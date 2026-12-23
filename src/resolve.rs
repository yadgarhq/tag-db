//! `ResolveTags`: a name to the id a record stores (ADR-1796), counting each
//! use (`plans/the-tag-module.md`, "Resolution").
//!
//! **RESOLUTION, PER DISTINCT NAME.** An exact row of any status wins: a
//! CANONICAL, RETIRED or PROPOSED row answers itself, an ALIAS answers its
//! target (`substituted`). Else a CANONICAL prefix row shorter than the name
//! makes the name CANONICAL, and a writing call inserts a CANONICAL row for the
//! full name (ADR-1799, OR8 (a)). Else the name is unknown: a writing call
//! inserts it PROPOSED, a read-only call (`reject_unknown`) refuses the whole
//! request naming every unknown name. `allow_propose` is ignored (ADR-1621).
//!
//! **THE ROW A NAME WRITES IS ALWAYS THE ROW OF THAT NAME.** Its own row, its
//! alias row (the alias is counted, not the target), or the row the call
//! inserts. So the lock order the plan asks for, "ascending byte order of the
//! name of the row written", is the sorted distinct names, and two calls that
//! name `p` and `q` in opposite orders lock them in the same one.
//!
//! **A USAGE COUNT IS NOT AN EDIT.** It moves neither `version` (D8: the
//! curator's compare-and-set must not lose to every writer) nor `updated_at`,
//! which the schema would otherwise stamp `ON UPDATE`.

use prost::Message as _;
use sqlx::{MySql, MySqlConnection, Row as _, Transaction};
use tonic::Status;
use yadgar_dial::Deadline;
use yadgar_store::idem::{self, Claim, ClaimTable, Claimed, IdemError};

use crate::pb::yadgar::common::v1::Scope;
use crate::pb::yadgar::tag::v1::*;
use crate::retry::Retry;
use crate::service::TagDb;
use crate::status::{check_count, check_names, deadlocked, distinct, internal};
use crate::txn::{self, Held};

/// The rpc name a claim records, so a key reused for a curation RPC is
/// refused (D9).
pub const RESOLVE_TAGS: &str = "ResolveTags";

/// The claim table migration 2 creates.
pub const CLAIM_TABLE: &str = "tag_write";

const ORG: i8 = 3;
const CANONICAL: i8 = TagStatus::Canonical as i8;
const PROPOSED: i8 = TagStatus::Proposed as i8;
const ALIAS: i8 = TagStatus::Alias as i8;

/// Why one attempt failed: a deadlock the loop may retry, or an answer.
/// Curation (`crate::write`) runs the same loop.
pub(crate) enum Fail {
    Deadlock(sqlx::Error),
    Answer(Status),
}

impl From<sqlx::Error> for Fail {
    fn from(e: sqlx::Error) -> Self {
        if deadlocked(&e) {
            Fail::Deadlock(e)
        } else {
            Fail::Answer(internal(e))
        }
    }
}

impl From<Status> for Fail {
    fn from(s: Status) -> Self {
        Fail::Answer(s)
    }
}

impl From<IdemError> for Fail {
    fn from(e: IdemError) -> Self {
        match e {
            IdemError::Database(e) => e.into(),
            IdemError::InvalidTable(t) => {
                tracing::error!(table = %t, "tag-db claim table name refused");
                Fail::Answer(Status::internal("storage error"))
            }
        }
    }
}

/// What D9's fingerprint is taken over: `tags` in the order sent and
/// `reject_unknown`. Not `allow_propose` (ignored, ADR-1621), not the scope
/// (the claim's key) and not the key. Prost encodes a message with only these
/// two fields set to the same bytes every time.
fn payload(req: &ResolveTagsRequest) -> Vec<u8> {
    ResolveTagsRequest {
        tags: req.tags.clone(),
        reject_unknown: req.reject_unknown,
        ..Default::default()
    }
    .encode_to_vec()
}

impl TagDb {
    pub(crate) async fn resolve(
        &self,
        req: ResolveTagsRequest,
        deadline: Deadline,
    ) -> Result<ResolveTagsResponse, Status> {
        check_count(RESOLVE_TAGS, req.tags.len())?;
        check_names(&req.tags)?;
        let names = distinct(&req.tags);
        let mut held = txn::acquire(&self.pool, deadline).await?;
        if req.reject_unknown {
            return read_only(&mut held, &names).await;
        }

        let scope = req.scope.clone().unwrap_or_default();
        let key = req.idempotency.as_ref().map_or("", |i| i.key.as_str());
        let payload = payload(&req);
        let claim = Claim {
            project_id: &scope.project_id,
            user_id: &scope.user_id,
            key,
            rpc: RESOLVE_TAGS,
            caller: None,
        };
        let mut retry = Retry::new(deadline);
        loop {
            match write_once(&mut held, &scope, &claim, &payload, &names).await {
                Ok(response) => return Ok(response),
                Err(Fail::Answer(status)) => return Err(status),
                Err(Fail::Deadlock(e)) => retry.again(&e)?,
            }
        }
    }
}

/// One attempt of a writing call, in one READ COMMITTED transaction (D5):
/// claim first, count each name in ascending order, answer in request order.
async fn write_once(
    held: &mut Held,
    scope: &Scope,
    claim: &Claim<'_>,
    payload: &[u8],
    names: &[&str],
) -> Result<ResolveTagsResponse, Fail> {
    let table = ClaimTable::new(CLAIM_TABLE)?;
    let mut tx = held.begin_read_committed().await?;
    match idem::claim(&mut tx, &table, claim, payload).await? {
        Claimed::Fresh => {}
        Claimed::Replay(stored) => {
            tx.rollback().await?;
            return ResolveTagsResponse::decode(stored.as_slice()).map_err(|e| {
                tracing::error!(error = %e, "tag-db stored a ResolveTags answer it cannot decode");
                Fail::Answer(Status::internal("storage error"))
            });
        }
        Claimed::Differs => return Err(Status::invalid_argument(idem::DIFFERENT_REQUEST).into()),
        Claimed::DifferentOperation => {
            return Err(Status::invalid_argument(idem::DIFFERENT_OPERATION).into())
        }
    }

    let mut ordered = names.to_vec();
    ordered.sort_unstable();
    for name in ordered {
        count(&mut tx, scope, name).await?;
    }

    let mut tags = Vec::with_capacity(names.len());
    for name in names {
        let row = exact(&mut *tx, name).await?.ok_or_else(|| {
            tracing::error!(%name, "tag-db counted a row it cannot read back");
            Status::internal("storage error")
        })?;
        tags.push(answer(&mut tx, name, row).await?);
    }
    let response = ResolveTagsResponse { tags };
    idem::record(&mut tx, &table, claim, &response.encode_to_vec()).await?;
    tx.commit().await?;
    Ok(response)
}

/// Add one use to the row of `name`, inserting it first when no row has it.
///
/// An existing row is counted by id. A missing one is inserted CANONICAL
/// under a prefix (OR8 (a)) or PROPOSED otherwise, with
/// `INSERT ... ON DUPLICATE KEY UPDATE`, so two first sightings that race give
/// one row counted twice and neither call fails. The losing racer's minted id
/// is discarded: the answer reads the row back by name.
async fn count(tx: &mut Transaction<'_, MySql>, scope: &Scope, name: &str) -> Result<(), Fail> {
    if let Some(row) = exact(&mut **tx, name).await? {
        sqlx::query(
            "UPDATE tag SET usage_count = usage_count + 1, updated_at = updated_at WHERE id = ?",
        )
        .bind(&row.id)
        .execute(&mut **tx)
        .await?;
        return Ok(());
    }
    let status = if under_prefix(&mut **tx, name).await? {
        CANONICAL
    } else {
        PROPOSED
    };
    sqlx::query(
        "INSERT INTO tag (id, project_id, owner_user_id, visibility, created_by, updated_by,
                          name, status, usage_count)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1)
         ON DUPLICATE KEY UPDATE usage_count = usage_count + 1, updated_at = updated_at",
    )
    .bind(format!("yadgar:tag:{}", uuid::Uuid::now_v7()))
    .bind(&scope.project_id)
    .bind(&scope.user_id)
    .bind(ORG)
    .bind(&scope.user_id)
    .bind(&scope.user_id)
    .bind(name)
    .bind(status)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A read-only call (`reject_unknown = true`): no claim, no count, no row
/// inserted (ADR-1795, OR2 (a)). A prefix match with no row of its own
/// answers CANONICAL with an empty id (OR8 (a)).
///
/// Its reads run in ONE READ COMMITTED transaction (D5: one call, one
/// transaction), the same isolation as a writing call. It writes nothing, so
/// it rolls back.
async fn read_only(held: &mut Held, names: &[&str]) -> Result<ResolveTagsResponse, Status> {
    let mut tx = held.begin_read_committed().await?;
    let mut tags = Vec::with_capacity(names.len());
    let mut unknown = Vec::new();
    for name in names {
        match exact(&mut *tx, name).await.map_err(internal)? {
            Some(row) => tags.push(answer(&mut tx, name, row).await.map_err(fail_status)?),
            None if under_prefix(&mut *tx, name).await.map_err(internal)? => {
                tags.push(resolved(name, name, CANONICAL, false, ""));
            }
            None => unknown.push(format!("{name:?}")),
        }
    }
    tx.rollback().await.map_err(internal)?;
    if unknown.is_empty() {
        Ok(ResolveTagsResponse { tags })
    } else {
        Err(Status::invalid_argument(format!(
            "reject_unknown is set and {} tag(s) are not in the vocabulary: {}",
            unknown.len(),
            unknown.join(", ")
        )))
    }
}

fn fail_status(f: Fail) -> Status {
    match f {
        Fail::Answer(s) => s,
        Fail::Deadlock(e) => internal(e),
    }
}

/// The columns resolution needs of one row.
struct Found {
    id: String,
    status: i8,
    canonical_urn: Option<String>,
}

/// The row named exactly `name`, by a non-locking read.
///
/// **A SOFT-DELETED ROW IS NOT FOUND**, as on every read here and in
/// `ListTags`. Slice 1 never sets `deleted_at` (Delete is a non-goal of S4),
/// so this changes nothing today. The unique key on `name` spans deleted
/// rows, though: a writing call that names a deleted tag collides with it,
/// cannot read the row back, and answers `INTERNAL` with its transaction
/// rolled back. It never counts or revives the deleted row. The stage that
/// adds delete decides what such a name resolves to. Under READ COMMITTED
/// it sees the latest committed row, and this transaction's own writes.
async fn exact<'c, E>(conn: E, name: &str) -> Result<Option<Found>, sqlx::Error>
where
    E: sqlx::Executor<'c, Database = MySql>,
{
    sqlx::query("SELECT id, status, canonical_urn FROM tag WHERE name = ? AND deleted_at IS NULL")
        .bind(name)
        .fetch_optional(conn)
        .await?
        .map(|r| {
            Ok(Found {
                id: r.try_get("id")?,
                status: r.try_get("status")?,
                canonical_urn: r.try_get("canonical_urn")?,
            })
        })
        .transpose()
}

/// Whether a CANONICAL prefix row shorter than `name` begins it. Which prefix
/// matched changes nothing under OR8 (a), so this asks only whether one did.
async fn under_prefix<'c, E>(conn: E, name: &str) -> Result<bool, sqlx::Error>
where
    E: sqlx::Executor<'c, Database = MySql>,
{
    let hit = sqlx::query(
        "SELECT 1 FROM tag
          WHERE is_prefix = TRUE AND status = ? AND deleted_at IS NULL
            AND CHAR_LENGTH(name) < CHAR_LENGTH(?)
            AND LEFT(?, CHAR_LENGTH(name)) = name
          LIMIT 1",
    )
    .bind(CANONICAL)
    .bind(name)
    .bind(name)
    .fetch_optional(conn)
    .await?;
    Ok(hit.is_some())
}

/// The answer for `name`, whose row is `row`: the row itself, or the target
/// of an ALIAS (`substituted`, the target's id, ADR-1796).
async fn answer(conn: &mut MySqlConnection, name: &str, row: Found) -> Result<ResolvedTag, Fail> {
    if row.status != ALIAS {
        return Ok(resolved(name, name, row.status, false, &row.id));
    }
    let target = row.canonical_urn.unwrap_or_default();
    let found = sqlx::query("SELECT name, status FROM tag WHERE id = ? AND deleted_at IS NULL")
        .bind(&target)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(found) = found else {
        tracing::error!(%name, %target, "tag-db alias points at no row");
        return Err(Status::internal("storage error").into());
    };
    let canonical: String = found.try_get("name")?;
    let status: i8 = found.try_get("status")?;
    Ok(resolved(name, &canonical, status, true, &target))
}

fn resolved(
    submitted: &str,
    canonical: &str,
    status: i8,
    substituted: bool,
    id: &str,
) -> ResolvedTag {
    ResolvedTag {
        submitted: submitted.into(),
        canonical: canonical.into(),
        status: i32::from(status),
        substituted,
        id: id.into(),
    }
}
