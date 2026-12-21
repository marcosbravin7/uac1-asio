//! Windows COM in-process server exports (`DllGetClassObject`,
//! `DllCanUnloadNow`, `DllRegisterServer`, `DllUnregisterServer`) and
//! panic-safe `IASIO` vtable trampolines.

use core::ffi::{c_char, c_void};
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering, fence};
use std::panic::{AssertUnwindSafe, catch_unwind};

use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY,
    E_POINTER, E_UNEXPECTED, ERROR_FILE_NOT_FOUND, HMODULE, S_FALSE, S_OK,
};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
};
use windows::core::{BOOL, GUID, HRESULT, HSTRING};

use crate::asio_abi::{
    ASE_HW_MALFUNCTION, ASIO_FALSE, AsioBool, AsioBufferInfo, AsioCallbacks, AsioChannelInfo,
    AsioClockSource, AsioError, AsioSampleRate, AsioSamples, AsioTimeStamp, IAsioVtbl,
};
use crate::driver::{AsioDriver, DRIVER_NAME};

/// Dedicated COM CLSID / `IASIO` interface IID for `UAC1 ASIO`.
pub const CLSID_UAC1_ASIO: GUID = GUID::from_u128(0x9D4B6E1A_3C7F_4A28_9E51_7F2B8C4D10A2);
pub const CLSID_UAC1_ASIO_STR: &str = "{9D4B6E1A-3C7F-4A28-9E51-7F2B8C4D10A2}";
pub const DRIVER_DESCRIPTION: &str = DRIVER_NAME;

const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_C000_000000000046);
const IID_ICLASSFACTORY: GUID = GUID::from_u128(0x00000001_0000_0000_C000_000000000046);
const DLL_PROCESS_ATTACH: u32 = 1;

static DLL_HMODULE: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());
static ACTIVE_OBJECTS: AtomicU32 = AtomicU32::new(0);
static SERVER_LOCKS: AtomicU32 = AtomicU32::new(0);

#[inline]
fn current_hmodule() -> HMODULE {
    HMODULE(DLL_HMODULE.load(Ordering::Acquire))
}

// ---------------------------------------------------------------------------
// IASIO COM object wrapper
// ---------------------------------------------------------------------------

#[repr(C)]
struct AsioDriverCom {
    vtbl: *const IAsioVtbl,
    ref_count: AtomicU32,
    driver: AsioDriver,
}

#[inline]
unsafe fn as_com<'a>(this: *mut c_void) -> &'a AsioDriverCom {
    unsafe { &*(this as *const AsioDriverCom) }
}

unsafe extern "system" fn asio_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        if ppv.is_null() {
            return E_POINTER;
        }
        unsafe { *ppv = core::ptr::null_mut() };
        if this.is_null() || riid.is_null() {
            return E_INVALIDARG;
        }
        let iid = unsafe { *riid };
        // ASIO convention: DAWs pass the driver's CLSID as `riid` to CoCreateInstance.
        if iid == IID_IUNKNOWN || iid == CLSID_UAC1_ASIO {
            unsafe {
                asio_add_ref(this);
                *ppv = this;
            }
            S_OK
        } else {
            E_NOINTERFACE
        }
    }))
    .unwrap_or(E_UNEXPECTED)
}

unsafe extern "system" fn asio_add_ref(this: *mut c_void) -> u32 {
    catch_unwind(AssertUnwindSafe(|| {
        let obj = unsafe { as_com(this) };
        obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }))
    .unwrap_or(1)
}

unsafe extern "system" fn asio_release(this: *mut c_void) -> u32 {
    catch_unwind(AssertUnwindSafe(|| {
        let obj = unsafe { as_com(this) };
        let prev = obj.ref_count.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            fence(Ordering::Acquire);
            unsafe { drop(Box::from_raw(this as *mut AsioDriverCom)) };
            ACTIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
            0
        } else {
            prev - 1
        }
    }))
    .unwrap_or(0)
}

unsafe extern "system" fn asio_init(this: *mut c_void, sys_handle: *mut c_void) -> AsioBool {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.init(sys_handle)
    }))
    .unwrap_or(ASIO_FALSE)
}

unsafe extern "system" fn asio_get_driver_name(this: *mut c_void, name: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.get_driver_name(name)
    }));
}

unsafe extern "system" fn asio_get_driver_version(this: *mut c_void) -> i32 {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.get_driver_version()
    }))
    .unwrap_or(0)
}

unsafe extern "system" fn asio_get_error_message(this: *mut c_void, string: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.get_error_message(string)
    }));
}

unsafe extern "system" fn asio_start(this: *mut c_void) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe { as_com(this).driver.start() }))
        .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_stop(this: *mut c_void) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe { as_com(this).driver.stop() }))
        .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_get_channels(
    this: *mut c_void,
    num_in: *mut i32,
    num_out: *mut i32,
) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.get_channels(num_in, num_out)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_get_latencies(
    this: *mut c_void,
    in_lat: *mut i32,
    out_lat: *mut i32,
) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.get_latencies(in_lat, out_lat)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_get_buffer_size(
    this: *mut c_void,
    min_size: *mut i32,
    max_size: *mut i32,
    preferred_size: *mut i32,
    granularity: *mut i32,
) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this)
            .driver
            .get_buffer_size(min_size, max_size, preferred_size, granularity)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_can_sample_rate(
    this: *mut c_void,
    sample_rate: AsioSampleRate,
) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.can_sample_rate(sample_rate)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_get_sample_rate(
    this: *mut c_void,
    sample_rate: *mut AsioSampleRate,
) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.get_sample_rate(sample_rate)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_set_sample_rate(
    this: *mut c_void,
    sample_rate: AsioSampleRate,
) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.set_sample_rate(sample_rate)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_get_clock_sources(
    this: *mut c_void,
    clocks: *mut AsioClockSource,
    num_sources: *mut i32,
) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.get_clock_sources(clocks, num_sources)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_set_clock_source(this: *mut c_void, reference: i32) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.set_clock_source(reference)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_get_sample_position(
    this: *mut c_void,
    s_pos: *mut AsioSamples,
    t_stamp: *mut AsioTimeStamp,
) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.get_sample_position(s_pos, t_stamp)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_get_channel_info(
    this: *mut c_void,
    info: *mut AsioChannelInfo,
) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.get_channel_info(info)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_create_buffers(
    this: *mut c_void,
    buffer_infos: *mut AsioBufferInfo,
    num_channels: i32,
    buffer_size: i32,
    callbacks: *const AsioCallbacks,
) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this)
            .driver
            .create_buffers(buffer_infos, num_channels, buffer_size, callbacks)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_dispose_buffers(this: *mut c_void) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.dispose_buffers()
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_control_panel(this: *mut c_void) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.control_panel(current_hmodule())
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_future(
    this: *mut c_void,
    selector: i32,
    opt: *mut c_void,
) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.future(selector, opt)
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

unsafe extern "system" fn asio_output_ready(this: *mut c_void) -> AsioError {
    catch_unwind(AssertUnwindSafe(|| unsafe {
        as_com(this).driver.output_ready()
    }))
    .unwrap_or(ASE_HW_MALFUNCTION)
}

static ASIO_VTBL: IAsioVtbl = IAsioVtbl {
    query_interface: asio_query_interface,
    add_ref: asio_add_ref,
    release: asio_release,
    init: asio_init,
    get_driver_name: asio_get_driver_name,
    get_driver_version: asio_get_driver_version,
    get_error_message: asio_get_error_message,
    start: asio_start,
    stop: asio_stop,
    get_channels: asio_get_channels,
    get_latencies: asio_get_latencies,
    get_buffer_size: asio_get_buffer_size,
    can_sample_rate: asio_can_sample_rate,
    get_sample_rate: asio_get_sample_rate,
    set_sample_rate: asio_set_sample_rate,
    get_clock_sources: asio_get_clock_sources,
    set_clock_source: asio_set_clock_source,
    get_sample_position: asio_get_sample_position,
    get_channel_info: asio_get_channel_info,
    create_buffers: asio_create_buffers,
    dispose_buffers: asio_dispose_buffers,
    control_panel: asio_control_panel,
    future: asio_future,
    output_ready: asio_output_ready,
};

// ---------------------------------------------------------------------------
// IClassFactory singleton
// ---------------------------------------------------------------------------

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
    lock_server: unsafe extern "system" fn(this: *mut c_void, f_lock: BOOL) -> HRESULT,
}

#[repr(C)]
struct ClassFactory {
    vtbl: *const IClassFactoryVtbl,
}

// Safety: `CLASS_FACTORY` holds an immutable pointer to a static vtable of pure function pointers.
unsafe impl Sync for ClassFactory {}

unsafe extern "system" fn cf_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        if ppv.is_null() {
            return E_POINTER;
        }
        unsafe { *ppv = core::ptr::null_mut() };
        if riid.is_null() {
            return E_INVALIDARG;
        }
        let iid = unsafe { *riid };
        if iid == IID_IUNKNOWN || iid == IID_ICLASSFACTORY {
            unsafe { *ppv = this };
            S_OK
        } else {
            E_NOINTERFACE
        }
    }))
    .unwrap_or(E_UNEXPECTED)
}

unsafe extern "system" fn cf_add_ref(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn cf_release(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn cf_create_instance(
    _this: *mut c_void,
    punk_outer: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        if ppv.is_null() {
            return E_POINTER;
        }
        unsafe { *ppv = core::ptr::null_mut() };
        if !punk_outer.is_null() {
            return CLASS_E_NOAGGREGATION;
        }
        if riid.is_null() {
            return E_INVALIDARG;
        }

        let obj = Box::new(AsioDriverCom {
            vtbl: &ASIO_VTBL,
            ref_count: AtomicU32::new(1),
            driver: AsioDriver::new(),
        });
        let raw = Box::into_raw(obj) as *mut c_void;
        if raw.is_null() {
            return E_OUTOFMEMORY;
        }
        ACTIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);

        let hr = unsafe { asio_query_interface(raw, riid, ppv) };
        unsafe { asio_release(raw) };
        hr
    }))
    .unwrap_or(E_UNEXPECTED)
}

unsafe extern "system" fn cf_lock_server(_this: *mut c_void, f_lock: BOOL) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        if f_lock.as_bool() {
            SERVER_LOCKS.fetch_add(1, Ordering::AcqRel);
        } else {
            let _ = SERVER_LOCKS.try_update(Ordering::AcqRel, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
        }
        S_OK
    }))
    .unwrap_or(E_UNEXPECTED)
}

static CLASS_FACTORY_VTBL: IClassFactoryVtbl = IClassFactoryVtbl {
    query_interface: cf_query_interface,
    add_ref: cf_add_ref,
    release: cf_release,
    create_instance: cf_create_instance,
    lock_server: cf_lock_server,
};

static CLASS_FACTORY: ClassFactory = ClassFactory {
    vtbl: &CLASS_FACTORY_VTBL,
};

// ---------------------------------------------------------------------------
// Registry helpers
// ---------------------------------------------------------------------------

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

fn reg_create_key(subkey: &str) -> Result<RegKeyGuard, HRESULT> {
    let wide = HSTRING::from(subkey);
    let mut hkey = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            &wide,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if err.0 == 0 {
        Ok(RegKeyGuard(hkey))
    } else {
        Err(HRESULT::from_win32(err.0))
    }
}

fn reg_set_sz(hkey: HKEY, name: Option<&str>, value: &str) -> Result<(), HRESULT> {
    let wide_name = name.map(HSTRING::from);
    let mut utf16: Vec<u16> = value.encode_utf16().collect();
    utf16.push(0);
    let bytes = unsafe {
        core::slice::from_raw_parts(utf16.as_ptr() as *const u8, utf16.len() * size_of::<u16>())
    };
    let err = match wide_name.as_ref() {
        Some(n) => unsafe { RegSetValueExW(hkey, n, None, REG_SZ, Some(bytes)) },
        None => unsafe { RegSetValueExW(hkey, None, None, REG_SZ, Some(bytes)) },
    };
    if err.0 == 0 {
        Ok(())
    } else {
        Err(HRESULT::from_win32(err.0))
    }
}

fn reg_delete_tree(subkey: &str) -> Result<(), HRESULT> {
    let wide = HSTRING::from(subkey);
    let err = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, &wide) };
    if err.0 == 0 || err == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(HRESULT::from_win32(err.0))
    }
}

fn dll_module_path() -> Result<String, HRESULT> {
    let mut buf = [0_u16; 1024];
    let len = unsafe { GetModuleFileNameW(Some(current_hmodule()), &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        return Err(E_UNEXPECTED);
    }
    Ok(String::from_utf16_lossy(&buf[..len]))
}

fn register_server_impl() -> Result<(), HRESULT> {
    let dll_path = dll_module_path()?;

    let clsid_key_path = format!(r"SOFTWARE\Classes\CLSID\{CLSID_UAC1_ASIO_STR}");
    let inproc_key_path = format!(r"SOFTWARE\Classes\CLSID\{CLSID_UAC1_ASIO_STR}\InprocServer32");
    let asio_key_path = format!(r"SOFTWARE\ASIO\{DRIVER_DESCRIPTION}");

    let clsid_key = reg_create_key(&clsid_key_path)?;
    reg_set_sz(clsid_key.0, None, DRIVER_DESCRIPTION)?;

    let inproc_key = reg_create_key(&inproc_key_path)?;
    reg_set_sz(inproc_key.0, None, &dll_path)?;
    reg_set_sz(inproc_key.0, Some("ThreadingModel"), "Both")?;

    let asio_key = reg_create_key(&asio_key_path)?;
    reg_set_sz(asio_key.0, Some("CLSID"), CLSID_UAC1_ASIO_STR)?;
    reg_set_sz(asio_key.0, Some("Description"), DRIVER_DESCRIPTION)?;

    Ok(())
}

fn unregister_server_impl() -> Result<(), HRESULT> {
    let clsid_key_path = format!(r"SOFTWARE\Classes\CLSID\{CLSID_UAC1_ASIO_STR}");
    let asio_key_path = format!(r"SOFTWARE\ASIO\{DRIVER_DESCRIPTION}");

    reg_delete_tree(&asio_key_path)?;
    reg_delete_tree(&clsid_key_path)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Exported DLL entry points
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "system" fn DllMain(
    hinst_dll: HMODULE,
    fdw_reason: u32,
    _lpv_reserved: *mut c_void,
) -> BOOL {
    if fdw_reason == DLL_PROCESS_ATTACH {
        DLL_HMODULE.store(hinst_dll.0, Ordering::Release);
    }
    BOOL(1)
}

/// COM class factory entry point.
///
/// # Safety
/// Non-null pointers must satisfy COM `DllGetClassObject` pointer validity requirements.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        if ppv.is_null() {
            return E_POINTER;
        }
        unsafe { *ppv = core::ptr::null_mut() };
        if rclsid.is_null() || riid.is_null() {
            return E_INVALIDARG;
        }
        let clsid = unsafe { *rclsid };
        if clsid != CLSID_UAC1_ASIO {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory_ptr = core::ptr::addr_of!(CLASS_FACTORY) as *mut c_void;
        unsafe { cf_query_interface(factory_ptr, riid, ppv) }
    }))
    .unwrap_or(E_UNEXPECTED)
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        if ACTIVE_OBJECTS.load(Ordering::Acquire) == 0 && SERVER_LOCKS.load(Ordering::Acquire) == 0
        {
            S_OK
        } else {
            S_FALSE
        }
    }))
    .unwrap_or(S_FALSE)
}

#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| match register_server_impl() {
        Ok(()) => S_OK,
        Err(hr) => hr,
    }))
    .unwrap_or(E_UNEXPECTED)
}

#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    catch_unwind(AssertUnwindSafe(|| match unregister_server_impl() {
        Ok(()) => S_OK,
        Err(hr) => hr,
    }))
    .unwrap_or(E_UNEXPECTED)
}
