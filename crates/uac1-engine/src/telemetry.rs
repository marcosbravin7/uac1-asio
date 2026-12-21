//! Lock-free atomic telemetry shared between the audio thread and UI/CLI callers.
//!
//! All methods called from the real-time audio path use `Ordering::Relaxed`
//! atomic operations with zero allocations and zero locks.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Driver lifecycle state reported via [`TelemetryBlock::driver_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum DriverState {
    Stopped = 0,
    Starting = 1,
    Running = 2,
    Invalidated = 3,
}

impl DriverState {
    /// Converts a raw `u32` atomic value back into a [`DriverState`].
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Starting,
            2 => Self::Running,
            3 => Self::Invalidated,
            _ => Self::Stopped,
        }
    }
}

/// Lock-free telemetry block with fixed C-compatible layout for future
/// shared-memory mapping between `uac1_asio.dll` and `uac1-panel.exe`.
#[repr(C)]
pub struct TelemetryBlock {
    pub driver_state: AtomicU32,
    pub sample_rate: AtomicU32,
    pub hw_period_frames: AtomicU32,
    pub callback_frames: AtomicU32,
    pub input_latency_frames: AtomicU32,
    pub output_latency_frames: AtomicU32,
    pub capture_xruns: AtomicU64,
    pub capture_discontinuities: AtomicU64,
    pub capture_overruns: AtomicU64,
    pub capture_underflows: AtomicU64,
    pub capture_drift_trims: AtomicU64,
    pub capture_rb_min_frames: AtomicU32,
    pub capture_rb_max_frames: AtomicU32,
    pub render_xruns: AtomicU64,
    pub loopback_xruns: AtomicU64,
    pub total_callbacks: AtomicU64,
    pub callback_delta_min_us: AtomicU64,
    pub callback_delta_max_us: AtomicU64,
    pub callback_delta_sum_us: AtomicU64,
    pub callback_delta_count: AtomicU64,
    pub callback_exec_max_us: AtomicU64,
    pub callback_exec_sum_us: AtomicU64,
    pub peak_in_l_bits: AtomicU32,
    pub peak_in_r_bits: AtomicU32,
    pub peak_out_l_bits: AtomicU32,
    pub peak_out_r_bits: AtomicU32,
    pub live_mix_gain_bits: AtomicU32,
    pub mix_in_active: AtomicU32,
}

/// Non-atomic point-in-time snapshot of [`TelemetryBlock`].
#[derive(Debug, Clone, Copy)]
pub struct TelemetrySnapshot {
    pub state: DriverState,
    pub sample_rate: u32,
    pub hw_period_frames: u32,
    pub callback_frames: u32,
    pub input_latency_frames: u32,
    pub output_latency_frames: u32,
    pub capture_xruns: u64,
    pub capture_discontinuities: u64,
    pub capture_overruns: u64,
    pub capture_underflows: u64,
    pub capture_drift_trims: u64,
    pub capture_rb_min_frames: Option<u32>,
    pub capture_rb_max_frames: u32,
    pub render_xruns: u64,
    pub loopback_xruns: u64,
    pub total_callbacks: u64,
    pub callback_delta_min_us: Option<u64>,
    pub callback_delta_avg_us: f64,
    pub callback_delta_max_us: u64,
    pub callback_exec_avg_us: f64,
    pub callback_exec_max_us: u64,
    pub peak_in_l: f32,
    pub peak_in_r: f32,
    pub peak_out_l: f32,
    pub peak_out_r: f32,
    pub live_mix_gain: f32,
    pub mix_in_active: bool,
}

impl Default for TelemetryBlock {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryBlock {
    /// Creates a zero-initialized telemetry block (`delta_min` initialized to `u64::MAX`).
    pub fn new() -> Self {
        Self {
            driver_state: AtomicU32::new(DriverState::Stopped as u32),
            sample_rate: AtomicU32::new(0),
            hw_period_frames: AtomicU32::new(0),
            callback_frames: AtomicU32::new(0),
            input_latency_frames: AtomicU32::new(0),
            output_latency_frames: AtomicU32::new(0),
            capture_xruns: AtomicU64::new(0),
            capture_discontinuities: AtomicU64::new(0),
            capture_overruns: AtomicU64::new(0),
            capture_underflows: AtomicU64::new(0),
            capture_drift_trims: AtomicU64::new(0),
            capture_rb_min_frames: AtomicU32::new(u32::MAX),
            capture_rb_max_frames: AtomicU32::new(0),
            render_xruns: AtomicU64::new(0),
            loopback_xruns: AtomicU64::new(0),
            total_callbacks: AtomicU64::new(0),
            callback_delta_min_us: AtomicU64::new(u64::MAX),
            callback_delta_max_us: AtomicU64::new(0),
            callback_delta_sum_us: AtomicU64::new(0),
            callback_delta_count: AtomicU64::new(0),
            callback_exec_max_us: AtomicU64::new(0),
            callback_exec_sum_us: AtomicU64::new(0),
            peak_in_l_bits: AtomicU32::new(0.0_f32.to_bits()),
            peak_in_r_bits: AtomicU32::new(0.0_f32.to_bits()),
            peak_out_l_bits: AtomicU32::new(0.0_f32.to_bits()),
            peak_out_r_bits: AtomicU32::new(0.0_f32.to_bits()),
            live_mix_gain_bits: AtomicU32::new(0.75_f32.to_bits()),
            mix_in_active: AtomicU32::new(0),
        }
    }

    /// Resets per-run counters and min/max timing statistics before starting a stream.
    pub fn reset_stats(&self) {
        self.capture_xruns.store(0, Ordering::Relaxed);
        self.capture_discontinuities.store(0, Ordering::Relaxed);
        self.capture_overruns.store(0, Ordering::Relaxed);
        self.capture_underflows.store(0, Ordering::Relaxed);
        self.capture_drift_trims.store(0, Ordering::Relaxed);
        self.render_xruns.store(0, Ordering::Relaxed);
        self.loopback_xruns.store(0, Ordering::Relaxed);
        self.total_callbacks.store(0, Ordering::Relaxed);
        self.reset_min_max();
        self.callback_delta_sum_us.store(0, Ordering::Relaxed);
        self.callback_delta_count.store(0, Ordering::Relaxed);
        self.callback_exec_sum_us.store(0, Ordering::Relaxed);
        self.peak_in_l_bits
            .store(0.0_f32.to_bits(), Ordering::Relaxed);
        self.peak_in_r_bits
            .store(0.0_f32.to_bits(), Ordering::Relaxed);
        self.peak_out_l_bits
            .store(0.0_f32.to_bits(), Ordering::Relaxed);
        self.peak_out_r_bits
            .store(0.0_f32.to_bits(), Ordering::Relaxed);
        self.mix_in_active.store(0, Ordering::Relaxed);
    }

    /// Resets min/max timing and ring-buffer depth watermarks.
    pub fn reset_min_max(&self) {
        self.callback_delta_min_us
            .store(u64::MAX, Ordering::Relaxed);
        self.callback_delta_max_us.store(0, Ordering::Relaxed);
        self.callback_exec_max_us.store(0, Ordering::Relaxed);
        self.capture_rb_min_frames
            .store(u32::MAX, Ordering::Relaxed);
        self.capture_rb_max_frames.store(0, Ordering::Relaxed);
    }

    /// Sets the current driver state.
    #[inline]
    pub fn set_state(&self, state: DriverState) {
        self.driver_state.store(state as u32, Ordering::Relaxed);
    }

    /// Stores stream geometry and latency metadata.
    #[inline]
    pub fn set_stream_info(
        &self,
        sample_rate: u32,
        hw_period_frames: u32,
        callback_frames: u32,
        input_latency_frames: u32,
        output_latency_frames: u32,
    ) {
        self.sample_rate.store(sample_rate, Ordering::Relaxed);
        self.hw_period_frames
            .store(hw_period_frames, Ordering::Relaxed);
        self.callback_frames
            .store(callback_frames, Ordering::Relaxed);
        self.input_latency_frames
            .store(input_latency_frames, Ordering::Relaxed);
        self.output_latency_frames
            .store(output_latency_frames, Ordering::Relaxed);
    }

    /// Records render callback wakeup delta and execution duration in microseconds.
    ///
    /// Real-time safe: wait-free relaxed atomics only.
    #[inline]
    pub fn record_callback_timing(&self, delta_us: Option<u64>, exec_us: u64) {
        self.total_callbacks.fetch_add(1, Ordering::Relaxed);

        if let Some(delta) = delta_us {
            self.callback_delta_min_us
                .fetch_min(delta, Ordering::Relaxed);
            self.callback_delta_max_us
                .fetch_max(delta, Ordering::Relaxed);
            self.callback_delta_sum_us
                .fetch_add(delta, Ordering::Relaxed);
            self.callback_delta_count.fetch_add(1, Ordering::Relaxed);
        }

        self.callback_exec_max_us
            .fetch_max(exec_us, Ordering::Relaxed);
        self.callback_exec_sum_us
            .fetch_add(exec_us, Ordering::Relaxed);
    }

    /// Updates peak meter levels for stereo input and output (`0.0..=1.0`).
    ///
    /// Real-time safe: relaxed atomic stores only.
    #[inline]
    pub fn record_peaks(&self, in_l: f32, in_r: f32, out_l: f32, out_r: f32) {
        self.peak_in_l_bits
            .store(in_l.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        self.peak_in_r_bits
            .store(in_r.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        self.peak_out_l_bits
            .store(out_l.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        self.peak_out_r_bits
            .store(out_r.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Increments capture discontinuity counter and total capture XRuns.
    #[inline]
    pub fn inc_capture_discontinuity(&self) {
        self.capture_discontinuities.fetch_add(1, Ordering::Relaxed);
        self.capture_xruns.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments capture overrun counter and total capture XRuns.
    #[inline]
    pub fn inc_capture_overrun(&self) {
        self.capture_overruns.fetch_add(1, Ordering::Relaxed);
        self.capture_xruns.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments capture underflow counter and total capture XRuns.
    #[inline]
    pub fn inc_capture_underflow(&self) {
        self.capture_underflows.fetch_add(1, Ordering::Relaxed);
        self.capture_xruns.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments capture drift-trim counter and total capture XRuns.
    #[inline]
    pub fn inc_capture_drift_trim(&self) {
        self.capture_drift_trims.fetch_add(1, Ordering::Relaxed);
        self.capture_xruns.fetch_add(1, Ordering::Relaxed);
    }

    /// Records the capture ring-buffer fill depth (in stereo frames) before popping.
    #[inline]
    pub fn record_capture_rb_frames(&self, frames: u32) {
        self.capture_rb_min_frames
            .fetch_min(frames, Ordering::Relaxed);
        self.capture_rb_max_frames
            .fetch_max(frames, Ordering::Relaxed);
    }

    /// Increments capture XRun counter directly.
    #[inline]
    pub fn inc_capture_xrun(&self) {
        self.capture_xruns.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments render XRun counter.
    #[inline]
    pub fn inc_render_xrun(&self) {
        self.render_xruns.fetch_add(1, Ordering::Relaxed);
    }

    /// Increments loopback XRun counter.
    #[inline]
    pub fn inc_loopback_xrun(&self) {
        self.loopback_xruns.fetch_add(1, Ordering::Relaxed);
    }

    /// Updates whether the desktop loopback mix-in capture stream is active.
    #[inline]
    pub fn set_mix_in_active(&self, active: bool) {
        self.mix_in_active
            .store(u32::from(active), Ordering::Relaxed);
    }

    /// Reads the live mix-in gain atomically.
    #[inline]
    pub fn live_mix_gain(&self) -> f32 {
        f32::from_bits(self.live_mix_gain_bits.load(Ordering::Relaxed))
    }

    /// Updates the live mix-in gain atomically.
    #[inline]
    pub fn set_live_mix_gain(&self, gain: f32) {
        let g = if gain.is_finite() {
            gain.clamp(0.0, 2.0)
        } else {
            0.0
        };
        self.live_mix_gain_bits.store(g.to_bits(), Ordering::Relaxed);
    }

    /// Takes a relaxed point-in-time snapshot of all telemetry fields.
    pub fn snapshot(&self) -> TelemetrySnapshot {
        let total_callbacks = self.total_callbacks.load(Ordering::Relaxed);
        let delta_count = self.callback_delta_count.load(Ordering::Relaxed);
        let delta_min_raw = self.callback_delta_min_us.load(Ordering::Relaxed);
        let delta_sum = self.callback_delta_sum_us.load(Ordering::Relaxed);
        let exec_sum = self.callback_exec_sum_us.load(Ordering::Relaxed);

        let callback_delta_avg_us = if delta_count > 0 {
            delta_sum as f64 / delta_count as f64
        } else {
            0.0
        };
        let callback_exec_avg_us = if total_callbacks > 0 {
            exec_sum as f64 / total_callbacks as f64
        } else {
            0.0
        };

        let capture_rb_min_raw = self.capture_rb_min_frames.load(Ordering::Relaxed);
        let capture_rb_min_frames =
            (total_callbacks > 0 && capture_rb_min_raw != u32::MAX).then_some(capture_rb_min_raw);

        TelemetrySnapshot {
            state: DriverState::from_u32(self.driver_state.load(Ordering::Relaxed)),
            sample_rate: self.sample_rate.load(Ordering::Relaxed),
            hw_period_frames: self.hw_period_frames.load(Ordering::Relaxed),
            callback_frames: self.callback_frames.load(Ordering::Relaxed),
            input_latency_frames: self.input_latency_frames.load(Ordering::Relaxed),
            output_latency_frames: self.output_latency_frames.load(Ordering::Relaxed),
            capture_xruns: self.capture_xruns.load(Ordering::Relaxed),
            capture_discontinuities: self.capture_discontinuities.load(Ordering::Relaxed),
            capture_overruns: self.capture_overruns.load(Ordering::Relaxed),
            capture_underflows: self.capture_underflows.load(Ordering::Relaxed),
            capture_drift_trims: self.capture_drift_trims.load(Ordering::Relaxed),
            capture_rb_min_frames,
            capture_rb_max_frames: self.capture_rb_max_frames.load(Ordering::Relaxed),
            render_xruns: self.render_xruns.load(Ordering::Relaxed),
            loopback_xruns: self.loopback_xruns.load(Ordering::Relaxed),
            total_callbacks,
            callback_delta_min_us: (delta_count > 0 && delta_min_raw != u64::MAX)
                .then_some(delta_min_raw),
            callback_delta_avg_us,
            callback_delta_max_us: self.callback_delta_max_us.load(Ordering::Relaxed),
            callback_exec_avg_us,
            callback_exec_max_us: self.callback_exec_max_us.load(Ordering::Relaxed),
            peak_in_l: f32::from_bits(self.peak_in_l_bits.load(Ordering::Relaxed)),
            peak_in_r: f32::from_bits(self.peak_in_r_bits.load(Ordering::Relaxed)),
            peak_out_l: f32::from_bits(self.peak_out_l_bits.load(Ordering::Relaxed)),
            peak_out_r: f32::from_bits(self.peak_out_r_bits.load(Ordering::Relaxed)),
            live_mix_gain: self.live_mix_gain(),
            mix_in_active: self.mix_in_active.load(Ordering::Relaxed) != 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_snapshot_is_stopped_and_empty() {
        let t = TelemetryBlock::new();
        let snap = t.snapshot();
        assert_eq!(snap.state, DriverState::Stopped);
        assert_eq!(snap.total_callbacks, 0);
        assert_eq!(snap.callback_delta_min_us, None);
        assert_eq!(snap.callback_delta_avg_us, 0.0);
        assert_eq!(snap.callback_exec_avg_us, 0.0);
        assert!((snap.live_mix_gain - 0.75).abs() < f32::EPSILON);
    }

    #[test]
    fn timing_peaks_and_reset_work() {
        let t = TelemetryBlock::new();
        t.set_state(DriverState::Running);
        t.set_stream_info(48_000, 144, 144, 216, 144);
        t.record_callback_timing(None, 40);
        t.record_callback_timing(Some(2990), 50);
        t.record_callback_timing(Some(3010), 90);
        t.record_peaks(0.25, 0.5, 0.75, 1.5);
        t.inc_capture_discontinuity();
        t.inc_capture_overrun();
        t.inc_capture_underflow();
        t.inc_capture_drift_trim();
        t.record_capture_rb_frames(140);
        t.record_capture_rb_frames(220);
        t.inc_render_xrun();
        t.inc_render_xrun();
        t.set_live_mix_gain(1.1);
        t.set_mix_in_active(true);

        let snap = t.snapshot();
        assert_eq!(snap.state, DriverState::Running);
        assert_eq!(snap.sample_rate, 48_000);
        assert_eq!(snap.total_callbacks, 3);
        assert_eq!(snap.callback_delta_min_us, Some(2990));
        assert!((snap.callback_delta_avg_us - 3000.0).abs() < 1e-6);
        assert_eq!(snap.callback_delta_max_us, 3010);
        assert!((snap.callback_exec_avg_us - 60.0).abs() < 1e-6);
        assert_eq!(snap.callback_exec_max_us, 90);
        assert!((snap.peak_in_l - 0.25).abs() < f32::EPSILON);
        assert!((snap.peak_in_r - 0.5).abs() < f32::EPSILON);
        assert!((snap.peak_out_l - 0.75).abs() < f32::EPSILON);
        assert!((snap.peak_out_r - 1.0).abs() < f32::EPSILON);
        assert_eq!(snap.capture_xruns, 4);
        assert_eq!(snap.capture_discontinuities, 1);
        assert_eq!(snap.capture_overruns, 1);
        assert_eq!(snap.capture_underflows, 1);
        assert_eq!(snap.capture_drift_trims, 1);
        assert_eq!(snap.capture_rb_min_frames, Some(140));
        assert_eq!(snap.capture_rb_max_frames, 220);
        assert_eq!(snap.render_xruns, 2);
        assert!((snap.live_mix_gain - 1.1).abs() < f32::EPSILON);
        assert!(snap.mix_in_active);

        t.reset_stats();
        let after = t.snapshot();
        assert!(!after.mix_in_active);
        assert_eq!(after.total_callbacks, 0);
        assert_eq!(after.capture_xruns, 0);
        assert_eq!(after.capture_discontinuities, 0);
        assert_eq!(after.capture_overruns, 0);
        assert_eq!(after.capture_underflows, 0);
        assert_eq!(after.capture_drift_trims, 0);
        assert_eq!(after.capture_rb_min_frames, None);
        assert_eq!(after.capture_rb_max_frames, 0);
        assert_eq!(after.render_xruns, 0);
        assert_eq!(after.callback_delta_min_us, None);
        assert_eq!(after.callback_exec_max_us, 0);
    }
}
