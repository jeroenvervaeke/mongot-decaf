//! Why a command fails, and how the reply says it.

use bson::{Document, doc};

use crate::bsonx::ParseError;
use crate::bulkhead::Rejection;

/// A MongoDB error code with its name, as `Errors.java` lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorCode(pub i32, pub &'static str);

pub const INDEX_NOT_FOUND: ErrorCode = ErrorCode(27, "IndexNotFound");
pub const MAX_TIME_MS_EXPIRED: ErrorCode = ErrorCode(50, "MaxTimeMSExpired");
pub const COMMAND_NOT_FOUND: ErrorCode = ErrorCode(59, "CommandNotFound");
pub const COMMAND_FAILED: ErrorCode = ErrorCode(125, "CommandFailed");

/// `{ok: 0, errmsg}`.
pub fn error_body(message: &str) -> Document {
    doc! {"ok": 0, "errmsg": message}
}

/// `{ok: 0, code, codeName, errmsg}`.
pub fn coded_error(code: ErrorCode, message: &str) -> Document {
    doc! {"ok": 0, "code": code.0, "codeName": code.1, "errmsg": message}
}

/// Why a command did not produce its reply.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    /// Answered in-band as `{ok: 0, errmsg}`.
    #[error("{0}")]
    Message(String),
    /// Answered in-band with a code.
    #[error("{1}")]
    Coded(ErrorCode, String),
    /// The definition of the index does not parse on this node; another one may have it. Answered
    /// in-band, or by ending the stream so that envoy asks another node.
    #[error("{0}")]
    Quarantined(String),
    /// The index exists but does not answer queries now. Answered in-band as `{ok: 0, errmsg}`.
    #[error("{0}")]
    Unavailable(String),
    /// The query pool is full: answered in-band with labels, or by ending the stream so that
    /// envoy retries on another node.
    #[error("{}", Rejection::AtCapacity)]
    Shed,
}

macro_rules! in_band {
    ($($error:ty),*) => {$(
        impl From<$error> for CommandError {
            fn from(error: $error) -> Self {
                Self::Message(error.to_string())
            }
        }
    )*};
}
in_band!(&str, String, ParseError, bson::error::Error);
