//! Fetch-layer error type for the engines crate.
//!
//! Encapsulates all failures that can occur during data fetching
//! *before* reaching the intent layer.  Handlers map these into
//! [`IntentError`](crate::intents::IntentError) at the call site.

use std::fmt;

/// Errors originating in the fetch / analysis-fetch layer.
///
/// This type keeps the engines layer free of dependencies on the
/// intents layer, satisfying the DDD rule that inner layers must
/// not reference outer layers.
#[derive(Debug)]
pub enum FetchError {
    /// The requested date range is invalid.
    InvalidDateRange(String),
    /// Upstream returned HTTP 429 rate limiting.
    RateLimited(String),
    /// An upstream API or I/O error occurred.
    ClientError(String),
    /// Cooperative cancellation was triggered before completion.
    Cancelled(String),
}

impl FetchError {
    /// Convert an [`intervals_icu_client::IntervalsError`] into a fetch-layer error,
    /// preserving `429` rate-limit classification separately from generic errors.
    #[must_use]
    pub fn from_intervals(context: &str, err: &intervals_icu_client::IntervalsError) -> Self {
        let message = format!("{context}: {err}");
        if err.is_rate_limited() {
            Self::RateLimited(message)
        } else {
            Self::ClientError(message)
        }
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDateRange(msg) => {
                write!(f, "invalid date range: {msg}")
            }
            Self::RateLimited(msg) => {
                write!(f, "rate limited: {msg}")
            }
            Self::ClientError(msg) => {
                write!(f, "client error: {msg}")
            }
            Self::Cancelled(msg) => {
                write!(f, "cancelled: {msg}")
            }
        }
    }
}

impl std::error::Error for FetchError {}
