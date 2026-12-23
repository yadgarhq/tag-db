//! ADR-1019: the caller's deadline bounds this module's pool acquire, and a
//! handler dropped at that deadline leaves the pool clean. Modelled on
//! task-db v0.11.58's `tests/deadline.rs`.
//!
//! **WHY BOTH HALVES SHIP TOGETHER.** Once `tag` sends `grpc-timeout`, tonic's
//! server drops a handler future at the deadline wherever it is awaiting. The
//! first half makes this module answer `DEADLINE_EXCEEDED` itself, from the
//! acquire. The second half makes the drop safe: sqlx 0.9 counts a transaction
//! only after `BEGIN`'s answer is read, so a handler dropped while `BEGIN` is
//! on the wire would otherwise return a connection the engine holds inside a
//! transaction.

mod support;

use std::future::{poll_fn, Future};
use std::pin::pin;
use std::task::Poll;
use std::time::{Duration, Instant};

use sqlx::Row as _;
use support::*;
use tonic::{Code, Request, Status};
use yadgar_dial::Deadline;
use yadgar_tag_db::pb::yadgar::tag::v1::tag_db_service_server::TagDbService as _;
use yadgar_tag_db::pb::yadgar::tag::v1::*;
use yadgar_tag_db::txn;

/// The criteria's numbers: an acquire ceiling of 10 seconds, a caller that
/// sends `grpc-timeout` 1 second, and an answer within 2 seconds.
const CEILING: Duration = Duration::from_secs(10);
const CALLER: Duration = Duration::from_secs(1);
const WITHIN: Duration = Duration::from_secs(2);

fn with_deadline<T>(message: T, timeout: Option<Duration>) -> Request<T> {
    let mut request = Request::new(message);
    if let Some(timeout) = timeout {
        request.set_timeout(timeout);
    }
    request
}

/// Every RPC this module serves, so each acquire site is driven.
///
/// The curation calls name distinct PROPOSED rows (from [`curatable`]) at
/// their right versions, so each call would change a row if it got through:
/// `AliasTag(x, x)` is refused before the acquire and would test nothing, and
/// a reserved row is refused after it.
async fn every_rpc(
    w: &World,
    rows: &Curatable,
    timeout: Option<Duration>,
) -> Vec<(&'static str, Status, Duration)> {
    let mut seen = Vec::new();
    macro_rules! run {
        ($name:literal, $call:expr) => {{
            let started = Instant::now();
            let status = $call
                .await
                .expect_err(concat!($name, " answered with the pool held"));
            seen.push(($name, status, started.elapsed()));
        }};
    }
    run!(
        "ResolveTags",
        w.db.resolve_tags(with_deadline(
            request(&["decision"], false, fresh_key()),
            timeout
        ))
    );
    run!(
        "ResolveTags(read-only)",
        w.db.resolve_tags(with_deadline(request(&["decision"], true, None), timeout))
    );
    run!(
        "ListTags",
        w.db.list_tags(with_deadline(ListTagsRequest::default(), timeout))
    );
    run!(
        "BatchGetTags",
        w.db.batch_get_tags(with_deadline(
            BatchGetTagsRequest {
                scope: scope(),
                ids: vec![yadgar_tag_db::seed::RESERVED[1].1.into()],
            },
            timeout
        ))
    );
    run!(
        "ExpandTags",
        w.db.expand_tags(with_deadline(
            ExpandTagsRequest {
                scope: scope(),
                tags: vec!["decision".into()],
            },
            timeout
        ))
    );
    run!(
        "PromoteTag",
        w.db.promote_tag(with_deadline(
            PromoteTagRequest {
                idempotency: fresh_key(),
                scope: scope(),
                id: rows.promote.clone(),
                expect_version: 1,
            },
            timeout
        ))
    );
    run!(
        "AliasTag",
        w.db.alias_tag(with_deadline(
            AliasTagRequest {
                idempotency: fresh_key(),
                scope: scope(),
                id: rows.alias.clone(),
                canonical_urn: rows.target.clone(),
                expect_version: 1,
            },
            timeout
        ))
    );
    run!(
        "RetireTag",
        w.db.retire_tag(with_deadline(
            RetireTagRequest {
                idempotency: fresh_key(),
                scope: scope(),
                id: rows.retire.clone(),
                expect_version: 1,
            },
            timeout
        ))
    );
    seen
}

/// Rows each curation call would move if it reached the engine.
struct Curatable {
    promote: String,
    alias: String,
    target: String,
    retire: String,
}

/// Seeded before the pool is held: three PROPOSED rows and `decision`, the
/// CANONICAL alias target.
async fn curatable(w: &World) -> Curatable {
    Curatable {
        promote: w.seed_tag("to-promote", PROPOSED, None, false, 0).await,
        alias: w.seed_tag("to-alias", PROPOSED, None, false, 0).await,
        target: w.id_of("decision").await,
        retire: w.seed_tag("to-retire", PROPOSED, None, false, 0).await,
    }
}

/// Every row's `(name, status, version, canonical_urn)`, read on a SEPARATE
/// pool: the service's own is held.
async fn rows_of(name: &str) -> Vec<(String, i8, u64, Option<String>)> {
    let pool = sqlx::mysql::MySqlPoolOptions::new()
        .max_connections(1)
        .connect(&format!("{}/{name}", base_dsn()))
        .await
        .expect("pool");
    let rows = sqlx::query_as("SELECT name, status, version, canonical_urn FROM tag ORDER BY name")
        .fetch_all(&pool)
        .await
        .expect("select");
    pool.close().await;
    rows
}

/// Read on a SEPARATE pool: the service's own is held.
async fn usage_of_decision(name: &str) -> u64 {
    let pool = sqlx::mysql::MySqlPoolOptions::new()
        .max_connections(1)
        .connect(&format!("{}/{name}", base_dsn()))
        .await
        .expect("pool");
    let n = sqlx::query("SELECT usage_count FROM tag WHERE name = 'decision'")
        .fetch_one(&pool)
        .await
        .expect("select")
        .get("usage_count");
    pool.close().await;
    n
}

#[tokio::test]
async fn an_exhausted_pool_answers_deadline_exceeded_inside_the_callers_deadline() {
    let name = "tag_db_deadline_exhausted";
    let w = World::exhaustible(name, CEILING).await;
    let rows = curatable(&w).await;
    let before = rows_of(name).await;
    let _only = w.pool.acquire().await.expect("hold the only connection");

    for (rpc, status, elapsed) in every_rpc(&w, &rows, Some(CALLER)).await {
        assert_eq!(
            status.code(),
            Code::DeadlineExceeded,
            "{rpc} answered {status:?} instead of DEADLINE_EXCEEDED"
        );
        assert!(
            elapsed < WITHIN,
            "{rpc} took {elapsed:?}: the acquire waited toward its {CEILING:?} ceiling"
        );
    }
    assert_eq!(usage_of_decision(name).await, 0, "no usage_count changed");
    assert_eq!(rows_of(name).await, before, "no row changed");
}

#[tokio::test]
async fn without_a_deadline_the_acquire_still_fails_at_its_own_ceiling() {
    let ceiling = Duration::from_millis(400);
    let w = World::exhaustible("tag_db_deadline_none", ceiling).await;
    let rows = curatable(&w).await;
    let _only = w.pool.acquire().await.expect("hold the only connection");

    for (rpc, status, elapsed) in every_rpc(&w, &rows, None).await {
        assert_eq!(status.code(), Code::Unavailable, "{rpc}: {status:?}");
        assert!(elapsed >= ceiling, "{rpc} gave up after {elapsed:?}");
    }
}

#[tokio::test]
async fn a_deadline_already_spent_answers_without_touching_the_pool() {
    let w = World::exhaustible("tag_db_deadline_spent", CEILING).await;
    let started = Instant::now();
    let Err(err) = txn::acquire(&w.pool, Deadline::after(Duration::from_millis(10))).await else {
        panic!("a 10ms budget is inside the 50ms margin, and the acquire went ahead");
    };
    assert_eq!(err.code(), Code::DeadlineExceeded);
    assert!(started.elapsed() < Duration::from_millis(50));
}

/// How many times the dropped-`BEGIN` test tries to catch `BEGIN` on the wire.
const ATTEMPTS: usize = 50;

async fn in_transaction(w: &World) -> u64 {
    let mut conn = w.pool.acquire().await.expect("acquire");
    sqlx::query("SELECT @@in_transaction AS t")
        .fetch_one(&mut *conn)
        .await
        .expect("select")
        .get::<u64, _>("t")
}

#[tokio::test]
async fn a_begin_dropped_on_the_wire_leaves_the_next_borrower_outside_any_transaction() {
    let w = World::exhaustible("tag_db_deadline_begin_drop", CEILING).await;
    assert_eq!(in_transaction(&w).await, 0, "the fixture starts clean");

    // ONE POLL writes `BEGIN` and reads whatever has arrived. A fast engine
    // can answer before that poll returns (seen on CI), and then there is
    // nothing on the wire to drop. Such an attempt is rolled back and tried
    // again; only an attempt that left `BEGIN` pending is dropped and judged.
    let mut pending = None;
    for _ in 0..ATTEMPTS {
        let mut held = txn::acquire(&w.pool, Deadline::none())
            .await
            .expect("acquire");
        let answered = {
            let mut begin = pin!(held.begin());
            match poll_fn(|cx| Poll::Ready(begin.as_mut().poll(cx))).await {
                Poll::Pending => None,
                Poll::Ready(tx) => Some(tx.expect("begin").rollback().await),
            }
        };
        match answered {
            None => {
                pending = Some(held);
                break;
            }
            Some(rolled_back) => rolled_back.expect("rollback"),
        }
    }
    let held = pending.unwrap_or_else(|| {
        panic!("BEGIN answered inside one poll {ATTEMPTS} times; the drop tests nothing")
    });
    drop(held);

    assert_eq!(
        in_transaction(&w).await,
        0,
        "the connection went back to the pool inside the dropped handler's transaction"
    );
}
