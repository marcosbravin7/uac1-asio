//! Optional WASAPI Shared Mode full-duplex fallback backend.
//!
//! Used when the user wants casual non-exclusive DAW playback without routing
//! desktop audio through a virtual loopback device. On inbox `usbaudio.sys`
//! UAC1 interfaces, Shared Mode operates at a fixed `10.00 ms` period
//! (`480` frames @ 48 kHz).

use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use rtrb::{Consumer, Producer, RingBuffer};
use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    IAudioCaptureClient, IAudioClient, IAudioRenderClient,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForMultipleObjects,
};
use windows::core::w;

use crate::backend::{AudioBackend, AudioCallback, StreamConfig, StreamEvents, StreamInfo};
use crate::config::{MAX_BUFFER_MULTIPLIER, MIN_BUFFER_MULTIPLIER};
use crate::devices::{ComGuard, OwnedHandle, open_device_by_id};
use crate::dsp::{
    CubicStereoResampler, LoopbackEncoding, LoopbackFormat, decode_interleaved_to_stereo_f32,
};
use crate::error::{EngineError, Result};
use crate::ipc::TelemetrySink;
use crate::loopback::{MixFormatGuard, parse_wave_format};
use crate::telemetry::DriverState;
use crate::wasapi_exclusive::stereo_peaks_i16;

const SHARED_RB_CAPACITY_SAMPLES: usize = 32_768;
const WASAPI_WAIT_TIMEOUT_MS: u32 = 2_000;
const INIT_TIMEOUT_MS: u32 = 5_000;

/// Probed Windows Shared Mode mix rate and default period for an endpoint.
#[derive(Debug, Clone, Copy)]
pub struct SharedDeviceProbe {
    pub sample_rate: u32,
    pub period_frames: u32,
}

/// Probes an endpoint's active Windows Shared Mode mix format sample rate and
/// default period (in frames).
pub fn probe_shared_device(device_id: &str) -> Result<SharedDeviceProbe> {
    let _com = ComGuard::init_mta()?;
    let device = open_device_by_id(device_id)?;
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
    let mix_raw = unsafe { client.GetMixFormat()? };
    let _guard = MixFormatGuard(mix_raw);
    let fmt = unsafe { parse_wave_format(mix_raw)? };

    let mut default_hns: i64 = 0;
    unsafe {
        client.GetDevicePeriod(Some(&mut default_hns), None)?;
    }
    let period_frames = ((fmt.sample_rate as f64 * default_hns.max(1) as f64 / 10_000_000.0) + 0.5)
        .max(1.0) as u32;

    Ok(SharedDeviceProbe {
        sample_rate: fmt.sample_rate,
        period_frames,
    })
}

/// Encodes interleaved stereo `i16` PCM into an arbitrary WASAPI Shared mix format buffer.
///
/// For mono outputs, averages L/R. For multichannel outputs (`> 2`), writes front
/// L/R channels and zeros all remaining channels. Zero heap allocations.
pub fn encode_i16_to_mix_format(src_i16: &[i16], dst_bytes: &mut [u8], fmt: LoopbackFormat) {
    let ch = fmt.channels as usize;
    if ch == 0 {
        return;
    }
    let bps = fmt.encoding.bytes_per_sample();
    let stride = ch * bps;
    let frames = (src_i16.len() / 2).min(dst_bytes.len() / stride);

    const INV_32768: f32 = 1.0 / 32_768.0;

    for f in 0..frames {
        let l = src_i16[f * 2];
        let r = src_i16[f * 2 + 1];
        let base = f * stride;
        let frame_slice = &mut dst_bytes[base..base + stride];
        if ch > 2 {
            frame_slice.fill(0);
        }
        if ch == 1 {
            let mono = ((l as i32 + r as i32) / 2) as i16;
            write_sample(&mut frame_slice[..bps], mono, INV_32768, fmt.encoding);
        } else {
            write_sample(&mut frame_slice[..bps], l, INV_32768, fmt.encoding);
            write_sample(
                &mut frame_slice[bps..2 * bps],
                r,
                INV_32768,
                fmt.encoding,
            );
        }
    }
}

#[inline]
fn write_sample(dst: &mut [u8], sample: i16, inv_32768: f32, encoding: LoopbackEncoding) {
    match encoding {
        LoopbackEncoding::Float32 => {
            dst.copy_from_slice(&(sample as f32 * inv_32768).to_le_bytes());
        }
        LoopbackEncoding::Pcm16 => {
            dst.copy_from_slice(&sample.to_le_bytes());
        }
        LoopbackEncoding::Pcm24 => {
            let v = (sample as i32) << 8;
            let bytes = v.to_le_bytes();
            dst[0] = bytes[0];
            dst[1] = bytes[1];
            dst[2] = bytes[2];
        }
        LoopbackEncoding::Pcm32 => {
            let v = (sample as i32) << 16;
            dst.copy_from_slice(&v.to_le_bytes());
        }
    }
}

#[inline]
fn ticks_to_us(ticks: i64, qpc_freq: i64) -> u64 {
    if ticks <= 0 || qpc_freq <= 0 {
        return 0;
    }
    ((ticks as i128 * 1_000_000) / qpc_freq as i128) as u64
}

struct MmcssGuard(windows::Win32::Foundation::HANDLE);

impl MmcssGuard {
    fn enter_pro_audio() -> Option<Self> {
        let mut idx = 0_u32;
        unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut idx) }
            .ok()
            .filter(|h| !h.is_invalid())
            .map(Self)
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

struct SharedSync {
    stop: OwnedHandle,
    begin: OwnedHandle,
}

impl SharedSync {
    fn new() -> Result<Self> {
        Ok(Self {
            stop: OwnedHandle(unsafe { CreateEventW(None, true, false, None)? }),
            begin: OwnedHandle(unsafe { CreateEventW(None, true, false, None)? }),
        })
    }

    fn signal_stop(&self) {
        unsafe {
            let _ = SetEvent(self.stop.0);
        }
    }

    fn signal_begin(&self) {
        unsafe {
            let _ = SetEvent(self.begin.0);
        }
    }
}

#[inline]
fn push_i16_batch(prod: &mut Producer<i16>, samples: &[i16]) -> bool {
    if samples.is_empty() {
        return true;
    }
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

#[inline]
fn pop_i16_or_zero(cons: &mut Consumer<i16>, dst: &mut [i16]) -> bool {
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

#[inline]
fn f32_to_i16(x: f32) -> i16 {
    (x * 32_768.0)
        .round()
        .clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

fn shared_capture_main(
    device_id: String,
    target_sample_rate: u32,
    mut prod: Producer<i16>,
    sync: Arc<SharedSync>,
    telemetry: TelemetrySink,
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
    let client: IAudioClient = match unsafe { device.Activate(CLSCTX_ALL, None) } {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(e.into()));
            return;
        }
    };
    let mix_raw = match unsafe { client.GetMixFormat() } {
        Ok(p) => p,
        Err(e) => {
            let _ = ready_tx.send(Err(e.into()));
            return;
        }
    };
    let _mix_guard = MixFormatGuard(mix_raw);
    let fmt = match unsafe { parse_wave_format(mix_raw) } {
        Ok(f) => f,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    if let Err(e) = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            0,
            0,
            mix_raw,
            None,
        )
    } {
        let _ = ready_tx.send(Err(e.into()));
        return;
    }

    let event = match unsafe { CreateEventW(None, false, false, None) } {
        Ok(h) => OwnedHandle(h),
        Err(e) => {
            let _ = ready_tx.send(Err(e.into()));
            return;
        }
    };
    if let Err(e) = unsafe { client.SetEventHandle(event.0) } {
        let _ = ready_tx.send(Err(e.into()));
        return;
    }
    let capture_client: IAudioCaptureClient = match unsafe { client.GetService() } {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(e.into()));
            return;
        }
    };
    let mut default_hns = 0_i64;
    let _ = unsafe { client.GetDevicePeriod(Some(&mut default_hns), None) };
    let cap_period_frames =
        ((fmt.sample_rate as f64 * default_hns.max(1) as f64 / 10_000_000.0) + 0.5).max(1.0) as u32;

    let mut resampler = (fmt.sample_rate != target_sample_rate)
        .then(|| CubicStereoResampler::new(fmt.sample_rate, target_sample_rate));
    let mut batch_buf = Vec::<i16>::with_capacity(4_096);
    let frame_bytes = (fmt.channels as usize) * fmt.encoding.bytes_per_sample();

    let _ = ready_tx.send(Ok(cap_period_frames));

    if unsafe { WaitForMultipleObjects(&[sync.stop.0, sync.begin.0], false, INIT_TIMEOUT_MS) }
        != WAIT_OBJECT_0
    {
        // WAIT_OBJECT_0 + 1 means `begin` fired; WAIT_OBJECT_0 means `stop` fired.
    } else {
        return;
    }

    if let Err(e) = unsafe { client.Start() } {
        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
            telemetry.set_state(DriverState::Invalidated);
            events.on_device_invalidated();
        }
        sync.signal_stop();
        return;
    }

    let handles = [sync.stop.0, event.0];
    let mut got_first_packet = false;
    'outer: loop {
        let wait = unsafe { WaitForMultipleObjects(&handles, false, WASAPI_WAIT_TIMEOUT_MS) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        if wait == WAIT_TIMEOUT {
            telemetry.inc_capture_overrun();
            continue;
        }

        loop {
            let pkt = match unsafe { capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) => {
                    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        telemetry.set_state(DriverState::Invalidated);
                        events.on_device_invalidated();
                    }
                    sync.signal_stop();
                    break 'outer;
                }
            };
            if pkt == 0 {
                break;
            }

            let mut data_ptr = core::ptr::null_mut();
            let mut frames_read = 0_u32;
            let mut flags = 0_u32;
            if let Err(e) = unsafe {
                capture_client.GetBuffer(&mut data_ptr, &mut frames_read, &mut flags, None, None)
            } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    telemetry.set_state(DriverState::Invalidated);
                    events.on_device_invalidated();
                }
                sync.signal_stop();
                break 'outer;
            }

            if (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0 && got_first_packet {
                telemetry.inc_capture_discontinuity();
            }
            if frames_read > 0 {
                got_first_packet = true;
            }

            batch_buf.clear();
            if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                let count = (frames_read as usize) * 2;
                let max = count.min(batch_buf.capacity());
                batch_buf.resize(max, 0);
            } else {
                let bytes = unsafe {
                    core::slice::from_raw_parts(data_ptr, (frames_read as usize) * frame_bytes)
                };
                decode_interleaved_to_stereo_f32(bytes, frames_read as usize, fmt, |l, r| {
                    if let Some(ref mut rs) = resampler {
                        rs.process_frame(l, r, |ol, or| {
                            if batch_buf.len() + 2 <= batch_buf.capacity() {
                                batch_buf.push(f32_to_i16(ol));
                                batch_buf.push(f32_to_i16(or));
                            }
                        });
                    } else if batch_buf.len() + 2 <= batch_buf.capacity() {
                        batch_buf.push(f32_to_i16(l));
                        batch_buf.push(f32_to_i16(r));
                    }
                });
            }

            if !push_i16_batch(&mut prod, &batch_buf) {
                telemetry.inc_capture_overrun();
            }

            if let Err(e) = unsafe { capture_client.ReleaseBuffer(frames_read) } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    telemetry.set_state(DriverState::Invalidated);
                    events.on_device_invalidated();
                }
                sync.signal_stop();
                break 'outer;
            }
        }
    }

    unsafe {
        let _ = client.Stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn shared_render_main<C: AudioCallback>(
    device_id: String,
    buffer_multiplier: u32,
    mut callback: C,
    mut cons: Consumer<i16>,
    sync: Arc<SharedSync>,
    telemetry: TelemetrySink,
    events: Arc<dyn StreamEvents>,
    ready_tx: mpsc::SyncSender<Result<(u32, u32)>>,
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
    let client: IAudioClient = match unsafe { device.Activate(CLSCTX_ALL, None) } {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(e.into()));
            return;
        }
    };
    let mix_raw = match unsafe { client.GetMixFormat() } {
        Ok(p) => p,
        Err(e) => {
            let _ = ready_tx.send(Err(e.into()));
            return;
        }
    };
    let _mix_guard = MixFormatGuard(mix_raw);
    let fmt = match unsafe { parse_wave_format(mix_raw) } {
        Ok(f) => f,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    if let Err(e) = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            0,
            0,
            mix_raw,
            None,
        )
    } {
        let _ = ready_tx.send(Err(e.into()));
        return;
    }

    let buffer_frames = match unsafe { client.GetBufferSize() } {
        Ok(n) if n > 0 => n,
        Ok(_) => {
            let _ = ready_tx.send(Err(EngineError::InvalidConfig(
                "shared render reported zero buffer frames".into(),
            )));
            return;
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e.into()));
            return;
        }
    };

    let mut default_hns = 0_i64;
    let _ = unsafe { client.GetDevicePeriod(Some(&mut default_hns), None) };
    let period_frames = ((fmt.sample_rate as f64 * default_hns.max(1) as f64 / 10_000_000.0) + 0.5)
        .max(1.0) as u32;
    let period_frames = period_frames.min(buffer_frames);

    let event = match unsafe { CreateEventW(None, false, false, None) } {
        Ok(h) => OwnedHandle(h),
        Err(e) => {
            let _ = ready_tx.send(Err(e.into()));
            return;
        }
    };
    if let Err(e) = unsafe { client.SetEventHandle(event.0) } {
        let _ = ready_tx.send(Err(e.into()));
        return;
    }
    let render_client: IAudioRenderClient = match unsafe { client.GetService() } {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(e.into()));
            return;
        }
    };

    let hw_samples = (period_frames as usize) * 2;
    let mult = buffer_multiplier as usize;
    let cb_frames = (period_frames as usize) * mult;
    let cb_samples = cb_frames * 2;
    let frame_bytes = (fmt.channels as usize) * fmt.encoding.bytes_per_sample();

    let mut stage_in = vec![0_i16; cb_samples];
    let mut stage_out = vec![0_i16; cb_samples];
    let mut out_fifo = vec![0_i16; cb_samples];
    let mut render_sub = vec![0_i16; hw_samples];

    let mut qpc_freq = 0_i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut qpc_freq);
    }

    let _ = ready_tx.send(Ok((fmt.sample_rate, period_frames)));

    if unsafe { WaitForMultipleObjects(&[sync.stop.0, sync.begin.0], false, INIT_TIMEOUT_MS) }
        == WAIT_OBJECT_0
    {
        return;
    }

    if let Ok(ptr) = unsafe { render_client.GetBuffer(buffer_frames) } {
        let _ = ptr;
        let _ = unsafe {
            render_client.ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
        };
    }

    if let Err(e) = unsafe { client.Start() } {
        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
            telemetry.set_state(DriverState::Invalidated);
            events.on_device_invalidated();
        }
        sync.signal_stop();
        return;
    }

    telemetry.set_state(DriverState::Running);

    let handles = [sync.stop.0, event.0];
    let mut prev_wake_qpc: Option<i64> = None;
    let mut sub_idx = 0_usize;
    let mut warmed_up = false;

    'outer: loop {
        let wait = unsafe { WaitForMultipleObjects(&handles, false, WASAPI_WAIT_TIMEOUT_MS) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        if wait == WAIT_TIMEOUT {
            telemetry.inc_render_xrun();
            continue;
        }

        let mut wake_qpc = 0_i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut wake_qpc);
        }
        let delta_us = prev_wake_qpc.map(|p| ticks_to_us(wake_qpc - p, qpc_freq));
        prev_wake_qpc = Some(wake_qpc);

        let padding = match unsafe { client.GetCurrentPadding() } {
            Ok(p) => p,
            Err(e) => {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    telemetry.set_state(DriverState::Invalidated);
                    events.on_device_invalidated();
                }
                sync.signal_stop();
                break 'outer;
            }
        };
        let mut avail = buffer_frames.saturating_sub(padding);
        let mut did_work = false;

        while avail >= period_frames {
            did_work = true;
            telemetry.record_capture_rb_frames((cons.slots() / 2) as u32);
            let slots = cons.slots();
            if slots > hw_samples * 6 {
                let to_drop = hw_samples.min(slots);
                if let Ok(chunk) = cons.read_chunk(to_drop) {
                    chunk.commit_all();
                }
                if warmed_up {
                    telemetry.inc_capture_drift_trim();
                }
            }

            let in_offset = sub_idx * hw_samples;
            let in_slice = &mut stage_in[in_offset..in_offset + hw_samples];
            let got_full = pop_i16_or_zero(&mut cons, in_slice);
            if !got_full && warmed_up {
                telemetry.inc_capture_underflow();
            }
            if got_full {
                warmed_up = true;
            }

            let (in_peak_l, in_peak_r) = stereo_peaks_i16(in_slice);
            let render_slice: &[i16] = if mult == 1 {
                callback.process(&stage_in, &mut stage_out, period_frames as usize);
                &stage_out[..hw_samples]
            } else {
                render_sub.copy_from_slice(&out_fifo[in_offset..in_offset + hw_samples]);
                sub_idx += 1;
                if sub_idx == mult {
                    sub_idx = 0;
                    callback.process(&stage_in, &mut stage_out, cb_frames);
                    std::mem::swap(&mut out_fifo, &mut stage_out);
                }
                &render_sub
            };
            let (out_peak_l, out_peak_r) = stereo_peaks_i16(render_slice);

            let ptr = match unsafe { render_client.GetBuffer(period_frames) } {
                Ok(p) => p,
                Err(e) => {
                    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        telemetry.set_state(DriverState::Invalidated);
                        events.on_device_invalidated();
                    }
                    sync.signal_stop();
                    break 'outer;
                }
            };
            let byte_len = (period_frames as usize) * frame_bytes;
            let dst = unsafe { core::slice::from_raw_parts_mut(ptr, byte_len) };
            encode_i16_to_mix_format(render_slice, dst, fmt);

            if let Err(e) = unsafe { render_client.ReleaseBuffer(period_frames, 0) } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    telemetry.set_state(DriverState::Invalidated);
                    events.on_device_invalidated();
                }
                sync.signal_stop();
                break 'outer;
            }

            telemetry.record_peaks(in_peak_l, in_peak_r, out_peak_l, out_peak_r);
            avail -= period_frames;
        }

        if did_work {
            let mut end_qpc = 0_i64;
            unsafe {
                let _ = QueryPerformanceCounter(&mut end_qpc);
            }
            telemetry.record_callback_timing(delta_us, ticks_to_us(end_qpc - wake_qpc, qpc_freq));
        }
    }

    unsafe {
        let _ = client.Stop();
    }
    telemetry.set_state(DriverState::Stopped);
}

struct SharedSession {
    sync: Arc<SharedSync>,
    capture_thread: Option<JoinHandle<()>>,
    render_thread: Option<JoinHandle<()>>,
}

impl SharedSession {
    fn shutdown(&mut self) {
        self.sync.signal_stop();
        if let Some(h) = self.capture_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.render_thread.take() {
            let _ = h.join();
        }
    }
}

/// Optional non-exclusive WASAPI Shared Mode fallback backend (10 ms on UAC1).
#[derive(Default)]
pub struct WasapiSharedBackend {
    session: Option<SharedSession>,
}

impl Drop for WasapiSharedBackend {
    fn drop(&mut self) {
        if let Some(mut s) = self.session.take() {
            s.shutdown();
        }
    }
}

impl AudioBackend for WasapiSharedBackend {
    fn start<C: AudioCallback>(
        &mut self,
        config: StreamConfig,
        callback: C,
        telemetry: TelemetrySink,
        events: Arc<dyn StreamEvents>,
    ) -> Result<StreamInfo> {
        if self.session.is_some() {
            return Err(EngineError::AlreadyRunning);
        }
        if !(MIN_BUFFER_MULTIPLIER..=MAX_BUFFER_MULTIPLIER).contains(&config.buffer_multiplier) {
            return Err(EngineError::InvalidConfig(format!(
                "buffer_multiplier must be in {}..={} (got {})",
                MIN_BUFFER_MULTIPLIER, MAX_BUFFER_MULTIPLIER, config.buffer_multiplier
            )));
        }

        let probe = probe_shared_device(&config.render_device_id)?;
        telemetry.reset_stats();
        telemetry.set_state(DriverState::Starting);

        let sync = Arc::new(SharedSync::new()?);
        let (prod, cons) = RingBuffer::<i16>::new(SHARED_RB_CAPACITY_SAMPLES);

        let (cap_tx, cap_rx) = mpsc::sync_channel::<Result<u32>>(1);
        let (ren_tx, ren_rx) = mpsc::sync_channel::<Result<(u32, u32)>>(1);

        let cap_sync = Arc::clone(&sync);
        let cap_tel = telemetry.clone();
        let cap_ev = Arc::clone(&events);
        let cap_id = config.capture_device_id;
        let cap_thread = thread::Builder::new()
            .name("uac1-shared-cap".into())
            .spawn(move || {
                shared_capture_main(
                    cap_id,
                    probe.sample_rate,
                    prod,
                    cap_sync,
                    cap_tel,
                    cap_ev,
                    cap_tx,
                );
            })?;

        let ren_sync = Arc::clone(&sync);
        let ren_tel = telemetry.clone();
        let ren_ev = Arc::clone(&events);
        let ren_id = config.render_device_id;
        let mult = config.buffer_multiplier;
        let ren_thread = thread::Builder::new()
            .name("uac1-shared-ren".into())
            .spawn(move || {
                shared_render_main(ren_id, mult, callback, cons, ren_sync, ren_tel, ren_ev, ren_tx);
            })?;

        let mut session = SharedSession {
            sync: Arc::clone(&sync),
            capture_thread: Some(cap_thread),
            render_thread: Some(ren_thread),
        };

        let cap_period = match cap_rx
            .recv()
            .map_err(|_| EngineError::InvalidConfig("shared capture thread exited".into()))?
        {
            Ok(p) => p,
            Err(e) => {
                session.shutdown();
                telemetry.set_state(DriverState::Stopped);
                return Err(e);
            }
        };
        let (sample_rate, ren_period) = match ren_rx
            .recv()
            .map_err(|_| EngineError::InvalidConfig("shared render thread exited".into()))?
        {
            Ok(v) => v,
            Err(e) => {
                session.shutdown();
                telemetry.set_state(DriverState::Stopped);
                return Err(e);
            }
        };

        let callback_frames = ren_period * config.buffer_multiplier;
        let input_latency_frames = cap_period + ren_period;
        let output_latency_frames = ren_period * config.buffer_multiplier;
        let estimated_roundtrip_ms =
            (input_latency_frames + output_latency_frames) as f64 * 1000.0 / sample_rate as f64;

        telemetry.set_stream_info(
            sample_rate,
            ren_period,
            callback_frames,
            input_latency_frames,
            output_latency_frames,
        );

        sync.signal_begin();
        self.session = Some(session);

        Ok(StreamInfo {
            sample_rate,
            hw_period_frames: ren_period,
            callback_frames,
            capture_buffer_frames: cap_period,
            render_buffer_frames: ren_period,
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
    fn encode_float32_stereo_and_pcm16_stereo() {
        let src = [16_384_i16, -8_192];
        let mut f32_bytes = [0_u8; 8];
        encode_i16_to_mix_format(
            &src,
            &mut f32_bytes,
            LoopbackFormat {
                sample_rate: 48_000,
                channels: 2,
                encoding: LoopbackEncoding::Float32,
            },
        );
        let l = f32::from_le_bytes(f32_bytes[0..4].try_into().unwrap());
        let r = f32::from_le_bytes(f32_bytes[4..8].try_into().unwrap());
        assert!((l - 0.5).abs() < 1e-6);
        assert!((r + 0.25).abs() < 1e-6);

        let mut i16_bytes = [0_u8; 4];
        encode_i16_to_mix_format(
            &src,
            &mut i16_bytes,
            LoopbackFormat {
                sample_rate: 48_000,
                channels: 2,
                encoding: LoopbackEncoding::Pcm16,
            },
        );
        assert_eq!(i16::from_le_bytes(i16_bytes[0..2].try_into().unwrap()), 16_384);
        assert_eq!(i16::from_le_bytes(i16_bytes[2..4].try_into().unwrap()), -8_192);
    }

    #[test]
    fn encode_float32_multichannel_zeros_rear_channels() {
        let src = [16_384_i16, -16_384];
        let mut bytes = [0xFF_u8; 16]; // 4 channels f32
        encode_i16_to_mix_format(
            &src,
            &mut bytes,
            LoopbackFormat {
                sample_rate: 48_000,
                channels: 4,
                encoding: LoopbackEncoding::Float32,
            },
        );
        let ch0 = f32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let ch1 = f32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let ch2 = f32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let ch3 = f32::from_le_bytes(bytes[12..16].try_into().unwrap());
        assert!((ch0 - 0.5).abs() < 1e-6);
        assert!((ch1 + 0.5).abs() < 1e-6);
        assert_eq!(ch2, 0.0);
        assert_eq!(ch3, 0.0);
    }
}
