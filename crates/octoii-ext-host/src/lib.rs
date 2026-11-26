//! Optional capabilities supplied by desktop and daemon hosts.
pub mod browser;
pub mod claude_code;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Error(String);
impl Error {
    fn invalid(message: impl Into<String>) -> Self {
        Self(message.into())
    }
    fn external(error: impl std::fmt::Display) -> Self {
        Self(error.to_string())
    }
}
impl From<serde_json::Error> for Error {
    fn from(value: serde_json::Error) -> Self {
        Self::external(value)
    }
}
pub type Result<T> = std::result::Result<T, Error>;
