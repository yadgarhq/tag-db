//! `ResolveTags` under load: first sightings that race, and two calls that
//! name the same rows in opposite orders.
//!
//! **THE POOL IS WIDER THAN THE FIXTURE'S.** Contention is the subject, so
//! each test names its own width: at four connections the hundred calls
//! mostly queue on the pool and never meet on a row lock.
//!
//! A deadlock is retried inside `tag-db` (up to three times, then
//! `UNAVAILABLE`). These tests assert that every call SUCCEEDS, so a lock
//! order that deadlocks often enough to exhaust the retries shows up here as
//! a failed call, and a lost count as a wrong total.

mod support;

use std::sync::Arc;

use support::*;

const WIDTH: u32 = 16;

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

    race(Arc::clone(&w), &[(&["race"], 2)]).await;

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

    race(Arc::clone(&w), &[(&["p", "q"], 50), (&["q", "p"], 50)]).await;

    assert_eq!(w.usage("p").await, 100);
    assert_eq!(w.usage("q").await, 100);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn opposite_orders_through_a_prefix_neither_fail_nor_lose_a_count() {
    let w = Arc::new(World::with_pool_size("tag_db_conc_prefix", WIDTH).await);
    w.seed_tag("a-", CANONICAL, None, true, 0).await;
    w.seed_tag("a-b", CANONICAL, None, false, 0).await;

    race(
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
