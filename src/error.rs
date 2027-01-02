//! Machine-readable operation failures, independent of diagnostic text.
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
pub(crate) struct Failure {
    pub(crate) code: ErrorCode,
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
