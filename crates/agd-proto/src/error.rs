//! Codec errors for the IPC wire protocol.

use thiserror::Error;

/// Errors produced while encoding or decoding IPC frames.
#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("IPC frame size {size} bytes exceeds maximum {max} bytes")]
    FrameTooLarge { size: usize, max: usize },
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}
