//! Translate operation-specific evidence to the public error vocabulary.
use crate::{
    ErrorCode,
    error::Failure,
    gap::{Missing, Need},
};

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
