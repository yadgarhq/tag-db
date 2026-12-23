//! `ResolveTags` and curation under load: first sightings that race, two
//! calls that name the same rows in opposite orders, and an `AliasTag` that
//! locks the two rows a `ResolveTags` counts.
//!
//! **THE POOL IS WIDER THAN THE FIXTURE'S.** Contention is the subject, so
//! each test names its own width: at four connections the hundred calls
//! mostly queue on the pool and never meet on a row lock.
//!
//! A deadlock is retried inside `tag-db` (up to three times, then
//! `UNAVAILABLE`), so "every call succeeds" alone could pass against an
//! unordered loop whose deadlocks the retry absorbs. Each race therefore also
//! asserts the engine's `Innodb_deadlocks` counter did not move: the lock
//! order, not the retry, is what keeps these calls apart.
//!
//! **THE COUNTER IS GLOBAL TO THE ENGINE**, so the races run one at a time
//! (the `SERIAL` lock), and the engine must not be shared with another suite
//! that deadlocks while this one runs. `cargo test` runs test binaries one
//! after another, so within this repository only this file's own tests
//! could interleave.

mod support;

use std::sync::Arc;

use support::*;

const WIDTH: u32 = 16;

/// One race at a time: `Innodb_deadlocks` is engine-wide.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn deadlocks(w: &World) -> u64 {
    let row: (String, String) = sqlx::query_as("SHOW GLOBAL STATUS LIKE 'Innodb_deadlocks'")
        .fetch_one(&w.pool)
        .await
        .expect("Innodb_deadlocks");
    row.1.parse().expect("a count")
}

/// [`race`], asserting the engine broke no deadlock while it ran.
async fn race_without_deadlocks(w: Arc<World>, batches: &[(&'static [&'static str], usize)]) {
    let _one_at_a_time = SERIAL.lock().await;
    let before = deadlocks(&w).await;
    race(Arc::clone(&w), batches).await;
    let broke = deadlocks(&w).await - before;
    assert_eq!(
        broke, 0,
        "the engine broke {broke} deadlock(s): the calls did not take their row locks in one order"
    );
}

async fn race(w: Arc<World>, batches: &[(&'static [&'static str], usize)]) {
    let mut calls = Vec::new();
    for &(tags, times) in batches {
        for _ in 0..times {
            let w = Arc::clone(&w);
            calls.push(tokio::spawn(async move {
                w.try_resolve(request(tags, false, fresh_key())).await
            }));
        }
    }
    for call in calls {
        call.await
            .expect("join")
            .expect("every concurrent call succeeds");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn two_first_sightings_of_one_name_give_one_row_counted_twice() {
    let w = Arc::new(World::with_pool_size("tag_db_conc_race", WIDTH).await);

    race_without_deadlocks(Arc::clone(&w), &[(&["race"], 2)]).await;

    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tag WHERE name = 'race'")
        .fetch_one(&w.pool)
        .await
        .expect("count");
    assert_eq!(rows, 1);
    assert_eq!(w.usage("race").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn opposite_orders_on_new_names_neither_fail_nor_lose_a_count() {
    let w = Arc::new(World::with_pool_size("tag_db_conc_pq", WIDTH).await);

    race_without_deadlocks(Arc::clone(&w), &[(&["p", "q"], 50), (&["q", "p"], 50)]).await;

    assert_eq!(w.usage("p").await, 100);
    assert_eq!(w.usage("q").await, 100);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn opposite_orders_through_a_prefix_neither_fail_nor_lose_a_count() {
    let w = Arc::new(World::with_pool_size("tag_db_conc_prefix", WIDTH).await);
    w.seed_tag("a-", CANONICAL, None, true, 0).await;
    w.seed_tag("a-b", CANONICAL, None, false, 0).await;

    race_without_deadlocks(
        Arc::clone(&w),
        &[(&["a-b", "a-z"], 50), (&["a-", "a-b"], 50)],
    )
    .await;

    assert_eq!(w.usage("a-b").await, 100);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tag WHERE name = 'a-z'")
        .fetch_one(&w.pool)
        .await
        .expect("count");
    assert_eq!(rows, 1, "the prefix match inserts one a-z row (OR8 (a))");
    assert_eq!(w.usage("a-z").await, 50);
    assert_eq!(
        w.usage("a-").await,
        50,
        "only the exact a- calls count the prefix row"
    );
}

/// The lock order is the NAME's, on both sides. The rows are made by
/// `ResolveTags` in reverse name order, so their UUIDv7 ids sort the other way
/// (`id(zz) < id(aa)`): a curation call that locked by id, or by the
/// primary-key order of one `IN (...) FOR UPDATE`, would take them opposite
/// to the resolves and deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn alias_and_resolve_on_the_same_two_rows_take_their_locks_in_one_order() {
    let w = Arc::new(World::with_pool_size("tag_db_conc_curation", WIDTH).await);
    w.resolve(&["zz"]).await;
    w.resolve(&["aa"]).await;
    let (zz, aa) = (w.id_of("zz").await, w.id_of("aa").await);
    assert!(zz < aa, "the ids must sort opposite to the names");
    w.promote(&zz, 1, fresh_key())
        .await
        .expect("zz is the CANONICAL target");

    let _one_at_a_time = SERIAL.lock().await;
    let before = deadlocks(&w).await;
    let mut calls = Vec::new();
    for _ in 0..50 {
        for tags in [&["aa", "zz"][..], &["zz", "aa"][..]] {
            let w = Arc::clone(&w);
            calls.push(tokio::spawn(async move {
                w.try_resolve(request(tags, false, fresh_key()))
                    .await
                    .map(|_| ())
            }));
        }
    }
    // Four curators alias aa to zz and promote it back, over and over, each
    // at the version it last read: a lost compare-and-set is an answer, not
    // a failure.
    for _ in 0..4 {
        let (w, zz, aa) = (Arc::clone(&w), zz.clone(), aa.clone());
        calls.push(tokio::spawn(async move {
            for _ in 0..25 {
                let row = w.row("aa").await;
                let done = if row.status == ALIAS {
                    w.promote(&aa, row.version, fresh_key()).await
                } else {
                    w.alias(&aa, &zz, row.version, fresh_key()).await
                };
                match done {
                    Ok(_) => {}
                    Err(e) if e.message().starts_with("VERSION_MISMATCH: ") => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }));
    }
    for call in calls {
        if let Err(e) = call.await.expect("join") {
            assert!(
                e.code() == tonic::Code::FailedPrecondition
                    && e.message().starts_with("VERSION_MISMATCH: "),
                "only a lost compare-and-set may fail: {e:?}"
            );
        }
    }
    let broke = deadlocks(&w).await - before;
    assert_eq!(
        broke, 0,
        "the engine broke {broke} deadlock(s): curation and resolution locked in different orders"
    );
    assert_eq!(w.usage("aa").await, 101);
    assert_eq!(w.usage("zz").await, 101);
}

/// RetireTag(T) and AliasTag(S -> T) race on non-reserved rows. Exactly one
/// wins each time, and never both: S an ALIAS of a RETIRED T is the state the
/// alias target's lock exists to prevent ("an alias always points at a
/// CANONICAL row").
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn retire_and_alias_onto_the_same_target_never_both_win() {
    const PAIRS: usize = 200;
    let w = Arc::new(World::with_pool_size("tag_db_conc_retire_alias", WIDTH).await);
    let mut pairs = Vec::with_capacity(PAIRS);
    for i in 0..PAIRS {
        let s = w.seed_tag(&format!("s{i}"), PROPOSED, None, false, 0).await;
        let t = w
            .seed_tag(&format!("t{i}"), CANONICAL, None, false, 0)
            .await;
        pairs.push((i, s, t));
    }

    let _one_at_a_time = SERIAL.lock().await;
    let mut calls = Vec::with_capacity(PAIRS);
    for (i, s, t) in pairs {
        let w = Arc::clone(&w);
        calls.push(tokio::spawn(async move {
            let retire = {
                let (w, t) = (Arc::clone(&w), t.clone());
                tokio::spawn(async move { w.retire(&t, 1, fresh_key()).await })
            };
            let alias = w.alias(&s, &t, 1, fresh_key()).await;
            (i, retire.await.expect("join"), alias)
        }));
    }
    for call in calls {
        let (i, retire, alias) = call.await.expect("join");
        let source = w.row(&format!("s{i}")).await;
        let target = w.row(&format!("t{i}")).await;
        assert!(
            !(source.status == ALIAS && target.status == RETIRED),
            "pair {i}: s{i} is an ALIAS of a RETIRED t{i}"
        );
        assert!(
            retire.is_ok() != alias.is_ok(),
            "pair {i}: exactly one call wins, got retire {retire:?} and alias {alias:?}"
        );
    }
}
