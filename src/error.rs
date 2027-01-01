//! Machine-readable operation failures, independent of diagnostic text.
use crate::gap::{Missing, Need};
use serde::Serialize;
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotFound,
    Conflict,
    UnsupportedFormat,
    InvalidData,
    Refused,
    Busy,
    /// An object is absent locally.
    Missing,
    /// A scoped request for input from an authorized operation.
    Need,
    Unknown,
}

/// Guidance for automatically retrying the same operation unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum RetryPolicy {
    Backoff,
    Never,
}

impl ErrorCode {
    pub fn retry(self) -> RetryPolicy {
        match self {
            Self::Busy => RetryPolicy::Backoff,
            _ => RetryPolicy::Never,
        }
    }
}

#[derive(Debug)]
struct Failure {
    code: ErrorCode,
    message: String,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Failure {}

pub(crate) fn failure(code: ErrorCode, message: impl Into<String>) -> anyhow::Error {
    Failure {
        code,
        message: message.into(),
    }
    .into()
}

/// Recognize typed failures through `anyhow` context, never by message text.
pub fn classify_error(error: &anyhow::Error) -> ErrorCode {
    if let Some(failure) = error.downcast_ref::<Failure>() {
        failure.code
    } else if error.is::<crate::revert::Conflict>() {
        ErrorCode::Conflict
    } else if error.is::<Need>() {
        ErrorCode::Need
    } else if error.is::<Missing>() {
        ErrorCode::Missing
    } else if error
        .downcast_ref::<serde_json::Error>()
        .is_some_and(|e| !e.is_io())
    {
        ErrorCode::InvalidData
    } else {
        ErrorCode::Unknown
    }
}
