//! Automated COM & `IASIO` lifecycle test runner for `uac1_asio.dll`.
//!
//! Supports both:
//! - Direct unregistered DLL loading (`LoadLibraryW` + `DllGetClassObject`),
//!   usable without Administrator privileges during development.
//! - Registered COM activation (`--registered`, reading `HKLM\SOFTWARE\ASIO`
//!   and calling `CoCreateInstance`), matching Ableton Live's exact load path.

use core::ffi::{CStr, c_char, c_void};
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use uac1_asio::asio_abi::{
    ASE_NO_CLOCK, ASE_OK, ASIO_FALSE, ASIO_TRUE, ASIOST_INT32_LSB, AsioBufferInfo, AsioCallbacks,
    AsioChannelInfo, AsioClockSource, AsioSamples, AsioTime, AsioTimeStamp, IAsioVtbl,
    K_ASIO_SELECTOR_SUPPORTED, K_ASIO_SUPPORTS_TIME_INFO,
};
use uac1_asio::{CLSID_UAC1_ASIO, DRIVER_DESCRIPTION};
use windows::Win32::Foundation::{FreeLibrary, HMODULE, S_OK};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{GUID, HRESULT, HSTRING, Interface, s};

const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_C000_000000000046);
const IID_ICLASSFACTORY: GUID = GUID::from_u128(0x00000001_0000_0000_C000_000000000046);

#[derive(Debug, Parser)]
#[command(name = "asio-test-host", version, about)]
struct Cli {
    /// Path to `uac1_asio.dll` when loading directly (unregistered mode).
    #[arg(long, default_value = "target/release/uac1_asio.dll")]
    dll: PathBuf,

    /// Load through Windows registry + `CoCreateInstance` (requires prior `register.ps1`).
    #[arg(long)]
    registered: bool,

    /// Streaming duration per pass in seconds.
    #[arg(long, default_value_t = 5)]
    duration: u64,

    /// Sample rate to test in Hz (48000 or 44100).
    #[arg(long, default_value_t = 48_000)]
    sample_rate: u32,

    /// Buffer multiplier over the hardware period (1..=4).
    #[arg(long, default_value_t = 1)]
    buffer_multiplier: u32,

    /// Also verify a partial 3-channel subset pass (In 1, Out 1, Out 2) like Ableton Live.
    #[arg(long)]
    subset: bool,
}

#[repr(C)]
struct IClassFactoryVtbl {
    query_interface:
        unsafe extern "system" fn(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    create_instance: unsafe extern "system" fn(
        this: *mut c_void,
        punk_outer: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT,
    lock_server: unsafe extern "system" fn(this: *mut c_void, f_lock: i32) -> HRESULT,
}

type DllGetClassObjectFn =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type DllCanUnloadNowFn = unsafe extern "system" fn() -> HRESULT;

// Global callback state for the single test host process.
static CB_COUNT: AtomicU64 = AtomicU64::new(0);
static CB_LAST_INDEX: AtomicI32 = AtomicI32::new(-1);
static CB_INDEX_ERRORS: AtomicU64 = AtomicU64::new(0);
static CB_POS_ERRORS: AtomicU64 = AtomicU64::new(0);
static CB_TIME_ERRORS: AtomicU64 = AtomicU64::new(0);
static CB_OUTPUT_READY_ERRORS: AtomicU64 = AtomicU64::new(0);
static CB_LAST_POS: AtomicU64 = AtomicU64::new(0);
static CB_LAST_TIME_NS: AtomicU64 = AtomicU64::new(0);
static CB_EXPECTED_STEP: AtomicU64 = AtomicU64::new(0);
static CB_ACTIVE_ASIO: std::sync::atomic::AtomicPtr<c_void> =
    std::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

fn reset_cb_state(expected_step: u64, asio_ptr: *mut c_void) {
    CB_COUNT.store(0, Ordering::Release);
    CB_LAST_INDEX.store(-1, Ordering::Release);
    CB_INDEX_ERRORS.store(0, Ordering::Release);
    CB_POS_ERRORS.store(0, Ordering::Release);
    CB_TIME_ERRORS.store(0, Ordering::Release);
    CB_OUTPUT_READY_ERRORS.store(0, Ordering::Release);
    CB_LAST_POS.store(0, Ordering::Release);
    CB_LAST_TIME_NS.store(0, Ordering::Release);
    CB_EXPECTED_STEP.store(expected_step, Ordering::Release);
    CB_ACTIVE_ASIO.store(asio_ptr, Ordering::Release);
}

unsafe extern "C" fn host_buffer_switch(_double_buffer_index: i32, _direct_process: i32) {
    CB_COUNT.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" fn host_sample_rate_did_change(_s_rate: f64) {}

unsafe extern "C" fn host_asio_message(
    selector: i32,
    value: i32,
    _message: *mut c_void,
    _opt: *mut f64,
) -> i32 {
    if selector == K_ASIO_SELECTOR_SUPPORTED && value == K_ASIO_SUPPORTS_TIME_INFO {
        1
    } else {
        0
    }
}

unsafe extern "C" fn host_buffer_switch_time_info(
    params: *mut AsioTime,
    double_buffer_index: i32,
    _direct_process: i32,
) -> *mut AsioTime {
    let prev_idx = CB_LAST_INDEX.swap(double_buffer_index, Ordering::Relaxed);
    if prev_idx != -1 && double_buffer_index != (1 - prev_idx) {
        CB_INDEX_ERRORS.fetch_add(1, Ordering::Relaxed);
    }

    let n = CB_COUNT.fetch_add(1, Ordering::Relaxed);
    if !params.is_null() {
        let info = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*params).time_info)) };
        let pos = info.sample_position.to_u64();
        let ns = info.system_time.to_u64();
        let prev_pos = CB_LAST_POS.swap(pos, Ordering::Relaxed);
        let prev_ns = CB_LAST_TIME_NS.swap(ns, Ordering::Relaxed);
        let step = CB_EXPECTED_STEP.load(Ordering::Relaxed);
        if n > 0 {
            if pos != prev_pos.wrapping_add(step) {
                CB_POS_ERRORS.fetch_add(1, Ordering::Relaxed);
            }
            if ns <= prev_ns {
                CB_TIME_ERRORS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    let asio = CB_ACTIVE_ASIO.load(Ordering::Acquire);
    if !asio.is_null() {
        let vtbl = unsafe { *(asio as *const *const IAsioVtbl) };
        let err = unsafe { ((*vtbl).output_ready)(asio) };
        if err != ASE_OK {
            CB_OUTPUT_READY_ERRORS.fetch_add(1, Ordering::Relaxed);
        }
    }

    params
}

struct ComGuard;
impl ComGuard {
    fn init() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self)
        } else {
            Err(format!("CoInitializeEx failed: {hr:?}"))
        }
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct LoadedModule {
    handle: HMODULE,
    can_unload: Option<DllCanUnloadNowFn>,
}

impl Drop for LoadedModule {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = FreeLibrary(self.handle);
            }
        }
    }
}

fn load_direct(dll_path: &PathBuf) -> Result<(LoadedModule, *mut c_void), String> {
    let abs = std::fs::canonicalize(dll_path)
        .map_err(|e| format!("failed to locate DLL '{}': {e}", dll_path.display()))?;
    let wide = HSTRING::from(abs.as_os_str());
    let handle = unsafe { LoadLibraryW(&wide) }
        .map_err(|e| format!("LoadLibraryW('{}') failed: {e}", abs.display()))?;

    let get_cf_raw = unsafe { GetProcAddress(handle, s!("DllGetClassObject")) }
        .ok_or("missing export DllGetClassObject")?;
    let can_unload_raw = unsafe { GetProcAddress(handle, s!("DllCanUnloadNow")) }
        .ok_or("missing export DllCanUnloadNow")?;

    let get_cf: DllGetClassObjectFn = unsafe { core::mem::transmute(get_cf_raw) };
    let can_unload: DllCanUnloadNowFn = unsafe { core::mem::transmute(can_unload_raw) };

    let mut cf_ptr: *mut c_void = core::ptr::null_mut();
    let hr = unsafe { get_cf(&CLSID_UAC1_ASIO, &IID_ICLASSFACTORY, &mut cf_ptr) };
    if hr != S_OK || cf_ptr.is_null() {
        return Err(format!("DllGetClassObject failed: {hr:?}"));
    }

    let cf_vtbl = unsafe { *(cf_ptr as *const *const IClassFactoryVtbl) };
    let mut asio_ptr: *mut c_void = core::ptr::null_mut();
    let hr = unsafe {
        ((*cf_vtbl).create_instance)(cf_ptr, core::ptr::null_mut(), &CLSID_UAC1_ASIO, &mut asio_ptr)
    };
    unsafe { ((*cf_vtbl).release)(cf_ptr) };
    if hr != S_OK || asio_ptr.is_null() {
        return Err(format!("IClassFactory::CreateInstance failed: {hr:?}"));
    }

    Ok((
        LoadedModule {
            handle,
            can_unload: Some(can_unload),
        },
        asio_ptr,
    ))
}

fn load_registered() -> Result<*mut c_void, String> {
    let subkey = HSTRING::from(format!(r"SOFTWARE\ASIO\{DRIVER_DESCRIPTION}"));
    let value_name = HSTRING::from("CLSID");
    let mut buf = [0_u16; 128];
    let mut size_bytes = (buf.len() * size_of::<u16>()) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &subkey,
            &value_name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut size_bytes),
        )
    };
    if status.0 != 0 {
        return Err(format!(
            "HKLM\\SOFTWARE\\ASIO\\{DRIVER_DESCRIPTION}\\CLSID not found (run scripts/register.ps1 elevated; err={})",
            status.0
        ));
    }
    let len_u16 = (size_bytes as usize / 2).saturating_sub(1);
    let clsid_str = String::from_utf16_lossy(&buf[..len_u16]);
    println!("  Registry CLSID:    {clsid_str}");

    let mut asio_ptr: *mut c_void = core::ptr::null_mut();
    let raw: windows::core::IUnknown =
        unsafe { CoCreateInstance(&CLSID_UAC1_ASIO, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| format!("CoCreateInstance failed: {e}"))?;
    let hr = unsafe { raw.query(&CLSID_UAC1_ASIO, &mut asio_ptr) };
    if hr != S_OK || asio_ptr.is_null() {
        return Err(format!("QueryInterface(CLSID_UAC1_ASIO) failed: {hr:?}"));
    }
    Ok(asio_ptr)
}

fn cstr_buf_to_string(buf: &[u8]) -> String {
    CStr::from_bytes_until_nul(buf)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|_| String::from_utf8_lossy(buf).into_owned())
}

fn run_stream_pass(
    asio: *mut c_void,
    vtbl: &IAsioVtbl,
    label: &str,
    mut buf_infos: Vec<AsioBufferInfo>,
    buf_size: i32,
    duration_secs: u64,
) -> Result<(), String> {
    let callbacks = AsioCallbacks {
        buffer_switch: Some(host_buffer_switch),
        sample_rate_did_change: Some(host_sample_rate_did_change),
        asio_message: Some(host_asio_message),
        buffer_switch_time_info: Some(host_buffer_switch_time_info),
    };

    let err = unsafe {
        (vtbl.create_buffers)(
            asio,
            buf_infos.as_mut_ptr(),
            buf_infos.len() as i32,
            buf_size,
            &callbacks,
        )
    };
    if err != ASE_OK {
        return Err(format!("{label}: createBuffers failed ({err})"));
    }

    for (i, info) in buf_infos.iter().enumerate() {
        let b0 = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(info.buffers[0])) };
        let b1 = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!(info.buffers[1])) };
        if b0.is_null() || b1.is_null() || b0 == b1 {
            return Err(format!("{label}: invalid double-buffer pointers at index {i}"));
        }
    }

    let (mut in_lat, mut out_lat) = (0_i32, 0_i32);
    let err = unsafe { (vtbl.get_latencies)(asio, &mut in_lat, &mut out_lat) };
    if err != ASE_OK || in_lat <= 0 || out_lat <= 0 {
        return Err(format!("{label}: getLatencies failed ({err}: {in_lat}/{out_lat})"));
    }

    reset_cb_state(buf_size as u64, asio);
    let err = unsafe { (vtbl.start)(asio) };
    if err != ASE_OK {
        return Err(format!("{label}: start failed ({err})"));
    }

    let start = Instant::now();
    let total = Duration::from_secs(duration_secs);
    let mut mid_pos_seen = 0_u64;
    while start.elapsed() < total {
        thread::sleep(Duration::from_millis(250));
        let (mut s_pos, mut t_stamp) = (AsioSamples::default(), AsioTimeStamp::default());
        let err = unsafe { (vtbl.get_sample_position)(asio, &mut s_pos, &mut t_stamp) };
        if err != ASE_OK {
            return Err(format!("{label}: mid-stream getSamplePosition failed ({err})"));
        }
        mid_pos_seen = mid_pos_seen.max(s_pos.to_u64());
    }

    CB_ACTIVE_ASIO.store(core::ptr::null_mut(), Ordering::Release);
    let stop_err = unsafe { (vtbl.stop)(asio) };
    let disp_err = unsafe { (vtbl.dispose_buffers)(asio) };
    if stop_err != ASE_OK {
        return Err(format!("{label}: stop failed ({stop_err})"));
    }
    if disp_err != ASE_OK {
        return Err(format!("{label}: disposeBuffers failed ({disp_err})"));
    }

    let count = CB_COUNT.load(Ordering::Relaxed);
    let idx_err = CB_INDEX_ERRORS.load(Ordering::Relaxed);
    let pos_err = CB_POS_ERRORS.load(Ordering::Relaxed);
    let time_err = CB_TIME_ERRORS.load(Ordering::Relaxed);
    let out_rdy_err = CB_OUTPUT_READY_ERRORS.load(Ordering::Relaxed);

    println!(
        "  [{label}] ch={} buf={buf_size} lat={in_lat}/{out_lat} fr | cb={count} mid_pos={mid_pos_seen} | err(idx/pos/time/rdy)={idx_err}/{pos_err}/{time_err}/{out_rdy_err}",
        buf_infos.len()
    );

    if count == 0 {
        return Err(format!("{label}: received 0 bufferSwitchTimeInfo callbacks"));
    }
    if idx_err > 0 || pos_err > 0 || time_err > 0 || out_rdy_err > 0 {
        return Err(format!(
            "{label}: callback invariant errors (idx={idx_err} pos={pos_err} time={time_err} rdy={out_rdy_err})"
        ));
    }
    Ok(())
}

fn run(cli: &Cli) -> Result<(), String> {
    if cli.sample_rate != 48_000 && cli.sample_rate != 44_100 {
        return Err(format!("unsupported sample rate {} Hz", cli.sample_rate));
    }
    if !(1..=4).contains(&cli.buffer_multiplier) {
        return Err("buffer_multiplier must be 1..=4".into());
    }

    let _com = ComGuard::init()?;
    println!(
        "asio-test-host ({})",
        if cli.registered {
            "registered CoCreateInstance"
        } else {
            "direct DllGetClassObject"
        }
    );

    let (module_opt, asio) = if cli.registered {
        (None, load_registered()?)
    } else {
        let (m, p) = load_direct(&cli.dll)?;
        (Some(m), p)
    };

    let test_result = (|| -> Result<(), String> {
        let vtbl = unsafe { &**(asio as *const *const IAsioVtbl) };

        // Verify IUnknown round-trip.
        let mut punk: *mut c_void = core::ptr::null_mut();
        let hr = unsafe { (vtbl.query_interface)(asio, &IID_IUNKNOWN, &mut punk) };
        if hr != S_OK || punk.is_null() {
            return Err(format!("QueryInterface(IID_IUnknown) failed: {hr:?}"));
        }
        unsafe { (vtbl.release)(punk) };

        if unsafe { (vtbl.init)(asio, core::ptr::null_mut()) } != ASIO_TRUE {
            let mut err_buf = [0_u8; 124];
            unsafe { (vtbl.get_error_message)(asio, err_buf.as_mut_ptr() as *mut c_char) };
            return Err(format!("init failed: {}", cstr_buf_to_string(&err_buf)));
        }

        let mut name_buf = [0_u8; 32];
        unsafe { (vtbl.get_driver_name)(asio, name_buf.as_mut_ptr() as *mut c_char) };
        let driver_name = cstr_buf_to_string(&name_buf);
        let version = unsafe { (vtbl.get_driver_version)(asio) };
        if driver_name != DRIVER_DESCRIPTION || version < 1 {
            return Err(format!("unexpected driver metadata: '{driver_name}' v{version}"));
        }
        println!("  Driver:            {driver_name} (v{version})");

        let (mut num_in, mut num_out) = (0_i32, 0_i32);
        let err = unsafe { (vtbl.get_channels)(asio, &mut num_in, &mut num_out) };
        if err != ASE_OK || num_in != 2 || num_out != 2 {
            return Err(format!("getChannels unexpected: err={err} ({num_in}, {num_out})"));
        }

        for (is_input, count) in [(ASIO_TRUE, num_in), (ASIO_FALSE, num_out)] {
            for ch in 0..count {
                let mut info = AsioChannelInfo {
                    channel: ch,
                    is_input,
                    is_active: 0,
                    channel_group: 0,
                    sample_type: 0,
                    name: [0; 32],
                };
                let err = unsafe { (vtbl.get_channel_info)(asio, &mut info) };
                let sample_type = { info.sample_type };
                if err != ASE_OK || sample_type != ASIOST_INT32_LSB {
                    return Err(format!(
                        "getChannelInfo(in={is_input}, ch={ch}) failed: err={err}, type={sample_type}"
                    ));
                }
                let cname = cstr_buf_to_string(&info.name);
                if cname.is_empty() {
                    return Err(format!("empty channel name for in={is_input}, ch={ch}"));
                }
                println!(
                    "  Channel:           {} {ch} = '{cname}' (ASIOSTInt32LSB)",
                    if is_input == ASIO_TRUE { "IN " } else { "OUT" }
                );
            }
        }

        if unsafe { (vtbl.can_sample_rate)(asio, 48_000.0) } != ASE_OK
            || unsafe { (vtbl.can_sample_rate)(asio, 44_100.0) } != ASE_OK
            || unsafe { (vtbl.can_sample_rate)(asio, 192_000.0) } != ASE_NO_CLOCK
        {
            return Err("canSampleRate returned unexpected results".into());
        }

        let target_rate = cli.sample_rate as f64;
        if unsafe { (vtbl.set_sample_rate)(asio, target_rate) } != ASE_OK {
            return Err(format!("setSampleRate({target_rate}) failed"));
        }
        let mut active_rate = 0.0_f64;
        if unsafe { (vtbl.get_sample_rate)(asio, &mut active_rate) } != ASE_OK
            || (active_rate - target_rate).abs() > 0.5
        {
            return Err(format!("getSampleRate mismatch: {active_rate} != {target_rate}"));
        }

        let (mut min_sz, mut max_sz, mut pref_sz, mut gran) = (0_i32, 0_i32, 0_i32, 0_i32);
        if unsafe { (vtbl.get_buffer_size)(asio, &mut min_sz, &mut max_sz, &mut pref_sz, &mut gran) }
            != ASE_OK
            || min_sz <= 0
            || gran != min_sz
        {
            return Err(format!(
                "getBufferSize invalid: min={min_sz} max={max_sz} pref={pref_sz} gran={gran}"
            ));
        }
        println!(
            "  Rate / Buffers:    {active_rate:.0} Hz | min={min_sz} max={max_sz} pref={pref_sz} gran={gran}"
        );

        let mut clock = AsioClockSource {
            index: 0,
            associated_channel: 0,
            associated_group: 0,
            is_current_source: 0,
            name: [0; 32],
        };
        let mut num_clocks = 1_i32;
        if unsafe { (vtbl.get_clock_sources)(asio, &mut clock, &mut num_clocks) } != ASE_OK
            || num_clocks != 1
            || { clock.is_current_source } != ASIO_TRUE
        {
            return Err("getClockSources returned unexpected clock".into());
        }

        let buf_size = min_sz * cli.buffer_multiplier as i32;
        let full_infos = vec![
            AsioBufferInfo {
                is_input: ASIO_TRUE,
                channel_num: 0,
                buffers: [core::ptr::null_mut(); 2],
            },
            AsioBufferInfo {
                is_input: ASIO_TRUE,
                channel_num: 1,
                buffers: [core::ptr::null_mut(); 2],
            },
            AsioBufferInfo {
                is_input: ASIO_FALSE,
                channel_num: 0,
                buffers: [core::ptr::null_mut(); 2],
            },
            AsioBufferInfo {
                is_input: ASIO_FALSE,
                channel_num: 1,
                buffers: [core::ptr::null_mut(); 2],
            },
        ];
        run_stream_pass(asio, vtbl, "full-2in-2out", full_infos, buf_size, cli.duration)?;

        if cli.subset {
            let subset_infos = vec![
                AsioBufferInfo {
                    is_input: ASIO_TRUE,
                    channel_num: 0,
                    buffers: [core::ptr::null_mut(); 2],
                },
                AsioBufferInfo {
                    is_input: ASIO_FALSE,
                    channel_num: 0,
                    buffers: [core::ptr::null_mut(); 2],
                },
                AsioBufferInfo {
                    is_input: ASIO_FALSE,
                    channel_num: 1,
                    buffers: [core::ptr::null_mut(); 2],
                },
            ];
            run_stream_pass(
                asio,
                vtbl,
                "subset-1in-2out",
                subset_infos,
                buf_size,
                cli.duration.min(2),
            )?;
        }

        Ok(())
    })();

    let vtbl = unsafe { &**(asio as *const *const IAsioVtbl) };
    let remaining = unsafe { (vtbl.release)(asio) };
    if remaining != 0 {
        return Err(format!("COM ref leak: Release() returned {remaining}"));
    }

    if let Some(ref module) = module_opt
        && let Some(can_unload) = module.can_unload
    {
        let hr = unsafe { can_unload() };
        if hr != S_OK {
            return Err(format!("DllCanUnloadNow returned {hr:?} (expected S_OK)"));
        }
        println!("  DllCanUnloadNow:   S_OK (0 leaked objects)");
    }

    test_result?;
    println!("  Verdict:           PASS");
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("FAIL: {e}");
            ExitCode::FAILURE
        }
    }
}
