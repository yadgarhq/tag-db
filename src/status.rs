//! How an engine error becomes a status, and the boundary checks every RPC
//! shares.

use tonic::Status;

/// The most names one name check reports, so a refusal stays readable.
const NAMED: usize = 8;

/// The most entries a `ResolveTags` or `ExpandTags` request carries
/// (`plans/the-tag-module.md`, "Normalisation" step 3: "more than 32 entries,
/// counted before" duplicates collapse; `tag.proto` documents both refusals
/// since proto v4.0.0). `tag` refuses first; `tag-db` holds
/// the same bound as a backstop, before it takes a connection, so an
/// over-limit request costs the pool nothing and the claim payload stays
/// sized for 32 names.
pub const MAX_TAGS: usize = 32; // ADR-0569-EXCEPTION(CB): contract bound, not a knob — the plan states it.

/// Refuse a request of more than [`MAX_TAGS`] entries (`INVALID_ARGUMENT`).
pub fn check_count(rpc: &str, entries: usize) -> Result<(), Status> {
    if entries > MAX_TAGS {
        return Err(Status::invalid_argument(format!(
            "{rpc} takes at most {MAX_TAGS} tag names, not {entries}"
        )));
    }
    Ok(())
}

/// An engine error is never returned to the caller verbatim: it carries table
/// names, column names and sometimes values. Logged here, generic on the wire.
///
/// Two classes the caller can act on keep their meaning (as in task-db):
/// - `PoolTimedOut`: every connection was busy. `UNAVAILABLE`, retryable.
/// - A deadlock or a lock wait timeout outside `ResolveTags`' own retry:
///   `ABORTED`, retryable.
pub fn internal(e: sqlx::Error) -> Status {
    if matches!(e, sqlx::Error::PoolTimedOut) {
        tracing::warn!(error = %e, "tag-db pool exhausted; the caller may retry");
        return Status::unavailable("no connection was free in time — retry");
    }
    if contended(&e) {
        tracing::warn!(error = %e, "tag-db lock contention; the caller may retry");
        return Status::aborted("the write could not be serialised — retry");
    }
    tracing::error!(error = %e, "tag-db engine error");
    Status::internal("storage error")
}

/// Whether `e` is a deadlock the engine broke by rolling this transaction
/// back (MariaDB 1213, SQLSTATE 40001), so the whole transaction may run again.
pub fn deadlocked(e: &sqlx::Error) -> bool {
    let Some(db) = e.as_database_error() else {
        return false;
    };
    db.code().as_deref() == Some("40001")
        || db
            .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
            .is_some_and(|e| e.number() == 1213)
}

/// 1213 and 1205 (ER_LOCK_WAIT_TIMEOUT, which reports HY000).
fn contended(e: &sqlx::Error) -> bool {
    deadlocked(e)
        || e.as_database_error()
            .and_then(|db| db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
            .is_some_and(|e| e.number() == 1205)
}

/// Whether `name` is already normalised: 1-64 characters, each in
/// `[a-z0-9.:-]`.
///
/// **NO UNDERSCORE.** ADR-1624: "No underscore is allowed." `tag.proto`
/// states `[a-z0-9.:-]` since proto v4.0.0; the plan's bracket text
/// `[a-z0-9._:-]` still lists one (#1104). Migration 1's CHECK and this check
/// follow the sentence. tag-db does not normalise:
/// `tag` does (D51). This is the backstop the CHECK also enforces.
pub fn normalised(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b':' | b'-')
        })
}

/// Refuse the whole request when any name is not already normalised, naming
/// each one (`INVALID_ARGUMENT`, ADR-1621).
pub fn check_names<'a>(names: impl IntoIterator<Item = &'a String>) -> Result<(), Status> {
    let bad: Vec<&String> = names.into_iter().filter(|n| !normalised(n)).collect();
    if bad.is_empty() {
        return Ok(());
    }
    let listed: Vec<String> = bad.iter().take(NAMED).map(|n| format!("{n:?}")).collect();
    Err(Status::invalid_argument(format!(
        "{} tag name(s) not normalised ([a-z0-9.:-], 1-64 characters; tag normalises, \
         tag-db does not): {}",
        bad.len(),
        listed.join(", ")
    )))
}

/// The distinct names of a request, in first-occurrence order.
pub fn distinct(names: &[String]) -> Vec<&str> {
    let mut seen = std::collections::HashSet::new();
    names
        .iter()
        .map(String::as_str)
        .filter(|n| seen.insert(*n))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_charset_is_lowercase_digits_dot_colon_and_hyphen() {
        for ok in ["decision", "ledger-698", "a.b:c-9", &"a".repeat(64)] {
            assert!(normalised(ok), "{ok:?}");
        }
        for bad in [
            "",
            "Foo",
            "_x",
            "a_b",
            " x",
            "a b",
            "decision\n",
            "ü",
            &"a".repeat(65),
        ] {
            assert!(!normalised(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_refusal_names_each_bad_name() {
        let names = vec!["ok".to_string(), "Foo".into(), "_x".into()];
        let err = check_names(&names).expect_err("two bad names");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("\"Foo\""), "{}", err.message());
        assert!(err.message().contains("\"_x\""), "{}", err.message());
        assert!(!err.message().contains("\"ok\""), "{}", err.message());
    }

    #[test]
    fn distinct_keeps_first_occurrence_order() {
        let names: Vec<String> = ["b", "a", "b", "c", "a"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(distinct(&names), ["b", "a", "c"]);
    }

    /// A database error with a chosen SQLSTATE, for the classifier. MariaDB
    /// reports 1213 with SQLSTATE 40001.
    #[derive(Debug)]
    struct Engine(&'static str);
    impl std::fmt::Display for Engine {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for Engine {}
    impl sqlx::error::DatabaseError for Engine {
        fn message(&self) -> &str {
            self.0
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(self.0.into())
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    #[test]
    fn a_deadlock_is_retryable_and_answers_aborted_when_mapped() {
        let e = sqlx::Error::Database(Box::new(Engine("40001")));
        assert!(deadlocked(&e));
        assert_eq!(internal(e).code(), tonic::Code::Aborted);
    }

    #[test]
    fn another_sqlstate_is_no_deadlock() {
        assert!(!deadlocked(&sqlx::Error::Database(Box::new(Engine(
            "23000"
        )))));
    }

    #[test]
    fn a_pool_timeout_is_unavailable() {
        assert_eq!(
            internal(sqlx::Error::PoolTimedOut).code(),
            tonic::Code::Unavailable
        );
    }

    #[test]
    fn any_other_error_is_an_opaque_internal_and_no_deadlock() {
        let e = sqlx::Error::RowNotFound;
        assert!(!deadlocked(&e));
        let status = internal(e);
        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(status.message(), "storage error");
    }
}
