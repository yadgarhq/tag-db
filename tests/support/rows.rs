//! Rows the suites seed and read back directly, and the curation calls.
//!
//! An S4 suite that needs an ALIAS, RETIRED or prefix row inserts it at the
//! storage level: a prefix row only a migration writes, and those suites
//! predate S5's curation RPCs. Reaching around the service for a fixture is
//! honest; the code under test never does.

use sqlx::Row as _;
use tonic::{Request, Status};
use yadgar_tag_db::pb::yadgar::common::v1::{Idempotency, Meta, Scope};
use yadgar_tag_db::pb::yadgar::tag::v1::tag_db_service_server::TagDbService as _;
use yadgar_tag_db::pb::yadgar::tag::v1::*;

use super::World;

/// The scope every S4 criterion names unless it says otherwise.
pub const PROJECT: &str = "acme/a";
pub const USER: &str = "u1";

pub const CANONICAL: i8 = TagStatus::Canonical as i8;
pub const PROPOSED: i8 = TagStatus::Proposed as i8;
pub const ALIAS: i8 = TagStatus::Alias as i8;
pub const RETIRED: i8 = TagStatus::Retired as i8;

/// A row as stored, for assertions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub id: String,
    pub version: u64,
    pub project_id: String,
    pub owner_user_id: String,
    pub created_by: String,
    pub visibility: i8,
    pub status: i8,
    pub canonical_urn: Option<String>,
    pub usage_count: u64,
    pub is_prefix: bool,
    pub is_reserved: bool,
    pub updated_at: i64,
}

pub fn scope() -> Option<Scope> {
    Some(Scope {
        project_id: PROJECT.into(),
        user_id: USER.into(),
        ..Default::default()
    })
}

pub fn key(k: &str) -> Option<Idempotency> {
    Some(Idempotency { key: k.into() })
}

/// A key no other call in the process uses: "a fresh key" in the criteria.
pub fn fresh_key() -> Option<Idempotency> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    key(&format!("test:{}", NEXT.fetch_add(1, Ordering::Relaxed)))
}

pub fn request(
    tags: &[&str],
    reject_unknown: bool,
    key: Option<Idempotency>,
) -> ResolveTagsRequest {
    #[allow(deprecated)]
    ResolveTagsRequest {
        scope: scope(),
        tags: tags.iter().map(|t| (*t).to_string()).collect(),
        allow_propose: false,
        idempotency: key,
        reject_unknown,
    }
}

impl World {
    /// `ResolveTags` as the criteria phrase it: `reject_unknown = false`,
    /// `allow_propose` unset, a fresh key.
    pub async fn resolve(&self, tags: &[&str]) -> Vec<ResolvedTag> {
        self.try_resolve(request(tags, false, fresh_key()))
            .await
            .expect("resolve")
    }

    pub async fn try_resolve(&self, req: ResolveTagsRequest) -> Result<Vec<ResolvedTag>, Status> {
        self.db
            .resolve_tags(Request::new(req))
            .await
            .map(|r| r.into_inner().tags)
    }

    /// `PromoteTag(id, expect_version)` with `key` under [`scope`].
    pub async fn promote(
        &self,
        id: &str,
        expect_version: u64,
        key: Option<Idempotency>,
    ) -> Result<Meta, Status> {
        self.promote_as(scope(), id, expect_version, key).await
    }

    pub async fn promote_as(
        &self,
        scope: Option<Scope>,
        id: &str,
        expect_version: u64,
        key: Option<Idempotency>,
    ) -> Result<Meta, Status> {
        self.db
            .promote_tag(Request::new(PromoteTagRequest {
                idempotency: key,
                scope,
                id: id.into(),
                expect_version,
            }))
            .await
            .map(|r| r.into_inner().meta.expect("a curation answer carries meta"))
    }

    /// `AliasTag(id -> canonical_urn, expect_version)` with `key`.
    pub async fn alias(
        &self,
        id: &str,
        canonical_urn: &str,
        expect_version: u64,
        key: Option<Idempotency>,
    ) -> Result<Meta, Status> {
        self.db
            .alias_tag(Request::new(AliasTagRequest {
                idempotency: key,
                scope: scope(),
                id: id.into(),
                canonical_urn: canonical_urn.into(),
                expect_version,
            }))
            .await
            .map(|r| r.into_inner().meta.expect("a curation answer carries meta"))
    }

    /// `RetireTag(id, expect_version)` with `key`.
    pub async fn retire(
        &self,
        id: &str,
        expect_version: u64,
        key: Option<Idempotency>,
    ) -> Result<Meta, Status> {
        self.db
            .retire_tag(Request::new(RetireTagRequest {
                idempotency: key,
                scope: scope(),
                id: id.into(),
                expect_version,
            }))
            .await
            .map(|r| r.into_inner().meta.expect("a curation answer carries meta"))
    }

    /// Insert a row the way curation or a migration would leave it.
    pub async fn seed_tag(
        &self,
        name: &str,
        status: i8,
        canonical_urn: Option<&str>,
        is_prefix: bool,
        usage_count: u64,
    ) -> String {
        let id = format!("yadgar:tag:test-{name}");
        sqlx::query(
            "INSERT INTO tag (id, project_id, owner_user_id, visibility, created_by,
                              updated_by, name, status, canonical_urn, usage_count, is_prefix)
             VALUES (?, ?, ?, 3, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(PROJECT)
        .bind(USER)
        .bind(USER)
        .bind(USER)
        .bind(name)
        .bind(status)
        .bind(canonical_urn)
        .bind(usage_count)
        .bind(is_prefix)
        .execute(&self.pool)
        .await
        .expect("seed a tag row");
        id
    }

    pub async fn stored(&self, name: &str) -> Option<Stored> {
        sqlx::query(
            "SELECT id, version, project_id, owner_user_id, created_by, visibility, status,
                    canonical_urn, usage_count, is_prefix, is_reserved,
                    CAST(UNIX_TIMESTAMP(updated_at) AS SIGNED) AS updated
               FROM tag WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .expect("read a tag row")
        .map(|r| Stored {
            id: r.get("id"),
            version: r.get("version"),
            project_id: r.get("project_id"),
            owner_user_id: r.get("owner_user_id"),
            created_by: r.get("created_by"),
            visibility: r.get("visibility"),
            status: r.get("status"),
            canonical_urn: r.get("canonical_urn"),
            usage_count: r.get("usage_count"),
            is_prefix: r.get("is_prefix"),
            is_reserved: r.get("is_reserved"),
            updated_at: r.get("updated"),
        })
    }

    pub async fn row(&self, name: &str) -> Stored {
        self.stored(name)
            .await
            .unwrap_or_else(|| panic!("no row named {name:?}"))
    }

    pub async fn usage(&self, name: &str) -> u64 {
        self.row(name).await.usage_count
    }

    pub async fn id_of(&self, name: &str) -> String {
        self.row(name).await.id
    }

    pub async fn count_rows(&self) -> i64 {
        sqlx::query("SELECT COUNT(*) AS n FROM tag")
            .fetch_one(&self.pool)
            .await
            .expect("count")
            .get("n")
    }

    /// How many idempotency claims `tag_write` holds: a refused call must
    /// leave none behind.
    pub async fn claims(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM tag_write")
            .fetch_one(&self.pool)
            .await
            .expect("count claims")
    }

    /// Every row's `(name, usage_count, version)`, to prove a call changed none.
    pub async fn snapshot(&self) -> Vec<(String, u64, u64)> {
        sqlx::query("SELECT name, usage_count, version FROM tag ORDER BY name")
            .fetch_all(&self.pool)
            .await
            .expect("snapshot")
            .iter()
            .map(|r| (r.get("name"), r.get("usage_count"), r.get("version")))
            .collect()
    }
}
