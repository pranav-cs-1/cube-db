//! Error type shared across the crate.

use std::fmt::Display;

/// All errors produced by cube-db.
///
/// `Query` errors are the caller's fault (bad member name, bad filter value, ...) and are
/// reported as HTTP 400. `Model` and `Data` errors surface while loading the data model.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Query(String),
    #[error("model error: {0}")]
    Model(String),
    #[error("data error: {0}")]
    Data(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl Error {
    pub fn query(msg: impl Display) -> Self {
        Error::Query(msg.to_string())
    }
    pub fn model(msg: impl Display) -> Self {
        Error::Model(msg.to_string())
    }
    pub fn data(msg: impl Display) -> Self {
        Error::Data(msg.to_string())
    }

    /// True if the error was caused by the request rather than the server.
    pub fn is_user_error(&self) -> bool {
        matches!(self, Error::Query(_))
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Return early with a [`Error::Query`] built from a format string.
#[macro_export]
macro_rules! bail_query {
    ($($arg:tt)*) => { return Err($crate::error::Error::Query(format!($($arg)*))) };
}

/// Return early with a [`Error::Model`] built from a format string.
#[macro_export]
macro_rules! bail_model {
    ($($arg:tt)*) => { return Err($crate::error::Error::Model(format!($($arg)*))) };
}
