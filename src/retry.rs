//! When a deadlocked `ResolveTags` transaction runs again, and when it gives
//! up (the plan's "Lock order"; #776).
//!
//! The engine broke the deadlock by rolling this transaction back, so the
//! whole transaction, claim included, may run again. It does so at most
//! [`DEADLOCK_RETRIES`] times, and never once the caller's remaining time is
//! at or below [`DEADLINE_MARGIN`]: a retry that cannot finish before the
//! caller gives up only holds row locks another caller is waiting for
//! (ADR-1019). Either way the answer is `UNAVAILABLE`, which a tagging module
//! passes on and an agent retries (ADR-1644).

use tonic::Status;
use yadgar_dial::{Deadline, DEADLINE_MARGIN};

/// How many times a deadlocked transaction runs again before the call answers
/// `UNAVAILABLE`.
pub const DEADLOCK_RETRIES: u32 = 3; // ADR-0569-EXCEPTION(CB): a ruled contract bound, not a deployment knob.

/// The retry budget of one call.
#[derive(Debug)]
pub struct Retry {
    deadline: Deadline,
    retries: u32,
}

impl Retry {
    pub fn new(deadline: Deadline) -> Self {
        Self {
            deadline,
            retries: 0,
        }
    }

    /// The retries taken so far.
    pub fn taken(&self) -> u32 {
        self.retries
    }

    /// The attempt just failed with the deadlock `e`. `Ok` means run the
    /// transaction again; `Err` is the call's answer, `UNAVAILABLE`.
    pub fn again(&mut self, e: &sqlx::Error) -> Result<(), Status> {
        let short = self
            .deadline
            .remaining()
            .is_some_and(|left| left <= DEADLINE_MARGIN);
        if self.retries >= DEADLOCK_RETRIES || short {
            tracing::warn!(error = %e, retries = self.retries, short, "tag-db ResolveTags deadlocked; giving up");
            return Err(Status::unavailable(
                "the tags could not be resolved under contention — retry",
            ));
        }
        self.retries += 1;
        tracing::info!(
            retries = self.retries,
            "tag-db ResolveTags deadlocked; running it again"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn deadlock() -> sqlx::Error {
        sqlx::Error::Protocol("a stand-in for error 1213".into())
    }

    #[test]
    fn three_retries_then_unavailable() {
        let mut retry = Retry::new(Deadline::none());
        for n in 1..=DEADLOCK_RETRIES {
            retry.again(&deadlock()).expect("a retry is left");
            assert_eq!(retry.taken(), n);
        }
        let err = retry.again(&deadlock()).expect_err("the budget is spent");
        assert_eq!(err.code(), tonic::Code::Unavailable);
        assert_eq!(retry.taken(), DEADLOCK_RETRIES);
    }

    #[test]
    fn a_caller_with_time_to_spare_is_retried() {
        let mut retry = Retry::new(Deadline::after(Duration::from_secs(10)));
        retry.again(&deadlock()).expect("ten seconds left");
    }

    #[test]
    fn under_the_margin_it_gives_up_at_once() {
        // Inside DEADLINE_MARGIN but not zero: the old gate retried here.
        let mut retry = Retry::new(Deadline::after(DEADLINE_MARGIN / 2));
        let err = retry
            .again(&deadlock())
            .expect_err("no time for another attempt");
        assert_eq!(err.code(), tonic::Code::Unavailable);
        assert_eq!(retry.taken(), 0);
    }

    #[test]
    fn a_spent_deadline_gives_up_at_once() {
        let mut retry = Retry::new(Deadline::after(Duration::ZERO));
        assert!(retry.again(&deadlock()).is_err());
    }
}
