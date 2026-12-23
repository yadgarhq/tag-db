//! What `tag-db` refuses at its boundary, against a real MariaDB.
//!
//! `tag-db` does not normalise: `tag` does (D51). A name that is not already
//! normalised reaching this store is a defect in the caller, and it is refused
//! whole, naming the name, before anything is claimed or written (ADR-1621).

mod support;

use support::*;
use tonic::Code;

#[tokio::test]
async fn a_name_that_is_not_normalised_is_refused_naming_it_and_writes_nothing() {
    let w = World::fresh("tag_db_contract_foo").await;
    let before = w.snapshot().await;

    let err = w
        .try_resolve(request(&["Foo"], false, key("k-foo")))
        .await
        .expect_err("Foo is not normalised");

    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(err.message().contains("Foo"), "{}", err.message());
    assert_eq!(w.snapshot().await, before);
    // Nothing was claimed either: the same key with a valid payload is fresh.
    w.try_resolve(request(&["decision"], false, key("k-foo")))
        .await
        .expect("a refused call records no claim");
}

#[tokio::test]
async fn every_shape_outside_the_charset_or_length_is_refused() {
    let w = World::fresh("tag_db_contract_shapes").await;
    let long = "a".repeat(65);
    for bad in [
        "",
        " x",
        "x ",
        "_x",
        "a_b",
        "Ü",
        "a b",
        "decision\n",
        long.as_str(),
    ] {
        for reject_unknown in [false, true] {
            let err = w
                .try_resolve(request(&["decision", bad], reject_unknown, fresh_key()))
                .await
                .expect_err("not normalised");
            assert_eq!(err.code(), Code::InvalidArgument, "{bad:?}");
        }
    }
    assert_eq!(
        w.usage("decision").await,
        0,
        "a refused request counts nothing"
    );
}

#[tokio::test]
async fn sixty_four_characters_from_the_whole_charset_are_accepted() {
    let w = World::fresh("tag_db_contract_edges").await;
    let longest = "a".repeat(64);
    let got = w.resolve(&[longest.as_str(), "a.b:c-9"]).await;
    assert_eq!(got.len(), 2);
}

#[tokio::test]
async fn an_empty_request_resolves_to_an_empty_answer() {
    let w = World::fresh("tag_db_contract_empty").await;
    assert!(w.resolve(&[]).await.is_empty());
}

/// The plan's 32-entry bound ("Normalisation", step 3, counted before
/// duplicates collapse), enforced here as a backstop to `tag` and BEFORE a
/// connection is taken: an over-limit request costs the pool nothing.
#[tokio::test]
async fn more_than_32_entries_is_refused_before_a_connection_is_taken() {
    let w = World::exhaustible("tag_db_contract_limit", std::time::Duration::from_secs(10)).await;
    let only = w.pool.acquire().await.expect("hold the only connection");
    let names: Vec<String> = (0..33).map(|i| format!("n{i}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();

    for reject_unknown in [false, true] {
        let started = std::time::Instant::now();
        let err = w
            .try_resolve(request(&names, reject_unknown, fresh_key()))
            .await
            .expect_err("33 entries");
        assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
        assert!(err.message().contains("32"), "{}", err.message());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "the refusal waited on the held pool: it acquired a connection first"
        );
    }
    // Duplicates count: 33 entries naming one tag are still 33 entries.
    let same = vec!["decision"; 33];
    let err = w
        .try_resolve(request(&same, false, fresh_key()))
        .await
        .expect_err("33 entries, one name");
    assert_eq!(err.code(), Code::InvalidArgument);

    drop(only);
    let got = w.resolve(&names[..32]).await;
    assert_eq!(got.len(), 32, "32 entries are accepted");
}
