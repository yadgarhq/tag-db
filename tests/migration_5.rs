//! Migration 5: the `Meta` envelope references and `tag.name` compare byte for
//! byte (yaadgaar #1492, ADR-1808; the same class as task-db's migration 12,
//! project-db's migration 10 and iam-db's migration 24).
//!
//! Migration 4 moved `tag.id`, `tag.canonical_urn` and the three `tag_write`
//! claim-key columns. Migration 1 left the five envelope references of `tag`
//! (`project_id`, `owner_user_id`, `team_id`, `created_by`, `updated_by`) on
//! the server default, `utf8mb4_uca1400_ai_ci`, which is PAD SPACE and folds
//! case, and `tag.name` on `utf8mb4_bin`, which is PAD SPACE.
//!
//! The claim-key half of the criterion (`k` and `k ` are two claims) is
//! migration 4's and stays in `tests/idempotency.rs`
//! (`a_key_and_the_same_key_with_a_trailing_space_are_distinct_claims`).
//!
//! The shape test reads `information_schema`, so it also proves that type,
//! nullability and default survived the MODIFY. The upgrade tests build at 4,
//! write rows, and run the ordinary `apply` over them.

mod support;

use sqlx::{Connection, MySqlPool};
use support::*;
use tonic::{Code, Request};
use yadgar_store::migrate::{MigrationError, MigrationSet};
use yadgar_tag_db::pb::yadgar::tag::v1::tag_db_service_server::TagDbService as _;
use yadgar_tag_db::pb::yadgar::tag::v1::*;
use yadgar_tag_db::schema;

/// The migration this file tests, and the head of the set.
const HEAD: u64 = 5;

/// `(column, COLUMN_TYPE, COLUMN_DEFAULT)` for every `tag` column migration 5
/// moves. Each is NOT NULL. `COLUMN_DEFAULT` is as MariaDB 11.8 reports it:
/// `None` for no default, `Some("''")` for `DEFAULT ''`.
const MOVED: [(&str, &str, Option<&str>); 6] = [
    ("project_id", "varchar(255)", None),
    ("owner_user_id", "varchar(64)", None),
    ("team_id", "varchar(64)", Some("''")),
    ("created_by", "varchar(64)", None),
    ("updated_by", "varchar(64)", None),
    ("name", "varchar(64)", None),
];

/// `(table, column)` moved to `utf8mb4_nopad_bin` by migration 4.
const MOVED_BY_4: [(&str, &str); 5] = [
    ("tag", "id"),
    ("tag", "canonical_urn"),
    ("tag_write", "project_id"),
    ("tag_write", "user_id"),
    ("tag_write", "idem_key"),
];

/// A character column that stays where it is, and why: `tag_write.rpc` is one
/// of this crate's RPC-name literals, which `yadgar-store`'s claim unit reads
/// back and compares in Rust (`stored_rpc != claim.rpc`, byte equality). No
/// SQL compares it, so moving it would copy `tag_write` for nothing.
const KEPT: [(&str, &str); 1] = [("tag_write", "rpc")];

async fn count(pool: &MySqlPool, sql: &str) -> i64 {
    // AUDIT: `sql` is a literal in this file.
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_one(pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

// ------------------------------------------------------------- behaviour

/// The seed rows carry `project_id` `yadgar:project:01a1…` and the system
/// user as owner and actor. A lookup by any of those references, upper-cased
/// or with a trailing space, finds no row.
#[tokio::test]
async fn a_variant_envelope_reference_does_not_match_the_stored_row() {
    let w = World::fresh("tag_db_m5_envelope").await;
    for column in ["project_id", "owner_user_id", "created_by", "updated_by"] {
        // AUDIT: `column` is a literal in this file.
        let stored: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT {column} FROM tag WHERE name = 'decision'"
        )))
        .fetch_one(&w.pool)
        .await
        .expect("the seed row");
        assert_ne!(stored.to_uppercase(), stored, "{column} holds letters");
        for variant in [stored.clone(), format!("{stored} "), stored.to_uppercase()] {
            // AUDIT: `column` is a literal in this file.
            let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM tag WHERE name = 'decision' AND {column} = ?"
            )))
            .bind(&variant)
            .fetch_one(&w.pool)
            .await
            .expect("count");
            assert_eq!(n, i64::from(variant == stored), "{column} {variant:?}");
        }
    }
}

/// `team_id` defaults to `''`: a single space no longer matches it.
#[tokio::test]
async fn a_space_does_not_match_the_empty_team_id() {
    let w = World::fresh("tag_db_m5_team").await;
    let n = count(&w.pool, "SELECT COUNT(*) FROM tag WHERE team_id = ' '").await;
    assert_eq!(n, 0);
    let all = count(&w.pool, "SELECT COUNT(*) FROM tag WHERE team_id = ''").await;
    assert_eq!(all, count(&w.pool, "SELECT COUNT(*) FROM tag").await);
}

/// `name` was `utf8mb4_bin`, PAD SPACE: `WHERE name = 'decision '` found the
/// `decision` row. The CHECK kept a space out of the column, not out of a
/// comparison.
#[tokio::test]
async fn a_name_with_a_trailing_space_does_not_match_the_stored_row() {
    let w = World::fresh("tag_db_m5_name").await;
    for (variant, expected) in [("decision", 1), ("decision ", 0), ("Decision", 0)] {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tag WHERE name = ?")
            .bind(variant)
            .fetch_one(&w.pool)
            .await
            .expect("count");
        assert_eq!(n, expected, "{variant:?}");
    }
}

/// Through the service: `ResolveTags` and `ExpandTags` refuse a name with a
/// trailing space or in upper case before any lookup, and write nothing. The
/// column no longer depends on that refusal to keep the variant apart.
#[tokio::test]
async fn resolve_and_expand_refuse_a_variant_name_and_write_nothing() {
    let w = World::fresh("tag_db_m5_rpc").await;
    let before = w.snapshot().await;
    let claims = w.claims().await;
    for variant in ["decision ", "Decision"] {
        let resolve = w
            .try_resolve(request(&[variant], false, fresh_key()))
            .await
            .expect_err("a variant is not a normalised name");
        assert_eq!(resolve.code(), Code::InvalidArgument, "{variant:?}");
        let expand =
            w.db.expand_tags(Request::new(ExpandTagsRequest {
                scope: scope(),
                tags: vec![variant.to_string()],
            }))
            .await
            .expect_err("a variant is not a normalised name");
        assert_eq!(expand.code(), Code::InvalidArgument, "{variant:?}");
    }
    assert_eq!(w.snapshot().await, before);
    assert_eq!(w.claims().await, claims);
}

// ----------------------------------------------------------------- shape

/// Every moved column is `utf8mb4` / `utf8mb4_nopad_bin`, keeps the type,
/// nullability and default migration 1 gave it, and is not generated.
#[tokio::test]
async fn every_envelope_reference_and_the_name_are_nopad_bin_with_their_shape_kept() {
    let w = World::fresh("tag_db_m5_shape").await;
    for (column, ty, default) in MOVED {
        let row: (String, String, String, String, Option<String>, String) = sqlx::query_as(
            "SELECT CAST(CHARACTER_SET_NAME AS CHAR), CAST(COLLATION_NAME AS CHAR),
                    CAST(COLUMN_TYPE AS CHAR), CAST(IS_NULLABLE AS CHAR),
                    CAST(COLUMN_DEFAULT AS CHAR), CAST(IS_GENERATED AS CHAR)
               FROM information_schema.COLUMNS
              WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'tag' AND COLUMN_NAME = ?",
        )
        .bind(column)
        .fetch_one(&w.pool)
        .await
        .unwrap_or_else(|e| panic!("tag.{column}: {e}"));
        assert_eq!(row.0, "utf8mb4", "tag.{column} character set");
        assert_eq!(row.1, "utf8mb4_nopad_bin", "tag.{column} collation");
        assert_eq!(row.2, ty, "tag.{column} type");
        assert_eq!(row.3, "NO", "tag.{column} nullability");
        assert_eq!(row.4.as_deref(), default, "tag.{column} default");
        assert_eq!(row.5, "NEVER", "tag.{column} is not generated");
    }
}

/// No character column outside `MOVED`, `MOVED_BY_4` and `KEPT` exists: a new
/// one has to be classified here. Every column but the kept ones is nopad.
#[tokio::test]
async fn every_character_column_is_classified() {
    let w = World::fresh("tag_db_m5_census").await;
    let all: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT CAST(TABLE_NAME AS CHAR), CAST(COLUMN_NAME AS CHAR),
                CAST(COLLATION_NAME AS CHAR)
           FROM information_schema.COLUMNS
          WHERE TABLE_SCHEMA = DATABASE() AND CHARACTER_SET_NAME IS NOT NULL
            AND TABLE_NAME IN ('tag', 'tag_write')
          ORDER BY TABLE_NAME, COLUMN_NAME",
    )
    .fetch_all(&w.pool)
    .await
    .expect("columns");
    for (table, column, collation) in &all {
        let moved = (table == "tag" && MOVED.iter().any(|m| m.0 == column))
            || MOVED_BY_4.iter().any(|m| m.0 == table && m.1 == column);
        let kept = KEPT.iter().any(|k| k.0 == table && k.1 == column);
        assert!(moved || kept, "{table}.{column} is not classified");
        if moved {
            assert_eq!(collation, "utf8mb4_nopad_bin", "{table}.{column}");
        }
    }
    assert_eq!(all.len(), MOVED.len() + MOVED_BY_4.len() + KEPT.len());
    let tables = count(
        &w.pool,
        "SELECT COUNT(*) FROM information_schema.TABLES
          WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME <> 'yadgar_schema_migrations'",
    )
    .await;
    assert_eq!(tables, 2, "a new table has to be classified here");
}

// --------------------------------------------------------------- upgrade

/// This release's migrations 1-4, the store as the previous release left it.
fn through_4() -> MigrationSet {
    MigrationSet::new(
        schema::migrations()
            .expect("set")
            .pending_after(0)
            .filter(|m| m.version < HEAD)
            .cloned()
            .collect(),
    )
    .expect("the previous release's set")
}

/// An empty database named `name`, with nothing applied.
async fn empty(name: &str) -> MySqlPool {
    assert_test_db_name(name);
    let mut root = sqlx::MySqlConnection::connect(&dsn())
        .await
        .expect("connect");
    for stmt in [
        format!("DROP DATABASE IF EXISTS {name}"),
        format!("CREATE DATABASE {name}"),
    ] {
        // AUDIT: `name` is a literal in this file, checked above.
        sqlx::raw_sql(sqlx::AssertSqlSafe(stmt))
            .execute(&mut root)
            .await
            .expect("ddl");
    }
    sqlx::mysql::MySqlPoolOptions::new()
        .max_connections(4)
        .connect(&format!("{}/{name}", base_dsn()))
        .await
        .expect("pool")
}

async fn apply(pool: &MySqlPool, set: &MigrationSet) -> Result<u64, MigrationError> {
    yadgar_store::migrate::apply(pool, set, &lock()).await
}

async fn apply_full(pool: &MySqlPool) -> Result<u64, MigrationError> {
    apply(pool, &schema::migrations().expect("set")).await
}

async fn ledger_head(pool: &MySqlPool) -> u64 {
    count(
        pool,
        "SELECT CAST(MAX(version) AS SIGNED) FROM yadgar_schema_migrations",
    )
    .await as u64
}

/// A store at 4 with a proposed tag and an alias beside the four seed rows,
/// and one claim.
async fn at_4_with_rows(name: &str) -> MySqlPool {
    let pool = empty(name).await;
    assert_eq!(apply(&pool, &through_4()).await.expect("1-4"), 4);
    for stmt in [
        "INSERT INTO tag (id, project_id, owner_user_id, team_id, visibility, created_by,
                          updated_by, name, status)
         VALUES ('yadgar:tag:0192f3a4-0000-7000-8000-0000000000a1', 'acme/a', 'u1', 't1', 3,
                 'u1', 'u1', 'new-thing', 2)",
        "INSERT INTO tag (id, project_id, owner_user_id, visibility, created_by, updated_by,
                          name, status, canonical_urn)
         VALUES ('yadgar:tag:0192f3a4-0000-7000-8000-0000000000a2', 'acme/a', 'u1', 3, 'u1',
                 'u1', 'decisions', 3, 'yadgar:tag:7c290f69-dc22-5287-bd8f-4d4e063672ef')",
        "INSERT INTO tag_write (project_id, user_id, idem_key, rpc, response)
         VALUES ('acme/a', 'u1', 'k', 'ResolveTags', '')",
    ] {
        sqlx::raw_sql(stmt)
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("seed at 4: {stmt}: {e}"));
    }
    pool
}

/// MariaDB's own error number for a refused statement.
fn code(err: &sqlx::Error) -> String {
    err.as_database_error()
        .and_then(|e| e.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
        .map(|e| e.number().to_string())
        .unwrap_or_else(|| panic!("not a MariaDB refusal: {err}"))
}

/// Over a database at 4 that holds rows, migration 5 applies and keeps every
/// row, the CHECK on `name`, the UNIQUE on `name`, both primary keys and the
/// `canonical_urn` index. The CHECK still refuses `Foo` and the UNIQUE a
/// second `decision`.
#[tokio::test]
async fn migration_5_keeps_the_rows_and_the_constraints() {
    let pool = at_4_with_rows("tag_db_m5_upgrade").await;

    assert_eq!(apply_full(&pool).await.expect("migrate"), HEAD);
    assert_eq!(ledger_head(&pool).await, HEAD);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM tag").await, 6);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM tag_write").await, 1);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM tag WHERE name = 'new-thing' AND project_id = 'acme/a'
                AND owner_user_id = 'u1' AND team_id = 't1' AND created_by = 'u1'
                AND updated_by = 'u1'"
        )
        .await,
        1,
        "the values are unchanged"
    );

    let checks: Vec<String> = sqlx::query_scalar(
        "SELECT CAST(CONSTRAINT_NAME AS CHAR) FROM information_schema.CHECK_CONSTRAINTS
          WHERE CONSTRAINT_SCHEMA = DATABASE() ORDER BY CONSTRAINT_NAME",
    )
    .fetch_all(&pool)
    .await
    .expect("check constraints");
    assert_eq!(checks, ["ck_tag_name"]);

    let indexes: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT DISTINCT CAST(TABLE_NAME AS CHAR), CAST(INDEX_NAME AS CHAR),
                CAST(NON_UNIQUE AS SIGNED)
           FROM information_schema.STATISTICS
          WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME IN ('tag', 'tag_write')
          ORDER BY 1, 2",
    )
    .fetch_all(&pool)
    .await
    .expect("indexes");
    let own = |t: &str, i: &str, n: i64| (t.to_string(), i.to_string(), n);
    assert_eq!(
        indexes,
        [
            own("tag", "ix_tag_canonical_urn", 1),
            own("tag", "PRIMARY", 0),
            own("tag", "uq_tag_name", 0),
            own("tag_write", "PRIMARY", 0),
        ]
    );

    let insert = |id: &'static str, name: &'static str| {
        sqlx::query(
            "INSERT INTO tag (id, project_id, owner_user_id, visibility, created_by,
                              updated_by, name, status)
             VALUES (?, 'p', 'u', 3, 'u', 'u', ?, 2)",
        )
        .bind(id)
        .bind(name)
        .execute(&pool)
    };
    let upper = insert("yadgar:tag:upper", "Foo").await.expect_err("Foo");
    assert_eq!(code(&upper), "4025", "the CHECK still refuses: {upper}");
    let dup = insert("yadgar:tag:dup", "decision").await.expect_err("dup");
    assert_eq!(code(&dup), "1062", "the UNIQUE still refuses: {dup}");
}

/// Nothing in a row can fail migration 5: `tag` has no foreign key, and the
/// new collation only holds apart what the old ones held apart. A row whose
/// envelope references differ from another's only by case or a trailing space
/// keeps its bytes exactly, and afterwards matches only its own spelling.
#[tokio::test]
async fn a_variant_spelled_reference_keeps_its_bytes_and_matches_only_itself() {
    let pool = at_4_with_rows("tag_db_m5_variant_row").await;
    sqlx::raw_sql(
        "INSERT INTO tag (id, project_id, owner_user_id, team_id, visibility, created_by,
                          updated_by, name, status)
         VALUES ('yadgar:tag:0192f3a4-0000-7000-8000-0000000000a3', 'ACME/a ', 'U1 ', 'T1', 3,
                 'U1', 'u1 ', 'other-thing', 2)",
    )
    .execute(&pool)
    .await
    .expect("a variant-spelled row at 4");
    let before = count(
        &pool,
        "SELECT COUNT(*) FROM tag WHERE project_id = 'acme/a' AND owner_user_id = 'u1'",
    )
    .await;
    assert_eq!(before, 3, "at 4 the old collation folds the variant in");

    assert_eq!(apply_full(&pool).await.expect("migrate"), HEAD);

    let hex: (String, String, String, String, String) = sqlx::query_as(
        "SELECT HEX(project_id), HEX(owner_user_id), HEX(team_id), HEX(created_by),
                HEX(updated_by)
           FROM tag WHERE name = 'other-thing'",
    )
    .fetch_one(&pool)
    .await
    .expect("the variant row");
    let h = |s: &str| s.bytes().map(|b| format!("{b:02X}")).collect::<String>();
    assert_eq!(
        hex,
        (h("ACME/a "), h("U1 "), h("T1"), h("U1"), h("u1 ")),
        "the bytes are kept"
    );
    let after = count(
        &pool,
        "SELECT COUNT(*) FROM tag WHERE project_id = 'acme/a' AND owner_user_id = 'u1'",
    )
    .await;
    assert_eq!(after, 2, "the variant matches only its own spelling");
}

/// DDL is not transactional: a boot can finish migration 5's ALTER and stop
/// before the ledger records 5. The next boot runs it again over the moved
/// columns and succeeds.
#[tokio::test]
async fn migration_5_is_safe_to_re_run() {
    let w = World::fresh("tag_db_m5_rerun").await;
    sqlx::query("DELETE FROM yadgar_schema_migrations WHERE version = ?")
        .bind(HEAD)
        .execute(&w.pool)
        .await
        .expect("forget 5");
    assert_eq!(apply_full(&w.pool).await.expect("re-run"), HEAD);
}
