//! Non-blocking WASAPI Shared Loopback capture worker for Practice Mode.
//!
//! Runs on a normal-priority background thread (never `"Pro Audio"`) polling
//! every 5 ms so it cannot preempt or block the 3 ms Exclusive ASIO threads,
//! works even with virtual audio cables that dislike `LOOPBACK | EVENTCALLBACK`,
//! and automatically recovers if the loopback endpoint disconnects or changes format.

use rtrb::Producer;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient, WAVE_FORMAT_PCM, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{CLSCTX_ALL, CoTaskMemFree};
use windows::Win32::System::Threading::WaitForMultipleObjects;

use crate::devices::{ComGuard, open_device_by_id};
use crate::dsp::{
    CubicStereoResampler, DriftController, LoopbackEncoding, LoopbackFormat,
    decode_interleaved_to_stereo_f32,
};
use crate::error::{EngineError, Result};
use crate::ipc::TelemetrySink;
use crate::telemetry::TelemetryBlock;

/// Fixed ring-buffer capacity in interleaved stereo `f32` samples (`8_192` frames ≈ 170 ms @ 48 kHz).
pub const LOOPBACK_RB_CAPACITY_SAMPLES: usize = 16_384;

/// Target ring-buffer fill depth (ms) maintained by the PI drift controller.
pub const LOOPBACK_TARGET_MS: f64 = 25.0;

/// Minimum buffered desktop audio (ms) before the render thread fades in playback.
pub const LOOPBACK_PRIME_MS: f64 = 18.0;

/// Polling cadence (ms) for draining WASAPI Shared Loopback packets.
const LOOPBACK_POLL_MS: u32 = 5;

/// Delay (ms) before retrying after a loopback device error or disconnect.
const LOOPBACK_RETRY_MS: u32 = 500;

/// RAII wrapper ensuring `CoTaskMemFree` is called for pointers from `GetMixFormat`.
pub(crate) struct MixFormatGuard(pub(crate) *mut WAVEFORMATEX);

impl Drop for MixFormatGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 as *const core::ffi::c_void)) };
        }
    }
}

/// Parses a `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` pointer returned by `GetMixFormat`.
///
/// # Safety
/// `wfx_ptr` must be non-null and point to a valid WASAPI mix format buffer.
pub(crate) unsafe fn parse_wave_format(wfx_ptr: *const WAVEFORMATEX) -> Result<LoopbackFormat> {
    if wfx_ptr.is_null() {
        return Err(EngineError::InvalidConfig("null mix format pointer".into()));
    }
    let wfx = unsafe { core::ptr::read_unaligned(wfx_ptr) };
    let tag = u32::from(wfx.wFormatTag);
    let channels = wfx.nChannels;
    let sample_rate = wfx.nSamplesPerSec;
    let bits = wfx.wBitsPerSample;

    let encoding = if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
        LoopbackEncoding::Float32
    } else if tag == WAVE_FORMAT_PCM {
        pcm_encoding_from_bits(bits)?
    } else if tag == WAVE_FORMAT_EXTENSIBLE && wfx.cbSize >= 22 {
        let ext = unsafe { core::ptr::read_unaligned(wfx_ptr as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            LoopbackEncoding::Float32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            pcm_encoding_from_bits(bits)?
        } else {
            return Err(EngineError::UnsupportedFormat {
                device: "loopback".into(),
                sample_rate,
                detail: format!("unsupported extensible subformat {sub:?} ({bits}-bit)"),
            });
        }
    } else {
        return Err(EngineError::UnsupportedFormat {
            device: "loopback".into(),
            sample_rate,
            detail: format!("unsupported mix format tag={tag} bits={bits}"),
        });
    };

    if channels == 0 || sample_rate == 0 {
        return Err(EngineError::InvalidConfig(
            "loopback mix format reported zero channels or sample rate".into(),
        ));
    }

    Ok(LoopbackFormat {
        sample_rate,
        channels,
        encoding,
    })
}

fn pcm_encoding_from_bits(bits: u16) -> Result<LoopbackEncoding> {
    match bits {
        16 => Ok(LoopbackEncoding::Pcm16),
        24 => Ok(LoopbackEncoding::Pcm24),
        32 => Ok(LoopbackEncoding::Pcm32),
        _ => Err(EngineError::InvalidConfig(format!(
            "unsupported loopback PCM bit depth: {bits}"
        ))),
    }
}

#[inline]
fn push_f32_batch(prod: &mut Producer<f32>, samples: &[f32]) -> bool {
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

fn run_loopback_session(
    device_id: &str,
    target_sample_rate: u32,
    stop_event: HANDLE,
    prod: &mut Producer<f32>,
    telemetry: &TelemetryBlock,
    batch_buf: &mut Vec<f32>,
) -> Result<()> {
    let device = open_device_by_id(device_id)?;
    let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };

    let mix_fmt_raw = unsafe { audio_client.GetMixFormat()? };
    let _mix_guard = MixFormatGuard(mix_fmt_raw);
    let fmt = unsafe { parse_wave_format(mix_fmt_raw)? };

    // 100 ms shared loopback buffer (hnsPeriodicity must be 0 in shared mode).
    unsafe {
        audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            1_000_000,
            0,
            mix_fmt_raw,
            None,
        )?;
    }

    let capture_client: IAudioCaptureClient = unsafe { audio_client.GetService()? };
    unsafe {
        audio_client.Start()?;
    }
    telemetry.set_mix_in_active(true);

    let target_frames = (target_sample_rate as f64 * LOOPBACK_TARGET_MS / 1000.0).max(256.0);
    let mut resampler = CubicStereoResampler::new(fmt.sample_rate, target_sample_rate);
    let mut drift = DriftController::new(target_frames);
    let frame_bytes = (fmt.channels as usize) * fmt.encoding.bytes_per_sample();

    let result = 'poll: loop {
        let wait = unsafe { WaitForMultipleObjects(&[stop_event], false, LOOPBACK_POLL_MS) };
        if wait == WAIT_OBJECT_0 {
            break 'poll Ok(());
        }

        loop {
            let packet_frames = match unsafe { capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) => {
                    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        break 'poll Err(EngineError::DeviceInvalidated);
                    }
                    break 'poll Err(e.into());
                }
            };
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = core::ptr::null_mut();
            let mut frames_read: u32 = 0;
            let mut flags: u32 = 0;
            if let Err(e) = unsafe {
                capture_client.GetBuffer(&mut data_ptr, &mut frames_read, &mut flags, None, None)
            } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    break 'poll Err(EngineError::DeviceInvalidated);
                }
                break 'poll Err(e.into());
            }

            let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
            let mut overflowed = false;

            if !silent && frames_read > 0 {
                let fill_frames = LOOPBACK_RB_CAPACITY_SAMPLES.saturating_sub(prod.slots()) / 2;
                let adj = drift.update(fill_frames);
                resampler.set_drift_adjustment(adj);

                let byte_len = (frames_read as usize) * frame_bytes;
                let bytes = unsafe { core::slice::from_raw_parts(data_ptr, byte_len) };

                batch_buf.clear();
                decode_interleaved_to_stereo_f32(bytes, frames_read as usize, fmt, |l, r| {
                    resampler.process_frame(l, r, |ol, or| {
                        batch_buf.push(ol);
                        batch_buf.push(or);
                    });
                });

                if !push_f32_batch(prod, batch_buf) {
                    overflowed = true;
                }
            }

            if let Err(e) = unsafe { capture_client.ReleaseBuffer(frames_read) } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    break 'poll Err(EngineError::DeviceInvalidated);
                }
                break 'poll Err(e.into());
            }

            if overflowed {
                telemetry.inc_loopback_xrun();
            }
        }
    };

    unsafe {
        let _ = audio_client.Stop();
    }
    telemetry.set_mix_in_active(false);
    result
}

/// Entry point for the background `uac1-loopback` worker thread.
pub(crate) fn loopback_thread_main(
    device_id: String,
    target_sample_rate: u32,
    stop_event: HANDLE,
    mut prod: Producer<f32>,
    telemetry: TelemetrySink,
) {
    let Ok(_com) = ComGuard::init_mta() else {
        telemetry.set_mix_in_active(false);
        return;
    };

    let mut batch_buf = Vec::with_capacity(4_096);

    loop {
        if unsafe { WaitForMultipleObjects(&[stop_event], false, 0) } == WAIT_OBJECT_0 {
            break;
        }

        let _ = run_loopback_session(
            &device_id,
            target_sample_rate,
            stop_event,
            &mut prod,
            &telemetry,
            &mut batch_buf,
        );

        let wait = unsafe { WaitForMultipleObjects(&[stop_event], false, LOOPBACK_RETRY_MS) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
    }

    telemetry.set_mix_in_active(false);
}
