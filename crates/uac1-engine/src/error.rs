//! Error types for the `uac1-engine` audio engine.

use thiserror::Error;

/// Unified error type returned by `uac1-engine` operations.
#[derive(Debug, Error)]
pub enum EngineError {
    /// No matching audio endpoint could be located.
    #[error("audio device not found: {0}")]
    DeviceNotFound(String),

    /// The requested sample format is not supported by the target device.
    #[error("unsupported format on '{device}' ({sample_rate} Hz): {detail}")]
    UnsupportedFormat {
        device: String,
        sample_rate: u32,
        detail: String,
    },

    /// The active WASAPI endpoint was invalidated (unplugged, disabled, or reset).
    #[error("audio device invalidated")]
    DeviceInvalidated,

    /// Invalid configuration or stream parameter.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    /// Attempted to start a backend that is already streaming.
    #[error("audio backend is already running")]
    AlreadyRunning,

    /// Filesystem or I/O error (e.g. config persistence).
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Underlying Windows / COM / WASAPI error.
    #[error("Windows API error: {0}")]
    Windows(#[from] windows::core::Error),
}

/// Convenience result alias for `uac1-engine`.
pub type Result<T> = std::result::Result<T, EngineError>;
