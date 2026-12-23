//! `ListTags`, `BatchGetTags` and `ExpandTags`: the three reads.
//!
//! None of them writes: no claim, no usage count, no row inserted. Each takes
//! one connection, its acquire bounded by the caller's deadline (ADR-1019),
//! and runs its statements outside a transaction, as task-db's reads do.
//!
//! Every tag row is ORG-visible (D51), so no read filters by scope; the scope
//! is carried for telemetry.

use std::collections::{HashMap, HashSet};

use sqlx::{MySqlConnection, Row as _};
use tonic::Status;
use yadgar_dial::Deadline;

use crate::pb::yadgar::tag::v1::*;
use crate::rows::{row_to_tag, COLUMNS};
use crate::service::TagDb;
use crate::status::{check_names, distinct, internal};
use crate::txn;

/// D56 bounds a page: 0 means 50, above 500 means 500 (`tag.proto`).
const MAX_PAGE: i32 = 500; // ADR-0569-EXCEPTION(CB): contract bound, not a knob — tag.proto states it.
const DEFAULT_PAGE: i32 = 50; // ADR-0569-EXCEPTION(CB): contract bound, not a knob — tag.proto states it.

/// `BatchGetTags` takes 1-500 ids (`tag.proto`).
pub const MAX_IDS: usize = 500; // ADR-0569-EXCEPTION(CB): contract bound, not a knob — tag.proto states it.

/// `ExpandTags` takes 1-32 names and answers at most 256 ids per name.
pub const MAX_NAMES: usize = crate::status::MAX_TAGS;
pub const MAX_EXPANSION: usize = 256; // ADR-0569-EXCEPTION(CB): contract bound, not a knob — tag.proto states it.

const URN: &str = "yadgar:tag:";
const ALIAS: i32 = TagStatus::Alias as i32;
const ALIAS_I8: i8 = TagStatus::Alias as i8;

impl TagDb {
    pub(crate) async fn list(
        &self,
        req: ListTagsRequest,
        deadline: Deadline,
    ) -> Result<ListTagsResponse, Status> {
        let limit = page_size(req.page_size);
        let mut sql = format!("SELECT {COLUMNS} FROM tag WHERE deleted_at IS NULL");
        if req.status.is_some() {
            sql.push_str(" AND status = ?");
        }
        if !req.page_token.is_empty() {
            // Keyset, not OFFSET: a page boundary is a value, so a row is
            // neither skipped nor repeated when the set changes between pages.
            sql.push_str(" AND id > ?");
        }
        // One more than asked for, to learn whether a next page exists.
        sql.push_str(" ORDER BY id LIMIT ?");

        // AUDIT: the interpolation is this module's column list and fixed
        // clauses; every caller value is bound.
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        if let Some(status) = req.status {
            // A value outside TagStatus matches no row: an empty page, not a
            // refusal tag.proto does not document (ADR-1621).
            query = query.bind(status);
        }
        if !req.page_token.is_empty() {
            query = query.bind(&req.page_token);
        }
        let mut held = txn::acquire(&self.pool, deadline).await?;
        let mut rows = query
            .bind(i64::from(limit) + 1)
            .fetch_all(held.conn())
            .await
            .map_err(internal)?;

        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let tags = rows.iter().map(row_to_tag).collect::<Result<Vec<_>, _>>()?;
        let next_page_token = match tags.last() {
            Some(last) if more => last.meta.as_ref().map(|m| m.id.clone()).unwrap_or_default(),
            _ => String::new(),
        };
        Ok(ListTagsResponse {
            tags,
            next_page_token,
        })
    }

    pub(crate) async fn batch_get(
        &self,
        req: BatchGetTagsRequest,
        deadline: Deadline,
    ) -> Result<BatchGetTagsResponse, Status> {
        check_ids(&req.ids)?;
        let ids = distinct(&req.ids);
        let mut held = txn::acquire(&self.pool, deadline).await?;
        let found = by_id(held.conn(), &ids).await?;

        let mut tags = Vec::with_capacity(ids.len());
        let mut unknown_ids = Vec::new();
        for id in &ids {
            match found.get(*id) {
                Some(tag) => tags.push(tag.clone()),
                None => unknown_ids.push((*id).to_string()),
            }
        }

        // One hop: an alias never points at an alias.
        let requested: HashSet<&str> = ids.iter().copied().collect();
        let targets: Vec<String> = tags
            .iter()
            .filter(|t| t.status == ALIAS && !requested.contains(t.canonical_urn.as_str()))
            .map(|t| t.canonical_urn.clone())
            .collect();
        let targets = distinct(&targets);
        let found = by_id(held.conn(), &targets).await?;
        tags.extend(targets.iter().filter_map(|id| found.get(*id).cloned()));

        Ok(BatchGetTagsResponse { tags, unknown_ids })
    }

    pub(crate) async fn expand(
        &self,
        req: ExpandTagsRequest,
        deadline: Deadline,
    ) -> Result<ExpandTagsResponse, Status> {
        if req.tags.is_empty() || req.tags.len() > MAX_NAMES {
            return Err(Status::invalid_argument(format!(
                "ExpandTags takes 1-{MAX_NAMES} names, not {}",
                req.tags.len()
            )));
        }
        check_names(&req.tags)?;
        let names = distinct(&req.tags);
        let mut held = txn::acquire(&self.pool, deadline).await?;
        let mut expansions = Vec::with_capacity(names.len());
        for name in names {
            expansions.push(expand_one(held.conn(), name).await?);
        }
        Ok(ExpandTagsResponse { expansions })
    }
}

/// A page size the caller did not set is 0, which would return nothing and
/// look like an empty store. Bounded above as well (D56).
fn page_size(requested: i32) -> i32 {
    match requested {
        n if n <= 0 => DEFAULT_PAGE,
        n if n > MAX_PAGE => MAX_PAGE,
        n => n,
    }
}

/// 1-500 ids, each a `yadgar:tag:` URN (`tag.proto`).
fn check_ids(ids: &[String]) -> Result<(), Status> {
    if ids.is_empty() || ids.len() > MAX_IDS {
        return Err(Status::invalid_argument(format!(
            "BatchGetTags takes 1-{MAX_IDS} ids, not {}",
            ids.len()
        )));
    }
    match ids
        .iter()
        .find(|id| id.strip_prefix(URN).is_none_or(str::is_empty))
    {
        Some(bad) => Err(Status::invalid_argument(format!(
            "{bad:?} is not a tag id (a {URN}<uuid> URN)"
        ))),
        None => Ok(()),
    }
}

/// The rows with these ids, keyed by id. One statement.
async fn by_id(conn: &mut MySqlConnection, ids: &[&str]) -> Result<HashMap<String, Tag>, Status> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let holes = vec!["?"; ids.len()].join(", ");
    let sql = format!("SELECT {COLUMNS} FROM tag WHERE id IN ({holes}) AND deleted_at IS NULL");
    // AUDIT: the interpolations are this module's column list and a count of
    // `?` placeholders; every id is bound.
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for id in ids {
        query = query.bind(*id);
    }
    let rows = query.fetch_all(conn).await.map_err(internal)?;
    rows.iter()
        .map(|row| {
            let tag = row_to_tag(row)?;
            let id = tag.meta.as_ref().map(|m| m.id.clone()).unwrap_or_default();
            Ok((id, tag))
        })
        .collect()
}

/// One name to its id set: the canonical id (the row's own, or an ALIAS
/// row's target) and every ALIAS id that points at it (OR9 (a)). An unknown
/// name, a prefix match with no row of its own included, is an empty set.
async fn expand_one(conn: &mut MySqlConnection, name: &str) -> Result<TagExpansion, Status> {
    let row = sqlx::query(
        "SELECT id, status, canonical_urn FROM tag WHERE name = ? AND deleted_at IS NULL",
    )
    .bind(name)
    .fetch_optional(&mut *conn)
    .await
    .map_err(internal)?;
    let Some(row) = row else {
        return Ok(TagExpansion {
            name: name.into(),
            canonical_id: String::new(),
            ids: Some(TagIdSet::default()),
        });
    };
    let status: i8 = row.try_get("status").map_err(internal)?;
    let canonical_id: String = if status == ALIAS_I8 {
        row.try_get::<Option<String>, _>("canonical_urn")
            .map_err(internal)?
            .unwrap_or_default()
    } else {
        row.try_get("id").map_err(internal)?
    };

    // One past the bound, to tell "exactly 256" from "more".
    let aliases: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM tag WHERE canonical_urn = ? AND status = ? AND deleted_at IS NULL \
         ORDER BY id LIMIT ?",
    )
    .bind(&canonical_id)
    .bind(ALIAS_I8)
    .bind(MAX_EXPANSION as i64)
    .fetch_all(&mut *conn)
    .await
    .map_err(internal)?;
    if 1 + aliases.len() > MAX_EXPANSION {
        return Err(Status::resource_exhausted(format!(
            "tag {name:?} expands to more than {MAX_EXPANSION} ids"
        )));
    }
    let mut ids = Vec::with_capacity(1 + aliases.len());
    ids.push(canonical_id.clone());
    ids.extend(aliases);
    Ok(TagExpansion {
        name: name.into(),
        canonical_id,
        ids: Some(TagIdSet { ids }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_size_is_bounded_both_ways() {
        assert_eq!(page_size(0), 50);
        assert_eq!(page_size(-1), 50);
        assert_eq!(page_size(7), 7);
        assert_eq!(page_size(1000), 500);
    }

    #[test]
    fn an_id_must_be_a_non_empty_tag_urn() {
        assert!(check_ids(&["yadgar:tag:x".into()]).is_ok());
        for bad in ["decision", "yadgar:tag:", "yadgar:task:x"] {
            assert!(check_ids(&[bad.into()]).is_err(), "{bad}");
        }
        assert!(check_ids(&[]).is_err());
    }
}
