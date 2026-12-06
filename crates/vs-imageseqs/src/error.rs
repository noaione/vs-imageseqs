use std::ffi::{CStr, CString};

use thiserror::Error;

pub use imageseqs_core::error::{ImgSeqError, Result};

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
