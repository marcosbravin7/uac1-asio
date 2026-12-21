//! Clean-room binary-compatible Windows `x86_64` `IASIO` COM ABI definitions.
//!
//! No proprietary Steinberg ASIO SDK source or header files are included.
//! Layouts match Windows x64 (`#pragma pack(push, 4)` and `NATIVE_INT64 == 0`,
//! i.e. 64-bit sample/time integers split into `{ hi: u32, lo: u32 }`).

use core::ffi::{c_char, c_void};

use windows::core::{GUID, HRESULT};

/// ASIO boolean representation (`0` = false, `1` = true).
pub type AsioBool = i32;
pub const ASIO_FALSE: AsioBool = 0;
pub const ASIO_TRUE: AsioBool = 1;

/// ASIO status/error return code.
pub type AsioError = i32;
pub const ASE_OK: AsioError = 0;
pub const ASE_SUCCESS: AsioError = 0x3f48_47a0;
pub const ASE_NOT_PRESENT: AsioError = -1000;
pub const ASE_HW_MALFUNCTION: AsioError = -999;
pub const ASE_INVALID_PARAMETER: AsioError = -998;
pub const ASE_INVALID_MODE: AsioError = -997;
pub const ASE_SP_NOT_ADVANCING: AsioError = -996;
pub const ASE_NO_CLOCK: AsioError = -995;
pub const ASE_NO_MEMORY: AsioError = -994;

/// ASIO buffer sample format identifier.
pub type AsioSampleType = i32;
pub const ASIOST_INT16_LSB: AsioSampleType = 16;
pub const ASIOST_INT32_LSB: AsioSampleType = 18;
pub const ASIOST_FLOAT32_LSB: AsioSampleType = 19;

/// IEEE 754 64-bit sample rate in Hz.
pub type AsioSampleRate = f64;

/// `asioMessage` selector constants.
pub const K_ASIO_SELECTOR_SUPPORTED: i32 = 1;
pub const K_ASIO_ENGINE_VERSION: i32 = 2;
pub const K_ASIO_RESET_REQUEST: i32 = 3;
pub const K_ASIO_BUFFER_SIZE_CHANGE: i32 = 4;
pub const K_ASIO_RESYNC_REQUEST: i32 = 5;
pub const K_ASIO_LATENCIES_CHANGED: i32 = 6;
pub const K_ASIO_SUPPORTS_TIME_INFO: i32 = 7;
pub const K_ASIO_SUPPORTS_TIME_CODE: i32 = 8;
pub const K_ASIO_OVERLOAD: i32 = 15;

/// `AsioTimeInfo::flags` bit masks.
pub const K_SYSTEM_TIME_VALID: u32 = 1 << 0;
pub const K_SAMPLE_POSITION_VALID: u32 = 1 << 1;
pub const K_SAMPLE_RATE_VALID: u32 = 1 << 2;
pub const K_SPEED_VALID: u32 = 1 << 3;

/// Split 64-bit integer matching Windows `NATIVE_INT64 == 0` (`hi` word first).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AsioInt64 {
    pub hi: u32,
    pub lo: u32,
}

impl AsioInt64 {
    /// Packs a `u64` into `{ hi, lo }`.
    #[inline]
    pub const fn from_u64(v: u64) -> Self {
        Self {
            hi: (v >> 32) as u32,
            lo: v as u32,
        }
    }

    /// Unpacks `{ hi, lo }` back into a `u64`.
    #[inline]
    pub const fn to_u64(self) -> u64 {
        ((self.hi as u64) << 32) | (self.lo as u64)
    }
}

/// Absolute stream sample position.
pub type AsioSamples = AsioInt64;

/// System timestamp in nanoseconds.
pub type AsioTimeStamp = AsioInt64;

/// Double-buffer registration descriptor passed to `IASIO::createBuffers`.
#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy)]
pub struct AsioBufferInfo {
    pub is_input: AsioBool,
    pub channel_num: i32,
    pub buffers: [*mut c_void; 2],
}

/// Channel metadata filled by `IASIO::getChannelInfo`.
#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy)]
pub struct AsioChannelInfo {
    pub channel: i32,
    pub is_input: AsioBool,
    pub is_active: AsioBool,
    pub channel_group: i32,
    pub sample_type: AsioSampleType,
    pub name: [u8; 32],
}

/// Clock source entry filled by `IASIO::getClockSources`.
#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy)]
pub struct AsioClockSource {
    pub index: i32,
    pub associated_channel: i32,
    pub associated_group: i32,
    pub is_current_source: AsioBool,
    pub name: [u8; 32],
}

/// Time information block delivered in `bufferSwitchTimeInfo`.
#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy, Default)]
pub struct AsioTimeInfo {
    pub speed: f64,
    pub system_time: AsioTimeStamp,
    pub sample_position: AsioSamples,
    pub sample_rate: AsioSampleRate,
    pub flags: u32,
    pub reserved: [u8; 12],
}

/// Optional SMPTE/timecode block embedded inside [`AsioTime`].
#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy)]
pub struct AsioTimeCode {
    pub speed: f64,
    pub time_code_samples: AsioSamples,
    pub flags: u32,
    pub future: [u8; 64],
}

impl Default for AsioTimeCode {
    fn default() -> Self {
        Self {
            speed: 0.0,
            time_code_samples: AsioInt64::default(),
            flags: 0,
            future: [0; 64],
        }
    }
}

/// Combined timing structure passed to `ASIOCallbacks::bufferSwitchTimeInfo`.
#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy, Default)]
pub struct AsioTime {
    pub reserved: [i32; 4],
    pub time_info: AsioTimeInfo,
    pub time_code: AsioTimeCode,
}

/// Host callback table passed to `IASIO::createBuffers`.
#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy, Default)]
pub struct AsioCallbacks {
    pub buffer_switch:
        Option<unsafe extern "C" fn(double_buffer_index: i32, direct_process: AsioBool)>,
    pub sample_rate_did_change: Option<unsafe extern "C" fn(s_rate: AsioSampleRate)>,
    pub asio_message: Option<
        unsafe extern "C" fn(
            selector: i32,
            value: i32,
            message: *mut c_void,
            opt: *mut f64,
        ) -> i32,
    >,
    pub buffer_switch_time_info: Option<
        unsafe extern "C" fn(
            params: *mut AsioTime,
            double_buffer_index: i32,
            direct_process: AsioBool,
        ) -> *mut AsioTime,
    >,
}

// Safety: Function pointers passed by the ASIO host are invoked strictly from the
// dedicated audio thread or off-thread reset dispatcher while buffers are active.
unsafe impl Send for AsioCallbacks {}
unsafe impl Sync for AsioCallbacks {}

/// 24-slot `IASIO` COM vtable (`IUnknown` + 21 ASIO methods) for Windows `x86_64`.
#[repr(C)]
pub struct IAsioVtbl {
    // Slot 0..=2: IUnknown
    pub query_interface:
        unsafe extern "system" fn(this: *mut c_void, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT,
    pub add_ref: unsafe extern "system" fn(this: *mut c_void) -> u32,
    pub release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    // Slot 3..=23: IASIO
    pub init: unsafe extern "system" fn(this: *mut c_void, sys_handle: *mut c_void) -> AsioBool,
    pub get_driver_name: unsafe extern "system" fn(this: *mut c_void, name: *mut c_char),
    pub get_driver_version: unsafe extern "system" fn(this: *mut c_void) -> i32,
    pub get_error_message: unsafe extern "system" fn(this: *mut c_void, string: *mut c_char),
    pub start: unsafe extern "system" fn(this: *mut c_void) -> AsioError,
    pub stop: unsafe extern "system" fn(this: *mut c_void) -> AsioError,
    pub get_channels: unsafe extern "system" fn(
        this: *mut c_void,
        num_input_channels: *mut i32,
        num_output_channels: *mut i32,
    ) -> AsioError,
    pub get_latencies: unsafe extern "system" fn(
        this: *mut c_void,
        input_latency: *mut i32,
        output_latency: *mut i32,
    ) -> AsioError,
    pub get_buffer_size: unsafe extern "system" fn(
        this: *mut c_void,
        min_size: *mut i32,
        max_size: *mut i32,
        preferred_size: *mut i32,
        granularity: *mut i32,
    ) -> AsioError,
    pub can_sample_rate:
        unsafe extern "system" fn(this: *mut c_void, sample_rate: AsioSampleRate) -> AsioError,
    pub get_sample_rate:
        unsafe extern "system" fn(this: *mut c_void, sample_rate: *mut AsioSampleRate) -> AsioError,
    pub set_sample_rate:
        unsafe extern "system" fn(this: *mut c_void, sample_rate: AsioSampleRate) -> AsioError,
    pub get_clock_sources: unsafe extern "system" fn(
        this: *mut c_void,
        clocks: *mut AsioClockSource,
        num_sources: *mut i32,
    ) -> AsioError,
    pub set_clock_source:
        unsafe extern "system" fn(this: *mut c_void, reference: i32) -> AsioError,
    pub get_sample_position: unsafe extern "system" fn(
        this: *mut c_void,
        s_pos: *mut AsioSamples,
        t_stamp: *mut AsioTimeStamp,
    ) -> AsioError,
    pub get_channel_info:
        unsafe extern "system" fn(this: *mut c_void, info: *mut AsioChannelInfo) -> AsioError,
    pub create_buffers: unsafe extern "system" fn(
        this: *mut c_void,
        buffer_infos: *mut AsioBufferInfo,
        num_channels: i32,
        buffer_size: i32,
        callbacks: *const AsioCallbacks,
    ) -> AsioError,
    pub dispose_buffers: unsafe extern "system" fn(this: *mut c_void) -> AsioError,
    pub control_panel: unsafe extern "system" fn(this: *mut c_void) -> AsioError,
    pub future:
        unsafe extern "system" fn(this: *mut c_void, selector: i32, opt: *mut c_void) -> AsioError,
    pub output_ready: unsafe extern "system" fn(this: *mut c_void) -> AsioError,
}

/// Writes an ASCII/UTF-8 string into a fixed-size C buffer, always NUL-terminating.
///
/// # Safety
/// `dst` must be valid for writes of `max_len` bytes when non-null and `max_len > 0`.
pub unsafe fn write_cstr_truncated(dst: *mut u8, max_len: usize, src: &str) {
    if dst.is_null() || max_len == 0 {
        return;
    }
    let bytes = src.as_bytes();
    let copy_len = bytes.len().min(max_len - 1);
    unsafe {
        core::ptr::write_bytes(dst, 0, max_len);
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, copy_len);
    }
}

/// Converts a native 16-bit PCM sample to `ASIOSTInt32LSB` (left-justified in `i32`).
#[inline]
pub const fn i16_to_asio_i32(sample: i16) -> i32 {
    (sample as i32) << 16
}

/// Converts an `ASIOSTInt32LSB` sample back to native 16-bit PCM with rounding and saturation.
#[inline]
pub const fn asio_i32_to_i16(sample: i32) -> i16 {
    let rounded = sample.saturating_add(0x8000) >> 16;
    if rounded < i16::MIN as i32 {
        i16::MIN
    } else if rounded > i16::MAX as i32 {
        i16::MAX
    } else {
        rounded as i16
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    #[test]
    fn asio_error_and_selector_values_match_spec() {
        assert_eq!(ASE_OK, 0);
        assert_eq!(ASE_SUCCESS, 0x3f48_47a0);
        assert_eq!(ASE_NOT_PRESENT, -1000);
        assert_eq!(ASE_HW_MALFUNCTION, -999);
        assert_eq!(ASE_INVALID_PARAMETER, -998);
        assert_eq!(ASE_INVALID_MODE, -997);
        assert_eq!(ASE_SP_NOT_ADVANCING, -996);
        assert_eq!(ASE_NO_CLOCK, -995);
        assert_eq!(ASE_NO_MEMORY, -994);
        assert_eq!(ASIOST_INT16_LSB, 16);
        assert_eq!(ASIOST_INT32_LSB, 18);
        assert_eq!(K_ASIO_SELECTOR_SUPPORTED, 1);
        assert_eq!(K_ASIO_ENGINE_VERSION, 2);
        assert_eq!(K_ASIO_RESET_REQUEST, 3);
        assert_eq!(K_ASIO_SUPPORTS_TIME_INFO, 7);
        assert_eq!(K_ASIO_OVERLOAD, 15);
    }

    #[test]
    fn struct_sizes_and_offsets_match_win64_pack4_abi() {
        assert_eq!(size_of::<AsioInt64>(), 8);
        assert_eq!(offset_of!(AsioInt64, hi), 0);
        assert_eq!(offset_of!(AsioInt64, lo), 4);

        assert_eq!(size_of::<AsioBufferInfo>(), 24);
        assert_eq!(offset_of!(AsioBufferInfo, is_input), 0);
        assert_eq!(offset_of!(AsioBufferInfo, channel_num), 4);
        assert_eq!(offset_of!(AsioBufferInfo, buffers), 8);

        assert_eq!(size_of::<AsioChannelInfo>(), 52);
        assert_eq!(offset_of!(AsioChannelInfo, channel), 0);
        assert_eq!(offset_of!(AsioChannelInfo, is_input), 4);
        assert_eq!(offset_of!(AsioChannelInfo, is_active), 8);
        assert_eq!(offset_of!(AsioChannelInfo, channel_group), 12);
        assert_eq!(offset_of!(AsioChannelInfo, sample_type), 16);
        assert_eq!(offset_of!(AsioChannelInfo, name), 20);

        assert_eq!(size_of::<AsioClockSource>(), 48);
        assert_eq!(offset_of!(AsioClockSource, index), 0);
        assert_eq!(offset_of!(AsioClockSource, is_current_source), 12);
        assert_eq!(offset_of!(AsioClockSource, name), 16);

        assert_eq!(size_of::<AsioCallbacks>(), 32);
        assert_eq!(offset_of!(AsioCallbacks, buffer_switch), 0);
        assert_eq!(offset_of!(AsioCallbacks, sample_rate_did_change), 8);
        assert_eq!(offset_of!(AsioCallbacks, asio_message), 16);
        assert_eq!(offset_of!(AsioCallbacks, buffer_switch_time_info), 24);

        assert_eq!(size_of::<AsioTimeInfo>(), 48);
        assert_eq!(offset_of!(AsioTimeInfo, speed), 0);
        assert_eq!(offset_of!(AsioTimeInfo, system_time), 8);
        assert_eq!(offset_of!(AsioTimeInfo, sample_position), 16);
        assert_eq!(offset_of!(AsioTimeInfo, sample_rate), 24);
        assert_eq!(offset_of!(AsioTimeInfo, flags), 32);
        assert_eq!(offset_of!(AsioTimeInfo, reserved), 36);

        assert_eq!(size_of::<AsioTimeCode>(), 84);
        assert_eq!(size_of::<AsioTime>(), 148);
        assert_eq!(offset_of!(AsioTime, time_info), 16);
        assert_eq!(offset_of!(AsioTime, time_code), 64);

        assert_eq!(size_of::<IAsioVtbl>(), 24 * 8);
        assert_eq!(offset_of!(IAsioVtbl, init), 0x18);
        assert_eq!(offset_of!(IAsioVtbl, create_buffers), 0x98);
        assert_eq!(offset_of!(IAsioVtbl, control_panel), 0xA8);
        assert_eq!(offset_of!(IAsioVtbl, output_ready), 0xB8);
    }

    #[test]
    fn asio_int64_hi_lo_roundtrip_above_u32_max() {
        let value = 0x0123_4567_89AB_CDEF_u64;
        let packed = AsioInt64::from_u64(value);
        assert_eq!(packed.hi, 0x0123_4567);
        assert_eq!(packed.lo, 0x89AB_CDEF);
        assert_eq!(packed.to_u64(), value);
    }

    #[test]
    fn i16_and_asio_i32_roundtrip_is_bit_exact() {
        for s in i16::MIN..=i16::MAX {
            let wide = i16_to_asio_i32(s);
            let back = asio_i32_to_i16(wide);
            assert_eq!(back, s, "mismatch at sample {s} (wide={wide:#x})");
        }
        assert_eq!(asio_i32_to_i16(i32::MAX), i16::MAX);
        assert_eq!(asio_i32_to_i16(i32::MIN), i16::MIN);
    }

    #[test]
    fn write_cstr_truncated_always_nul_terminates() {
        let mut buf = [0xAA_u8; 8];
        unsafe { write_cstr_truncated(buf.as_mut_ptr(), buf.len(), "UAC1 ASIO LONG NAME") };
        assert_eq!(&buf, b"UAC1 AS\0");
    }
}
