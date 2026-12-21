//! Zero-allocation DSP primitives for Practice Mode (desktop loopback mix-in).
//!
//! Includes:
//! - Transparent soft-clipping limiter ([`soft_clip`]) and in-place mixer ([`mix_loopback_into_i16`]).
//! - Clickless linear fade helper ([`apply_stereo_ramp`]).
//! - 4-point cubic Hermite (Catmull-Rom) streaming stereo resampler ([`CubicStereoResampler`]).
//! - PI clock-drift controller ([`DriftController`]) keeping loopback ring depth centered.
//! - Multi-format / multi-channel interleaved PCM & IEEE float decoder ([`decode_interleaved_to_stereo_f32`]).

/// Linear amplitude threshold below which [`soft_clip`] is bit-transparent.
pub const SOFT_CLIP_THRESHOLD: f32 = 0.85;

/// Transparent soft-clipping limiter.
///
/// Passes `|x| <= 0.85` unchanged, then smoothly saturates with a `C1`-continuous
/// hyperbolic curve asymptotically bounded inside `(-1.0, 1.0)`.
#[inline]
pub fn soft_clip(x: f32) -> f32 {
    if x.is_nan() {
        return 0.0;
    }
    let ax = x.abs();
    if ax <= SOFT_CLIP_THRESHOLD {
        return x;
    }
    const HEADROOM: f32 = 1.0 - SOFT_CLIP_THRESHOLD;
    let over = (ax - SOFT_CLIP_THRESHOLD) / HEADROOM;
    let shaped = SOFT_CLIP_THRESHOLD + HEADROOM * over.tanh();
    shaped.copysign(x).clamp(-1.0, 1.0)
}

/// Sums interleaved stereo `f32` loopback samples (scaled by `gain`) into
/// `daw_out_i16` through [`soft_clip`].
///
/// When `gain <= 0.0` (or non-finite) or `loopback_f32` is empty, `daw_out_i16`
/// is left untouched.
#[inline]
pub fn mix_loopback_into_i16(daw_out_i16: &mut [i16], loopback_f32: &[f32], gain: f32) {
    if !gain.is_finite() || gain <= 0.0 || loopback_f32.is_empty() {
        return;
    }
    const INV_32768: f32 = 1.0 / 32_768.0;
    let len = daw_out_i16.len().min(loopback_f32.len());
    for (dst, &lb) in daw_out_i16[..len].iter_mut().zip(&loopback_f32[..len]) {
        let daw_f = *dst as f32 * INV_32768;
        let mixed = soft_clip(daw_f + lb * gain);
        let scaled = (mixed * 32_768.0).round();
        *dst = scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    }
}

/// Applies a linear gain ramp across interleaved stereo `f32` frames.
#[inline]
pub fn apply_stereo_ramp(interleaved_f32: &mut [f32], start_gain: f32, end_gain: f32) {
    let frames = interleaved_f32.len() / 2;
    if frames == 0 {
        return;
    }
    if frames == 1 {
        let mid = 0.5 * (start_gain + end_gain);
        interleaved_f32[0] *= mid;
        interleaved_f32[1] *= mid;
        return;
    }
    let inv_span = 1.0 / (frames - 1) as f32;
    for (idx, frame) in interleaved_f32.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let g = start_gain + (end_gain - start_gain) * (idx as f32 * inv_span);
        frame[0] *= g;
        frame[1] *= g;
    }
}

/// 4-point Catmull-Rom / cubic Hermite interpolation at `t in [0.0, 1.0]`.
#[inline]
fn hermite4(t: f32, y0: f32, y1: f32, y2: f32, y3: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

/// Streaming 4-point cubic Hermite stereo resampler with dynamic drift trim.
#[derive(Debug, Clone)]
pub struct CubicStereoResampler {
    base_ratio: f64,
    ratio: f64,
    frac: f64,
    history: [[f32; 2]; 4],
}

impl CubicStereoResampler {
    /// Creates a new resampler converting from `src_rate` Hz to `dst_rate` Hz.
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        let base_ratio = if dst_rate > 0 {
            src_rate as f64 / dst_rate as f64
        } else {
            1.0
        };
        Self {
            base_ratio,
            ratio: base_ratio,
            frac: 0.0,
            history: [[0.0; 2]; 4],
        }
    }

    /// Applies a fractional ratio adjustment (`adj > 0` consumes input faster / emits fewer frames).
    #[inline]
    pub fn set_drift_adjustment(&mut self, adj: f64) {
        let clamped = adj.clamp(-0.002, 0.002);
        self.ratio = self.base_ratio * (1.0 + clamped);
    }

    /// Clears interpolation history and fractional phase accumulator.
    pub fn reset(&mut self) {
        self.frac = 0.0;
        self.ratio = self.base_ratio;
        self.history = [[0.0; 2]; 4];
    }

    /// Feeds one stereo input frame and invokes `emit(out_l, out_r)` for every
    /// generated output frame.
    #[inline]
    pub fn process_frame<F: FnMut(f32, f32)>(&mut self, in_l: f32, in_r: f32, mut emit: F) {
        self.history[0] = self.history[1];
        self.history[1] = self.history[2];
        self.history[2] = self.history[3];
        self.history[3] = [in_l, in_r];

        while self.frac < 1.0 {
            let t = self.frac as f32;
            let l = hermite4(
                t,
                self.history[0][0],
                self.history[1][0],
                self.history[2][0],
                self.history[3][0],
            );
            let r = hermite4(
                t,
                self.history[0][1],
                self.history[1][1],
                self.history[2][1],
                self.history[3][1],
            );
            emit(l, r);
            self.frac += self.ratio;
        }
        self.frac -= 1.0;
    }
}

/// Gentle proportional-integral controller compensating clock drift between an
/// asynchronous loopback endpoint and the UM2's USB clock.
///
/// Output adjustment is capped at `±500 ppm` (`±0.0005`, < 0.87 cents).
#[derive(Debug, Clone)]
pub struct DriftController {
    target_frames: f64,
    integral: f64,
    max_adj: f64,
}

impl DriftController {
    /// Creates a drift controller targeting `target_frames` in the ring buffer.
    pub fn new(target_frames: f64) -> Self {
        Self {
            target_frames: target_frames.max(1.0),
            integral: 0.0,
            max_adj: 0.0005,
        }
    }

    /// Resets integrator state.
    pub fn reset(&mut self) {
        self.integral = 0.0;
    }

    /// Computes a fractional resampling ratio adjustment from current buffer fill.
    ///
    /// Positive output means buffer is above target (consume input faster / emit fewer frames).
    #[inline]
    pub fn update(&mut self, current_fill_frames: usize) -> f64 {
        let err = ((current_fill_frames as f64 - self.target_frames) / self.target_frames)
            .clamp(-1.0, 1.0);
        self.integral = (self.integral + err * 0.000_05).clamp(-self.max_adj, self.max_adj);
        (err * 0.000_4 + self.integral).clamp(-self.max_adj, self.max_adj)
    }
}

/// Sample encoding of a WASAPI Shared loopback mix format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackEncoding {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}

impl LoopbackEncoding {
    /// Bytes per individual sample.
    #[inline]
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            Self::Pcm16 => 2,
            Self::Pcm24 => 3,
            Self::Float32 | Self::Pcm32 => 4,
        }
    }
}

/// Decoded WASAPI Shared loopback stream format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopbackFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub encoding: LoopbackEncoding,
}

/// Decodes interleaved little-endian WASAPI audio bytes into stereo `f32` frames.
///
/// Mono inputs are duplicated to both L and R; multichannel inputs extract the
/// front L/R channels (indices `0` and `1`). Zero heap allocations.
pub fn decode_interleaved_to_stereo_f32<F: FnMut(f32, f32)>(
    bytes: &[u8],
    frames: usize,
    fmt: LoopbackFormat,
    mut emit: F,
) {
    let ch = fmt.channels as usize;
    if ch == 0 || frames == 0 {
        return;
    }
    let bps = fmt.encoding.bytes_per_sample();
    let frame_stride = ch * bps;
    let available_frames = (bytes.len() / frame_stride).min(frames);

    for f in 0..available_frames {
        let base = f * frame_stride;
        let l = decode_sample(&bytes[base..base + bps], fmt.encoding);
        let r = if ch >= 2 {
            decode_sample(&bytes[base + bps..base + 2 * bps], fmt.encoding)
        } else {
            l
        };
        emit(l, r);
    }
}

#[inline]
fn decode_sample(raw: &[u8], encoding: LoopbackEncoding) -> f32 {
    match encoding {
        LoopbackEncoding::Float32 => f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
        LoopbackEncoding::Pcm16 => i16::from_le_bytes([raw[0], raw[1]]) as f32 * (1.0 / 32_768.0),
        LoopbackEncoding::Pcm24 => {
            let v = ((raw[0] as i32) | ((raw[1] as i32) << 8) | ((raw[2] as i32) << 16)) << 8;
            (v >> 8) as f32 * (1.0 / 8_388_608.0)
        }
        LoopbackEncoding::Pcm32 => {
            i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as f32 * (1.0 / 2_147_483_648.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    #[test]
    fn soft_clip_is_transparent_below_threshold_and_bounded_above() {
        for x in [-0.85_f32, -0.5, -0.1, 0.0, 0.1, 0.5, 0.85] {
            assert_eq!(soft_clip(x), x);
        }
        assert!(soft_clip(0.95) > 0.85 && soft_clip(0.95) <= 1.0);
        assert!(soft_clip(100.0) <= 1.0 && soft_clip(100.0) > 0.99);
        assert!(soft_clip(-100.0) >= -1.0 && soft_clip(-100.0) < -0.99);
        assert!(soft_clip(0.9) < soft_clip(1.2));
        assert!(soft_clip(1.2) < soft_clip(2.0));
        assert_eq!(soft_clip(f32::NAN), 0.0);
    }

    #[test]
    fn mix_loopback_preserves_daw_when_silent_and_soft_clips_hot_sum() {
        let mut daw = [1000_i16, -2000, 12_345, -12_345];
        let orig = daw;
        mix_loopback_into_i16(&mut daw, &[0.0, 0.0, 0.0, 0.0], 0.8);
        assert_eq!(daw, orig);

        mix_loopback_into_i16(&mut daw, &[1.0, -1.0, 1.0, -1.0], 0.0);
        assert_eq!(daw, orig);

        // Hot sum: DAW = 0.8, loopback = 0.8 => 1.6 -> smoothly bounded (no wraparound)
        let mut hot = [26_214_i16, -26_214];
        mix_loopback_into_i16(&mut hot, &[0.8, -0.8], 1.0);
        assert!(hot[0] > 28_000);
        assert!(hot[1] < -28_000);
    }

    #[test]
    fn stereo_ramp_fades_smoothly() {
        let mut buf = [1.0_f32; 8]; // 4 stereo frames
        apply_stereo_ramp(&mut buf, 0.0, 1.0);
        assert!((buf[0] - 0.0).abs() < 1e-6);
        assert!((buf[1] - 0.0).abs() < 1e-6);
        assert!((buf[2] - (1.0 / 3.0)).abs() < 1e-6);
        assert!((buf[6] - 1.0).abs() < 1e-6);
        assert!((buf[7] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn cubic_resampler_frame_count_and_sine_fidelity() {
        // 44.1 kHz -> 48 kHz
        let mut rs = CubicStereoResampler::new(44_100, 48_000);
        let mut out_l = Vec::new();
        let freq = 440.0;
        for i in 0..1000 {
            let s = (TAU * freq * i as f64 / 44_100.0).sin() as f32;
            rs.process_frame(s, -s, |l, r| {
                assert!((l + r).abs() < 1e-5);
                out_l.push(l);
            });
        }
        let expected = (1000.0_f64 * 48_000.0 / 44_100.0).round() as i32;
        assert!((out_l.len() as i32 - expected).abs() <= 2);

        // Verify low RMS error against analytic 440 Hz sine at 48 kHz (after 8-sample startup)
        // Account for 2-sample group delay of 4-point Catmull-Rom (`history[1]` is t=0).
        let mut sq_err = 0.0_f64;
        let check = &out_l[16..out_l.len() - 16];
        for (idx, &val) in check.iter().enumerate() {
            let k = idx + 16;
            let t_sec = (k as f64 / 48_000.0) - (2.0 / 44_100.0);
            let ref_s = (TAU * freq * t_sec).sin();
            let d = val as f64 - ref_s;
            sq_err += d * d;
        }
        let rms = (sq_err / check.len() as f64).sqrt();
        assert!(rms < 0.01, "resampler sine RMS error too high: {rms}");

        // 48 kHz -> 44.1 kHz count check
        let mut rs_down = CubicStereoResampler::new(48_000, 44_100);
        let mut count_down = 0_i32;
        for _ in 0..1000 {
            rs_down.process_frame(0.0, 0.0, |_, _| count_down += 1);
        }
        let expected_down = (1000.0_f64 * 44_100.0 / 48_000.0).round() as i32;
        assert!((count_down - expected_down).abs() <= 2);
    }

    #[test]
    fn drift_controller_converges_under_pos_and_neg_clock_drift() {
        for drift_ppm in [100.0_f64, -100.0_f64] {
            let target = 1200.0_f64; // 25 ms @ 48 kHz
            let mut ctrl = DriftController::new(target);
            let mut fill = target;
            let block = 144.0_f64; // 3 ms step
            for _ in 0..2000 {
                let adj = ctrl.update(fill.round() as usize);
                // Producer runs at (1 + drift_ppm * 1e-6), resampler adjusts emitted frames by 1 / (1 + adj)
                let produced = block * (1.0 + drift_ppm * 1e-6) / (1.0 + adj);
                fill += produced - block;
                assert!(fill > 200.0 && fill < 2400.0, "drift={drift_ppm} diverged: fill={fill}");
            }
            assert!(
                (fill - target).abs() < 80.0,
                "drift={drift_ppm} did not settle near target: fill={fill}"
            );
        }
    }

    #[test]
    fn decoder_handles_float32_pcm16_mono_pcm24_and_pcm32_multichannel() {
        // Float32 stereo
        let mut f32_bytes = Vec::new();
        f32_bytes.extend_from_slice(&0.5_f32.to_le_bytes());
        f32_bytes.extend_from_slice(&(-0.25_f32).to_le_bytes());
        let mut out = Vec::new();
        decode_interleaved_to_stereo_f32(
            &f32_bytes,
            1,
            LoopbackFormat {
                sample_rate: 48_000,
                channels: 2,
                encoding: LoopbackEncoding::Float32,
            },
            |l, r| out.push((l, r)),
        );
        assert_eq!(out, vec![(0.5, -0.25)]);

        // PCM16 mono -> duplicated L/R
        let pcm16_bytes = 16_384_i16.to_le_bytes();
        out.clear();
        decode_interleaved_to_stereo_f32(
            &pcm16_bytes,
            1,
            LoopbackFormat {
                sample_rate: 48_000,
                channels: 1,
                encoding: LoopbackEncoding::Pcm16,
            },
            |l, r| out.push((l, r)),
        );
        assert!((out[0].0 - 0.5).abs() < 1e-6 && (out[0].1 - 0.5).abs() < 1e-6);

        // PCM24 stereo (+0.5 and -1.0)
        let pcm24_bytes: [u8; 6] = [0x00, 0x00, 0x40, 0x00, 0x00, 0x80];
        out.clear();
        decode_interleaved_to_stereo_f32(
            &pcm24_bytes,
            1,
            LoopbackFormat {
                sample_rate: 48_000,
                channels: 2,
                encoding: LoopbackEncoding::Pcm24,
            },
            |l, r| out.push((l, r)),
        );
        assert!((out[0].0 - 0.5).abs() < 1e-6);
        assert!((out[0].1 + 1.0).abs() < 1e-6);

        // PCM32 6-channel surround (extract front L/R only)
        let mut pcm32_bytes = Vec::new();
        pcm32_bytes.extend_from_slice(&0x4000_0000_i32.to_le_bytes()); // +0.5 L
        pcm32_bytes.extend_from_slice(&(-0x2000_0000_i32).to_le_bytes()); // -0.25 R
        for _ in 0..4 {
            pcm32_bytes.extend_from_slice(&0x7FFF_0000_i32.to_le_bytes()); // rear/LFE ignored
        }
        out.clear();
        decode_interleaved_to_stereo_f32(
            &pcm32_bytes,
            1,
            LoopbackFormat {
                sample_rate: 48_000,
                channels: 6,
                encoding: LoopbackEncoding::Pcm32,
            },
            |l, r| out.push((l, r)),
        );
        assert!((out[0].0 - 0.5).abs() < 1e-6);
        assert!((out[0].1 + 0.25).abs() < 1e-6);
    }
}
