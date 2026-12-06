use std::{
    ffi::{CStr, CString},
    fmt::Display,
    io,
    path::{Path, PathBuf},
};

use thiserror::Error;

/// Error returned by image sequence probing, decoding, and pixel operations.
#[derive(Debug, Error)]
pub enum ImgSeqError {
    /// An error while reading, probing, or decoding a specific image path.
    #[error("failed to {action} image '{}': {message}", path.display())]
    Image {
        action: String,
        path: PathBuf,
        message: String,
    },
    /// An I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// A descriptive error message.
    #[error("{0}")]
    Message(String),
}

impl ImgSeqError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    #[must_use]
    pub fn from_display(error: impl Display) -> Self {
        Self::Message(error.to_string())
    }

    #[must_use]
    pub fn image(action: &str, path: &Path, error: impl Display) -> Self {
        Self::Image {
            action: action.to_owned(),
            path: path.to_path_buf(),
            message: error.to_string(),
        }
    }
}

pub type Result<T> = std::result::Result<T, ImgSeqError>;

/// Error type passed back to VapourSynth.
#[derive(Debug, Error)]
#[error("{}", .0.to_string_lossy())]
pub struct VsError(CString);

impl VsError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        let message = CString::new(message.into())
            .unwrap_or_else(|_| CString::new("image sequence error contained a NUL byte").unwrap());
        Self(message)
    }
}

impl From<ImgSeqError> for VsError {
    fn from(error: ImgSeqError) -> Self {
        Self::new(error.to_string())
    }
}

impl AsRef<CStr> for VsError {
    fn as_ref(&self) -> &CStr {
        &self.0
    }
}

pub type VsResult<T> = std::result::Result<T, VsError>;
