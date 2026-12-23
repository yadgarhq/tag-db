//! `ResolveTags`: the resolution order, the id a record stores (ADR-1796), and
//! what each match counts (`plans/the-tag-module.md`, S4).
//!
//! Every call sends `reject_unknown = false`, leaves `allow_propose` unset, and
//! sends a fresh key unless the test says otherwise.

mod support;

use support::*;
use tonic::Code;
use yadgar_tag_db::pb::yadgar::tag::v1::{ResolvedTag, TagStatus};
use yadgar_tag_db::seed;

fn resolved(
    submitted: &str,
    canonical: &str,
    status: TagStatus,
    substituted: bool,
    id: &str,
) -> ResolvedTag {
    ResolvedTag {
        submitted: submitted.into(),
        canonical: canonical.into(),
        status: status as i32,
        substituted,
        id: id.into(),
    }
}

#[tokio::test]
async fn an_exact_canonical_match_counts_once_and_leaves_version_alone() {
    let w = World::fresh("tag_db_resolve_exact").await;
    // In the past, so an `ON UPDATE CURRENT_TIMESTAMP` that fired would show
    // even inside the same second as the seed.
    sqlx::query("UPDATE tag SET updated_at = '2020-01-01 00:00:00' WHERE name = 'decision'")
        .execute(&w.pool)
        .await
        .expect("backdate");
    let before = w.row("decision").await;

    let got = w
        .try_resolve(request(&["decision"], false, key("k1")))
        .await
        .expect("resolve");

    let decision = seed::id_of("decision").expect("seeded");
    assert_eq!(
        got,
        vec![resolved(
            "decision",
            "decision",
            TagStatus::Canonical,
            false,
            decision
        )]
    );
    let after = w.row("decision").await;
    assert_eq!(after.usage_count, 1);
    assert_eq!(
        after.version, before.version,
        "a usage count is not a version bump"
    );
    assert_eq!(
        after.updated_at, before.updated_at,
        "a usage count does not move updated_at either"
    );
}

#[tokio::test]
async fn a_prefix_match_inserts_a_canonical_row_for_the_full_name() {
    let w = World::fresh("tag_db_resolve_prefix").await;

    let got = w.resolve(&["ledger-698"]).await;

    let row = w.row("ledger-698").await;
    assert_eq!(
        got,
        vec![resolved(
            "ledger-698",
            "ledger-698",
            TagStatus::Canonical,
            false,
            &row.id
        )]
    );
    assert!(row.id.starts_with("yadgar:tag:"), "{}", row.id);
    assert_eq!(row.status, CANONICAL);
    assert!(!row.is_prefix);
    assert!(!row.is_reserved);
    assert_eq!(row.usage_count, 1);
    assert_eq!(
        w.usage("ledger-").await,
        0,
        "the prefix row is not counted (OR8 (a))"
    );

    let rows = w.count_rows().await;
    let again = w.resolve(&["ledger-698"]).await;
    assert_eq!(
        again[0].id, row.id,
        "the second sighting matches the row the first wrote"
    );
    assert_eq!(w.count_rows().await, rows, "and inserts nothing");
}

#[tokio::test]
async fn a_read_only_prefix_match_with_no_row_returns_an_empty_id_and_writes_nothing() {
    let w = World::fresh("tag_db_resolve_prefix_ro").await;
    let before = w.snapshot().await;

    let got = w
        .try_resolve(request(&["ledger-699"], true, None))
        .await
        .expect("a prefix match is known, so a read-only call succeeds");

    assert_eq!(
        got,
        vec![resolved(
            "ledger-699",
            "ledger-699",
            TagStatus::Canonical,
            false,
            ""
        )]
    );
    assert!(w.stored("ledger-699").await.is_none());
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn an_alias_resolves_to_its_target_and_counts_the_alias_row() {
    let w = World::fresh("tag_db_resolve_alias").await;
    let decision = w.id_of("decision").await;
    w.seed_tag("decisions", ALIAS, Some(&decision), false, 0)
        .await;

    let got = w.resolve(&["decisions"]).await;

    assert_eq!(
        got,
        vec![resolved(
            "decisions",
            "decision",
            TagStatus::Canonical,
            true,
            &decision
        )]
    );
    assert_eq!(
        w.usage("decisions").await,
        1,
        "the alias row gains the usage"
    );
    assert_eq!(w.usage("decision").await, 0, "its target does not");
}

#[tokio::test]
async fn a_retired_row_resolves_retired_and_counts() {
    let w = World::fresh("tag_db_resolve_retired").await;
    let wip = w.seed_tag("wip", RETIRED, None, false, 0).await;

    let got = w.resolve(&["wip"]).await;

    assert_eq!(
        got,
        vec![resolved("wip", "wip", TagStatus::Retired, false, &wip)]
    );
    assert_eq!(w.usage("wip").await, 1);
}

#[tokio::test]
async fn a_proposed_row_resolves_proposed_and_counts_without_a_second_row() {
    let w = World::fresh("tag_db_resolve_proposed").await;
    let id = w.seed_tag("new-thing", PROPOSED, None, false, 1).await;
    let rows = w.count_rows().await;

    let got = w.resolve(&["new-thing"]).await;

    assert_eq!(
        got,
        vec![resolved(
            "new-thing",
            "new-thing",
            TagStatus::Proposed,
            false,
            &id
        )]
    );
    assert_eq!(w.count_rows().await, rows);
    assert_eq!(w.usage("new-thing").await, 2);
}

#[tokio::test]
async fn an_exact_match_wins_over_a_prefix() {
    let w = World::fresh("tag_db_resolve_exact_wins").await;
    let id = w.seed_tag("ledger-1", RETIRED, None, false, 0).await;

    let got = w.resolve(&["ledger-1"]).await;

    assert_eq!(
        got,
        vec![resolved(
            "ledger-1",
            "ledger-1",
            TagStatus::Retired,
            false,
            &id
        )]
    );
    assert_eq!(w.usage("ledger-").await, 0);
}

#[tokio::test]
async fn under_two_prefixes_the_full_name_gets_a_row_and_neither_prefix_counts() {
    let w = World::fresh("tag_db_resolve_two_prefixes").await;
    w.seed_tag("a-", CANONICAL, None, true, 0).await;
    w.seed_tag("a-b-", CANONICAL, None, true, 0).await;

    let got = w.resolve(&["a-b-c"]).await;

    let row = w.row("a-b-c").await;
    assert_eq!(
        got,
        vec![resolved(
            "a-b-c",
            "a-b-c",
            TagStatus::Canonical,
            false,
            &row.id
        )]
    );
    assert_eq!(row.status, CANONICAL);
    assert_eq!(row.usage_count, 1);
    assert_eq!(w.usage("a-b-").await, 0);
    assert_eq!(w.usage("a-").await, 0);
}

#[tokio::test]
async fn an_unknown_name_is_inserted_proposed_with_the_callers_scope() {
    let w = World::fresh("tag_db_resolve_new").await;

    let got = w.resolve(&["new-thing"]).await;

    let row = w.row("new-thing").await;
    assert_eq!(
        got,
        vec![resolved(
            "new-thing",
            "new-thing",
            TagStatus::Proposed,
            false,
            &row.id
        )]
    );
    let uuid = row
        .id
        .strip_prefix("yadgar:tag:")
        .unwrap_or_else(|| panic!("{} is not a tag URN", row.id));
    let uuid = uuid::Uuid::parse_str(uuid).expect("a uuid");
    assert_eq!(uuid.get_version_num(), 7, "a proposed tag's id is a UUIDv7");
    assert_eq!(row.status, PROPOSED);
    assert_eq!(row.usage_count, 1);
    assert_eq!(row.visibility, 3, "every tag row is ORG-visible");
    assert_eq!(row.project_id, PROJECT);
    assert_eq!(row.owner_user_id, USER);
    assert_eq!(row.created_by, USER);
}

#[tokio::test]
async fn reject_unknown_refuses_the_whole_request_naming_the_unknown_and_writes_nothing() {
    let w = World::fresh("tag_db_resolve_reject").await;
    let before = w.snapshot().await;

    let err = w
        .try_resolve(request(&["decision", "new-thing"], true, fresh_key()))
        .await
        .expect_err("new-thing is unknown");

    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(err.message().contains("new-thing"), "{}", err.message());
    assert!(!err.message().contains("\"decision\""), "{}", err.message());
    assert!(w.stored("new-thing").await.is_none());
    assert_eq!(
        w.snapshot().await,
        before,
        "decision's usage_count is unchanged"
    );
}

#[tokio::test]
async fn reject_unknown_names_every_unknown_name() {
    let w = World::fresh("tag_db_resolve_reject_all").await;

    let err = w
        .try_resolve(request(&["one-x", "decision", "two-y"], true, None))
        .await
        .expect_err("two unknown names");

    assert_eq!(err.code(), Code::InvalidArgument);
    for name in ["one-x", "two-y"] {
        assert!(err.message().contains(name), "{}", err.message());
    }
}

#[tokio::test]
async fn names_that_normalise_alike_are_answered_once_in_first_occurrence_order() {
    let w = World::fresh("tag_db_resolve_distinct").await;

    let got = w.resolve(&["zeta", "decision", "zeta"]).await;

    let names: Vec<_> = got.iter().map(|t| t.submitted.as_str()).collect();
    assert_eq!(names, ["zeta", "decision"]);
    assert_eq!(w.usage("zeta").await, 1, "a repeated name counts once");
    assert_eq!(w.usage("decision").await, 1);
}
