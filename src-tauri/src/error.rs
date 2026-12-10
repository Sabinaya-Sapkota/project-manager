//! Typed application error.
//!
//! Tauri sends command errors to the UI as a serialized value. `AppError`
//! serializes to its display string, so the front end keeps receiving plain
//! text messages exactly as before.

use serde::{Serialize, Serializer};

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("{0}")]
    Db(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Base64(#[from] base64::DecodeError),
    #[error("{0}")]
    Notification(#[from] tauri_plugin_notification::Error),
    /// A problem with user input or app state that the user can act on.
    #[error("{0}")]
    Invalid(String),
}

impl From<&str> for AppError {
    fn from(msg: &str) -> Self {
        Self::Invalid(msg.to_owned())
    }
}

impl From<String> for AppError {
    fn from(msg: String) -> Self {
        Self::Invalid(msg)
    }
}

impl Serialize for AppError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

pub type R<T> = Result<T, AppError>;
