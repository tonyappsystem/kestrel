use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirebirdErrorKind {
    Auth,
    Connection,
    Sql,
    NotFound,
    LockConflict,
    Transaction,
    ClientLoad,
    Unsupported,
    Internal,
}

#[derive(Debug, Clone)]
pub struct FirebirdError {
    pub kind: FirebirdErrorKind,
    pub isc_code: Option<i64>,
    pub sqlcode: Option<i32>,
    pub message: String,
}

impl FirebirdError {
    pub fn new(kind: FirebirdErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            isc_code: None,
            sqlcode: None,
            message: message.into(),
        }
    }

    pub fn with_codes(mut self, isc_code: Option<i64>, sqlcode: Option<i32>) -> Self {
        self.isc_code = isc_code;
        self.sqlcode = sqlcode;
        self
    }

    pub fn client_load(message: impl Into<String>) -> Self {
        Self::new(FirebirdErrorKind::ClientLoad, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(FirebirdErrorKind::Unsupported, message)
    }

    /// Map common ISC codes. Prefer ISC code over SQLCODE.
    pub fn from_isc(isc_code: i64, sqlcode: i32, message: impl Into<String>) -> Self {
        let kind = match isc_code {
            // object not found / relation/procedure/field unknown (common codes)
            335544569 | 335544580 | 335544581 | 335544396 => FirebirdErrorKind::NotFound,
            // deadlock / update conflict / lock timeout
            335544336 | 335544345 | 335544451 | 335544510 => FirebirdErrorKind::LockConflict,
            // auth / login
            335544472 | 335545106 | 335545110 => FirebirdErrorKind::Auth,
            // connection/network
            335544721 | 335544722 | 335544723 | 335544421 => FirebirdErrorKind::Connection,
            _ => FirebirdErrorKind::Sql,
        };
        Self {
            kind,
            isc_code: Some(isc_code),
            sqlcode: Some(sqlcode),
            message: message.into(),
        }
    }
}

impl fmt::Display for FirebirdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.isc_code, self.sqlcode) {
            (Some(isc), Some(sql)) => write!(
                f,
                "[{:?} isc={} sql={}] {}",
                self.kind, isc, sql, self.message
            ),
            _ => write!(f, "[{:?}] {}", self.kind, self.message),
        }
    }
}

impl std::error::Error for FirebirdError {}

pub type FbResult<T> = Result<T, FirebirdError>;
