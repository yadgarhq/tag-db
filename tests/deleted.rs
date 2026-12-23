//! A soft-deleted row (`deleted_at` set) is invisible to every read, as it is
//! to `ListTags`. Slice 1 never deletes a tag; these rows are written directly
//! so the filters are pinned before a stage that deletes relies on them.

mod support;

use support::*;
use tonic::{Code, Request};
use yadgar_tag_db::pb::yadgar::tag::v1::tag_db_service_server::TagDbService as _;
use yadgar_tag_db::pb::yadgar::tag::v1::*;

async fn delete(w: &World, name: &str) {
    sqlx::query("UPDATE tag SET deleted_at = CURRENT_TIMESTAMP WHERE name = ?")
        .bind(name)
        .execute(&w.pool)
        .await
        .expect("soft-delete");
}

#[tokio::test]
async fn reads_do_not_see_a_deleted_row() {
    let w = World::fresh("tag_db_deleted_reads").await;
    let gone = w.seed_tag("gone", PROPOSED, None, false, 0).await;
    let decision = w.id_of("decision").await;
    let gone_alias = w
        .seed_tag("decisionz", ALIAS, Some(&decision), false, 0)
        .await;
    delete(&w, "gone").await;
    delete(&w, "decisionz").await;

    let got =
        w.db.batch_get_tags(Request::new(BatchGetTagsRequest {
            scope: scope(),
            ids: vec![gone.clone()],
        }))
        .await
        .expect("batch get")
        .into_inner();
    assert!(got.tags.is_empty());
    assert_eq!(got.unknown_ids, [gone]);

    let got =
        w.db.expand_tags(Request::new(ExpandTagsRequest {
            scope: scope(),
            tags: vec!["gone".into(), "decision".into()],
        }))
        .await
        .expect("expand")
        .into_inner()
        .expansions;
    assert!(
        got[0].canonical_id.is_empty(),
        "a deleted name expands empty"
    );
    let ids = got[1].ids.clone().unwrap_or_default().ids;
    assert_eq!(
        ids,
        [decision],
        "a deleted alias is not in its target's set"
    );
    assert!(!ids.contains(&gone_alias));

    let err = w
        .try_resolve(request(&["gone"], true, None))
        .await
        .expect_err("a deleted name is unknown to a read-only call");
    assert_eq!(err.code(), Code::InvalidArgument);
}

#[tokio::test]
async fn a_writing_call_never_counts_or_revives_a_deleted_row() {
    let w = World::fresh("tag_db_deleted_write").await;
    w.seed_tag("gone", PROPOSED, None, false, 0).await;
    delete(&w, "gone").await;
    let before = w.snapshot().await;

    let err = w
        .try_resolve(request(&["decision", "gone"], false, key("k-gone")))
        .await
        .expect_err("the deleted row holds the name");

    assert_eq!(err.code(), Code::Internal);
    assert_eq!(w.snapshot().await, before, "the transaction rolled back");
    w.try_resolve(request(&["decision"], false, key("k-gone")))
        .await
        .expect("no claim was recorded either");
}
