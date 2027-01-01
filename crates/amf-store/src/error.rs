use std::fmt;

#[derive(Debug, Clone)]
pub enum StoreError {
    Conflict(String),
    NotFound(String),
    InvalidInput(String),
    Unauthorized(String),
    Forbidden(String),
    SecretPolicy(String),
    Backend(String),
}

impl StoreError {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::Conflict(_) => 400,
            Self::NotFound(_) => 404,
            Self::InvalidInput(_) => 422,
            Self::Unauthorized(_) => 401,
            Self::Forbidden(_) => 403,
            Self::SecretPolicy(_) => 500,
            Self::Backend(_) => 500,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Conflict(m)
            | Self::NotFound(m)
            | Self::InvalidInput(m)
            | Self::Unauthorized(m)
            | Self::Forbidden(m)
            | Self::SecretPolicy(m)
            | Self::Backend(m) => m,
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message())
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        match e {
            rusqlite::Error::SqliteFailure(ref err, _)
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Self::Conflict("constraint violated".into())
            }
            other => Self::Backend(other.to_string()),
        }
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        Self::InvalidInput(e.to_string())
    }
}

impl From<redis::RedisError> for StoreError {
    fn from(e: redis::RedisError) -> Self {
        Self::Backend(format!("redis error: {e}"))
    }
}

impl From<StoreError> for amf_contract::BackendError {
    fn from(e: StoreError) -> Self {
        amf_contract::BackendError::new(e.status_code(), e.to_string())
    }
}

pub type StoreResult<T> = Result<T, StoreError>;
