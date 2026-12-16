use quip_types::ErrorCode;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{kind} {id} was not found")]
    NotFound { kind: &'static str, id: String },
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("the goal is on hold. Send your message again to start an ordinary chat turn")]
    GoalOnHold {
        status: quip_types::GoalStatusKind,
        target: quip_types::GoalTarget,
        context_revision: quip_types::Revision,
        stopped_goal: Option<quip_types::RunLease>,
    },
    #[error("invalid operation: {0}")]
    Invalid(String),
    #[error("busy: {0}")]
    Busy(String),
    #[error("the database does not belong to Quip")]
    ForeignDatabase,
    #[error("database schema {found} is unsupported; this build supports {supported}")]
    UnsupportedSchema { found: u32, supported: u32 },
    #[error("corrupt journal: {0}")]
    Corrupt(String),
    #[error("database error: {0}")]
    Database(#[source] rusqlite::Error),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<rusqlite::Error> for StoreError {
    /// A trigger of the shipped import schema refuses with the message its
    /// journal stores; the error carries Quip's wording instead.
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(crate::legacy_import::trigger_message(error))
    }
}

impl StoreError {
    /// SQLite's full database or the filesystem's capacity/quota limit.
    pub fn is_storage_full(&self) -> bool {
        match self {
            Self::Database(error) => {
                error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull)
            }
            Self::Io(error) => matches!(
                error.kind(),
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
            ),
            _ => false,
        }
    }

    pub fn code(&self) -> ErrorCode {
        match self {
            Self::NotFound { .. } => ErrorCode::NotFound,
            Self::Conflict(_) | Self::GoalOnHold { .. } => ErrorCode::Conflict,
            Self::Invalid(_) | Self::ForeignDatabase => ErrorCode::InvalidRequest,
            Self::Busy(_) => ErrorCode::Busy,
            Self::UnsupportedSchema { .. } => ErrorCode::VersionMismatch,
            Self::Database(rusqlite::Error::SqliteFailure(error, _))
                if matches!(
                    error.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                ErrorCode::Busy
            }
            _ => ErrorCode::Internal,
        }
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;
