use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    UnsupportedPlatform,
    AccessDenied,
    ProcessUnavailable,
    UnsupportedBuild { module: String },
    UnsupportedMode,
    InvalidData(&'static str),
    MemoryRead { os_code: u32 },
    NotInDuel { client_step: Option<i32> },
    UnstableSnapshot,
    Io(String),
    Json(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => write!(f, "live reading requires 64-bit Windows"),
            Self::AccessDenied => write!(
                f,
                "read access denied; run the caller at the game's privilege level"
            ),
            Self::ProcessUnavailable => write!(f, "the target Master Duel process is unavailable"),
            Self::UnsupportedBuild { module } => {
                write!(f, "unsupported or changed game build: {module}")
            }
            Self::UnsupportedMode => {
                write!(f, "this setup is not a verified standard two-player duel")
            }
            Self::InvalidData(reason) => write!(f, "invalid or unavailable game state: {reason}"),
            Self::MemoryRead { os_code } => {
                write!(f, "process read failed (Windows error {os_code})")
            }
            Self::NotInDuel { client_step } => write!(
                f,
                "no initialized duel is available (client step {client_step:?})"
            ),
            Self::UnstableSnapshot => write!(
                f,
                "game state changed during reading; no partial snapshot returned"
            ),
            Self::Io(message) => write!(f, "I/O error: {message}"),
            Self::Json(message) => write!(f, "JSON error: {message}"),
        }
    }
}

impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}
impl From<serde_json::Error> for Error {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value.to_string())
    }
}
