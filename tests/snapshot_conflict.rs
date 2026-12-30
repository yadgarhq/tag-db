//! MariaDB 1020 (`ER_CHECKREAD`, a snapshot conflict) takes the 1213 arm
//! (ADR-1616, `yadgar_store::sqlstate::classify`).
//!
//! 1020 reports SQLSTATE `HY000`, like 1205, so only its number names it. The
//! errors here are real engine errors raised by `SIGNAL` in a trigger on
//! `tag`, which reaches the classifier the way an engine 1020 does.

mod support;

use support::*;
use tonic::Code;
use yadgar_tag_db::status::{deadlocked, internal};

/// Make every `UPDATE` of `tag` answer engine error `errno`.
async fn rig(w: &World, errno: u16) {
    let sql = format!(
        "CREATE TRIGGER rig_update BEFORE UPDATE ON tag FOR EACH ROW \
         SIGNAL SQLSTATE 'HY000' SET MYSQL_ERRNO = {errno}, MESSAGE_TEXT = 'injected'"
    );
    // AUDIT: `errno` is a literal in the calling test.
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&w.pool)
        .await
        .expect("trigger");
}

async fn update_error(w: &World) -> sqlx::Error {
    sqlx::query("UPDATE tag SET usage_count = usage_count + 1 WHERE name = 'decision'")
        .execute(&w.pool)
        .await
        .expect_err("the trigger refuses")
}

#[tokio::test]
async fn a_1020_is_a_deadlock_the_loop_retries() {
    let w = World::fresh("tag_db_snapshot_1020_class").await;
    rig(&w, 1020).await;
    let e = update_error(&w).await;
    assert!(deadlocked(&e), "1020 takes the 1213 arm: {e:?}");
    assert_eq!(internal(e).code(), Code::Aborted);
}

#[tokio::test]
async fn resolve_tags_answers_unavailable_when_every_attempt_is_a_1020() {
    let w = World::fresh("tag_db_snapshot_1020_rpc").await;
    rig(&w, 1020).await;
    let status = w
        .try_resolve(request(&["decision"], false, key("k1020")))
        .await
        .expect_err("every attempt is refused");
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
}

/// The 1205 arm does not move: no retry, `ABORTED` outside the loop.
#[tokio::test]
async fn a_1205_is_no_deadlock_and_still_answers_aborted() {
    let w = World::fresh("tag_db_snapshot_1205_class").await;
    rig(&w, 1205).await;
    let e = update_error(&w).await;
    assert!(!deadlocked(&e), "1205 is no deadlock: {e:?}");
    assert_eq!(internal(e).code(), Code::Aborted);
}
