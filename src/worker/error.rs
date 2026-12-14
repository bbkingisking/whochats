pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Backend unavailable")]
    BackendUnavailable,
    #[error("No account selected")]
    NoAccount,
    #[error("Select a chat")]
    NoChat,
    #[error("Unknown send key")]
    UnknownSendKey,
    #[error("No sign-in in progress")]
    NoLogin,
    #[error("Resume the sign-in request before cancelling")]
    LoginNotAdmitted,
    #[error("A profile is already configured")]
    ProfileExists,
    #[error("Login belongs to a different account")]
    LoginAccountMismatch,
    #[error("Invalid login operation identity")]
    LoginIdentity,
    #[error("Whochats supports only one account; the store contains multiple accounts")]
    MultipleAccounts,
    #[error("The saved journal belongs to a different account")]
    JournalAccountMismatch,
    #[error("Too many chats to load in one refresh")]
    TooManyChats,
    #[error("Could not verify the loaded history range. Please retry.")]
    HistoryBoundary,
    #[error("The backend did not return a usable event cursor")]
    EventBoundary,
    #[error("Only failed sends can be retried")]
    SendNotRetryable,
    #[error("WeChat is disconnected; retry when connected")]
    RetryDisconnected,
    #[error("Retry needs a new send key")]
    RetryKeyReused,
    #[error("Choose the attachment again; the original upload did not finish")]
    AttachmentUnavailable,
    #[error("Sticker collection is no longer available")]
    CollectionUnavailable,
    #[error("Not a video message")]
    NotVideo,
    #[error("Media worker unavailable")]
    MediaUnavailable,
    #[error("WeChat is disconnected; video was not sent")]
    VideoDisconnected,
    #[error("WeChat is disconnected; photo was not sent")]
    PhotoDisconnected,
    #[error("Send key already exists")]
    SendKeyExists,
    #[error("Upload returned no source ID")]
    MissingUploadId,
    #[error("Choose an image file")]
    NotImageFile,
    #[error("Photo exceeds 8 MiB")]
    PhotoTooLarge,
    #[error("Choose a PNG, JPEG, or WebP photo")]
    UnsupportedImage,
    #[error("{0}")]
    Backend(#[from] crate::backend::Error),
    #[error("Client state failed: {0}")]
    State(#[from] anyhow::Error),
    #[error("Media operation failed: {0}")]
    Media(#[source] anyhow::Error),
    #[error("Cannot open photo")]
    OpenPhoto(#[source] std::io::Error),
    #[error("Worker I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("Cannot decode photo: {0}")]
    Image(#[from] image::ImageError),
    #[error("Could not decode response: {0}")]
    Response(#[from] serde_json::Error),
    #[error("Could not open video: {0}")]
    OpenVideo(String),
}

impl Error {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::BackendUnavailable => "BackendUnavailable",
            Self::NoAccount => "NoAccount",
            Self::NoChat => "NoChat",
            Self::UnknownSendKey => "UnknownSendKey",
            Self::NoLogin => "NoLogin",
            Self::LoginNotAdmitted => "LoginNotAdmitted",
            Self::ProfileExists => "ProfileExists",
            Self::LoginAccountMismatch => "LoginAccountMismatch",
            Self::LoginIdentity => "LoginIdentity",
            Self::MultipleAccounts => "MultipleAccounts",
            Self::JournalAccountMismatch => "JournalAccountMismatch",
            Self::EventBoundary => "EventBoundary",
            Self::HistoryBoundary => "HistoryBoundary",
            Self::TooManyChats => "TooManyChats",
            Self::SendNotRetryable => "SendNotRetryable",
            Self::RetryDisconnected => "RetryDisconnected",
            Self::RetryKeyReused => "RetryKeyReused",
            Self::AttachmentUnavailable => "AttachmentUnavailable",
            Self::CollectionUnavailable => "CollectionUnavailable",
            Self::NotVideo => "NotVideo",
            Self::MediaUnavailable => "MediaUnavailable",
            Self::VideoDisconnected => "VideoDisconnected",
            Self::PhotoDisconnected => "PhotoDisconnected",
            Self::SendKeyExists => "SendKeyExists",
            Self::MissingUploadId => "MissingUploadId",
            Self::NotImageFile => "NotImageFile",
            Self::PhotoTooLarge => "PhotoTooLarge",
            Self::UnsupportedImage => "UnsupportedImage",
            Self::Backend(error) => error.kind(),
            Self::State(..) => "State",
            Self::Media(..) => "Media",
            Self::OpenPhoto(..) => "OpenPhoto",
            Self::Io(..) => "Io",
            Self::Image(..) => "Image",
            Self::Response(..) => "Response",
            Self::OpenVideo(..) => "OpenVideo",
        }
    }
}
