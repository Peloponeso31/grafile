//! Bounded waiting for locks held by other connections.
//!
//! Lock requests never block. A request that finds the lock taken fails with
//! `Busy`, and [`retry_busy`] repeats it with backoff until a deadline, the
//! way SQLite's busy timeout handler does.

use std::thread;
use std::time::{Duration, Instant};

use crate::error::{ErrorCode, Result};

/// Sleeps between attempts, in milliseconds; the last one repeats.
const BACKOFF_MS: [u64; 7] = [1, 2, 5, 10, 25, 50, 100];

/// Run `attempt` until it succeeds, fails with an error other than `Busy`, or
/// `timeout` elapses.
///
/// # Arguments
///
/// * `timeout` - Longest total wait; `Duration::ZERO` makes a single attempt
/// * `attempt` - The lock request to repeat
///
/// # Returns
///
/// The first non-`Busy` outcome of `attempt`.
///
/// # Errors
///
/// Returns the last `Busy` error once the timeout has elapsed.
pub(crate) fn retry_busy<T>(
    timeout: Duration,
    mut attempt: impl FnMut() -> Result<T>,
) -> Result<T> {
    // `None` means the deadline is beyond what `Instant` can represent, so
    // the wait is effectively unbounded.
    let deadline = Instant::now().checked_add(timeout);
    let last = BACKOFF_MS[BACKOFF_MS.len() - 1];
    let mut delays = BACKOFF_MS
        .into_iter()
        .chain(std::iter::repeat(last))
        .map(Duration::from_millis);
    loop {
        match attempt() {
            Err(err) if err.code() == ErrorCode::Busy => {
                let remaining = deadline.map_or(Duration::MAX, |at| {
                    at.saturating_duration_since(Instant::now())
                });
                if remaining.is_zero() {
                    return Err(err);
                }
                // `repeat` makes the iterator endless, so `next` always yields.
                let delay = delays.next().expect("backoff schedule is endless");
                thread::sleep(delay.min(remaining));
            }
            outcome => return outcome,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    fn busy() -> Error {
        Error::new(ErrorCode::Busy, "held")
    }

    #[test]
    fn zero_timeout_makes_one_attempt() {
        let mut attempts = 0;
        let err = retry_busy(Duration::ZERO, || -> Result<()> {
            attempts += 1;
            Err(busy())
        })
        .expect_err("busy");
        assert_eq!(err.code(), ErrorCode::Busy);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn succeeds_once_the_lock_frees_up() {
        let mut attempts = 0;
        let value = retry_busy(Duration::from_secs(5), || {
            attempts += 1;
            if attempts < 4 {
                Err(busy())
            } else {
                Ok(attempts)
            }
        })
        .expect("acquired");
        assert_eq!(value, 4);
    }

    #[test]
    fn other_errors_are_not_retried() {
        let mut attempts = 0;
        let err = retry_busy(Duration::from_secs(5), || -> Result<()> {
            attempts += 1;
            Err(Error::new(ErrorCode::Io, "disk"))
        })
        .expect_err("io");
        assert_eq!(err.code(), ErrorCode::Io);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn gives_up_after_the_timeout() {
        let timeout = Duration::from_millis(30);
        let start = Instant::now();
        let err = retry_busy(timeout, || -> Result<()> { Err(busy()) }).expect_err("busy");
        assert_eq!(err.code(), ErrorCode::Busy);
        assert!(start.elapsed() >= timeout);
    }
}
