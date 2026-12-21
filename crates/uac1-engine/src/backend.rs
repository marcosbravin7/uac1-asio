//! Hardware-agnostic audio backend abstraction for `uac1-engine`.
//!
//! Keeping hardware I/O behind [`AudioBackend`] allows adding a future direct
//! WinUSB isochronous backend without rewriting the ASIO COM layer or UI.

use std::sync::Arc;

use crate::error::Result;
use crate::telemetry::TelemetryBlock;

/// Optional desktop loopback mix-in configuration for a stream.
#[derive(Debug, Clone)]
pub struct MixInStreamConfig {
    /// WASAPI endpoint ID of the secondary/virtual playback device to capture via Loopback.
    pub loopback_device_id: String,
    /// Initial linear mix-in gain (`0.0..=2.0`).
    pub initial_gain: f32,
}

/// Parameters used to start a full-duplex audio stream.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    /// WASAPI endpoint ID for the capture (input) device.
    pub capture_device_id: String,
    /// WASAPI endpoint ID for the render (output) device.
    pub render_device_id: String,
    /// Sample rate in Hz (`48000` or `44100`).
    pub sample_rate: u32,
    /// Integer multiplier over the hardware Exclusive period (`1..=4`).
    pub buffer_multiplier: u32,
    /// Optional Practice Mode loopback mix-in source.
    pub mix_in: Option<MixInStreamConfig>,
}

/// Achieved runtime parameters returned after starting a backend.
#[derive(Debug, Clone)]
pub struct StreamInfo {
    /// Active sample rate in Hz.
    pub sample_rate: u32,
    /// Aligned hardware render period in frames (e.g. `144` frames = 3.00 ms @ 48 kHz).
    pub hw_period_frames: u32,
    /// Callback block size presented to [`AudioCallback::process`] in frames.
    pub callback_frames: u32,
    /// Achieved hardware capture buffer size in frames.
    pub capture_buffer_frames: u32,
    /// Achieved hardware render buffer size in frames.
    pub render_buffer_frames: u32,
    /// Estimated capture latency in frames (capture buffer + anti-phase priming margin).
    pub input_latency_frames: u32,
    /// Estimated output latency in frames.
    pub output_latency_frames: u32,
    /// Estimated round-trip latency in milliseconds (excluding ~1 ms USB 1.1 framing).
    pub estimated_roundtrip_ms: f64,
}

/// Real-time audio processing callback invoked on the engine's `Pro Audio` thread.
///
/// Implementations **must not** allocate, lock mutexes, perform I/O, or block.
pub trait AudioCallback: Send + 'static {
    /// Processes `frames` interleaved stereo 16-bit PCM frames (`len == frames * 2`).
    fn process(&mut self, input_i16: &[i16], output_i16: &mut [i16], frames: usize);
}

/// Out-of-band stream lifecycle notifications delivered off the hot audio path.
pub trait StreamEvents: Send + Sync + 'static {
    /// Called when an active audio endpoint is invalidated (unplugged or reset).
    fn on_device_invalidated(&self) {}

    /// Called when a fatal non-invalidation error stops the audio thread.
    fn on_error(&self, _message: &str) {}
}

/// Default no-op implementation of [`StreamEvents`].
pub struct NoopStreamEvents;

impl StreamEvents for NoopStreamEvents {}

/// Trait implemented by audio I/O backends (WASAPI Exclusive, future Shared / WinUSB).
pub trait AudioBackend {
    /// Opens devices, primes the pipeline, and begins real-time streaming.
    fn start<C: AudioCallback>(
        &mut self,
        config: StreamConfig,
        callback: C,
        telemetry: Arc<TelemetryBlock>,
        events: Arc<dyn StreamEvents>,
    ) -> Result<StreamInfo>;

    /// Stops streaming and releases all audio threads and device handles.
    fn stop(&mut self) -> Result<()>;

    /// Returns `true` if the backend currently has active worker threads.
    fn is_running(&self) -> bool;
}
