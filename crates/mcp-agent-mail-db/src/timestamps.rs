//! Mailbox wall time and shared timestamp conversions.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use crate::{DbError, DbResult};

pub use mcp_agent_mail_core::timestamps::{
    ClockSkewMetrics, clock_skew_metrics, clock_skew_reset, iso_to_micros, micros_to_iso,
    micros_to_naive, naive_to_micros, now_micros, now_micros_raw,
};

/// Host authority for an embedded store. Clones share a high-water mark.
/// Supply the same nondecreasing UTC timeline across all writers and restarts.
/// This never drives scheduler deadlines or backoff.
#[derive(Clone)]
pub struct MailboxClock(Arc<dyn Fn() -> DbResult<i64> + Send + Sync>);

impl MailboxClock {
    /// The callback must be fast, nonblocking and safe inside a transaction or
    /// archive lock. Return `None` when the host cannot establish current time.
    #[must_use]
    pub fn new(sample: impl Fn() -> Option<i64> + Send + Sync + 'static) -> Self {
        let latest = AtomicI64::new(0);
        Self(Arc::new(move || {
            let now = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&sample))
                .ok()
                .flatten()
                .ok_or_else(|| DbError::invalid("mailbox_clock", "host time unavailable"))?;
            Self::validate(now)?;
            if latest.fetch_max(now, Ordering::AcqRel) > now {
                return Err(DbError::invalid("mailbox_clock", "host time regressed"));
            }
            Ok(now)
        }))
    }

    /// Sample positive Unix microseconds. Equal instants are legal.
    ///
    /// # Errors
    /// Rejects unavailable, regressing or unrepresentable host timestamps.
    pub fn now_micros(&self) -> DbResult<i64> {
        (self.0)()
    }

    pub(crate) fn validate(micros: i64) -> DbResult<()> {
        // Zero denotes absent state in recovery. Four-digit years round-trip
        // through the canonical archive filenames and RFC 3339 timestamps.
        if !(1..=253_402_300_799_999_999).contains(&micros) {
            return Err(DbError::invalid(
                "mailbox_clock",
                "time outside archive range",
            ));
        }
        Ok(())
    }
}
