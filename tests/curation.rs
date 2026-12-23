//! `PromoteTag`, `AliasTag` and `RetireTag` (tag S5, `plans/the-tag-module.md`
//! "Curation"). Each is a compare-and-set on `version` (D8) that moves
//! `status` and `canonical_urn`, and never rewrites a record (D51, ADR-1796).
//!
//! **EVERY NO-TOKEN REFUSAL IS SENT AT THE ROW'S RIGHT VERSION.** A test that
//! sent a stale one would pass on the `VERSION_MISMATCH` path and prove
//! nothing about the check it names.

mod support;

use support::*;
use tonic::{Code, Request, Status};
use yadgar_tag_db::pb::yadgar::common::v1::Scope;
use yadgar_tag_db::pb::yadgar::tag::v1::tag_db_service_server::TagDbService as _;
use yadgar_tag_db::pb::yadgar::tag::v1::*;

const NOWHERE: &str = "yadgar:tag:0192f3c1-8a4e-7c2d-9b11-5f0e7a3d84c6";

/// A refusal the gateway keeps at 503 (ADR-1645): `FAILED_PRECONDITION` whose
/// message starts with no `WORD:` reason token.
fn assert_untokened(status: &Status, what: &str) {
    assert_eq!(
        status.code(),
        Code::FailedPrecondition,
        "{what}: {status:?}"
    );
    let head = status.message().split(':').next().unwrap_or_default();
    assert!(
        head.is_empty() || !head.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'),
        "{what}: the message starts with a reason token: {:?}",
        status.message()
    );
    for token in ["VERSION_MISMATCH:", "UNKNOWN_TAG:"] {
        assert!(!status.message().starts_with(token), "{what}: {status:?}");
    }
}

fn assert_token(status: &Status, code: Code, token: &str) {
    assert_eq!(status.code(), code, "{status:?}");
    assert!(
        status.message().starts_with(&format!("{token}: ")),
        "the message must start {token:?}: {:?}",
        status.message()
    );
}

/// Move `name`'s `updated_at` into the past, so a curation write that stamps
/// it is visible at the column's one-second resolution.
async fn age(w: &World, name: &str) {
    sqlx::query("UPDATE tag SET updated_at = '2001-01-01 00:00:00' WHERE name = ?")
        .bind(name)
        .execute(&w.pool)
        .await
        .expect("age the row");
}

async fn proposed(w: &World, name: &str) -> String {
    let got = w.resolve(&[name]).await;
    assert_eq!(got[0].status, TagStatus::Proposed as i32, "{name}");
    got[0].id.clone()
}

/// `decisions` (PROPOSED) aliased to the reserved CANONICAL `decision`.
async fn decisions_aliased(w: &World) -> (String, String) {
    let decisions = proposed(w, "decisions").await;
    let decision = w.id_of("decision").await;
    w.alias(&decisions, &decision, 1, fresh_key())
        .await
        .expect("alias decisions to decision");
    (decisions, decision)
}

#[tokio::test]
async fn promote_moves_a_proposed_row_to_canonical_and_bumps_version_and_updated_at() {
    let w = World::fresh("tag_db_cur_promote").await;
    let id = proposed(&w, "new-thing").await;
    age(&w, "new-thing").await;
    let before = w.row("new-thing").await;
    assert_eq!(before.version, 1);

    let meta = w.promote(&id, 1, fresh_key()).await.expect("promote");

    let after = w.row("new-thing").await;
    assert_eq!(after.status, CANONICAL);
    assert_eq!(after.version, 2);
    assert!(after.updated_at > before.updated_at, "updated_at moved");
    assert_eq!(after.usage_count, before.usage_count, "no use counted");
    assert_eq!(meta.id, id);
    assert_eq!(meta.version, 2);
}

#[tokio::test]
async fn a_stale_version_is_version_mismatch_and_changes_nothing() {
    let w = World::fresh("tag_db_cur_stale").await;
    let id = proposed(&w, "new-thing").await;
    w.promote(&id, 1, fresh_key()).await.expect("promote");
    let before = w.row("new-thing").await;
    assert_eq!(before.version, 2);

    let err = w.promote(&id, 1, fresh_key()).await.expect_err("stale");

    assert_token(&err, Code::FailedPrecondition, "VERSION_MISMATCH");
    assert_eq!(w.row("new-thing").await, before);
}

#[tokio::test]
async fn a_stale_version_is_refused_on_alias_and_retire_too() {
    let w = World::fresh("tag_db_cur_stale_all").await;
    let x = proposed(&w, "x").await;
    let decision = w.id_of("decision").await;
    let before = w.snapshot().await;

    let alias = w
        .alias(&x, &decision, 7, fresh_key())
        .await
        .expect_err("alias");
    let retire = w.retire(&x, 0, fresh_key()).await.expect_err("retire");

    assert_token(&alias, Code::FailedPrecondition, "VERSION_MISMATCH");
    assert_token(&retire, Code::FailedPrecondition, "VERSION_MISMATCH");
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn an_unknown_id_is_unknown_tag_on_every_curation_rpc() {
    let w = World::fresh("tag_db_cur_unknown").await;
    let decision = w.id_of("decision").await;
    let before = w.snapshot().await;

    let promote = w.promote(NOWHERE, 1, fresh_key()).await.expect_err("p");
    let alias = w
        .alias(NOWHERE, &decision, 1, fresh_key())
        .await
        .expect_err("a");
    let retire = w.retire(NOWHERE, 1, fresh_key()).await.expect_err("r");
    // Not a URN at all: curation documents no INVALID_ARGUMENT for the id's
    // shape, so it is simply an id no row has.
    let malformed = w.promote("decision", 1, fresh_key()).await.expect_err("m");

    for err in [&promote, &alias, &retire, &malformed] {
        assert_token(err, Code::NotFound, "UNKNOWN_TAG");
    }
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn promote_on_a_canonical_row_at_its_version_changes_nothing() {
    let w = World::fresh("tag_db_cur_promote_noop").await;
    let decision = w.id_of("decision").await;
    age(&w, "decision").await;
    let before = w.row("decision").await;
    assert_eq!(before.version, 1);

    let meta = w.promote(&decision, 1, fresh_key()).await.expect("promote");

    assert_eq!(w.row("decision").await, before, "row and version unchanged");
    assert_eq!(meta.version, 1);
    assert_eq!(meta.updated_by, before.created_by, "no actor stamped");
}

#[tokio::test]
async fn alias_points_the_source_at_a_canonical_target_and_resolve_substitutes() {
    let w = World::fresh("tag_db_cur_alias").await;
    let decisions = proposed(&w, "decisions").await;
    let decision = w.id_of("decision").await;
    age(&w, "decisions").await;
    let target_before = w.row("decision").await;
    let source_before = w.row("decisions").await;

    let meta = w
        .alias(&decisions, &decision, 1, fresh_key())
        .await
        .expect("alias");

    let source = w.row("decisions").await;
    assert_eq!(source.status, ALIAS);
    assert_eq!(source.canonical_urn.as_deref(), Some(decision.as_str()));
    assert_eq!(source.version, 2);
    assert!(source.updated_at > source_before.updated_at);
    assert_eq!(meta.version, 2);
    assert_eq!(
        w.row("decision").await,
        target_before,
        "the target is untouched"
    );

    let got = w.resolve(&["decisions"]).await;
    assert_eq!(got[0].canonical, "decision");
    assert_eq!(got[0].status, TagStatus::Canonical as i32);
    assert!(got[0].substituted);
    assert_eq!(got[0].id, decision);
}

#[tokio::test]
async fn an_id_stored_before_the_alias_reaches_the_canonical_tag_at_read_time() {
    let w = World::fresh("tag_db_cur_stored_id").await;
    let stored = proposed(&w, "decisions").await;
    let decision = w.id_of("decision").await;

    w.alias(&stored, &decision, 1, fresh_key())
        .await
        .expect("alias");

    let got =
        w.db.batch_get_tags(Request::new(BatchGetTagsRequest {
            scope: scope(),
            ids: vec![stored.clone()],
        }))
        .await
        .expect("batch get")
        .into_inner();
    let names: Vec<&str> = got.tags.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["decisions", "decision"]);
    assert_eq!(got.tags[0].status, TagStatus::Alias as i32);
    assert_eq!(got.tags[0].canonical_urn, decision);
    assert_eq!(
        got.tags[0].meta.as_ref().expect("meta").id,
        stored,
        "the stored id is the alias row's own"
    );
    assert_eq!(got.tags[1].meta.as_ref().expect("meta").id, decision);
    assert!(got.unknown_ids.is_empty());
}

#[tokio::test]
async fn alias_to_a_target_that_is_not_canonical_is_refused() {
    let w = World::fresh("tag_db_cur_alias_target").await;
    let x = proposed(&w, "x").await;
    let y = proposed(&w, "y").await;
    let before = w.snapshot().await;

    let err = w
        .alias(&x, &y, 1, fresh_key())
        .await
        .expect_err("y is PROPOSED");

    assert_untokened(&err, "AliasTag(x, y)");
    assert!(err.message().contains("not CANONICAL"), "{err:?}");
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn an_alias_target_can_be_neither_aliased_nor_retired() {
    // `decision` is reserved, which refuses both on its own; the non-reserved
    // `topic` below is what proves the alias check.
    let w = World::fresh("tag_db_cur_target_pinned").await;
    let (_, decision) = decisions_aliased(&w).await;
    let other = w.seed_tag("other", CANONICAL, None, false, 0).await;
    let claims = w.claims().await;

    let alias = w
        .alias(&decision, &other, 1, fresh_key())
        .await
        .expect_err("a");
    let retire = w.retire(&decision, 1, fresh_key()).await.expect_err("r");
    assert_untokened(&alias, "AliasTag(decision, other)");
    assert_untokened(&retire, "RetireTag(decision)");

    assert_eq!(w.claims().await, claims, "no refused call left a claim");

    let topic = w.seed_tag("topic", CANONICAL, None, false, 0).await;
    let topics = proposed(&w, "topics").await;
    w.alias(&topics, &topic, 1, fresh_key())
        .await
        .expect("alias");
    let claims = w.claims().await;
    let alias = w
        .alias(&topic, &other, 1, fresh_key())
        .await
        .expect_err("a");
    let retire = w.retire(&topic, 1, fresh_key()).await.expect_err("r");
    for (what, err) in [
        ("AliasTag(topic, other)", &alias),
        ("RetireTag(topic)", &retire),
    ] {
        assert_untokened(err, what);
        assert!(
            err.message().contains("an alias points at it"),
            "{what}: {err:?}"
        );
    }
    assert_eq!(w.claims().await, claims, "no refused call left a claim");
    assert_eq!(w.row("topic").await.status, CANONICAL);
    assert_eq!(w.row("topic").await.version, 1);
    let decision_row = w.row("decision").await;
    assert_eq!(decision_row.status, CANONICAL);
    assert_eq!(decision_row.version, 1);
}

#[tokio::test]
async fn alias_to_itself_is_invalid_argument() {
    let w = World::fresh("tag_db_cur_alias_self").await;
    let x = proposed(&w, "x").await;
    let before = w.snapshot().await;

    let err = w.alias(&x, &x, 1, fresh_key()).await.expect_err("self");

    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn a_reserved_row_can_be_neither_aliased_nor_retired_and_the_refusal_has_no_token() {
    let w = World::fresh("tag_db_cur_reserved").await;
    let other = w.seed_tag("other", CANONICAL, None, false, 0).await;
    let before = w.snapshot().await;
    let claims = w.claims().await;

    for (name, id) in yadgar_tag_db::seed::RESERVED {
        let alias = w
            .alias(id, &other, 1, fresh_key())
            .await
            .expect_err("alias");
        let retire = w.retire(id, 1, fresh_key()).await.expect_err("retire");
        for (what, err) in [("AliasTag", &alias), ("RetireTag", &retire)] {
            assert_untokened(err, &format!("{what}({name})"));
            assert!(
                err.message().contains("reserved"),
                "{what}({name}): {err:?}"
            );
        }
    }
    assert_eq!(w.snapshot().await, before);
    assert_eq!(w.claims().await, claims, "no refused call left a claim");
}

#[tokio::test]
async fn an_alias_or_retired_target_is_refused() {
    let w = World::fresh("tag_db_cur_target_status").await;
    let (decisions, _) = decisions_aliased(&w).await;
    let wip = proposed(&w, "wip").await;
    w.retire(&wip, 1, fresh_key()).await.expect("retire");
    let x = proposed(&w, "x").await;
    let before = w.snapshot().await;
    let claims = w.claims().await;

    let to_alias = w
        .alias(&x, &decisions, 1, fresh_key())
        .await
        .expect_err("a");
    let to_retired = w.alias(&x, &wip, 1, fresh_key()).await.expect_err("r");

    for (what, err) in [
        ("AliasTag(x, decisions)", &to_alias),
        ("AliasTag(x, wip)", &to_retired),
    ] {
        assert_untokened(err, what);
        assert!(err.message().contains("not CANONICAL"), "{what}: {err:?}");
    }
    assert_eq!(w.snapshot().await, before);
    assert_eq!(w.claims().await, claims);
}

#[tokio::test]
async fn a_reserved_row_can_be_an_alias_target() {
    let w = World::fresh("tag_db_cur_reserved_target").await;
    decisions_aliased(&w).await;
    assert_eq!(w.row("decisions").await.status, ALIAS);
}

#[tokio::test]
async fn promote_reverses_an_alias() {
    let w = World::fresh("tag_db_cur_unalias").await;
    let (decisions, _) = decisions_aliased(&w).await;

    let meta = w
        .promote(&decisions, 2, fresh_key())
        .await
        .expect("promote");

    let row = w.row("decisions").await;
    assert_eq!(row.status, CANONICAL);
    assert_eq!(row.canonical_urn, None);
    assert_eq!(row.version, 3);
    assert_eq!(meta.version, 3);
    let got = w.resolve(&["decisions"]).await;
    assert!(!got[0].substituted);
    assert_eq!(got[0].canonical, "decisions");
    assert_eq!(got[0].id, decisions);
}

#[tokio::test]
async fn promote_brings_a_retired_row_back() {
    let w = World::fresh("tag_db_cur_unretire").await;
    let wip = proposed(&w, "wip").await;
    w.retire(&wip, 1, fresh_key()).await.expect("retire");
    assert_eq!(w.row("wip").await.status, RETIRED);

    w.promote(&wip, 2, fresh_key()).await.expect("promote");

    let row = w.row("wip").await;
    assert_eq!(row.status, CANONICAL);
    assert_eq!(row.version, 3);
}

#[tokio::test]
async fn retire_moves_proposed_and_canonical_rows_to_retired() {
    let w = World::fresh("tag_db_cur_retire").await;
    let wip = proposed(&w, "wip").await;
    let old = w.seed_tag("old", CANONICAL, None, false, 0).await;
    age(&w, "wip").await;
    let before = w.row("wip").await;

    let meta = w.retire(&wip, 1, fresh_key()).await.expect("retire wip");
    w.retire(&old, 1, fresh_key()).await.expect("retire old");

    let row = w.row("wip").await;
    assert_eq!(row.status, RETIRED);
    assert_eq!(row.version, 2);
    assert!(row.updated_at > before.updated_at);
    assert_eq!(meta.version, 2);
    assert_eq!(w.row("old").await.status, RETIRED);
    let got = w.resolve(&["wip"]).await;
    assert_eq!(
        got[0].status,
        TagStatus::Retired as i32,
        "the caller keeps it"
    );
}

#[tokio::test]
async fn a_retired_row_can_be_aliased() {
    let w = World::fresh("tag_db_cur_alias_retired").await;
    let wip = proposed(&w, "wip").await;
    w.retire(&wip, 1, fresh_key()).await.expect("retire");
    let decision = w.id_of("decision").await;

    w.alias(&wip, &decision, 2, fresh_key())
        .await
        .expect("alias");

    assert_eq!(w.row("wip").await.status, ALIAS);
}

#[tokio::test]
async fn a_status_outside_the_from_column_is_refused_without_a_token() {
    let w = World::fresh("tag_db_cur_from").await;
    let (decisions, decision) = decisions_aliased(&w).await;
    let wip = proposed(&w, "wip").await;
    w.retire(&wip, 1, fresh_key()).await.expect("retire");
    let before = w.snapshot().await;

    let alias = w
        .alias(&decisions, &decision, 2, fresh_key())
        .await
        .expect_err("a");
    let retire_alias = w.retire(&decisions, 2, fresh_key()).await.expect_err("r");
    let retire_retired = w.retire(&wip, 2, fresh_key()).await.expect_err("rr");

    assert_untokened(&alias, "AliasTag(decisions, decision)");
    assert_untokened(&retire_alias, "RetireTag(decisions)");
    assert_untokened(&retire_retired, "RetireTag(wip)");
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn an_alias_target_no_row_has_is_unknown_tag() {
    let w = World::fresh("tag_db_cur_alias_nowhere").await;
    let x = proposed(&w, "x").await;
    let before = w.snapshot().await;

    let err = w
        .alias(&x, NOWHERE, 1, fresh_key())
        .await
        .expect_err("nowhere");

    assert_token(&err, Code::NotFound, "UNKNOWN_TAG");
    assert!(err.message().contains(NOWHERE), "{err:?}");
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn the_scope_user_is_recorded_as_updated_by() {
    let w = World::fresh("tag_db_cur_actor").await;
    let id = proposed(&w, "new-thing").await;
    let admin = Some(Scope {
        project_id: PROJECT.into(),
        user_id: "u-admin".into(),
        ..Default::default()
    });

    let meta = w
        .promote_as(admin, &id, 1, fresh_key())
        .await
        .expect("promote");

    assert_eq!(meta.updated_by, "u-admin");
    let stored: String = sqlx::query_scalar("SELECT updated_by FROM tag WHERE id = ?")
        .bind(&id)
        .fetch_one(&w.pool)
        .await
        .expect("read");
    assert_eq!(stored, "u-admin");
    assert_eq!(
        w.row("new-thing").await.created_by,
        USER,
        "the creator stays"
    );
}

#[tokio::test]
async fn concurrent_curation_at_one_version_moves_it_once() {
    let w = std::sync::Arc::new(World::with_pool_size("tag_db_cur_cas_race", 8).await);
    let id = proposed(&w, "new-thing").await;

    let calls: Vec<_> = (0..8)
        .map(|_| {
            let (w, id) = (std::sync::Arc::clone(&w), id.clone());
            tokio::spawn(async move { w.retire(&id, 1, fresh_key()).await })
        })
        .collect();
    let mut won = 0;
    for call in calls {
        match call.await.expect("join") {
            Ok(_) => won += 1,
            Err(e) => assert_token(&e, Code::FailedPrecondition, "VERSION_MISMATCH"),
        }
    }

    assert_eq!(won, 1, "exactly one compare-and-set wins");
    assert_eq!(w.row("new-thing").await.version, 2);
}

/// `id` and `canonical_urn` compare byte for byte (migration 4): a
/// case-variant or trailing-space id is an id no row has.
fn variants(id: &str) -> [String; 2] {
    // Only the uuid varies: an id outside the `yadgar:tag:` prefix is a
    // different refusal on BatchGetTags (`INVALID_ARGUMENT`).
    let uuid = id.strip_prefix("yadgar:tag:").expect("a tag URN");
    let upper = format!("yadgar:tag:{}", uuid.to_uppercase());
    assert_ne!(upper, id, "the id must carry a letter to vary");
    [upper, format!("{id} ")]
}

#[tokio::test]
async fn a_case_or_trailing_space_variant_of_an_id_is_unknown_tag() {
    let w = World::fresh("tag_db_cur_id_variant").await;
    let id = proposed(&w, "new-thing").await;
    let decision = w.id_of("decision").await;
    let before = w.snapshot().await;

    for variant in variants(&id) {
        let promote = w.promote(&variant, 1, fresh_key()).await.expect_err("p");
        let retire = w.retire(&variant, 1, fresh_key()).await.expect_err("r");
        let alias = w
            .alias(&variant, &decision, 1, fresh_key())
            .await
            .expect_err("a");
        for err in [&promote, &retire, &alias] {
            assert_token(err, Code::NotFound, "UNKNOWN_TAG");
        }
    }
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn an_alias_target_named_by_a_variant_is_unknown_and_never_bound() {
    let w = World::fresh("tag_db_cur_target_variant").await;
    let x = proposed(&w, "x").await;
    let decision = w.id_of("decision").await;
    let before = w.snapshot().await;

    for variant in variants(&decision).into_iter().chain(variants(&x)) {
        let err = w
            .alias(&x, &variant, 1, fresh_key())
            .await
            .expect_err("variant");
        assert_token(&err, Code::NotFound, "UNKNOWN_TAG");
    }
    assert_eq!(
        w.snapshot().await,
        before,
        "alias to self by a variant is refused"
    );

    w.alias(&x, &decision, 1, fresh_key()).await.expect("alias");
    let stored: Option<String> = sqlx::query_scalar("SELECT canonical_urn FROM tag WHERE id = ?")
        .bind(&x)
        .fetch_one(&w.pool)
        .await
        .expect("read");
    assert_eq!(stored.as_deref(), Some(decision.as_str()));
}

#[tokio::test]
async fn batch_get_lists_a_variant_id_as_unknown() {
    let w = World::fresh("tag_db_cur_batch_variant").await;
    let id = proposed(&w, "new-thing").await;

    for variant in variants(&id) {
        let got =
            w.db.batch_get_tags(Request::new(BatchGetTagsRequest {
                scope: scope(),
                ids: vec![variant.clone()],
            }))
            .await
            .expect("batch get")
            .into_inner();
        assert!(got.tags.is_empty(), "{variant:?}: {:?}", got.tags);
        assert_eq!(got.unknown_ids, [variant]);
    }
}
