//! Core low-latency audio engine for `uac1-asio`.
//!
//! Provides WASAPI endpoint discovery, configuration persistence, lock-free
//! telemetry, the hardware-agnostic [`backend::AudioBackend`] trait, and the
//! full-duplex WASAPI Exclusive engine.

pub mod backend;
pub mod config;
pub mod devices;
pub mod error;
pub mod telemetry;
pub mod wasapi_exclusive;

pub use backend::{
    AudioBackend, AudioCallback, NoopStreamEvents, StreamConfig, StreamEvents, StreamInfo,
};
pub use config::{DriverConfig, EngineMode, MixInConfig};
pub use devices::{
    AudioEndpointInfo, EndpointFlow, build_pcm16_stereo_format, enumerate_endpoints,
    resolve_endpoint,
};
pub use error::{EngineError, Result};
pub use telemetry::{DriverState, TelemetryBlock, TelemetrySnapshot};
pub use wasapi_exclusive::{
    WasapiExclusiveBackend, probe_exclusive_period_frames, target_exclusive_period_hns,
};
