//! `ExpandTags`: names to alias-expanded id sets for filters (ADR-1799, OR9
//! (a)). Not a write: no claim, no usage count, no PROPOSED row.

mod support;

use std::collections::BTreeSet;

use support::*;
use tonic::{Code, Request, Status};
use yadgar_tag_db::pb::yadgar::tag::v1::tag_db_service_server::TagDbService as _;
use yadgar_tag_db::pb::yadgar::tag::v1::*;

async fn expand(w: &World, tags: &[&str]) -> Result<Vec<TagExpansion>, Status> {
    w.db.expand_tags(Request::new(ExpandTagsRequest {
        scope: scope(),
        tags: tags.iter().map(|t| (*t).to_string()).collect(),
    }))
    .await
    .map(|r| r.into_inner().expansions)
}

fn ids(e: &TagExpansion) -> BTreeSet<String> {
    e.ids
        .as_ref()
        .map(|s| s.ids.iter().cloned().collect())
        .unwrap_or_default()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

async fn with_two_aliases(name: &str) -> (World, String, String, String) {
    let w = World::fresh(name).await;
    let decision = w.id_of("decision").await;
    let decisions = w
        .seed_tag("decisions", ALIAS, Some(&decision), false, 0)
        .await;
    let decided = w
        .seed_tag("decided", ALIAS, Some(&decision), false, 0)
        .await;
    (w, decision, decisions, decided)
}

#[tokio::test]
async fn a_canonical_name_expands_to_itself_and_every_alias() {
    let (w, decision, decisions, decided) = with_two_aliases("tag_db_expand_canonical").await;
    let before = w.snapshot().await;

    let got = expand(&w, &["decision"]).await.expect("expand");

    assert_eq!(got.len(), 1);
    assert_eq!(got[0].name, "decision");
    assert_eq!(got[0].canonical_id, decision);
    assert_eq!(ids(&got[0]), set(&[&decision, &decisions, &decided]));
    assert_eq!(w.snapshot().await, before);
}

#[tokio::test]
async fn an_alias_name_expands_to_its_targets_set() {
    let (w, decision, decisions, decided) = with_two_aliases("tag_db_expand_alias").await;

    let got = expand(&w, &["decisions"]).await.expect("expand");

    assert_eq!(got[0].name, "decisions");
    assert_eq!(got[0].canonical_id, decision);
    assert_eq!(ids(&got[0]), set(&[&decision, &decisions, &decided]));
}

#[tokio::test]
async fn unknown_names_and_a_rowless_prefix_match_come_back_empty_in_order() {
    let w = World::fresh("tag_db_expand_unknown").await;
    let new_thing = w.seed_tag("new-thing", PROPOSED, None, false, 0).await;
    let rows = w.count_rows().await;

    let got = expand(&w, &["new-thing", "nope", "ledger-699"])
        .await
        .expect("expand");

    let names: Vec<_> = got.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["new-thing", "nope", "ledger-699"]);
    assert_eq!(got[0].canonical_id, new_thing);
    assert_eq!(ids(&got[0]), set(&[&new_thing]));
    for e in &got[1..] {
        assert!(e.canonical_id.is_empty(), "{}", e.name);
        assert!(ids(e).is_empty(), "{}", e.name);
    }
    assert_eq!(w.count_rows().await, rows, "no row is inserted");
}

#[tokio::test]
async fn no_name_too_many_names_or_an_unnormalised_name_is_refused() {
    let w = World::fresh("tag_db_expand_bounds").await;
    let many: Vec<String> = (0..33).map(|i| format!("n{i}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();

    for (what, tags) in [
        ("no name", &[][..]),
        ("33 names", &many[..]),
        ("Foo", &["Foo"][..]),
    ] {
        let err = expand(&w, tags).await.expect_err(what);
        assert_eq!(err.code(), Code::InvalidArgument, "{what}");
    }
    let err = expand(&w, &["Foo"]).await.expect_err("Foo");
    assert!(err.message().contains("Foo"), "{}", err.message());
    expand(&w, &many[..32]).await.expect("32 names");
}

async fn big_with_aliases(name: &str, aliases: usize) -> (World, String) {
    let w = World::fresh(name).await;
    let big = w.seed_tag("big", CANONICAL, None, false, 0).await;
    let mut tx = w.pool.begin().await.expect("begin");
    for i in 0..aliases {
        sqlx::query(
            "INSERT INTO tag (id, project_id, owner_user_id, visibility, created_by,
                              updated_by, name, status, canonical_urn)
             VALUES (?, 'acme/a', 'u1', 3, 'u1', 'u1', ?, 3, ?)",
        )
        .bind(format!("yadgar:tag:alias-{i:03}"))
        .bind(format!("big-{i:03}"))
        .bind(&big)
        .execute(&mut *tx)
        .await
        .expect("seed an alias");
    }
    tx.commit().await.expect("commit");
    (w, big)
}

#[tokio::test]
async fn more_than_256_ids_is_resource_exhausted_naming_the_name() {
    let (w, _) = big_with_aliases("tag_db_expand_too_big", 256).await;

    let err = expand(&w, &["big"]).await.expect_err("257 ids");

    assert_eq!(err.code(), Code::ResourceExhausted);
    assert!(err.message().contains("big"), "{}", err.message());
}

#[tokio::test]
async fn exactly_256_ids_is_answered() {
    let (w, big) = big_with_aliases("tag_db_expand_256", 255).await;

    let got = expand(&w, &["big"]).await.expect("256 ids");

    assert_eq!(ids(&got[0]).len(), 256);
    assert!(ids(&got[0]).contains(&big));
}

#[tokio::test]
async fn an_alias_joins_its_targets_set_and_a_promote_takes_it_out() {
    let w = World::fresh("tag_db_expand_curated").await;
    let decisions = w.resolve(&["decisions"]).await[0].id.clone();
    let decision = w.id_of("decision").await;

    w.alias(&decisions, &decision, 1, fresh_key())
        .await
        .expect("alias");
    let got = expand(&w, &["decision"]).await.expect("expand");
    assert_eq!(ids(&got[0]), set(&[&decision, &decisions]));

    w.promote(&decisions, 2, fresh_key())
        .await
        .expect("promote");
    let got = expand(&w, &["decision"]).await.expect("expand");
    assert_eq!(ids(&got[0]), set(&[&decision]));
}
