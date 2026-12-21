//! Core `IASIO` driver state machine bridging `uac1-engine` to an ASIO host.
//!
//! Designed for deadlock-free compatibility with Ableton Live and other DAWs:
//! - `outputReady()` and `getSamplePosition()` are 100% lock-free (safe to call
//!   from inside `bufferSwitchTimeInfo` or concurrently during `stop()`).
//! - Arbitrary valid channel subsets (`0..=2` inputs, `0..=2` outputs, any order)
//!   are supported in `createBuffers`.
//! - Pinned `Box<[i32]>` double buffers keep host pointers stable until
//!   `disposeBuffers()` runs strictly AFTER both audio threads are joined.
//! - `kAsioResetRequest` is always dispatched off the audio thread and guarded
//!   against stale host callback pointers.

use std::ffi::{c_char, c_void};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use uac1_engine::config::{MAX_BUFFER_MULTIPLIER, MIN_BUFFER_MULTIPLIER};
use uac1_engine::{
    AudioBackend, AudioCallback, DriverConfig, EndpointFlow, EngineMode, MixInStreamConfig,
    OwnedHandle, StreamConfig, StreamEvents, StreamInfo, TelemetrySink, WasapiExclusiveBackend,
    WasapiSharedBackend, create_config_changed_event, probe_exclusive_period_frames,
    probe_shared_device, resolve_endpoint,
};
use windows::Win32::Foundation::{HMODULE, WAIT_OBJECT_0};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};

use crate::asio_abi::{
    ASE_HW_MALFUNCTION, ASE_INVALID_MODE, ASE_INVALID_PARAMETER, ASE_NO_CLOCK, ASE_NOT_PRESENT,
    ASE_OK, ASIO_FALSE, ASIO_TRUE, ASIOST_INT32_LSB, AsioBool, AsioBufferInfo, AsioCallbacks,
    AsioChannelInfo, AsioClockSource, AsioError, AsioInt64, AsioSampleRate, AsioSamples, AsioTime,
    AsioTimeStamp, K_ASIO_RESET_REQUEST, K_ASIO_SELECTOR_SUPPORTED, K_ASIO_SUPPORTS_TIME_INFO,
    K_SAMPLE_POSITION_VALID, K_SAMPLE_RATE_VALID, K_SPEED_VALID, K_SYSTEM_TIME_VALID,
    asio_i32_to_i16, i16_to_asio_i32, write_cstr_truncated,
};

pub const DRIVER_NAME: &str = "UAC1 ASIO";
pub const DRIVER_VERSION: i32 = 1;
const NUM_INPUT_CHANNELS: usize = 2;
const NUM_OUTPUT_CHANNELS: usize = 2;
const INPUT_NAMES: [&str; NUM_INPUT_CHANNELS] = ["UM2 In 1 (Mic/Line)", "UM2 In 2 (Inst)"];
const OUTPUT_NAMES: [&str; NUM_OUTPUT_CHANNELS] = ["UM2 Out 1 (L)", "UM2 Out 2 (R)"];
const CLOCK_NAME: &str = "Internal (UM2 USB)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriverPhase {
    Unloaded,
    Initialized,
    Prepared,
    Running,
}

/// Lock-free position & timestamp state shared between the audio thread and
/// `getSamplePosition()` / `outputReady()`.
struct SharedPosition {
    sample_position: AtomicU64,
    system_time_ns: AtomicU64,
    is_running: AtomicBool,
    qpc_freq: i64,
}

impl SharedPosition {
    fn new() -> Self {
        let mut qpc_freq: i64 = 0;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut qpc_freq);
        }
        Self {
            sample_position: AtomicU64::new(0),
            system_time_ns: AtomicU64::new(0),
            is_running: AtomicBool::new(false),
            qpc_freq,
        }
    }

    #[inline]
    fn now_ns(&self) -> u64 {
        if self.qpc_freq <= 0 {
            return 0;
        }
        let mut ticks: i64 = 0;
        unsafe {
            let _ = QueryPerformanceCounter(&mut ticks);
        }
        if ticks <= 0 {
            return 0;
        }
        ((ticks as i128 * 1_000_000_000) / self.qpc_freq as i128) as u64
    }
}

enum ActiveBackend {
    Exclusive(WasapiExclusiveBackend),
    Shared(WasapiSharedBackend),
}

impl ActiveBackend {
    fn start<C: AudioCallback>(
        &mut self,
        config: StreamConfig,
        callback: C,
        telemetry: TelemetrySink,
        events: Arc<dyn StreamEvents>,
    ) -> uac1_engine::Result<StreamInfo> {
        match self {
            Self::Exclusive(b) => b.start(config, callback, telemetry, events),
            Self::Shared(b) => b.start(config, callback, telemetry, events),
        }
    }

    fn stop(&mut self) -> uac1_engine::Result<()> {
        match self {
            Self::Exclusive(b) => b.stop(),
            Self::Shared(b) => b.stop(),
        }
    }
}

struct ConfigWatcher {
    stop_event: Arc<OwnedHandle>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ConfigWatcher {
    fn spawn(callbacks: AsioCallbacks, reset_guard: Arc<AtomicBool>) -> Option<Self> {
        let stop_raw = unsafe { CreateEventW(None, true, false, None) }.ok()?;
        let stop_event = Arc::new(OwnedHandle(stop_raw));
        let cfg_event = create_config_changed_event().ok()?;

        let stop_wait = Arc::clone(&stop_event);
        let msg_cb = callbacks.asio_message;
        let thread = thread::Builder::new()
            .name("uac1-asio-cfgwatch".into())
            .spawn(move || {
                let stop_wait = stop_wait;
                let cfg_event = cfg_event;
                let handles = [stop_wait.0, cfg_event.0];
                loop {
                    let wait = unsafe { WaitForMultipleObjects(&handles, false, u32::MAX) };
                    if wait == WAIT_OBJECT_0 {
                        break;
                    }
                    if reset_guard.load(Ordering::Acquire)
                        && let Some(cb) = msg_cb
                    {
                        unsafe {
                            cb(
                                K_ASIO_RESET_REQUEST,
                                0,
                                core::ptr::null_mut(),
                                core::ptr::null_mut(),
                            );
                        }
                    }
                }
            })
            .ok()?;

        Some(Self {
            stop_event,
            thread: Some(thread),
        })
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop_event.0);
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

/// Heap-pinned double buffers for up to 2 input + 2 output `ASIOSTInt32LSB` channels.
struct PreparedBuffers {
    buffer_multiplier: u32,
    in_bufs: [Option<[Box<[i32]>; 2]>; NUM_INPUT_CHANNELS],
    out_bufs: [Option<[Box<[i32]>; 2]>; NUM_OUTPUT_CHANNELS],
    callbacks: AsioCallbacks,
    use_time_info: bool,
    reset_guard: Arc<AtomicBool>,
    _cfg_watcher: Option<ConfigWatcher>,
}

impl PreparedBuffers {
    fn in_ptrs(&self) -> [Option<[*mut i32; 2]>; NUM_INPUT_CHANNELS] {
        [
            self.in_bufs[0]
                .as_ref()
                .map(|pair| [pair[0].as_ptr() as *mut i32, pair[1].as_ptr() as *mut i32]),
            self.in_bufs[1]
                .as_ref()
                .map(|pair| [pair[0].as_ptr() as *mut i32, pair[1].as_ptr() as *mut i32]),
        ]
    }

    fn out_ptrs(&self) -> [Option<[*mut i32; 2]>; NUM_OUTPUT_CHANNELS] {
        [
            self.out_bufs[0]
                .as_ref()
                .map(|pair| [pair[0].as_ptr() as *mut i32, pair[1].as_ptr() as *mut i32]),
            self.out_bufs[1]
                .as_ref()
                .map(|pair| [pair[0].as_ptr() as *mut i32, pair[1].as_ptr() as *mut i32]),
        ]
    }
}

impl Drop for PreparedBuffers {
    fn drop(&mut self) {
        // Ensure no off-thread reset notification calls into freed host callbacks.
        self.reset_guard.store(false, Ordering::Release);
    }
}

/// Real-time audio callback moved into `WasapiExclusiveBackend::start()`.
///
/// Safety invariant: `in_ptrs` and `out_ptrs` reference heap-allocated
/// `Box<[i32]>` slices owned by `PreparedBuffers`. `AsioDriver` guarantees
/// `backend.stop()` joins all worker threads strictly before `PreparedBuffers`
/// is dropped or replaced.
struct AsioAudioCallback {
    in_ptrs: [Option<[*mut i32; 2]>; NUM_INPUT_CHANNELS],
    out_ptrs: [Option<[*mut i32; 2]>; NUM_OUTPUT_CHANNELS],
    callbacks: AsioCallbacks,
    use_time_info: bool,
    sample_rate: f64,
    toggle: i32,
    sample_pos: u64,
    shared_pos: Arc<SharedPosition>,
}

// Safety: Exclusive ownership of buffer writes/reads stays on the single
// `uac1-render` audio thread; `PreparedBuffers` keeps allocations alive until
// after the audio thread joins.
unsafe impl Send for AsioAudioCallback {}

impl AudioCallback for AsioAudioCallback {
    #[inline]
    fn process(&mut self, input_i16: &[i16], output_i16: &mut [i16], frames: usize) {
        let idx = self.toggle as usize;

        // 1. De-interleave UM2 16-bit stereo PCM into active ASIOSTInt32LSB input buffers.
        if let Some(ptrs) = self.in_ptrs[0] {
            let dst = unsafe { core::slice::from_raw_parts_mut(ptrs[idx], frames) };
            for (i, d) in dst.iter_mut().enumerate() {
                *d = i16_to_asio_i32(input_i16[i * 2]);
            }
        }
        if let Some(ptrs) = self.in_ptrs[1] {
            let dst = unsafe { core::slice::from_raw_parts_mut(ptrs[idx], frames) };
            for (i, d) in dst.iter_mut().enumerate() {
                *d = i16_to_asio_i32(input_i16[i * 2 + 1]);
            }
        }

        // 2. Zero active output buffers before handing control to the DAW.
        for ptr_pair in self.out_ptrs.iter().flatten() {
            let dst = unsafe { core::slice::from_raw_parts_mut(ptr_pair[idx], frames) };
            dst.fill(0);
        }

        // 3. Publish monotonic sample position & QPC nanosecond timestamp lock-free.
        let now_ns = self.shared_pos.now_ns();
        self.shared_pos
            .sample_position
            .store(self.sample_pos, Ordering::Relaxed);
        self.shared_pos
            .system_time_ns
            .store(now_ns, Ordering::Relaxed);

        // 4. Invoke host callback (`bufferSwitchTimeInfo` preferred when negotiated).
        if self.use_time_info
            && let Some(cb) = self.callbacks.buffer_switch_time_info
        {
            let mut time = AsioTime::default();
            time.time_info.speed = 1.0;
            time.time_info.system_time = AsioInt64::from_u64(now_ns);
            time.time_info.sample_position = AsioInt64::from_u64(self.sample_pos);
            time.time_info.sample_rate = self.sample_rate;
            time.time_info.flags = K_SYSTEM_TIME_VALID
                | K_SAMPLE_POSITION_VALID
                | K_SAMPLE_RATE_VALID
                | K_SPEED_VALID;
            unsafe {
                cb(&mut time, self.toggle, ASIO_TRUE);
            }
        } else if let Some(cb) = self.callbacks.buffer_switch {
            unsafe {
                cb(self.toggle, ASIO_TRUE);
            }
        }

        // 5. Interleave active ASIOSTInt32LSB output buffers back to UM2 16-bit stereo PCM.
        let out_l = self.out_ptrs[0]
            .map(|ptrs| unsafe { core::slice::from_raw_parts(ptrs[idx], frames) });
        let out_r = self.out_ptrs[1]
            .map(|ptrs| unsafe { core::slice::from_raw_parts(ptrs[idx], frames) });

        for (i, frame) in output_i16[..frames * 2].as_chunks_mut::<2>().0.iter_mut().enumerate() {
            frame[0] = out_l.map_or(0, |ch| asio_i32_to_i16(ch[i]));
            frame[1] = out_r.map_or(0, |ch| asio_i32_to_i16(ch[i]));
        }

        self.sample_pos = self.sample_pos.wrapping_add(frames as u64);
        self.toggle = 1 - self.toggle;
    }
}

/// Dispatches `kAsioResetRequest` off the audio thread if the device invalidates.
struct AsioStreamEvents {
    callbacks: AsioCallbacks,
    reset_guard: Arc<AtomicBool>,
    reset_sent: AtomicBool,
}

impl StreamEvents for AsioStreamEvents {
    fn on_device_invalidated(&self) {
        if self
            .reset_sent
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let guard = Arc::clone(&self.reset_guard);
        let msg_cb = self.callbacks.asio_message;
        let _ = thread::Builder::new()
            .name("uac1-asio-reset".into())
            .spawn(move || {
                if guard.load(Ordering::Acquire)
                    && let Some(cb) = msg_cb
                {
                    unsafe {
                        cb(K_ASIO_RESET_REQUEST, 0, core::ptr::null_mut(), core::ptr::null_mut());
                    }
                }
            });
    }
}

struct DriverInner {
    phase: DriverPhase,
    config: DriverConfig,
    capture_device_id: String,
    render_device_id: String,
    loopback_device_id: Option<String>,
    sample_rate: u32,
    hw_period_frames: u32,
    input_latency_frames: i32,
    output_latency_frames: i32,
    last_error: String,
    prepared: Option<PreparedBuffers>,
    backend: Option<ActiveBackend>,
    telemetry: TelemetrySink,
}

impl DriverInner {
    fn new() -> Self {
        Self {
            phase: DriverPhase::Unloaded,
            config: DriverConfig::default(),
            capture_device_id: String::new(),
            render_device_id: String::new(),
            loopback_device_id: None,
            sample_rate: 48_000,
            hw_period_frames: 144,
            input_latency_frames: 216,
            output_latency_frames: 144,
            last_error: String::new(),
            prepared: None,
            backend: Some(ActiveBackend::Exclusive(WasapiExclusiveBackend::default())),
            telemetry: TelemetrySink::shared_or_local(),
        }
    }

    fn set_error(&mut self, msg: impl Into<String>) {
        self.last_error = msg.into();
    }

    fn update_default_latencies(&mut self, buffer_multiplier: u32) {
        let hw = self.hw_period_frames as i32;
        self.input_latency_frames = hw + (hw / 2);
        self.output_latency_frames = hw * (buffer_multiplier as i32);
    }
}

/// Safe Rust implementation of the `IASIO` driver methods.
pub struct AsioDriver {
    inner: Mutex<DriverInner>,
    shared_pos: Arc<SharedPosition>,
}

impl Default for AsioDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl AsioDriver {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(DriverInner::new()),
            shared_pos: Arc::new(SharedPosition::new()),
        }
    }

    pub fn init(&self, _sys_handle: *mut c_void) -> AsioBool {
        let Ok(mut inner) = self.inner.lock() else {
            return ASIO_FALSE;
        };
        if inner.phase != DriverPhase::Unloaded {
            return ASIO_TRUE;
        }

        let config = DriverConfig::load_from(&DriverConfig::default_path());
        let cap_ep = match resolve_endpoint(EndpointFlow::Capture, config.input_device_id.as_deref())
        {
            Ok(ep) => ep,
            Err(e) => {
                inner.set_error(e.to_string());
                return ASIO_FALSE;
            }
        };
        let ren_ep =
            match resolve_endpoint(EndpointFlow::Render, config.output_device_id.as_deref()) {
                Ok(ep) => ep,
                Err(e) => {
                    inner.set_error(e.to_string());
                    return ASIO_FALSE;
                }
            };

        let (sample_rate, hw_period_frames, backend) = match config.mode {
            EngineMode::Exclusive => {
                let rate = config.sample_rate;
                let frames = match probe_exclusive_period_frames(&ren_ep.id, rate) {
                    Ok(frames) => frames,
                    Err(e) => {
                        inner.set_error(format!(
                            "failed to probe Exclusive period on '{}' at {rate} Hz: {e}",
                            ren_ep.friendly_name
                        ));
                        return ASIO_FALSE;
                    }
                };
                (
                    rate,
                    frames,
                    ActiveBackend::Exclusive(WasapiExclusiveBackend::default()),
                )
            }
            EngineMode::Shared => {
                let probe = match probe_shared_device(&ren_ep.id) {
                    Ok(p) => p,
                    Err(e) => {
                        inner.set_error(format!(
                            "failed to probe Shared format on '{}': {e}",
                            ren_ep.friendly_name
                        ));
                        return ASIO_FALSE;
                    }
                };
                (
                    probe.sample_rate,
                    probe.period_frames,
                    ActiveBackend::Shared(WasapiSharedBackend::default()),
                )
            }
        };

        // Optional Practice Mode loopback mix-in (Exclusive mode only):
        // degrade gracefully if device is missing so the DAW always opens cleanly.
        let loopback_device_id = if config.mode == EngineMode::Exclusive && config.mix_in.enabled {
            config
                .mix_in
                .loopback_device_id
                .as_deref()
                .and_then(|filter| resolve_endpoint(EndpointFlow::Render, Some(filter)).ok())
                .filter(|ep| !ep.id.eq_ignore_ascii_case(&ren_ep.id))
                .map(|ep| ep.id)
        } else {
            None
        };

        let mult = config.buffer_multiplier;
        let mode = config.mode;
        inner.capture_device_id = cap_ep.id;
        inner.render_device_id = ren_ep.id;
        inner.loopback_device_id = loopback_device_id;
        inner.sample_rate = sample_rate;
        inner.hw_period_frames = hw_period_frames;
        inner.config = config;
        inner.backend = Some(backend);
        inner.telemetry.set_active_mode(mode);
        inner.update_default_latencies(mult);
        inner.last_error.clear();
        inner.phase = DriverPhase::Initialized;
        ASIO_TRUE
    }

    /// Writes the driver name (max 31 chars + NUL) into `name`.
    ///
    /// # Safety
    /// `name` must be valid for writes of 32 bytes.
    pub unsafe fn get_driver_name(&self, name: *mut c_char) {
        unsafe { write_cstr_truncated(name as *mut u8, 32, DRIVER_NAME) };
    }

    pub fn get_driver_version(&self) -> i32 {
        DRIVER_VERSION
    }

    /// Writes the last error message (max 123 chars + NUL) into `string`.
    ///
    /// # Safety
    /// `string` must be valid for writes of 124 bytes.
    pub unsafe fn get_error_message(&self, string: *mut c_char) {
        let msg = self
            .inner
            .lock()
            .map(|g| g.last_error.clone())
            .unwrap_or_default();
        unsafe { write_cstr_truncated(string as *mut u8, 124, &msg) };
    }

    /// Returns active input and output channel counts.
    ///
    /// # Safety
    /// Non-null pointers must be valid for aligned `i32` writes.
    pub unsafe fn get_channels(
        &self,
        num_input_channels: *mut i32,
        num_output_channels: *mut i32,
    ) -> AsioError {
        if num_input_channels.is_null() || num_output_channels.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let Ok(inner) = self.inner.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        if inner.phase == DriverPhase::Unloaded {
            return ASE_NOT_PRESENT;
        }
        unsafe {
            *num_input_channels = NUM_INPUT_CHANNELS as i32;
            *num_output_channels = NUM_OUTPUT_CHANNELS as i32;
        }
        ASE_OK
    }

    /// Returns reported input and output latencies in sample frames.
    ///
    /// # Safety
    /// Non-null pointers must be valid for aligned `i32` writes.
    pub unsafe fn get_latencies(
        &self,
        input_latency: *mut i32,
        output_latency: *mut i32,
    ) -> AsioError {
        if input_latency.is_null() || output_latency.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let Ok(inner) = self.inner.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        if inner.phase == DriverPhase::Unloaded {
            return ASE_NOT_PRESENT;
        }
        unsafe {
            *input_latency = inner.input_latency_frames;
            *output_latency = inner.output_latency_frames;
        }
        ASE_OK
    }

    /// Returns supported buffer sizes (`min`, `max`, `preferred`, `granularity`).
    ///
    /// # Safety
    /// Non-null pointers must be valid for aligned `i32` writes.
    pub unsafe fn get_buffer_size(
        &self,
        min_size: *mut i32,
        max_size: *mut i32,
        preferred_size: *mut i32,
        granularity: *mut i32,
    ) -> AsioError {
        if min_size.is_null()
            || max_size.is_null()
            || preferred_size.is_null()
            || granularity.is_null()
        {
            return ASE_INVALID_PARAMETER;
        }
        let Ok(inner) = self.inner.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        if inner.phase == DriverPhase::Unloaded {
            return ASE_NOT_PRESENT;
        }
        let hw = inner.hw_period_frames as i32;
        unsafe {
            *min_size = hw * MIN_BUFFER_MULTIPLIER as i32;
            *max_size = hw * MAX_BUFFER_MULTIPLIER as i32;
            *preferred_size = hw * inner.config.buffer_multiplier as i32;
            *granularity = hw;
        }
        ASE_OK
    }

    pub fn can_sample_rate(&self, sample_rate: AsioSampleRate) -> AsioError {
        let Ok(inner) = self.inner.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        if inner.phase == DriverPhase::Unloaded {
            return ASE_NOT_PRESENT;
        }
        match inner.config.mode {
            EngineMode::Exclusive => {
                if parse_supported_rate(sample_rate).is_some() {
                    ASE_OK
                } else {
                    ASE_NO_CLOCK
                }
            }
            EngineMode::Shared => {
                if (sample_rate - inner.sample_rate as f64).abs() <= 0.5 {
                    ASE_OK
                } else {
                    ASE_NO_CLOCK
                }
            }
        }
    }

    /// Returns the active sample rate in Hz.
    ///
    /// # Safety
    /// Non-null `sample_rate` must be valid for an aligned `f64` write.
    pub unsafe fn get_sample_rate(&self, sample_rate: *mut AsioSampleRate) -> AsioError {
        if sample_rate.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let Ok(inner) = self.inner.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        if inner.phase == DriverPhase::Unloaded {
            return ASE_NOT_PRESENT;
        }
        unsafe {
            *sample_rate = inner.sample_rate as f64;
        }
        ASE_OK
    }

    pub fn set_sample_rate(&self, sample_rate: AsioSampleRate) -> AsioError {
        let Some(new_rate) = parse_supported_rate(sample_rate) else {
            return ASE_NO_CLOCK;
        };
        let Ok(mut inner) = self.inner.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        if inner.phase == DriverPhase::Unloaded {
            return ASE_NOT_PRESENT;
        }
        if inner.phase == DriverPhase::Running {
            return ASE_INVALID_MODE;
        }
        if inner.config.mode == EngineMode::Shared {
            return if (sample_rate - inner.sample_rate as f64).abs() <= 0.5 {
                ASE_OK
            } else {
                ASE_NO_CLOCK
            };
        }
        if new_rate == inner.sample_rate {
            return ASE_OK;
        }

        let hw_period_frames = match probe_exclusive_period_frames(&inner.render_device_id, new_rate)
        {
            Ok(frames) => frames,
            Err(e) => {
                inner.set_error(format!(
                    "failed to probe Exclusive period at {new_rate} Hz: {e}"
                ));
                return ASE_NO_CLOCK;
            }
        };

        let mult = inner.config.buffer_multiplier;
        inner.sample_rate = new_rate;
        inner.hw_period_frames = hw_period_frames;
        inner.update_default_latencies(mult);
        ASE_OK
    }

    /// Enumerates available clock sources into `clocks`.
    ///
    /// # Safety
    /// `clocks` and `num_sources` must be valid for reads/writes when non-null.
    pub unsafe fn get_clock_sources(
        &self,
        clocks: *mut AsioClockSource,
        num_sources: *mut i32,
    ) -> AsioError {
        if clocks.is_null() || num_sources.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let Ok(inner) = self.inner.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        if inner.phase == DriverPhase::Unloaded {
            return ASE_NOT_PRESENT;
        }
        let max_sources = unsafe { *num_sources };
        if max_sources < 1 {
            return ASE_INVALID_PARAMETER;
        }
        unsafe {
            let mut src = AsioClockSource {
                index: 0,
                associated_channel: -1,
                associated_group: -1,
                is_current_source: ASIO_TRUE,
                name: [0; 32],
            };
            write_cstr_truncated(src.name.as_mut_ptr(), 32, CLOCK_NAME);
            *clocks = src;
            *num_sources = 1;
        }
        ASE_OK
    }

    pub fn set_clock_source(&self, reference: i32) -> AsioError {
        if reference == 0 {
            ASE_OK
        } else {
            ASE_INVALID_PARAMETER
        }
    }

    /// Lock-free sample position and nanosecond timestamp query.
    ///
    /// # Safety
    /// Non-null `s_pos` and `t_stamp` must be valid for writes of [`AsioInt64`].
    pub unsafe fn get_sample_position(
        &self,
        s_pos: *mut AsioSamples,
        t_stamp: *mut AsioTimeStamp,
    ) -> AsioError {
        if s_pos.is_null() || t_stamp.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        if !self.shared_pos.is_running.load(Ordering::Acquire) {
            unsafe {
                *s_pos = AsioInt64::default();
                *t_stamp = AsioInt64::default();
            }
            return ASE_OK;
        }
        let pos = self.shared_pos.sample_position.load(Ordering::Relaxed);
        let ns = self.shared_pos.system_time_ns.load(Ordering::Relaxed);
        unsafe {
            *s_pos = AsioInt64::from_u64(pos);
            *t_stamp = AsioInt64::from_u64(ns);
        }
        ASE_OK
    }

    /// Populates metadata for the channel identified by `info.channel` and `info.is_input`.
    ///
    /// # Safety
    /// Non-null `info` must be valid for reads and writes of [`AsioChannelInfo`].
    pub unsafe fn get_channel_info(&self, info: *mut AsioChannelInfo) -> AsioError {
        if info.is_null() {
            return ASE_INVALID_PARAMETER;
        }
        let Ok(inner) = self.inner.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        if inner.phase == DriverPhase::Unloaded {
            return ASE_NOT_PRESENT;
        }

        let (channel, is_input) = unsafe { ((*info).channel, (*info).is_input != ASIO_FALSE) };
        if channel < 0 {
            return ASE_INVALID_PARAMETER;
        }
        let ch = channel as usize;

        let (name, is_active) = if is_input {
            if ch >= NUM_INPUT_CHANNELS {
                return ASE_INVALID_PARAMETER;
            }
            let active = inner
                .prepared
                .as_ref()
                .is_some_and(|p| p.in_bufs[ch].is_some());
            (INPUT_NAMES[ch], active)
        } else {
            if ch >= NUM_OUTPUT_CHANNELS {
                return ASE_INVALID_PARAMETER;
            }
            let active = inner
                .prepared
                .as_ref()
                .is_some_and(|p| p.out_bufs[ch].is_some());
            (OUTPUT_NAMES[ch], active)
        };

        unsafe {
            let out = AsioChannelInfo {
                channel,
                is_input: if is_input { ASIO_TRUE } else { ASIO_FALSE },
                is_active: if is_active { ASIO_TRUE } else { ASIO_FALSE },
                channel_group: 0,
                sample_type: ASIOST_INT32_LSB,
                name: [0; 32],
            };
            *info = out;
            write_cstr_truncated(core::ptr::addr_of_mut!((*info).name) as *mut u8, 32, name);
        }
        ASE_OK
    }

    /// Allocates pinned double buffers for the requested channel subset.
    ///
    /// # Safety
    /// `buffer_infos` must point to `num_channels` valid [`AsioBufferInfo`] entries,
    /// and `callbacks` must remain valid until `dispose_buffers` returns.
    pub unsafe fn create_buffers(
        &self,
        buffer_infos: *mut AsioBufferInfo,
        num_channels: i32,
        buffer_size: i32,
        callbacks: *const AsioCallbacks,
    ) -> AsioError {
        if buffer_infos.is_null() || callbacks.is_null() || num_channels < 0 || buffer_size <= 0 {
            return ASE_INVALID_PARAMETER;
        }

        let Ok(mut inner) = self.inner.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        if inner.phase != DriverPhase::Initialized {
            return ASE_INVALID_MODE;
        }

        let hw = inner.hw_period_frames as usize;
        let requested = buffer_size as usize;
        if hw == 0 || !requested.is_multiple_of(hw) {
            inner.set_error(format!(
                "invalid buffer size {requested}; must be 1..={MAX_BUFFER_MULTIPLIER}x {hw}"
            ));
            return ASE_INVALID_PARAMETER;
        }
        let mult = (requested / hw) as u32;
        if !(MIN_BUFFER_MULTIPLIER..=MAX_BUFFER_MULTIPLIER).contains(&mult) {
            inner.set_error(format!(
                "invalid buffer size {requested}; must be 1..={MAX_BUFFER_MULTIPLIER}x {hw}"
            ));
            return ASE_INVALID_PARAMETER;
        }

        let mut in_bufs: [Option<[Box<[i32]>; 2]>; NUM_INPUT_CHANNELS] = [None, None];
        let mut out_bufs: [Option<[Box<[i32]>; 2]>; NUM_OUTPUT_CHANNELS] = [None, None];

        // Validate every descriptor before mutating host output pointers.
        for i in 0..num_channels as usize {
            let info = unsafe { core::ptr::read_unaligned(buffer_infos.add(i)) };
            let is_input = info.is_input != ASIO_FALSE;
            if info.channel_num < 0 {
                return ASE_INVALID_PARAMETER;
            }
            let ch = info.channel_num as usize;
            if is_input {
                if ch >= NUM_INPUT_CHANNELS || in_bufs[ch].is_some() {
                    return ASE_INVALID_PARAMETER;
                }
                in_bufs[ch] = Some([
                    vec![0_i32; requested].into_boxed_slice(),
                    vec![0_i32; requested].into_boxed_slice(),
                ]);
            } else {
                if ch >= NUM_OUTPUT_CHANNELS || out_bufs[ch].is_some() {
                    return ASE_INVALID_PARAMETER;
                }
                out_bufs[ch] = Some([
                    vec![0_i32; requested].into_boxed_slice(),
                    vec![0_i32; requested].into_boxed_slice(),
                ]);
            }
        }

        // Write stable heap buffer pointers back into caller's `AsioBufferInfo` array.
        for i in 0..num_channels as usize {
            let mut info = unsafe { core::ptr::read_unaligned(buffer_infos.add(i)) };
            let is_input = info.is_input != ASIO_FALSE;
            let ch = info.channel_num as usize;
            let pair = if is_input {
                in_bufs[ch].as_ref().unwrap()
            } else {
                out_bufs[ch].as_ref().unwrap()
            };
            info.buffers[0] = pair[0].as_ptr() as *mut c_void;
            info.buffers[1] = pair[1].as_ptr() as *mut c_void;
            unsafe { core::ptr::write_unaligned(buffer_infos.add(i), info) };
        }

        let host_cbs = unsafe { core::ptr::read_unaligned(callbacks) };
        let has_time_info_cb = {
            let cb = host_cbs.buffer_switch_time_info;
            cb.is_some()
        };
        let msg_cb = host_cbs.asio_message;
        let use_time_info = has_time_info_cb
            && msg_cb.is_some_and(|msg| unsafe {
                msg(
                    K_ASIO_SELECTOR_SUPPORTED,
                    K_ASIO_SUPPORTS_TIME_INFO,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                ) == 1
            });

        let reset_guard = Arc::new(AtomicBool::new(true));
        let cfg_watcher = ConfigWatcher::spawn(host_cbs, Arc::clone(&reset_guard));

        inner.prepared = Some(PreparedBuffers {
            buffer_multiplier: mult,
            in_bufs,
            out_bufs,
            callbacks: host_cbs,
            use_time_info,
            reset_guard,
            _cfg_watcher: cfg_watcher,
        });
        inner.update_default_latencies(mult);
        inner.phase = DriverPhase::Prepared;
        ASE_OK
    }

    pub fn start(&self) -> AsioError {
        let Ok(mut inner) = self.inner.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        if inner.phase != DriverPhase::Prepared {
            return ASE_INVALID_MODE;
        }
        let (in_ptrs, out_ptrs, host_cbs, use_time_info, buffer_multiplier, reset_guard) = {
            let Some(prepared) = inner.prepared.as_ref() else {
                return ASE_INVALID_MODE;
            };
            (
                prepared.in_ptrs(),
                prepared.out_ptrs(),
                prepared.callbacks,
                prepared.use_time_info,
                prepared.buffer_multiplier,
                Arc::clone(&prepared.reset_guard),
            )
        };

        let Some(mut backend) = inner.backend.take() else {
            return ASE_INVALID_MODE;
        };

        reset_guard.store(true, Ordering::Release);
        self.shared_pos.sample_position.store(0, Ordering::Relaxed);
        self.shared_pos
            .system_time_ns
            .store(self.shared_pos.now_ns(), Ordering::Relaxed);

        let callback = AsioAudioCallback {
            in_ptrs,
            out_ptrs,
            callbacks: host_cbs,
            use_time_info,
            sample_rate: inner.sample_rate as f64,
            toggle: 0,
            sample_pos: 0,
            shared_pos: Arc::clone(&self.shared_pos),
        };

        let events = Arc::new(AsioStreamEvents {
            callbacks: host_cbs,
            reset_guard,
            reset_sent: AtomicBool::new(false),
        });

        let mix_in = inner
            .loopback_device_id
            .as_ref()
            .map(|id| MixInStreamConfig {
                loopback_device_id: id.clone(),
                initial_gain: inner.config.mix_in.gain,
            });
        let stream_cfg = StreamConfig {
            capture_device_id: inner.capture_device_id.clone(),
            render_device_id: inner.render_device_id.clone(),
            sample_rate: inner.sample_rate,
            buffer_multiplier,
            mix_in,
        };
        let telemetry = inner.telemetry.clone();

        match backend.start(stream_cfg, callback, telemetry, events) {
            Ok(info) => {
                inner.hw_period_frames = info.hw_period_frames;
                inner.input_latency_frames = info.input_latency_frames as i32;
                inner.output_latency_frames = info.output_latency_frames as i32;
                inner.backend = Some(backend);
                inner.phase = DriverPhase::Running;
                self.shared_pos.is_running.store(true, Ordering::Release);
                ASE_OK
            }
            Err(e) => {
                inner.set_error(format!("failed to start audio stream: {e}"));
                inner.backend = Some(backend);
                ASE_HW_MALFUNCTION
            }
        }
    }

    /// Stops audio streaming without holding the control mutex while joining threads.
    pub fn stop(&self) -> AsioError {
        let mut backend_to_stop = {
            let Ok(mut inner) = self.inner.lock() else {
                return ASE_HW_MALFUNCTION;
            };
            if inner.phase != DriverPhase::Running {
                return ASE_OK;
            }
            inner.backend.take()
        };

        if let Some(ref mut backend) = backend_to_stop {
            let _ = backend.stop();
        }
        self.shared_pos.is_running.store(false, Ordering::Release);

        if let Ok(mut inner) = self.inner.lock() {
            inner.backend = backend_to_stop;
            if inner.phase == DriverPhase::Running {
                inner.phase = if inner.prepared.is_some() {
                    DriverPhase::Prepared
                } else {
                    DriverPhase::Initialized
                };
            }
        }
        ASE_OK
    }

    pub fn dispose_buffers(&self) -> AsioError {
        // Guarantee threads are stopped before freeing pinned buffers.
        let _ = self.stop();
        let Ok(mut inner) = self.inner.lock() else {
            return ASE_HW_MALFUNCTION;
        };
        inner.prepared = None;
        if inner.phase == DriverPhase::Prepared || inner.phase == DriverPhase::Running {
            inner.phase = DriverPhase::Initialized;
        }
        ASE_OK
    }

    pub fn control_panel(&self, dll_hmodule: HMODULE) -> AsioError {
        let Some(panel_path) = sibling_panel_path(dll_hmodule) else {
            return ASE_NOT_PRESENT;
        };
        if !panel_path.is_file() {
            return ASE_NOT_PRESENT;
        }
        match std::process::Command::new(&panel_path).spawn() {
            Ok(_) => ASE_OK,
            Err(e) => {
                if let Ok(mut inner) = self.inner.lock() {
                    inner.set_error(format!("failed to launch control panel: {e}"));
                }
                ASE_NOT_PRESENT
            }
        }
    }

    pub fn future(&self, _selector: i32, _opt: *mut c_void) -> AsioError {
        ASE_INVALID_PARAMETER
    }

    /// Lock-free post-process notification (always succeeds immediately).
    #[inline]
    pub fn output_ready(&self) -> AsioError {
        ASE_OK
    }
}

impl Drop for AsioDriver {
    fn drop(&mut self) {
        let _ = self.dispose_buffers();
    }
}

fn parse_supported_rate(rate: AsioSampleRate) -> Option<u32> {
    if (rate - 48_000.0).abs() <= 0.5 {
        Some(48_000)
    } else if (rate - 44_100.0).abs() <= 0.5 {
        Some(44_100)
    } else {
        None
    }
}

fn sibling_panel_path(dll_hmodule: HMODULE) -> Option<PathBuf> {
    let mut buf = [0_u16; 1024];
    let len = unsafe { GetModuleFileNameW(Some(dll_hmodule), &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let dll_path = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
    let dir = dll_path.parent()?;
    Some(dir.join("uac1-panel.exe"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_supported_rate_matches_48k_and_44k1() {
        assert_eq!(parse_supported_rate(48_000.0), Some(48_000));
        assert_eq!(parse_supported_rate(48_000.25), Some(48_000));
        assert_eq!(parse_supported_rate(44_100.0), Some(44_100));
        assert_eq!(parse_supported_rate(96_000.0), None);
        assert_eq!(parse_supported_rate(192_000.0), None);
    }

    #[test]
    fn driver_metadata_and_output_ready_are_lock_free() {
        let drv = AsioDriver::new();
        let mut name = [0_u8; 32];
        unsafe { drv.get_driver_name(name.as_mut_ptr() as *mut c_char) };
        let s = core::ffi::CStr::from_bytes_until_nul(&name)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(s, DRIVER_NAME);
        assert_eq!(drv.get_driver_version(), DRIVER_VERSION);
        assert_eq!(drv.output_ready(), ASE_OK);
        assert_eq!(drv.set_clock_source(0), ASE_OK);
        assert_eq!(drv.set_clock_source(1), ASE_INVALID_PARAMETER);
    }
}
