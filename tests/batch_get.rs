//! `BatchGetTags`: a reader turns the ids it stores into rows (ADR-1796). Not
//! a write: no claim, no usage count, no version change.

mod support;

use support::*;
use tonic::{Code, Request, Status};
use yadgar_tag_db::pb::yadgar::tag::v1::tag_db_service_server::TagDbService as _;
use yadgar_tag_db::pb::yadgar::tag::v1::*;

async fn batch_get(w: &World, ids: &[&str]) -> Result<BatchGetTagsResponse, Status> {
    w.db.batch_get_tags(Request::new(BatchGetTagsRequest {
        scope: scope(),
        ids: ids.iter().map(|i| (*i).to_string()).collect(),
    }))
    .await
    .map(|r| r.into_inner())
}

fn names(r: &BatchGetTagsResponse) -> Vec<&str> {
    r.tags.iter().map(|t| t.name.as_str()).collect()
}

#[tokio::test]
async fn known_ids_come_back_in_request_order_and_nothing_changes() {
    let w = World::fresh("tag_db_batch_order").await;
    let new_thing = w.seed_tag("new-thing", PROPOSED, None, false, 0).await;
    let decision = w.id_of("decision").await;
    let before = w.snapshot().await;

    let got = batch_get(&w, &[&new_thing, &decision]).await.expect("get");

    assert_eq!(names(&got), ["new-thing", "decision"]);
    assert_eq!(got.tags[0].status, TagStatus::Proposed as i32);
    assert_eq!(got.tags[1].status, TagStatus::Canonical as i32);
    for tag in &got.tags {
        assert!(tag.canonical_urn.is_empty());
        assert_eq!(tag.meta.as_ref().expect("meta").version, 1);
    }
    assert!(got.unknown_ids.is_empty());
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn an_alias_brings_its_target_that_was_not_requested() {
    let w = World::fresh("tag_db_batch_alias").await;
    let decision = w.id_of("decision").await;
    let decisions = w
        .seed_tag("decisions", ALIAS, Some(&decision), false, 0)
        .await;

    let got = batch_get(&w, &[&decisions]).await.expect("get");

    assert_eq!(names(&got), ["decisions", "decision"]);
    assert_eq!(got.tags[0].status, TagStatus::Alias as i32);
    assert_eq!(got.tags[0].canonical_urn, decision);
    assert_eq!(got.tags[1].status, TagStatus::Canonical as i32);
    assert_eq!(got.tags[1].meta.as_ref().expect("meta").id, decision);
}

#[tokio::test]
async fn an_alias_and_its_requested_target_are_each_answered_once() {
    let w = World::fresh("tag_db_batch_alias_both").await;
    let decision = w.id_of("decision").await;
    let decisions = w
        .seed_tag("decisions", ALIAS, Some(&decision), false, 0)
        .await;

    let got = batch_get(&w, &[&decision, &decisions]).await.expect("get");

    assert_eq!(names(&got), ["decision", "decisions"]);
}

#[tokio::test]
async fn a_duplicate_is_answered_once_and_an_unknown_id_is_listed_not_refused() {
    let w = World::fresh("tag_db_batch_unknown").await;
    let decision = w.id_of("decision").await;
    let unknown = "yadgar:tag:0192f3c1-8a4e-7c2d-9b11-5f0e7a3d84c6";

    let got = batch_get(&w, &[&decision, unknown, &decision])
        .await
        .expect("get");

    assert_eq!(names(&got), ["decision"]);
    assert_eq!(got.unknown_ids, [unknown]);
}

#[tokio::test]
async fn no_id_too_many_ids_or_a_non_urn_is_refused_and_five_hundred_succeed() {
    let w = World::fresh("tag_db_batch_bounds").await;
    let many: Vec<String> = (0..501).map(|i| format!("yadgar:tag:none-{i}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();

    for (what, ids) in [
        ("no id", &[][..]),
        ("501 ids", &many[..]),
        ("not a URN", &["decision"][..]),
    ] {
        let err = batch_get(&w, ids).await.expect_err(what);
        assert_eq!(err.code(), Code::InvalidArgument, "{what}");
    }

    let got = batch_get(&w, &many[..500]).await.expect("500 distinct ids");
    assert_eq!(got.unknown_ids.len(), 500);
}
