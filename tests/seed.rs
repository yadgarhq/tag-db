//! The reserved-tag seed (migration 3): the set (ADR-1624), its owner
//! (ADR-1623, ADR-1795 OR4), its project (ADR-1795 OR5) and its ids (D35, D86).

mod support;

use support::World;
use yadgar_tag_db::seed::{self, RESERVED, TAG_NAMESPACE, YADGARHQ_DOCS_PROJECT_ID};

type SeedRow = (String, i8, bool, bool);

#[tokio::test]
async fn the_seed_is_exactly_the_four_reserved_canonical_tags() {
    let w = World::fresh("tag_db_seed_set").await;
    let mut rows: Vec<SeedRow> =
        sqlx::query_as("SELECT name, status, is_prefix, is_reserved FROM tag")
            .fetch_all(&w.pool)
            .await
            .expect("rows");
    rows.sort();
    let mut expected: Vec<SeedRow> = vec![
        ("agent-prompt".into(), 1, false, true),
        ("decision".into(), 1, false, true),
        ("feedback".into(), 1, false, true),
        ("ledger-".into(), 1, true, true),
    ];
    expected.sort();
    assert_eq!(rows, expected);
}

#[tokio::test]
async fn every_seeded_row_is_owned_by_the_system_user_in_the_docs_project() {
    let w = World::fresh("tag_db_seed_owner").await;
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT DISTINCT owner_user_id, created_by, project_id FROM tag")
            .fetch_all(&w.pool)
            .await
            .expect("rows");
    assert_eq!(
        rows,
        [(
            yadgar_store::SYSTEM_USER_ID.to_string(),
            yadgar_store::SYSTEM_USER_ID.to_string(),
            YADGARHQ_DOCS_PROJECT_ID.to_string(),
        )]
    );
}

/// A project ID, never a name (ADR-1781, ADR-1784). The value is the
/// `yadgarhq/docs` project's id as the project registry answered it when S3
/// was built; the migration holds the same literal.
#[test]
fn the_seed_project_is_a_project_id_not_a_name() {
    assert!(
        YADGARHQ_DOCS_PROJECT_ID.starts_with("yadgar:project:"),
        "{YADGARHQ_DOCS_PROJECT_ID}"
    );
    assert_ne!(YADGARHQ_DOCS_PROJECT_ID, "yadgarhq/docs");
    let uuid = YADGARHQ_DOCS_PROJECT_ID
        .strip_prefix("yadgar:project:")
        .expect("prefix");
    uuid::Uuid::parse_str(uuid).expect("the suffix is a UUID");
}

/// The migration's SQL is a literal (a migration is checksummed), so it cannot
/// import the constants. This holds the literals and the constants equal.
#[test]
fn the_migration_writes_the_declared_owner_project_and_ids() {
    let set = yadgar_tag_db::schema::migrations().expect("set");
    let seed_sql = set
        .pending_after(2)
        .find(|m| m.version == 3)
        .expect("migration 3")
        .sql
        .clone();
    assert!(seed_sql.contains(yadgar_store::SYSTEM_USER_ID));
    assert!(seed_sql.contains(YADGARHQ_DOCS_PROJECT_ID));
    for (name, id) in RESERVED {
        assert!(seed_sql.contains(&format!("'{id}'")), "{name}: {id}");
        assert!(seed_sql.contains(&format!("'{name}'")), "{name}");
    }
}

/// D35/D86: a seeded id is UUIDv5 over the fixed tag namespace and the name.
/// Recomputed here, so the literals in the seed are checked, not trusted.
#[test]
fn each_seeded_id_is_uuidv5_over_the_tag_namespace_and_the_name() {
    let namespace = uuid::Uuid::parse_str(TAG_NAMESPACE).expect("namespace");
    // The namespace itself follows the seeds plan's rule: UUIDv5 over the URL
    // namespace and `https://github.com/yadgarhq/seeds#<entity>`.
    assert_eq!(
        namespace,
        uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_URL,
            b"https://github.com/yadgarhq/seeds#tag"
        )
    );
    assert_eq!(RESERVED.len(), 4);
    for (name, id) in RESERVED {
        let expected = format!(
            "yadgar:tag:{}",
            uuid::Uuid::new_v5(&namespace, name.as_bytes())
        );
        assert_eq!(id, expected, "{name}");
    }
    assert_eq!(seed::id_of("decision"), Some(RESERVED[1].1));
    assert_eq!(seed::id_of("unknown"), None);
}

#[tokio::test]
async fn two_fresh_databases_give_each_seeded_name_the_same_uuidv5_id() {
    let a = World::fresh("tag_db_seed_ids_a").await;
    let b = World::fresh("tag_db_seed_ids_b").await;
    let read = |pool: sqlx::MySqlPool| async move {
        let mut rows: Vec<(String, String)> = sqlx::query_as("SELECT name, id FROM tag")
            .fetch_all(&pool)
            .await
            .expect("rows");
        rows.sort();
        rows
    };
    let ids_a = read(a.pool.clone()).await;
    let ids_b = read(b.pool.clone()).await;
    assert_eq!(ids_a, ids_b);
    assert_eq!(ids_a.len(), 4);
    for (name, id) in &ids_a {
        let uuid = id
            .strip_prefix("yadgar:tag:")
            .unwrap_or_else(|| panic!("{name}: {id}"));
        let parsed = uuid::Uuid::parse_str(uuid).expect("uuid");
        assert_eq!(parsed.get_version_num(), 5, "{name}: {id}");
        assert_eq!(seed::id_of(name), Some(id.as_str()), "{name}");
    }
}

#[tokio::test]
async fn the_seed_carries_org_visibility_a_zero_count_and_no_alias_target() {
    let w = World::fresh("tag_db_seed_meta").await;
    let rows: Vec<(i8, u64, Option<String>, u64, String)> = sqlx::query_as(
        "SELECT DISTINCT visibility, usage_count, canonical_urn, version, team_id FROM tag",
    )
    .fetch_all(&w.pool)
    .await
    .expect("rows");
    assert_eq!(rows, [(3, 0, None, 1, String::new())]);
}
