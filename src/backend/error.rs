use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Backend is shutting down")]
    ShuttingDown,
    #[error("invalid_idempotency_key")]
    InvalidSendKey,
    #[error("login_challenge_superseded")]
    LoginChallengeSuperseded,
    #[error("sticker_pack_item_not_found")]
    StickerNotFound,
    #[error("Missing message media")]
    MissingMessageMedia,
    #[error("Cannot open video at {path}")]
    OpenVideo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Choose a video file")]
    NotVideoFile,
    #[error("Video exceeds 512 MiB")]
    VideoTooLarge,
    #[error("Choose a valid MP4 or MOV video")]
    InvalidVideo(#[source] anyhow::Error),
    #[error("Avatar refresh failed: {0}")]
    AvatarRefresh(serde_json::Value),
    #[error("Avatar refresh timed out")]
    AvatarTimeout,
    #[error("Invalid event cursor")]
    EventCursor(#[from] std::num::ParseIntError),
    #[error("Invalid backend response: {0}")]
    Response(#[from] serde_json::Error),
    #[error("Backend task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("Backend I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Upstream(#[from] anyhow::Error),
    #[cfg(feature = "simulator")]
    #[error("Could not read simulator token at {path}")]
    SimulatorToken {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[cfg(feature = "simulator")]
    #[error("Simulator session is missing")]
    SimulatorSession,
    #[cfg(feature = "simulator")]
    #[error("Invalid simulator response: {0}")]
    SimulatorResponse(&'static str),
    #[cfg(feature = "simulator")]
    #[error("Simulator login timed out")]
    SimulatorLoginTimeout,
    #[cfg(feature = "simulator")]
    #[error("Simulator initial sync timed out")]
    SimulatorSyncTimeout,
    #[cfg(feature = "simulator")]
    #[error("Simulator login failed: {0}")]
    SimulatorLogin(serde_json::Value),
}
