//! D9 on `ResolveTags` (ADR-1643) and the three curation RPCs, through
//! `yadgar-store`'s claim unit (ADR-1620).
//!
//! The `ResolveTags` payload is `tags` in the order sent and `reject_unknown`.
//! It is NOT `allow_propose` (ignored, ADR-1621), the scope (the claim's key)
//! or the key. The curation payload is `id` and `expect_version`, and
//! `canonical_urn` on `AliasTag` (`tag.proto`).

mod support;

use support::*;
use tonic::Code;

#[tokio::test]
async fn the_same_key_with_the_tags_reordered_is_refused() {
    let w = World::fresh("tag_db_idem_order").await;
    w.try_resolve(request(&["a1", "a2"], false, key("k1")))
        .await
        .expect("first");

    let err = w
        .try_resolve(request(&["a2", "a1"], false, key("k1")))
        .await
        .expect_err("order is part of the payload");

    assert_eq!(err.code(), Code::InvalidArgument);
}

#[tokio::test]
async fn the_same_call_repeated_replays_the_first_answer_and_counts_nothing() {
    let w = World::fresh("tag_db_idem_replay").await;
    let first = w
        .try_resolve(request(&["a1"], false, key("k1")))
        .await
        .expect("first");
    let before = w.snapshot().await;

    let again = w
        .try_resolve(request(&["a1"], false, key("k1")))
        .await
        .expect("replay");

    assert_eq!(again, first);
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn the_same_key_with_other_tags_is_refused() {
    let w = World::fresh("tag_db_idem_differs").await;
    w.try_resolve(request(&["a1"], false, key("k1")))
        .await
        .expect("first");

    let err = w
        .try_resolve(request(&["a2"], false, key("k1")))
        .await
        .expect_err("a different payload under one key");

    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(
        w.stored("a2").await.is_none(),
        "the refused call wrote nothing"
    );
}

#[tokio::test]
async fn an_empty_key_records_no_claim_so_each_call_counts() {
    let w = World::fresh("tag_db_idem_empty").await;
    for k in [None, key("")] {
        w.try_resolve(request(&["decision"], false, k))
            .await
            .expect("resolve");
    }
    assert_eq!(w.usage("decision").await, 2);
    let claims: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tag_write")
        .fetch_one(&w.pool)
        .await
        .expect("count");
    assert_eq!(claims, 0);
}

#[tokio::test]
async fn a_read_only_call_records_no_claim_even_with_a_key() {
    let w = World::fresh("tag_db_idem_read_only").await;
    w.try_resolve(request(&["decision"], true, key("k5")))
        .await
        .expect("read-only");
    assert_eq!(
        w.usage("decision").await,
        0,
        "a read-only call counts nothing"
    );

    w.try_resolve(request(&["decision"], false, key("k5")))
        .await
        .expect("the key is still fresh");

    assert_eq!(w.usage("decision").await, 1);
}

#[tokio::test]
async fn allow_propose_is_ignored_and_not_part_of_the_payload() {
    let w = World::fresh("tag_db_idem_allow_propose").await;

    let mut ignored = request(&["ignored"], false, fresh_key());
    #[allow(deprecated)]
    {
        ignored.allow_propose = false;
    }
    let got = w.try_resolve(ignored).await.expect("proposes");
    assert_eq!(got[0].status, PROPOSED as i32);
    assert!(w.stored("ignored").await.is_some());

    let first = w
        .try_resolve(request(&["a1"], false, key("k6")))
        .await
        .expect("first");
    let before = w.snapshot().await;
    let mut flipped = request(&["a1"], false, key("k6"));
    #[allow(deprecated)]
    {
        flipped.allow_propose = true;
    }
    let again = w.try_resolve(flipped).await.expect("replays");

    assert_eq!(again, first);
    assert_eq!(w.snapshot().await, before, "a replay counts nothing");
}

#[tokio::test]
async fn a_read_only_call_under_a_used_key_answers_and_counts_nothing() {
    let w = World::fresh("tag_db_idem_reject_flag").await;
    w.try_resolve(request(&["decision"], false, key("k7")))
        .await
        .expect("first");

    // A read-only call takes no claim, so it is never refused for its key: it
    // answers what the store holds and counts nothing.
    w.try_resolve(request(&["decision"], true, key("k7")))
        .await
        .expect("read-only");
    assert_eq!(w.usage("decision").await, 1);
}

#[tokio::test]
async fn a_repeated_retire_replays_its_answer_and_moves_version_once() {
    let w = World::fresh("tag_db_idem_retire_k9").await;
    let id = w.resolve(&["wip"]).await[0].id.clone();

    let first = w.retire(&id, 1, key("k9")).await.expect("retire");
    let again = w.retire(&id, 1, key("k9")).await.expect("replay");

    assert_eq!(again, first, "the response is identical");
    assert_eq!(w.row("wip").await.version, 2, "version rose once");
    assert_eq!(w.row("wip").await.status, RETIRED);
}

#[tokio::test]
async fn a_key_used_for_resolve_tags_is_refused_on_promote() {
    let w = World::fresh("tag_db_idem_k8").await;
    w.try_resolve(request(&["a1"], false, key("k8")))
        .await
        .expect("resolve");
    let id = w.id_of("a1").await;
    let before = w.snapshot().await;

    let err = w
        .promote(&id, 1, key("k8"))
        .await
        .expect_err("another RPC's key");

    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert_eq!(err.message(), yadgar_store::idem::DIFFERENT_OPERATION);
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn a_key_used_for_one_curation_rpc_is_refused_on_another() {
    let w = World::fresh("tag_db_idem_cur_rpc").await;
    let id = w.resolve(&["wip"]).await[0].id.clone();
    w.retire(&id, 1, key("k10")).await.expect("retire");

    let err = w
        .promote(&id, 1, key("k10"))
        .await
        .expect_err("RetireTag's key");

    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert_eq!(err.message(), yadgar_store::idem::DIFFERENT_OPERATION);
}

#[tokio::test]
async fn the_same_curation_key_with_another_payload_is_refused() {
    let w = World::fresh("tag_db_idem_cur_differs").await;
    let x = w.resolve(&["x"]).await[0].id.clone();
    let decision = w.id_of("decision").await;
    let feedback = w.id_of("feedback").await;
    w.alias(&x, &decision, 1, key("k11")).await.expect("alias");
    let before = w.snapshot().await;

    let target = w
        .alias(&x, &feedback, 1, key("k11"))
        .await
        .expect_err("target");
    let version = w
        .alias(&x, &decision, 2, key("k11"))
        .await
        .expect_err("version");

    for err in [&target, &version] {
        assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
        assert_eq!(err.message(), yadgar_store::idem::DIFFERENT_REQUEST);
    }
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn a_refused_curation_call_leaves_no_claim_behind() {
    let w = World::fresh("tag_db_idem_cur_refused").await;
    let id = w.resolve(&["new-thing"]).await[0].id.clone();

    w.promote(&id, 5, key("k12")).await.expect_err("stale");
    let claims: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tag_write WHERE idem_key = 'k12'")
        .fetch_one(&w.pool)
        .await
        .expect("count");
    assert_eq!(claims, 0, "the refusal rolled its claim back");

    w.promote(&id, 1, key("k12"))
        .await
        .expect("the key is still fresh");
    assert_eq!(w.row("new-thing").await.version, 2);
}

#[tokio::test]
async fn a_curation_call_with_no_key_records_no_claim() {
    let w = World::fresh("tag_db_idem_cur_empty").await;
    let id = w.resolve(&["wip"]).await[0].id.clone();
    let claims_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tag_write")
        .fetch_one(&w.pool)
        .await
        .expect("count");

    w.retire(&id, 1, None).await.expect("retire");

    let claims: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tag_write")
        .fetch_one(&w.pool)
        .await
        .expect("count");
    assert_eq!(claims, claims_before);
}

#[tokio::test]
async fn a_key_and_the_same_key_with_a_trailing_space_are_distinct_claims() {
    let w = World::fresh("tag_db_idem_key_pad").await;
    let wip = w.resolve(&["wip"]).await[0].id.clone();
    let other = w.resolve(&["other"]).await[0].id.clone();
    let claims = w.claims().await;

    w.retire(&wip, 1, key("k9")).await.expect("retire under k9");
    // Under a PAD SPACE collation `k9 ` is `k9`: this would replay the
    // retire's answer, or refuse the other payload.
    let second = w
        .retire(&other, 1, key("k9 "))
        .await
        .expect("its own claim");

    assert_eq!(second.id, other);
    assert_eq!(w.row("other").await.status, RETIRED);
    assert_eq!(w.claims().await, claims + 2);
}
