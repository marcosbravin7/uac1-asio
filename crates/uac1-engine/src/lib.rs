//! Core low-latency audio engine for `uac1-asio`.
//!
//! Provides WASAPI endpoint discovery, configuration persistence, lock-free
//! telemetry, the hardware-agnostic [`backend::AudioBackend`] trait, and the
//! full-duplex WASAPI Exclusive engine.

pub mod backend;
pub mod config;
pub mod devices;
pub mod dsp;
pub mod error;
pub mod ipc;
pub mod loopback;
pub mod telemetry;
pub mod wasapi_exclusive;
pub mod wasapi_shared;

pub use backend::{
    AudioBackend, AudioCallback, MixInStreamConfig, NoopStreamEvents, StreamConfig, StreamEvents,
    StreamInfo,
};
pub use config::{DriverConfig, EngineMode, MixInConfig};
pub use devices::{
    AudioEndpointInfo, EndpointFlow, OwnedHandle, build_pcm16_stereo_format, enumerate_endpoints,
    resolve_endpoint,
};
pub use dsp::{
    CubicStereoResampler, DriftController, LoopbackEncoding, LoopbackFormat, SOFT_CLIP_THRESHOLD,
    apply_stereo_ramp, decode_interleaved_to_stereo_f32, mix_loopback_into_i16, soft_clip,
};
pub use error::{EngineError, Result};
pub use ipc::{
    CONFIG_CHANGED_EVENT_NAME, PANEL_MUTEX_NAME, PanelInstanceGuard, SharedTelemetry,
    SharedTelemetryRegion, TELEMETRY_SHM_NAME, TelemetrySink, create_config_changed_event,
    signal_config_changed,
};
pub use telemetry::{DriverState, TelemetryBlock, TelemetrySnapshot};
pub use wasapi_exclusive::{
    WasapiExclusiveBackend, probe_exclusive_period_frames, target_exclusive_period_hns,
};
pub use wasapi_shared::{SharedDeviceProbe, WasapiSharedBackend, probe_shared_device};
