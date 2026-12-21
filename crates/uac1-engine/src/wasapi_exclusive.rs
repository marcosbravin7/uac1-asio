//! Full-duplex, event-driven WASAPI Exclusive audio backend.
//!
//! Runs two dedicated `Pro Audio` MMCSS threads (each owning its own MTA COM
//! apartment and WASAPI client—no cross-thread COM marshaling):
//!
//! - **Capture thread (`uac1-capture`):** drains `IAudioCaptureClient` packets
//!   into a pre-allocated wait-free `rtrb` SPSC ring buffer (`i16` stereo).
//! - **Render / master thread (`uac1-render`):** performs 180° anti-phase
//!   startup priming, pops `hw_period_frames` from the capture ring buffer,
//!   invokes [`AudioCallback::process`], and writes directly to
//!   `IAudioRenderClient`.
//!
//! Zero heap allocations, zero locks, and zero I/O occur inside either hot loop.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use rtrb::{Consumer, Producer, RingBuffer};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
    IMMDevice,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForMultipleObjects,
};
use windows::core::w;

use crate::backend::{AudioBackend, AudioCallback, StreamConfig, StreamEvents, StreamInfo};
use crate::config::{MAX_BUFFER_MULTIPLIER, MIN_BUFFER_MULTIPLIER, SUPPORTED_SAMPLE_RATES};
use crate::devices::{ComGuard, OwnedHandle, build_pcm16_stereo_format, open_device_by_id};
use crate::dsp::{apply_stereo_ramp, mix_loopback_into_i16};
use crate::error::{EngineError, Result};
use crate::loopback::{LOOPBACK_PRIME_MS, LOOPBACK_RB_CAPACITY_SAMPLES, loopback_thread_main};
use crate::telemetry::{DriverState, TelemetryBlock};

/// Fixed SPSC ring-buffer capacity in interleaved `i16` samples.
///
/// `16_384` samples = `8_192` stereo frames (~170 ms @ 48 kHz), comfortably
/// holding > 16× the hardware period even at 10 ms periods while consuming only 32 KiB.
const CAPTURE_RB_CAPACITY_SAMPLES: usize = 16_384;

/// Maximum timeout (ms) waiting for each WASAPI buffer notification.
const WASAPI_WAIT_TIMEOUT_MS: u32 = 2_000;

/// Maximum timeout (ms) waiting for Capture's first packet during startup priming.
const FIRST_CAPTURE_TIMEOUT_MS: u32 = 250;

/// Maximum timeout (ms) waiting for worker thread initialization handshake.
const INIT_TIMEOUT_MS: u32 = 5_000;

/// Consecutive in-window render wakeups required to exit startup warmup.
const WARMUP_STEADY_STREAK: u32 = 6;

/// Hard cap on warmup callbacks before entering steady state regardless.
const WARMUP_MAX_CALLBACKS: u32 = 32;

/// Selects the target WASAPI Exclusive period (`REFERENCE_TIME` in 100 ns units).
///
/// - `48000 Hz`: uses hardware minimum period (3.00 ms = 144 frames, exact 48 samples/ms).
/// - `44100 Hz`: uses 10.00 ms (441 frames, smallest exact integer-ms multiple on USB 1.1)
///   to avoid `usbaudio.sys` capture `DATA_DISCONTINUITY` packet drops at 3 ms.
#[inline]
pub fn target_exclusive_period_hns(sample_rate: u32, min_hns: i64, default_hns: i64) -> i64 {
    if sample_rate == 44_100 {
        default_hns.max(100_000)
    } else {
        min_hns.max(1)
    }
}

/// Probes the aligned Exclusive hardware period (in frames) for `device_id` at `sample_rate`.
pub fn probe_exclusive_period_frames(device_id: &str, sample_rate: u32) -> Result<u32> {
    let _com = ComGuard::init_mta()?;
    let device = open_device_by_id(device_id)?;
    let exclusive = init_exclusive_client(&device, sample_rate)?;
    Ok(exclusive.buffer_frames)
}

/// Converts a buffer frame count and sample rate into aligned 100 ns `REFERENCE_TIME` units.
///
/// Follows Microsoft's standard formula for retrying `IAudioClient::Initialize` after
/// `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` (`0x88890019`):
/// `hns = (10_000_000.0 * frames / sample_rate) + 0.5`.
#[inline]
pub fn frames_to_aligned_hns(frames: u32, sample_rate: u32) -> i64 {
    ((10_000_000.0 * frames as f64 / sample_rate as f64) + 0.5) as i64
}

/// Computes normalized stereo peak amplitudes (`0.0..=1.0`) from interleaved `i16` PCM.
#[inline]
pub fn stereo_peaks_i16(samples: &[i16]) -> (f32, f32) {
    let mut max_l: i32 = 0;
    let mut max_r: i32 = 0;
    for &[l_sample, r_sample] in samples.as_chunks::<2>().0 {
        let l = (l_sample as i32).abs();
        let r = (r_sample as i32).abs();
        if l > max_l {
            max_l = l;
        }
        if r > max_r {
            max_r = r;
        }
    }
    const INV_32768: f32 = 1.0 / 32_768.0;
    (
        (max_l as f32 * INV_32768).min(1.0),
        (max_r as f32 * INV_32768).min(1.0),
    )
}

/// Converts QPC tick delta to microseconds.
#[inline]
fn ticks_to_us(ticks: i64, qpc_freq: i64) -> u64 {
    if ticks <= 0 || qpc_freq <= 0 {
        return 0;
    }
    ((ticks as i128 * 1_000_000) / qpc_freq as i128) as u64
}

/// RAII guard for MMCSS `"Pro Audio"` thread priority boost.
struct MmcssGuard(HANDLE);

impl MmcssGuard {
    fn enter_pro_audio() -> Option<Self> {
        let mut task_index: u32 = 0;
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) };
        match handle {
            Ok(h) if !h.is_invalid() => Some(Self(h)),
            _ => None,
        }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

struct ExclusiveClient {
    audio_client: IAudioClient,
    event: OwnedHandle,
    buffer_frames: u32,
}

/// Performs event-driven WASAPI Exclusive initialization with the mandatory
/// two-step retry on `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` (`0x88890019`).
fn init_exclusive_client(device: &IMMDevice, sample_rate: u32) -> Result<ExclusiveClient> {
    let wfx = build_pcm16_stereo_format(sample_rate);
    let mut client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };

    let mut default_hns: i64 = 0;
    let mut min_hns: i64 = 0;
    unsafe {
        client.GetDevicePeriod(Some(&mut default_hns), Some(&mut min_hns))?;
    }
    let req_hns = target_exclusive_period_hns(sample_rate, min_hns, default_hns);

    let init_res = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            req_hns,
            req_hns,
            &wfx,
            None,
        )
    };

    if let Err(err) = init_res {
        if err.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
            let aligned_frames = unsafe { client.GetBufferSize()? };
            drop(client);

            client = unsafe { device.Activate(CLSCTX_ALL, None)? };
            let aligned_hns = frames_to_aligned_hns(aligned_frames, sample_rate);
            unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    aligned_hns,
                    aligned_hns,
                    &wfx,
                    None,
                )?;
            }
        } else {
            return Err(EngineError::UnsupportedFormat {
                device: format!("{sample_rate} Hz 16-bit 2ch"),
                sample_rate,
                detail: format!("{err}"),
            });
        }
    }

    let buffer_frames = unsafe { client.GetBufferSize()? };
    if buffer_frames == 0 {
        return Err(EngineError::InvalidConfig(
            "WASAPI returned zero buffer frames".into(),
        ));
    }

    let event = OwnedHandle(unsafe { CreateEventW(None, false, false, None)? });
    unsafe {
        client.SetEventHandle(event.0)?;
    }

    Ok(ExclusiveClient {
        audio_client: client,
        event,
        buffer_frames,
    })
}

/// Shared event handles and startup sync atomics coordinating priming and shutdown.
struct SharedEvents {
    stop: OwnedHandle,
    begin_stream: OwnedHandle,
    first_capture: OwnedHandle,
    steady_active: AtomicBool,
    last_capture_push_qpc: AtomicI64,
}

impl SharedEvents {
    fn new() -> Result<Self> {
        Ok(Self {
            stop: OwnedHandle(unsafe { CreateEventW(None, true, false, None)? }),
            begin_stream: OwnedHandle(unsafe { CreateEventW(None, true, false, None)? }),
            first_capture: OwnedHandle(unsafe { CreateEventW(None, true, false, None)? }),
            steady_active: AtomicBool::new(false),
            last_capture_push_qpc: AtomicI64::new(0),
        })
    }

    fn signal_stop(&self) {
        unsafe {
            let _ = SetEvent(self.stop.0);
        }
    }

    fn signal_begin(&self) {
        unsafe {
            let _ = SetEvent(self.begin_stream.0);
        }
    }

    fn signal_first_capture(&self) {
        unsafe {
            let _ = SetEvent(self.first_capture.0);
        }
    }
}

/// Copies up to `samples.len()` interleaved `i16` values into `prod` without blocking.
/// Returns `true` if all samples fit, `false` if any had to be dropped.
#[inline]
fn push_samples_nonblocking(prod: &mut Producer<i16>, samples: &[i16]) -> bool {
    let avail = prod.slots();
    if avail == 0 {
        return false;
    }
    let to_write = samples.len().min(avail);
    if let Ok(mut chunk) = prod.write_chunk(to_write) {
        let (first, second) = chunk.as_mut_slices();
        let n1 = first.len();
        first.copy_from_slice(&samples[..n1]);
        if !second.is_empty() {
            second.copy_from_slice(&samples[n1..to_write]);
        }
        chunk.commit_all();
    }
    to_write == samples.len()
}

/// Writes `count` zero samples into `prod` without blocking.
/// Returns `true` if all zeros fit.
#[inline]
fn push_silence_nonblocking(prod: &mut Producer<i16>, count: usize) -> bool {
    let avail = prod.slots();
    if avail == 0 {
        return false;
    }
    let to_write = count.min(avail);
    if let Ok(mut chunk) = prod.write_chunk(to_write) {
        let (first, second) = chunk.as_mut_slices();
        first.fill(0);
        second.fill(0);
        chunk.commit_all();
    }
    to_write == count
}

/// Pops up to `dst.len()` samples from `cons` without blocking, zero-filling any shortfall.
/// Returns `true` if the full `dst.len()` samples were available.
#[inline]
fn pop_samples_or_zero(cons: &mut Consumer<i16>, dst: &mut [i16]) -> bool {
    let avail = cons.slots();
    let to_read = dst.len().min(avail);
    if to_read > 0
        && let Ok(chunk) = cons.read_chunk(to_read)
    {
        let (first, second) = chunk.as_slices();
        let n1 = first.len();
        dst[..n1].copy_from_slice(first);
        if !second.is_empty() {
            dst[n1..to_read].copy_from_slice(second);
        }
        chunk.commit_all();
    }
    if to_read < dst.len() {
        dst[to_read..].fill(0);
        return false;
    }
    true
}

/// Pops up to `dst.len()` `f32` samples from `cons` without blocking.
/// Returns the exact number of samples copied into `dst`.
#[inline]
fn pop_f32_nonblocking(cons: &mut Consumer<f32>, dst: &mut [f32]) -> usize {
    let to_read = dst.len().min(cons.slots());
    if to_read > 0
        && let Ok(chunk) = cons.read_chunk(to_read)
    {
        let (first, second) = chunk.as_slices();
        let n1 = first.len();
        dst[..n1].copy_from_slice(first);
        if !second.is_empty() {
            dst[n1..to_read].copy_from_slice(second);
        }
        chunk.commit_all();
    }
    to_read
}

/// Discards `count` samples from `cons` without allocating (used for drift clamping).
#[inline]
fn discard_samples(cons: &mut Consumer<i16>, count: usize) {
    let to_drop = count.min(cons.slots());
    if to_drop > 0
        && let Ok(chunk) = cons.read_chunk(to_drop)
    {
        chunk.commit_all();
    }
}

fn capture_thread_main(
    device_id: String,
    sample_rate: u32,
    mut prod: Producer<i16>,
    shared: Arc<SharedEvents>,
    telemetry: Arc<TelemetryBlock>,
    events: Arc<dyn StreamEvents>,
    ready_tx: mpsc::SyncSender<Result<u32>>,
) {
    let _com = match ComGuard::init_mta() {
        Ok(g) => g,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    let _mmcss = MmcssGuard::enter_pro_audio();

    let device = match open_device_by_id(&device_id) {
        Ok(d) => d,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    let exclusive = match init_exclusive_client(&device, sample_rate) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    let capture_client: IAudioCaptureClient = match unsafe { exclusive.audio_client.GetService() } {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(e.into()));
            return;
        }
    };

    let _ = ready_tx.send(Ok(exclusive.buffer_frames));

    // Wait until the coordinator confirms BOTH capture and render initialized.
    let start_wait = unsafe {
        WaitForMultipleObjects(
            &[shared.stop.0, shared.begin_stream.0],
            false,
            INIT_TIMEOUT_MS,
        )
    };
    if start_wait == WAIT_OBJECT_0 || start_wait == WAIT_TIMEOUT {
        return;
    }

    if let Err(e) = unsafe { exclusive.audio_client.Start() } {
        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
            telemetry.set_state(DriverState::Invalidated);
            events.on_device_invalidated();
        } else {
            events.on_error(&format!("capture Start failed: {e}"));
        }
        shared.signal_stop();
        return;
    }

    let mut signaled_first = false;
    let wait_handles = [shared.stop.0, exclusive.event.0];

    'outer: loop {
        let wait = unsafe { WaitForMultipleObjects(&wait_handles, false, WASAPI_WAIT_TIMEOUT_MS) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        if wait == WAIT_TIMEOUT {
            if shared.steady_active.load(Ordering::Acquire) {
                telemetry.inc_capture_overrun();
            }
            continue;
        }

        loop {
            let packet_frames = match unsafe { capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) => {
                    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        telemetry.set_state(DriverState::Invalidated);
                        events.on_device_invalidated();
                    } else {
                        events.on_error(&format!("capture GetNextPacketSize failed: {e}"));
                    }
                    shared.signal_stop();
                    break 'outer;
                }
            };
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut frames_read: u32 = 0;
            let mut flags: u32 = 0;
            if let Err(e) = unsafe {
                capture_client.GetBuffer(&mut data_ptr, &mut frames_read, &mut flags, None, None)
            } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    telemetry.set_state(DriverState::Invalidated);
                    events.on_device_invalidated();
                } else {
                    events.on_error(&format!("capture GetBuffer failed: {e}"));
                }
                shared.signal_stop();
                break 'outer;
            }

            if (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0
                && shared.steady_active.load(Ordering::Acquire)
            {
                telemetry.inc_capture_discontinuity();
            }

            let sample_count = (frames_read as usize) * 2;
            let ok = if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                push_silence_nonblocking(&mut prod, sample_count)
            } else {
                // Safety: Exclusive format is 16-bit PCM stereo, `frames_read` frames valid
                // until `ReleaseBuffer` is called immediately below.
                let pcm =
                    unsafe { std::slice::from_raw_parts(data_ptr as *const i16, sample_count) };
                push_samples_nonblocking(&mut prod, pcm)
            };

            if let Err(e) = unsafe { capture_client.ReleaseBuffer(frames_read) } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    telemetry.set_state(DriverState::Invalidated);
                    events.on_device_invalidated();
                }
                shared.signal_stop();
                break 'outer;
            }

            if frames_read > 0 {
                let mut push_qpc: i64 = 0;
                unsafe {
                    let _ = QueryPerformanceCounter(&mut push_qpc);
                }
                shared
                    .last_capture_push_qpc
                    .store(push_qpc, Ordering::Relaxed);
            }

            if !ok && shared.steady_active.load(Ordering::Acquire) {
                telemetry.inc_capture_overrun();
            }

            if !signaled_first && frames_read > 0 {
                signaled_first = true;
                shared.signal_first_capture();
            }
        }
    }

    unsafe {
        let _ = exclusive.audio_client.Stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn render_thread_main<C: AudioCallback>(
    device_id: String,
    sample_rate: u32,
    buffer_multiplier: u32,
    mut callback: C,
    mut cons: Consumer<i16>,
    mut loopback_cons: Option<Consumer<f32>>,
    shared: Arc<SharedEvents>,
    telemetry: Arc<TelemetryBlock>,
    events: Arc<dyn StreamEvents>,
    ready_tx: mpsc::SyncSender<Result<u32>>,
) {
    let _com = match ComGuard::init_mta() {
        Ok(g) => g,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    let _mmcss = MmcssGuard::enter_pro_audio();

    let device = match open_device_by_id(&device_id) {
        Ok(d) => d,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    let exclusive = match init_exclusive_client(&device, sample_rate) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    let render_client: IAudioRenderClient = match unsafe { exclusive.audio_client.GetService() } {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(e.into()));
            return;
        }
    };

    let hw_frames = exclusive.buffer_frames;
    let hw_samples = (hw_frames as usize) * 2;
    let mult = buffer_multiplier as usize;
    let cb_frames = (hw_frames as usize) * mult;
    let cb_samples = cb_frames * 2;

    // Pre-allocate ALL scratch/staging buffers before entering real-time streaming.
    let mut stage_in = vec![0_i16; cb_samples];
    let mut stage_out = vec![0_i16; cb_samples];
    let mut out_fifo = vec![0_i16; cb_samples];
    let mut render_sub = vec![0_i16; hw_samples];
    let mut loopback_scratch = vec![0.0_f32; hw_samples];
    let loopback_prime_samples =
        ((sample_rate as f64 * LOOPBACK_PRIME_MS / 1000.0) as usize * 2).max(hw_samples * 2);
    let mut loopback_primed = false;

    let mut qpc_freq: i64 = 0;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut qpc_freq);
    }

    let _ = ready_tx.send(Ok(hw_frames));

    // Wait for coordinator signal that both streams are ready.
    let start_wait = unsafe {
        WaitForMultipleObjects(
            &[shared.stop.0, shared.begin_stream.0],
            false,
            INIT_TIMEOUT_MS,
        )
    };
    if start_wait == WAIT_OBJECT_0 || start_wait == WAIT_TIMEOUT {
        return;
    }

    // Ensure Capture is actively streaming before starting Render.
    let cap_wait = unsafe {
        WaitForMultipleObjects(
            &[shared.stop.0, shared.first_capture.0],
            false,
            FIRST_CAPTURE_TIMEOUT_MS,
        )
    };
    if cap_wait == WAIT_OBJECT_0 {
        return;
    }

    // Pre-fill initial render buffer with silence before calling Start().
    if let Ok(ptr) = unsafe { render_client.GetBuffer(hw_frames) } {
        let _ = ptr;
        if let Err(e) =
            unsafe { render_client.ReleaseBuffer(hw_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) }
        {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                telemetry.set_state(DriverState::Invalidated);
                events.on_device_invalidated();
            } else {
                events.on_error(&format!("render initial ReleaseBuffer failed: {e}"));
            }
            shared.signal_stop();
            return;
        }
    }

    if let Err(e) = unsafe { exclusive.audio_client.Start() } {
        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
            telemetry.set_state(DriverState::Invalidated);
            events.on_device_invalidated();
        } else {
            events.on_error(&format!("render Start failed: {e}"));
        }
        shared.signal_stop();
        return;
    }

    let nominal_period_us = (hw_frames as u64 * 1_000_000) / sample_rate as u64;
    let delta_lo_us = nominal_period_us / 2;
    let delta_hi_us = (nominal_period_us * 3) / 2;
    let margin_us = (nominal_period_us / 4).max(600);

    let wait_handles = [shared.stop.0, exclusive.event.0];
    let mut prev_wake_qpc: Option<i64> = None;
    let mut sub_idx: usize = 0;
    let mut steady_started = false;
    let mut warmup_callbacks: u32 = 0;
    let mut steady_streak: u32 = 0;

    loop {
        let wait = unsafe { WaitForMultipleObjects(&wait_handles, false, WASAPI_WAIT_TIMEOUT_MS) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        if wait == WAIT_TIMEOUT {
            if steady_started {
                telemetry.inc_render_xrun();
            }
            continue;
        }

        let mut wake_qpc: i64 = 0;
        unsafe {
            let _ = QueryPerformanceCounter(&mut wake_qpc);
        }
        let delta_us = prev_wake_qpc.map(|prev| ticks_to_us(wake_qpc - prev, qpc_freq));
        prev_wake_qpc = Some(wake_qpc);

        if !steady_started {
            // Keep capture ring buffer bounded silently during USB isochronous spin-up.
            let avail = cons.slots();
            if avail > hw_samples * 4 {
                discard_samples(&mut cons, avail - hw_samples * 2);
            }

            if let Ok(ptr) = unsafe { render_client.GetBuffer(hw_frames) } {
                let _ = ptr;
                if let Err(e) = unsafe {
                    render_client.ReleaseBuffer(hw_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                } {
                    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        telemetry.set_state(DriverState::Invalidated);
                        events.on_device_invalidated();
                    } else {
                        events.on_error(&format!("render warmup ReleaseBuffer failed: {e}"));
                    }
                    shared.signal_stop();
                    break;
                }
            } else {
                shared.signal_stop();
                break;
            }

            warmup_callbacks += 1;
            if let Some(d) = delta_us {
                if (delta_lo_us..=delta_hi_us).contains(&d) {
                    steady_streak += 1;
                } else {
                    steady_streak = 0;
                }
            }

            if steady_streak >= WARMUP_STEADY_STREAK || warmup_callbacks >= WARMUP_MAX_CALLBACKS {
                // Phase-aware one-shot ring-buffer sync before enabling audio output.
                let last_cap = shared.last_capture_push_qpc.load(Ordering::Relaxed);
                let phase_us = if last_cap > 0 {
                    ticks_to_us(wake_qpc - last_cap, qpc_freq)
                } else {
                    0
                };
                let near_boundary = phase_us < margin_us
                    || phase_us > nominal_period_us.saturating_sub(margin_us);
                let target_before_pop = if near_boundary {
                    hw_samples * 2
                } else {
                    hw_samples
                };
                let avail = cons.slots();
                if avail > target_before_pop {
                    discard_samples(&mut cons, avail - target_before_pop);
                }

                steady_started = true;
                shared.steady_active.store(true, Ordering::Release);
                prev_wake_qpc = Some(wake_qpc);
                telemetry.set_state(DriverState::Running);
            }
            continue;
        }

        // Record capture ring-buffer fill depth (in frames) before trimming/popping.
        telemetry.record_capture_rb_frames((cons.slots() / 2) as u32);

        // Drift safeguard: if capture ring buffer builds up > 4 periods, trim 1 period
        // to bound worst-case latency when devices do not share a hardware clock.
        if cons.slots() > hw_samples * 4 {
            discard_samples(&mut cons, hw_samples);
            telemetry.inc_capture_drift_trim();
        }

        let in_offset = sub_idx * hw_samples;
        let in_slice = &mut stage_in[in_offset..in_offset + hw_samples];
        let got_full = pop_samples_or_zero(&mut cons, in_slice);
        if !got_full {
            telemetry.inc_capture_underflow();
        }

        let (in_peak_l, in_peak_r) = stereo_peaks_i16(in_slice);

        let render_slice: &mut [i16] = if mult == 1 {
            callback.process(&stage_in, &mut stage_out, hw_frames as usize);
            &mut stage_out[..hw_samples]
        } else {
            // Serve previously rendered sub-period while accumulating next full callback block.
            render_sub.copy_from_slice(&out_fifo[in_offset..in_offset + hw_samples]);
            sub_idx += 1;
            if sub_idx == mult {
                sub_idx = 0;
                callback.process(&stage_in, &mut stage_out, cb_frames);
                std::mem::swap(&mut out_fifo, &mut stage_out);
            }
            &mut render_sub
        };

        // Optional Practice Mode desktop loopback mix-in (strictly wait-free & non-blocking).
        if let Some(ref mut lb_cons) = loopback_cons {
            let gain = telemetry.live_mix_gain();
            if !loopback_primed {
                if lb_cons.slots() >= loopback_prime_samples {
                    let read = pop_f32_nonblocking(lb_cons, &mut loopback_scratch);
                    if read >= 2 {
                        let fade_samples = read.min(64);
                        apply_stereo_ramp(&mut loopback_scratch[..fade_samples], 0.0, 1.0);
                        mix_loopback_into_i16(render_slice, &loopback_scratch[..read], gain);
                        loopback_primed = true;
                    }
                }
            } else {
                let avail = lb_cons.slots();
                if avail >= hw_samples {
                    let read = pop_f32_nonblocking(lb_cons, &mut loopback_scratch);
                    mix_loopback_into_i16(render_slice, &loopback_scratch[..read], gain);
                } else {
                    let even = avail & !1;
                    if even > 0 {
                        let read = pop_f32_nonblocking(lb_cons, &mut loopback_scratch[..even]);
                        if read >= 2 {
                            apply_stereo_ramp(&mut loopback_scratch[..read], 1.0, 0.0);
                            mix_loopback_into_i16(render_slice, &loopback_scratch[..read], gain);
                        }
                    }
                    loopback_primed = false;
                }
            }
        }

        let (out_peak_l, out_peak_r) = stereo_peaks_i16(render_slice);

        let data_ptr = match unsafe { render_client.GetBuffer(hw_frames) } {
            Ok(p) => p,
            Err(e) => {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    telemetry.set_state(DriverState::Invalidated);
                    events.on_device_invalidated();
                } else {
                    events.on_error(&format!("render GetBuffer failed: {e}"));
                }
                shared.signal_stop();
                break;
            }
        };

        unsafe {
            std::ptr::copy_nonoverlapping(
                render_slice.as_ptr(),
                data_ptr as *mut i16,
                hw_samples,
            );
        }

        if let Err(e) = unsafe { render_client.ReleaseBuffer(hw_frames, 0) } {
            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                telemetry.set_state(DriverState::Invalidated);
                events.on_device_invalidated();
            } else {
                events.on_error(&format!("render ReleaseBuffer failed: {e}"));
            }
            shared.signal_stop();
            break;
        }

        let mut end_qpc: i64 = 0;
        unsafe {
            let _ = QueryPerformanceCounter(&mut end_qpc);
        }
        let exec_us = ticks_to_us(end_qpc - wake_qpc, qpc_freq);

        telemetry.record_peaks(in_peak_l, in_peak_r, out_peak_l, out_peak_r);
        telemetry.record_callback_timing(delta_us, exec_us);
    }

    unsafe {
        let _ = exclusive.audio_client.Stop();
    }
    telemetry.set_state(DriverState::Stopped);
}

struct RunningSession {
    shared: Arc<SharedEvents>,
    capture_thread: Option<JoinHandle<()>>,
    render_thread: Option<JoinHandle<()>>,
    loopback_thread: Option<JoinHandle<()>>,
}

impl RunningSession {
    fn shutdown(&mut self) {
        self.shared.signal_stop();
        if let Some(h) = self.loopback_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.capture_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.render_thread.take() {
            let _ = h.join();
        }
    }
}

/// Full-duplex WASAPI Exclusive audio backend targeting native 16-bit 2ch PCM.
#[derive(Default)]
pub struct WasapiExclusiveBackend {
    session: Option<RunningSession>,
}

impl Drop for WasapiExclusiveBackend {
    fn drop(&mut self) {
        if let Some(mut s) = self.session.take() {
            s.shutdown();
        }
    }
}

impl AudioBackend for WasapiExclusiveBackend {
    fn start<C: AudioCallback>(
        &mut self,
        config: StreamConfig,
        callback: C,
        telemetry: Arc<TelemetryBlock>,
        events: Arc<dyn StreamEvents>,
    ) -> Result<StreamInfo> {
        if self.session.is_some() {
            return Err(EngineError::AlreadyRunning);
        }
        if !SUPPORTED_SAMPLE_RATES.contains(&config.sample_rate) {
            return Err(EngineError::InvalidConfig(format!(
                "unsupported sample rate {} Hz (supported: 44100, 48000)",
                config.sample_rate
            )));
        }
        if !(MIN_BUFFER_MULTIPLIER..=MAX_BUFFER_MULTIPLIER).contains(&config.buffer_multiplier) {
            return Err(EngineError::InvalidConfig(format!(
                "buffer_multiplier must be in {}..={} (got {})",
                MIN_BUFFER_MULTIPLIER, MAX_BUFFER_MULTIPLIER, config.buffer_multiplier
            )));
        }

        telemetry.reset_stats();
        telemetry.set_state(DriverState::Starting);

        let shared = Arc::new(SharedEvents::new()?);
        let (prod, cons) = RingBuffer::<i16>::new(CAPTURE_RB_CAPACITY_SAMPLES);

        let (cap_ready_tx, cap_ready_rx) = mpsc::sync_channel::<Result<u32>>(1);
        let (ren_ready_tx, ren_ready_rx) = mpsc::sync_channel::<Result<u32>>(1);

        let cap_shared = Arc::clone(&shared);
        let cap_tel = Arc::clone(&telemetry);
        let cap_events = Arc::clone(&events);
        let cap_id = config.capture_device_id.clone();
        let sr = config.sample_rate;
        let capture_thread = thread::Builder::new()
            .name("uac1-capture".into())
            .spawn(move || {
                capture_thread_main(cap_id, sr, prod, cap_shared, cap_tel, cap_events, cap_ready_tx);
            })?;

        let (lb_thread, lb_cons) = match config.mix_in {
            Some(ref mix)
                if !mix
                    .loopback_device_id
                    .eq_ignore_ascii_case(&config.render_device_id) =>
            {
                telemetry.set_live_mix_gain(mix.initial_gain);
                let (lb_prod, lb_cons) = RingBuffer::<f32>::new(LOOPBACK_RB_CAPACITY_SAMPLES);
                let lb_id = mix.loopback_device_id.clone();
                let lb_shared = Arc::clone(&shared);
                let lb_tel = Arc::clone(&telemetry);
                let sr = config.sample_rate;
                let handle = thread::Builder::new()
                    .name("uac1-loopback".into())
                    .spawn(move || {
                        loopback_thread_main(lb_id, sr, lb_shared.stop.0, lb_prod, lb_tel);
                    })?;
                (Some(handle), Some(lb_cons))
            }
            _ => (None, None),
        };

        let ren_shared = Arc::clone(&shared);
        let ren_tel = Arc::clone(&telemetry);
        let ren_events = Arc::clone(&events);
        let ren_id = config.render_device_id.clone();
        let mult = config.buffer_multiplier;
        let render_thread = thread::Builder::new()
            .name("uac1-render".into())
            .spawn(move || {
                render_thread_main(
                    ren_id,
                    sr,
                    mult,
                    callback,
                    cons,
                    lb_cons,
                    ren_shared,
                    ren_tel,
                    ren_events,
                    ren_ready_tx,
                );
            })?;

        let mut session = RunningSession {
            shared: Arc::clone(&shared),
            capture_thread: Some(capture_thread),
            render_thread: Some(render_thread),
            loopback_thread: lb_thread,
        };

        let cap_res = cap_ready_rx
            .recv()
            .map_err(|_| EngineError::InvalidConfig("capture thread exited during init".into()))?;
        let ren_res = ren_ready_rx
            .recv()
            .map_err(|_| EngineError::InvalidConfig("render thread exited during init".into()))?;

        let capture_buffer_frames = match cap_res {
            Ok(f) => f,
            Err(e) => {
                session.shutdown();
                telemetry.set_state(DriverState::Stopped);
                return Err(e);
            }
        };
        let render_buffer_frames = match ren_res {
            Ok(f) => f,
            Err(e) => {
                session.shutdown();
                telemetry.set_state(DriverState::Stopped);
                return Err(e);
            }
        };

        let hw_period_frames = render_buffer_frames;
        let callback_frames = hw_period_frames * config.buffer_multiplier;
        // Input path: capture period + ~half-period phase separation margin.
        let input_latency_frames = capture_buffer_frames + (hw_period_frames / 2);
        // Output path: 1 hardware period when multiplier == 1, plus staging FIFO when > 1.
        let output_latency_frames = render_buffer_frames * config.buffer_multiplier;
        let estimated_roundtrip_ms =
            (input_latency_frames + output_latency_frames) as f64 * 1000.0 / config.sample_rate as f64;

        telemetry.set_stream_info(
            config.sample_rate,
            hw_period_frames,
            callback_frames,
            input_latency_frames,
            output_latency_frames,
        );

        shared.signal_begin();
        self.session = Some(session);

        Ok(StreamInfo {
            sample_rate: config.sample_rate,
            hw_period_frames,
            callback_frames,
            capture_buffer_frames,
            render_buffer_frames,
            input_latency_frames,
            output_latency_frames,
            estimated_roundtrip_ms,
        })
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(mut s) = self.session.take() {
            s.shutdown();
        }
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.session.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_exclusive_period_uses_10ms_for_44k1_and_min_for_48k() {
        assert_eq!(target_exclusive_period_hns(48_000, 30_000, 100_000), 30_000);
        assert_eq!(
            target_exclusive_period_hns(44_100, 30_000, 100_000),
            100_000
        );
        assert_eq!(
            target_exclusive_period_hns(44_100, 30_000, 30_000),
            100_000
        );
    }

    #[test]
    fn frames_to_aligned_hns_matches_windows_formula() {
        assert_eq!(frames_to_aligned_hns(144, 48_000), 30_000);
        assert_eq!(frames_to_aligned_hns(132, 44_100), 29_932);
        assert_eq!(frames_to_aligned_hns(133, 44_100), 30_159);
        assert_eq!(frames_to_aligned_hns(480, 48_000), 100_000);
    }

    #[test]
    fn stereo_peaks_handles_extremes_without_overflow() {
        let samples = [i16::MIN, 0, 16_384, -8_192];
        let (l, r) = stereo_peaks_i16(&samples);
        assert!((l - 1.0).abs() < 1e-6);
        assert!((r - 0.25).abs() < 1e-5);
        assert_eq!(stereo_peaks_i16(&[]), (0.0, 0.0));
    }

    #[test]
    fn ring_buffer_helpers_handle_wrap_and_underflow() {
        let (mut prod, mut cons) = RingBuffer::<i16>::new(6);
        assert!(push_samples_nonblocking(&mut prod, &[1, 2, 3, 4]));
        assert_eq!(cons.slots(), 4);

        let mut out = [9_i16; 6];
        assert!(!pop_samples_or_zero(&mut cons, &mut out));
        assert_eq!(out, [1, 2, 3, 4, 0, 0]);

        // Force wrap-around write & read
        assert!(push_samples_nonblocking(&mut prod, &[10, 20, 30, 40]));
        let mut wrap = [0_i16; 4];
        assert!(pop_samples_or_zero(&mut cons, &mut wrap));
        assert_eq!(wrap, [10, 20, 30, 40]);

        // Discard clamps cleanly
        assert!(push_silence_nonblocking(&mut prod, 4));
        discard_samples(&mut cons, 10);
        assert_eq!(cons.slots(), 0);
    }
}
