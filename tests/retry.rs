//! The deadlock retry against a REAL MariaDB deadlock (error 1213).
//!
//! Two connections lock `feedback` and `decision` in opposite orders, so the
//! engine breaks the cycle by rolling one back. That error is what
//! `ResolveTags`' loop sees, so this proves the classifier recognises the
//! engine's own error, not a stand-in, and that the retry budget answers it:
//! a retry while budget is left, `UNAVAILABLE` once it is spent.
//!
//! The full RPC is not driven into a deadlock here: with the sorted lock
//! order no input to `ResolveTags` deadlocks (`tests/concurrency.rs` asserts
//! `Innodb_deadlocks` stays still), so a forced one would need a fault hook
//! in shipped code.

mod support;

use std::time::Duration;

use sqlx::{Connection, MySqlConnection};
use support::*;
use tonic::Code;
use yadgar_dial::Deadline;
use yadgar_tag_db::retry::{Retry, DEADLOCK_RETRIES};
use yadgar_tag_db::status::deadlocked;

async fn connect(name: &str) -> MySqlConnection {
    MySqlConnection::connect(&format!("{}/{name}", base_dsn()))
        .await
        .expect("connect")
}

async fn lock(conn: &mut MySqlConnection, name: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE tag SET usage_count = usage_count + 1 WHERE name = ?")
        .bind(name)
        .execute(conn)
        .await
        .map(|_| ())
}

/// A real 1213: A holds `feedback`, B holds `decision`, then each asks for
/// the other's row.
async fn a_real_deadlock(name: &str) -> sqlx::Error {
    let mut a = connect(name).await;
    let mut b = connect(name).await;
    sqlx::query("BEGIN").execute(&mut a).await.expect("begin a");
    sqlx::query("BEGIN").execute(&mut b).await.expect("begin b");
    lock(&mut a, "feedback").await.expect("a locks feedback");
    lock(&mut b, "decision").await.expect("b locks decision");

    let a_waits = tokio::spawn(async move {
        let outcome = lock(&mut a, "decision").await;
        (a, outcome)
    });
    // Let A queue on `decision` before B closes the cycle.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let b_outcome = lock(&mut b, "feedback").await;
    let (_a, a_outcome) = a_waits.await.expect("join");

    match (a_outcome, b_outcome) {
        (Err(e), Ok(())) | (Ok(()), Err(e)) => e,
        other => panic!("expected exactly one side to deadlock, got {other:?}"),
    }
}

#[tokio::test]
async fn the_engines_deadlock_is_retried_then_answers_unavailable() {
    let name = "tag_db_retry_real";
    let _w = World::fresh(name).await;
    let e = a_real_deadlock(name).await;

    assert!(deadlocked(&e), "the engine's own 1213 is classified: {e:?}");

    let mut retry = Retry::new(Deadline::after(Duration::from_secs(30)));
    for _ in 0..DEADLOCK_RETRIES {
        retry
            .again(&e)
            .expect("a retry is left: run the transaction again");
    }
    let answer = retry.again(&e).expect_err("three retries spent");
    assert_eq!(answer.code(), Code::Unavailable);
}

#[tokio::test]
async fn after_the_deadlock_the_rolled_back_side_runs_again_and_succeeds() {
    let name = "tag_db_retry_again";
    let _w = World::fresh(name).await;
    let e = a_real_deadlock(name).await;
    let mut retry = Retry::new(Deadline::none());
    retry.again(&e).expect("retry");

    // The second attempt, with no one holding the other row, commits.
    let mut c = connect(name).await;
    let mut tx = c.begin().await.expect("begin");
    lock(&mut tx, "feedback").await.expect("feedback");
    lock(&mut tx, "decision").await.expect("decision");
    tx.commit().await.expect("commit");
}
