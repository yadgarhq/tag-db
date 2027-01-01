//! The schema: migrations 1-3 (S3: the two tables, and the constraints the
//! database enforces itself; D82: a contract binds where it is enforced) and
//! migration 4 (S5: tag ids compare byte for byte). Migration 5 has its own
//! file, `tests/migration_5.rs`.
//!
//! Every insert here goes straight to the table. S3 has no RPC that writes a
//! row, and the point is what the ENGINE refuses, whoever the writer is.

mod support;

use sqlx::MySqlPool;
use support::World;

/// MariaDB's codes for the two ways a row is refused here.
///
/// `4025` is `ER_CONSTRAINT_FAILED` (a `CHECK`). `1406` is `ER_DATA_TOO_LONG`:
/// under the strict `sql_mode` MariaDB ships with, a value wider than its
/// `VARCHAR` is refused before any `CHECK` runs. `1062` is `ER_DUP_ENTRY`.
const CHECK_FAILED: &str = "4025";
const DATA_TOO_LONG: &str = "1406";
const DUPLICATE: &str = "1062";

/// MariaDB's own error number, not the SQLSTATE: `CHECK` and duplicate-key
/// refusals share SQLSTATE `23000`, so only the number tells them apart.
fn code(err: &sqlx::Error) -> String {
    err.as_database_error()
        .and_then(|e| e.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
        .map(|e| e.number().to_string())
        .unwrap_or_else(|| panic!("not a MariaDB refusal: {err}"))
}

async fn insert_tag(pool: &MySqlPool, id: &str, name: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO tag (id, project_id, owner_user_id, visibility, created_by, updated_by, \
         name, status) VALUES (?, 'p', 'u', 3, 'u', 'u', ?, 2)",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await
    .map(|_| ())
}

async fn count_named(pool: &MySqlPool, name: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM tag WHERE name = ?")
        .bind(name)
        .fetch_one(pool)
        .await
        .expect("count")
}

#[tokio::test]
async fn an_empty_database_boots_to_migration_5_with_both_tables() {
    let w = World::fresh("tag_db_migration_boot").await;
    assert_eq!(w.applied, 5, "migrations 1-5 apply, and no other");
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT CAST(table_name AS CHAR) FROM information_schema.tables \
         WHERE table_schema = DATABASE() AND table_name IN ('tag', 'tag_write') \
         ORDER BY table_name",
    )
    .fetch_all(&w.pool)
    .await
    .expect("tables");
    assert_eq!(tables, ["tag", "tag_write"]);
}

/// `Foo` is refused by the CHECK, which is case-sensitive only because `name`
/// has a binary collation (`utf8mb4_nopad_bin` since migration 5): under the default collation `REGEXP` folds case and `Foo`
/// would pass. `_anchor` is refused by the CHECK (no underscore, ADR-1624).
/// `a\n` and `decision\n` are refused too: PCRE's `$` matches before a final
/// newline, so an anchored `^...$` pattern would accept them.
#[tokio::test]
async fn the_check_refuses_an_uppercase_name_and_an_underscore() {
    let w = World::fresh("tag_db_migration_check").await;
    for (i, name) in ["Foo", "_anchor", "a_b", "", "a b", "a\n", "decision\n"]
        .into_iter()
        .enumerate()
    {
        let err = insert_tag(&w.pool, &format!("yadgar:tag:check-{i}"), name)
            .await
            .expect_err(name);
        assert_eq!(code(&err), CHECK_FAILED, "{name:?}: {err}");
        assert_eq!(count_named(&w.pool, name).await, 0, "{name:?} stored");
    }
}

/// 65 characters is refused. The `VARCHAR(64)` refuses it first, under strict
/// mode, so the code is `1406`; the CHECK's own length bound is the backstop
/// for an engine running a non-strict `sql_mode`, where the value would be
/// truncated instead. Either way no row is stored.
#[tokio::test]
async fn a_65_character_name_is_refused_and_64_is_accepted() {
    let w = World::fresh("tag_db_migration_length").await;
    let long = "a".repeat(65);
    let err = insert_tag(&w.pool, "yadgar:tag:long", &long)
        .await
        .expect_err("65 characters");
    assert!(
        [CHECK_FAILED, DATA_TOO_LONG].contains(&code(&err).as_str()),
        "{err}"
    );
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tag WHERE id = 'yadgar:tag:long'")
        .fetch_one(&w.pool)
        .await
        .expect("count");
    assert_eq!(stored, 0);

    insert_tag(&w.pool, "yadgar:tag:max", &"a".repeat(64))
        .await
        .expect("64 characters is a legal name");
    insert_tag(&w.pool, "yadgar:tag:chars", "a.b:c-0")
        .await
        .expect("the whole charset is legal");
}

#[tokio::test]
async fn a_second_row_named_decision_is_refused_by_the_unique_key() {
    let w = World::fresh("tag_db_migration_unique").await;
    let err = insert_tag(&w.pool, "yadgar:tag:second-decision", "decision")
        .await
        .expect_err("a second `decision`");
    assert_eq!(code(&err), DUPLICATE, "{err}");
    assert_eq!(count_named(&w.pool, "decision").await, 1);
}

async fn insert_claim(pool: &MySqlPool, key: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO tag_write (project_id, user_id, idem_key, rpc, response) \
         VALUES ('p', 'u', ?, 'ResolveTags', '')",
    )
    .bind(key)
    .execute(pool)
    .await
    .map(|_| ())
}

/// `idem_key` is `VARCHAR(288)`: task-db's 255 for the writer's own key, plus
/// 33 for a `<module>:` prefix of at most 32 characters and the colon.
#[tokio::test]
async fn tag_write_takes_a_268_character_key_and_refuses_289() {
    let w = World::fresh("tag_db_migration_idem_key").await;
    let fits = format!("agent-prompt:{}", "k".repeat(255));
    assert_eq!(fits.chars().count(), 268);
    insert_claim(&w.pool, &fits).await.expect("268 characters");

    let max = "m".repeat(288);
    insert_claim(&w.pool, &max).await.expect("288 characters");

    let over = "o".repeat(289);
    let err = insert_claim(&w.pool, &over)
        .await
        .expect_err("289 characters");
    assert_eq!(code(&err), DATA_TOO_LONG, "{err}");
}

/// `tag_write` follows `yadgar-store`'s claim-unit column contract (ADR-1620):
/// the unit reads and writes exactly these columns, and binds its keys under a
/// binary collation.
#[tokio::test]
async fn tag_write_has_the_claim_unit_columns_under_a_binary_collation() {
    let w = World::fresh("tag_db_migration_claim_shape").await;
    let columns: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT CAST(column_name AS CHAR), CAST(collation_name AS CHAR) \
         FROM information_schema.columns \
         WHERE table_schema = DATABASE() AND table_name = 'tag_write' \
         ORDER BY ordinal_position",
    )
    .fetch_all(&w.pool)
    .await
    .expect("columns");
    let names: Vec<&str> = columns.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "project_id",
            "user_id",
            "idem_key",
            "rpc",
            "response",
            "request_fingerprint",
            "caller_fingerprint",
            "created_at"
        ]
    );
    // Binary since migration 2; NO PAD binary since migration 4, so a key
    // and the same key with a trailing space are distinct claims.
    for (name, collation) in &columns[..3] {
        assert_eq!(collation.as_deref(), Some("utf8mb4_nopad_bin"), "{name}");
    }
    let pk: Vec<String> = sqlx::query_scalar(
        "SELECT CAST(column_name AS CHAR) FROM information_schema.statistics \
         WHERE table_schema = DATABASE() AND table_name = 'tag_write' \
         AND index_name = 'PRIMARY' ORDER BY seq_in_index",
    )
    .fetch_all(&w.pool)
    .await
    .expect("primary key");
    assert_eq!(pk, ["project_id", "user_id", "idem_key"]);
}

/// The reverse lookup `ExpandTags` uses (ADR-1799): every alias of a target.
#[tokio::test]
async fn one_index_of_tag_starts_with_canonical_urn() {
    let w = World::fresh("tag_db_migration_canonical_urn").await;
    let leading: Vec<String> = sqlx::query_scalar(
        "SELECT CAST(index_name AS CHAR) FROM information_schema.statistics \
         WHERE table_schema = DATABASE() AND table_name = 'tag' \
         AND seq_in_index = 1 AND column_name = 'canonical_urn'",
    )
    .fetch_all(&w.pool)
    .await
    .expect("indexes");
    assert_eq!(
        leading.len(),
        1,
        "indexes led by canonical_urn: {leading:?}"
    );
}

#[tokio::test]
async fn tag_ids_and_claim_keys_compare_byte_for_byte_after_migration_4() {
    let w = World::fresh("tag_db_migration_exact_ids").await;
    let collations: Vec<(String, String)> = sqlx::query_as(
        "SELECT CAST(column_name AS CHAR), CAST(collation_name AS CHAR)
           FROM information_schema.columns
          WHERE table_schema = DATABASE() AND table_name = 'tag'
            AND column_name IN ('id', 'canonical_urn')
          ORDER BY column_name",
    )
    .fetch_all(&w.pool)
    .await
    .expect("columns");
    assert_eq!(
        collations,
        [
            ("canonical_urn".to_string(), "utf8mb4_nopad_bin".to_string()),
            ("id".to_string(), "utf8mb4_nopad_bin".to_string()),
        ]
    );
    let claim: Vec<(String, String)> = sqlx::query_as(
        "SELECT CAST(column_name AS CHAR), CAST(collation_name AS CHAR)
           FROM information_schema.columns
          WHERE table_schema = DATABASE() AND table_name = 'tag_write'
            AND column_name IN ('project_id', 'user_id', 'idem_key')
          ORDER BY column_name",
    )
    .fetch_all(&w.pool)
    .await
    .expect("columns");
    let nopad = |c: &str| (c.to_string(), "utf8mb4_nopad_bin".to_string());
    assert_eq!(
        claim,
        [nopad("idem_key"), nopad("project_id"), nopad("user_id")]
    );
    let pk: Vec<String> = sqlx::query_scalar(
        "SELECT CAST(column_name AS CHAR) FROM information_schema.key_column_usage
          WHERE table_schema = DATABASE() AND table_name = 'tag_write'
            AND constraint_name = 'PRIMARY' ORDER BY ordinal_position",
    )
    .fetch_all(&w.pool)
    .await
    .expect("primary key");
    assert_eq!(
        pk,
        ["project_id", "user_id", "idem_key"],
        "the primary key survives"
    );
}
