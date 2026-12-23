//! `PromoteTag`, `AliasTag` and `RetireTag`: the curator's compare-and-set
//! on a tag's `status` and `canonical_urn` (`plans/the-tag-module.md`,
//! "Curation"; D51).
//!
//! | RPC        | From                         | To        |
//! | ---------- | ---------------------------- | --------- |
//! | PromoteTag | PROPOSED, RETIRED, ALIAS     | CANONICAL |
//! | AliasTag   | PROPOSED, CANONICAL, RETIRED | ALIAS     |
//! | RetireTag  | PROPOSED, CANONICAL          | RETIRED   |
//!
//! PromoteTag on an ALIAS clears `canonical_urn` (the reversal D51 needs). On
//! a CANONICAL row at the right version it changes nothing, `version`
//! included. Every other success moves `version` by one, stamps `updated_at`
//! and records the caller's `Scope.user_id` in `updated_by`: `tag` trusts its
//! caller for the actor, and the gateway decides who is an administrator.
//!
//! **ONE TRANSACTION, IN THIS ORDER (D5).**
//! 1. `AliasTag(x, x)` is refused before a connection is taken.
//! 2. The idempotency claim, first, so a repeated call replays its first
//!    answer instead of failing the version check it already moved past.
//! 3. The rows are LOCKED (`FOR UPDATE`), then every check reads the locked
//!    rows: two curators at one version cannot both pass.
//! 4. A refusal returns before `record`, so its claim rolls back with it and
//!    the key stays fresh.
//!
//! **THE LOCK ORDER IS ASCENDING BYTE ORDER OF THE ROW'S NAME**, the order
//! `ResolveTags` counts rows in (`crate::resolve`). `AliasTag` locks two rows,
//! the source and the target, so it first reads both names without a lock and
//! then locks one row per statement in name order. One `IN (...) FOR UPDATE`
//! would lock in primary-key order, which is the id's, and a resolve and an
//! alias on the same two rows would then deadlock (`tests/concurrency.rs`).
//! The target is locked though it is not written: every new alias holds its
//! target's lock, so "an alias points at it", read after the lock, cannot be
//! raced by an alias that has not committed.
//!
//! **TWO REFUSALS CARRY A REASON TOKEN** (ADR-1625, ADR-1645, ADR-1795, and
//! `tag.proto`): a stale `expect_version` is `FAILED_PRECONDITION`
//! `VERSION_MISMATCH: ...`, and an `id` or target no row has is `NOT_FOUND`
//! `UNKNOWN_TAG: ...`. Every other `FAILED_PRECONDITION` here starts with no
//! `WORD:` prefix, so the gateway keeps its 503 for it. A malformed `id` is
//! not refused for its shape: `tag.proto` documents no such refusal on
//! curation, so it is an id no row has.

use std::collections::HashMap;

use prost::Message as _;
use sqlx::{MySql, Row as _, Transaction};
use tonic::Status;
use yadgar_dial::Deadline;
use yadgar_store::idem::{self, Claim, ClaimTable, Claimed};

use crate::pb::yadgar::common::v1::{Idempotency, Meta, Scope};
use crate::pb::yadgar::tag::v1::*;
use crate::resolve::{Fail, CLAIM_TABLE};
use crate::retry::Retry;
use crate::rows::{row_to_tag, COLUMNS};
use crate::service::TagDb;
use crate::txn::{self, Held};

/// The rpc names a claim records (D9: a key used for another RPC is refused).
pub const PROMOTE_TAG: &str = "PromoteTag";
pub const ALIAS_TAG: &str = "AliasTag";
pub const RETIRE_TAG: &str = "RetireTag";

/// The reason tokens, spelled as `common.proto` lists them.
pub const VERSION_MISMATCH: &str = "VERSION_MISMATCH";
pub const UNKNOWN_TAG: &str = "UNKNOWN_TAG";

const CANONICAL: i8 = TagStatus::Canonical as i8;
const PROPOSED: i8 = TagStatus::Proposed as i8;
const ALIAS: i8 = TagStatus::Alias as i8;
const RETIRED: i8 = TagStatus::Retired as i8;

/// What a curation call asks for.
enum Op {
    Promote,
    Alias { target: String },
    Retire,
}

/// One curation call, as the transaction needs it.
struct Curate {
    rpc: &'static str,
    scope: Scope,
    key: String,
    id: String,
    expect_version: u64,
    op: Op,
    /// D9's payload: `id` and `expect_version`, and `canonical_urn` on
    /// `AliasTag` (`tag.proto`). Not the scope (the claim's key) or the key.
    payload: Vec<u8>,
}

fn key_of(idempotency: &Option<Idempotency>) -> String {
    idempotency
        .as_ref()
        .map(|i| i.key.clone())
        .unwrap_or_default()
}

impl TagDb {
    pub(crate) async fn promote(
        &self,
        req: PromoteTagRequest,
        deadline: Deadline,
    ) -> Result<PromoteTagResponse, Status> {
        let payload = PromoteTagRequest {
            id: req.id.clone(),
            expect_version: req.expect_version,
            ..Default::default()
        }
        .encode_to_vec();
        let meta = self
            .curate(
                Curate {
                    rpc: PROMOTE_TAG,
                    scope: req.scope.unwrap_or_default(),
                    key: key_of(&req.idempotency),
                    id: req.id,
                    expect_version: req.expect_version,
                    op: Op::Promote,
                    payload,
                },
                deadline,
            )
            .await?;
        Ok(PromoteTagResponse { meta: Some(meta) })
    }

    pub(crate) async fn alias(
        &self,
        req: AliasTagRequest,
        deadline: Deadline,
    ) -> Result<AliasTagResponse, Status> {
        let payload = AliasTagRequest {
            id: req.id.clone(),
            canonical_urn: req.canonical_urn.clone(),
            expect_version: req.expect_version,
            ..Default::default()
        }
        .encode_to_vec();
        let meta = self
            .curate(
                Curate {
                    rpc: ALIAS_TAG,
                    scope: req.scope.unwrap_or_default(),
                    key: key_of(&req.idempotency),
                    id: req.id,
                    expect_version: req.expect_version,
                    op: Op::Alias {
                        target: req.canonical_urn,
                    },
                    payload,
                },
                deadline,
            )
            .await?;
        Ok(AliasTagResponse { meta: Some(meta) })
    }

    pub(crate) async fn retire(
        &self,
        req: RetireTagRequest,
        deadline: Deadline,
    ) -> Result<RetireTagResponse, Status> {
        let payload = RetireTagRequest {
            id: req.id.clone(),
            expect_version: req.expect_version,
            ..Default::default()
        }
        .encode_to_vec();
        let meta = self
            .curate(
                Curate {
                    rpc: RETIRE_TAG,
                    scope: req.scope.unwrap_or_default(),
                    key: key_of(&req.idempotency),
                    id: req.id,
                    expect_version: req.expect_version,
                    op: Op::Retire,
                    payload,
                },
                deadline,
            )
            .await?;
        Ok(RetireTagResponse { meta: Some(meta) })
    }

    async fn curate(&self, call: Curate, deadline: Deadline) -> Result<Meta, Status> {
        if let Op::Alias { target } = &call.op {
            if *target == call.id {
                return Err(Status::invalid_argument(format!(
                    "AliasTag's canonical_urn equals its id ({:?}): a tag cannot be an alias \
                     of itself",
                    call.id
                )));
            }
        }
        let mut held = txn::acquire(&self.pool, deadline).await?;
        let claim = Claim {
            project_id: &call.scope.project_id,
            user_id: &call.scope.user_id,
            key: &call.key,
            rpc: call.rpc,
            caller: None,
        };
        let mut retry = Retry::new(deadline);
        loop {
            match once(&mut held, &call, &claim).await {
                Ok(meta) => return Ok(meta),
                Err(Fail::Answer(status)) => return Err(status),
                Err(Fail::Deadlock(e)) => retry.again(&e)?,
            }
        }
    }
}

/// A row as locked, with what the checks read.
struct Locked {
    /// The id as stored: what every statement after the lock binds.
    id: String,
    status: i8,
    version: u64,
    is_reserved: bool,
}

/// One attempt, in one READ COMMITTED transaction.
async fn once(held: &mut Held, call: &Curate, claim: &Claim<'_>) -> Result<Meta, Fail> {
    let table = ClaimTable::new(CLAIM_TABLE)?;
    let mut tx = held.begin_read_committed().await?;
    match idem::claim(&mut tx, &table, claim, &call.payload).await? {
        Claimed::Fresh => {}
        Claimed::Replay(stored) => {
            tx.rollback().await?;
            return Meta::decode(stored.as_slice()).map_err(|e| {
                tracing::error!(error = %e, rpc = call.rpc, "tag-db stored a curation answer it cannot decode");
                Fail::Answer(Status::internal("storage error"))
            });
        }
        Claimed::Differs => return Err(Status::invalid_argument(idem::DIFFERENT_REQUEST).into()),
        Claimed::DifferentOperation => {
            return Err(Status::invalid_argument(idem::DIFFERENT_OPERATION).into())
        }
    }

    let target = match &call.op {
        Op::Alias { target } => Some(target.as_str()),
        _ => None,
    };
    let mut locked = lock(&mut tx, &call.id, target).await?;
    let source = locked
        .remove(call.id.as_str())
        .ok_or_else(|| unknown(&format!("no tag has id {:?}", call.id)))?;
    let target = match target {
        Some(t) => Some((
            t,
            locked
                .remove(t)
                .ok_or_else(|| unknown(&format!("AliasTag's canonical_urn {t:?} names no tag")))?,
        )),
        None => None,
    };
    // From here on every statement binds the id AS STORED, never the
    // request's spelling (migration 4 makes the two equal; this keeps them so).
    let id = source.id.clone();
    if source.version != call.expect_version {
        return Err(Status::failed_precondition(format!(
            "{VERSION_MISMATCH}: tag {:?} is at version {}, not expect_version {}",
            id, source.version, call.expect_version
        ))
        .into());
    }

    let next = transition(&mut tx, call, &id, &source, target).await?;

    if let Some((status, canonical_urn)) = next {
        sqlx::query(
            "UPDATE tag SET status = ?, canonical_urn = ?, version = version + 1,
                            updated_by = ?, updated_at = CURRENT_TIMESTAMP
              WHERE id = ?",
        )
        .bind(status)
        .bind(canonical_urn)
        .bind(&call.scope.user_id)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    }

    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM tag WHERE id = ?"
    )))
    .bind(&id)
    .fetch_one(&mut *tx)
    .await?;
    let meta = row_to_tag(&row)?.meta.unwrap_or_default();
    idem::record(&mut tx, &table, claim, &meta.encode_to_vec()).await?;
    tx.commit().await?;
    Ok(meta)
}

/// The row `id` moves to, or `None` when PromoteTag finds it CANONICAL
/// already. Every refusal here is `FAILED_PRECONDITION` with no token, or
/// `INVALID_ARGUMENT` for an alias to itself.
async fn transition(
    tx: &mut Transaction<'_, MySql>,
    call: &Curate,
    id: &str,
    source: &Locked,
    target: Option<(&str, Locked)>,
) -> Result<Option<(i8, Option<String>)>, Fail> {
    Ok(match (&call.op, target) {
        (Op::Promote, _) if source.status == CANONICAL => None,
        (Op::Promote, _) => Some((CANONICAL, None::<String>)),
        (Op::Alias { .. }, Some((_, target))) => {
            if target.id == id {
                return Err(Status::invalid_argument(format!(
                    "AliasTag's canonical_urn names its own tag ({id:?}): a tag cannot be an \
                     alias of itself"
                ))
                .into());
            }
            if source.status == ALIAS {
                return Err(refused(
                    id,
                    "is an ALIAS; AliasTag moves a PROPOSED, CANONICAL or RETIRED tag",
                ));
            }
            if source.is_reserved {
                return Err(refused(id, "is reserved and cannot be aliased"));
            }
            if aliased(tx, id).await? {
                return Err(refused(id, "cannot be aliased: an alias points at it"));
            }
            if target.status != CANONICAL {
                return Err(refused(
                    &target.id,
                    "is not CANONICAL, so it cannot be an alias target",
                ));
            }
            Some((ALIAS, Some(target.id)))
        }
        (Op::Retire, _) => {
            if source.status != PROPOSED && source.status != CANONICAL {
                return Err(refused(
                    id,
                    "is an ALIAS or RETIRED; RetireTag moves a PROPOSED or CANONICAL tag",
                ));
            }
            if source.is_reserved {
                return Err(refused(id, "is reserved and cannot be retired"));
            }
            if aliased(tx, id).await? {
                return Err(refused(id, "cannot be retired: an alias points at it"));
            }
            Some((RETIRED, None))
        }
        (Op::Alias { .. }, None) => {
            // `lock` answered every id it was given or `unknown` refused it.
            tracing::error!(%id, "tag-db lost an AliasTag target it had locked");
            return Err(Status::internal("storage error").into());
        }
    })
}

/// Lock the rows of `id` and `target` in ascending order of their names,
/// one statement per row, and return what each check needs, keyed by id. An
/// id no row has is absent from the map.
async fn lock(
    tx: &mut Transaction<'_, MySql>,
    id: &str,
    target: Option<&str>,
) -> Result<HashMap<String, Locked>, Fail> {
    // (name, the id as requested, the id as stored).
    let mut named: Vec<(String, String, String)> = Vec::with_capacity(2);
    for want in std::iter::once(id).chain(target) {
        // A non-locking read: the name says where this row falls in the
        // order. A name never changes, so the order read here holds.
        let found = sqlx::query("SELECT id, name FROM tag WHERE id = ? AND deleted_at IS NULL")
            .bind(want)
            .fetch_optional(&mut **tx)
            .await?;
        if let Some(row) = found {
            let stored: String = row.try_get("id")?;
            named.push((row.try_get("name")?, want.to_string(), stored));
        }
    }
    named.sort_unstable();

    let mut locked = HashMap::with_capacity(named.len());
    for (_, want, stored) in named {
        let found = sqlx::query(
            "SELECT status, version, is_reserved FROM tag
              WHERE id = ? AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(&stored)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(row) = found {
            locked.insert(
                want,
                Locked {
                    id: stored,
                    status: row.try_get("status")?,
                    version: row.try_get("version")?,
                    is_reserved: row.try_get("is_reserved")?,
                },
            );
        }
    }
    Ok(locked)
}

/// Whether an ALIAS row points at `id`. Only an ALIAS carries a
/// `canonical_urn`: PromoteTag clears it. Read after `id`'s lock is held, and
/// every new alias holds its target's lock, so no uncommitted alias can be
/// missed.
async fn aliased(tx: &mut Transaction<'_, MySql>, id: &str) -> Result<bool, Fail> {
    let hit =
        sqlx::query("SELECT 1 FROM tag WHERE canonical_urn = ? AND deleted_at IS NULL LIMIT 1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(hit.is_some())
}

fn unknown(what: &str) -> Fail {
    Fail::Answer(Status::not_found(format!("{UNKNOWN_TAG}: {what}")))
}

/// A `FAILED_PRECONDITION` with no reason token: the message starts with the
/// word "tag", never a `WORD:` prefix.
fn refused(id: &str, why: &str) -> Fail {
    Fail::Answer(Status::failed_precondition(format!("tag {id:?} {why}")))
}
