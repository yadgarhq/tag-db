//! `ListTags`: keyset pages by id, an optional status filter, and the page
//! size bound (D56): 0 means 50, above 500 means 500.

mod support;

use support::*;
use tonic::Request;
use yadgar_tag_db::pb::yadgar::tag::v1::tag_db_service_server::TagDbService as _;
use yadgar_tag_db::pb::yadgar::tag::v1::*;

async fn list(
    w: &World,
    status: Option<TagStatus>,
    page_size: i32,
    token: &str,
) -> ListTagsResponse {
    w.db.list_tags(Request::new(ListTagsRequest {
        scope: scope(),
        status: status.map(|s| s as i32),
        page_size,
        page_token: token.into(),
    }))
    .await
    .expect("list")
    .into_inner()
}

fn names(r: &ListTagsResponse) -> Vec<String> {
    r.tags.iter().map(|t| t.name.clone()).collect()
}

#[tokio::test]
async fn a_status_filter_pages_by_token_to_the_end() {
    let w = World::fresh("tag_db_list_pages").await;
    for name in ["p-one", "p-two", "p-three"] {
        w.seed_tag(name, PROPOSED, None, false, 0).await;
    }

    let first = list(&w, Some(TagStatus::Proposed), 2, "").await;
    assert_eq!(first.tags.len(), 2);
    assert!(!first.next_page_token.is_empty());

    let second = list(&w, Some(TagStatus::Proposed), 2, &first.next_page_token).await;
    assert_eq!(second.tags.len(), 1);
    assert!(second.next_page_token.is_empty());

    let mut seen = names(&first);
    seen.extend(names(&second));
    seen.sort();
    assert_eq!(seen, ["p-one", "p-three", "p-two"]);
    assert!(
        first
            .tags
            .iter()
            .chain(&second.tags)
            .all(|t| t.status == TagStatus::Proposed as i32),
        "the filter holds on every page"
    );
}

#[tokio::test]
async fn page_size_zero_means_fifty_and_above_five_hundred_means_five_hundred() {
    let w = World::fresh("tag_db_list_bounds").await;
    let mut tx = w.pool.begin().await.expect("begin");
    for i in 0..600 {
        sqlx::query(
            "INSERT INTO tag (id, project_id, owner_user_id, visibility, created_by,
                              updated_by, name, status)
             VALUES (?, 'acme/a', 'u1', 3, 'u1', 'u1', ?, 2)",
        )
        .bind(format!("yadgar:tag:bulk-{i:04}"))
        .bind(format!("bulk-{i:04}"))
        .execute(&mut *tx)
        .await
        .expect("seed");
    }
    tx.commit().await.expect("commit");

    assert_eq!(list(&w, None, 0, "").await.tags.len(), 50);
    assert_eq!(list(&w, None, 1000, "").await.tags.len(), 500);
}

#[tokio::test]
async fn a_listed_row_carries_its_meta_and_fields() {
    let w = World::fresh("tag_db_list_fields").await;

    let all = list(&w, Some(TagStatus::Canonical), 0, "").await;

    let ledger = all
        .tags
        .iter()
        .find(|t| t.name == "ledger-")
        .expect("the seeded prefix row");
    let meta = ledger.meta.as_ref().expect("meta");
    assert_eq!(meta.id, w.id_of("ledger-").await);
    assert_eq!(meta.version, 1);
    assert_eq!(meta.owner_user_id, yadgar_store::SYSTEM_USER_ID);
    assert_eq!(meta.visibility, 3);
    assert!(meta.created_at.is_some());
    assert!(ledger.is_prefix);
    assert!(ledger.is_reserved);
    assert_eq!(ledger.status, TagStatus::Canonical as i32);
    assert!(ledger.canonical_urn.is_empty());
}
