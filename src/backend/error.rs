pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Messages cannot exceed 65,536 UTF-8 bytes")]
    MessageTooLong,
    #[error("Backend is shutting down")]
    ShuttingDown,
    #[error("invalid_idempotency_key")]
    InvalidSendKey,
    #[error("Backend must listen on loopback")]
    NonLoopback,
    #[error("Invalid catalog request")]
    InvalidCatalog,
    #[error("Backend HTTP {status} returned an invalid error response")]
    InvalidErrorResponse { status: u16 },
    #[error("Backend returned no operation ID")]
    MissingOperationId,
    #[error("Backend HTTP {status}: {code}")]
    Api { status: u16, code: String },
    #[error("Choose a valid MP4 or MOV video: {0}")]
    InvalidVideo(#[source] anyhow::Error),
    #[error("Avatar refresh failed: {0}")]
    AvatarRefresh(serde_json::Value),
    #[error("Avatar refresh timed out")]
    AvatarTimeout,
    #[error("Invalid backend response: {0}")]
    Response(#[from] serde_json::Error),
    #[error("Backend HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Backend I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Upstream(#[from] anyhow::Error),
}

impl Error {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::MessageTooLong => "MessageTooLong",
            Self::ShuttingDown => "ShuttingDown",
            Self::InvalidSendKey => "InvalidSendKey",
            Self::NonLoopback => "NonLoopback",
            Self::InvalidCatalog => "InvalidCatalog",
            Self::InvalidErrorResponse { .. } => "InvalidErrorResponse",
            Self::MissingOperationId => "MissingOperationId",
            Self::Api { .. } => "Api",
            Self::InvalidVideo(..) => "InvalidVideo",
            Self::AvatarRefresh(..) => "AvatarRefresh",
            Self::AvatarTimeout => "AvatarTimeout",
            Self::Response(..) => "Response",
            Self::Http(..) => "Http",
            Self::Io(..) => "Io",
            Self::Upstream(..) => "Upstream",
        }
    }
}
