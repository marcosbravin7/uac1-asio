//! Windows Core Audio (WASAPI) endpoint enumeration and UAC1/UM2 resolution.

use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_Device_FriendlyName, PKEY_DeviceInterface_FriendlyName,
};
use windows::Win32::Devices::Properties::DEVPKEY_Device_InstanceId;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, PROPERTYKEY, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_EXCLUSIVE, DEVICE_STATE_ACTIVE, EDataFlow, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture, eRender,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::core::{HSTRING, PWSTR};

use crate::error::{EngineError, Result};

/// Hardware ID substring identifying the Behringer U-Phoria UM2 (TI PCM2902 / Coolaudio V2902).
pub const UM2_HARDWARE_ID_TOKEN: &str = "VID_08BB&PID_2902";

/// Inbox `usbaudio.sys` friendly name token for TI PCM2902 / UAC1 audio CODEC devices.
pub const UAC1_NAME_TOKEN: &str = "USB Audio CODEC";

/// Audio endpoint direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointFlow {
    Capture,
    Render,
}

impl EndpointFlow {
    pub(crate) fn as_data_flow(self) -> EDataFlow {
        match self {
            Self::Capture => eCapture,
            Self::Render => eRender,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Capture => "Capture",
            Self::Render => "Render",
        }
    }
}

/// Discovered active Windows audio endpoint with probed Exclusive capabilities.
#[derive(Debug, Clone)]
pub struct AudioEndpointInfo {
    /// Stable WASAPI endpoint ID string (used with `IMMDeviceEnumerator::GetDevice`).
    pub id: String,
    /// Human-readable friendly name (e.g. `Speakers (USB Audio CODEC)`).
    pub friendly_name: String,
    /// Parent device interface name (e.g. `USB Audio CODEC`).
    pub interface_name: String,
    /// Underlying PnP instance ID (e.g. `SWD\MMDEVAPI\...` or `USB\VID_08BB&PID_2902\...`).
    pub instance_id: String,
    /// Capture or Render direction.
    pub flow: EndpointFlow,
    /// `true` if this endpoint matches the target UM2 / UAC1 codec tokens.
    pub is_uac1_um2_match: bool,
    /// Minimum device period in 100 ns units (`REFERENCE_TIME`).
    pub min_period_hns: i64,
    /// Default device period in 100 ns units (`REFERENCE_TIME`).
    pub default_period_hns: i64,
    /// Whether `48000 Hz / 16-bit / 2ch` Exclusive PCM is supported.
    pub supports_exclusive_48k_16bit: bool,
    /// Whether `44100 Hz / 16-bit / 2ch` Exclusive PCM is supported.
    pub supports_exclusive_44k1_16bit: bool,
}

impl AudioEndpointInfo {
    /// Returns the minimum device period in milliseconds.
    pub fn min_period_ms(&self) -> f64 {
        self.min_period_hns as f64 / 10_000.0
    }

    /// Returns the default device period in milliseconds.
    pub fn default_period_ms(&self) -> f64 {
        self.default_period_hns as f64 / 10_000.0
    }
}

/// RAII guard for COM multithreaded apartment initialization.
///
/// Only calls `CoUninitialize` when `CoInitializeEx` returned `S_OK` or `S_FALSE`.
/// If the caller thread is already initialized as STA (`RPC_E_CHANGED_MODE`),
/// we leave the apartment intact and do not uninitialize it.
pub(crate) struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub(crate) fn init_mta() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(EngineError::Windows(windows::core::Error::from_hresult(hr)))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// RAII wrapper for a Win32 `HANDLE` that closes it on drop.
pub(crate) struct OwnedHandle(pub(crate) HANDLE);

// Safety: Win32 event handles are thread-safe kernel objects and may be moved
// or waited on across threads.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// RAII wrapper ensuring `CoTaskMemFree` is called for `PWSTR` returned by `GetId`.
struct CoTaskPwstr(PWSTR);

impl Drop for CoTaskPwstr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.0 as *const core::ffi::c_void)) };
        }
    }
}

/// RAII wrapper ensuring `PropVariantClear` is called for `PROPVARIANT`.
struct OwnedPropVariant(PROPVARIANT);

impl Drop for OwnedPropVariant {
    fn drop(&mut self) {
        unsafe {
            let _ = PropVariantClear(&mut self.0);
        }
    }
}

/// Builds a native `WAVE_FORMAT_PCM` 16-bit, 2-channel format descriptor.
pub fn build_pcm16_stereo_format(sample_rate: u32) -> WAVEFORMATEX {
    let channels: u16 = 2;
    let bits_per_sample: u16 = 16;
    let block_align = channels * (bits_per_sample / 8);
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: bits_per_sample,
        cbSize: 0,
    }
}

fn read_device_id(device: &IMMDevice) -> Result<String> {
    let raw = unsafe { device.GetId()? };
    let guard = CoTaskPwstr(raw);
    let id = unsafe { guard.0.to_string() }
        .map_err(|e| EngineError::InvalidConfig(format!("invalid UTF-16 device ID: {e}")))?;
    Ok(id)
}

fn read_string_property(
    store: &windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore,
    key: &PROPERTYKEY,
) -> String {
    let Ok(val) = (unsafe { store.GetValue(key) }) else {
        return String::new();
    };
    let guard = OwnedPropVariant(val);
    unsafe {
        let inner = &guard.0.Anonymous.Anonymous;
        if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
            inner.Anonymous.pwszVal.to_string().unwrap_or_default()
        } else {
            String::new()
        }
    }
}

fn probe_exclusive_support(device: &IMMDevice, sample_rate: u32) -> (bool, i64, i64) {
    let Ok(client) = (unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }) else {
        return (false, 0, 0);
    };

    let mut default_hns: i64 = 0;
    let mut min_hns: i64 = 0;
    let _ = unsafe { client.GetDevicePeriod(Some(&mut default_hns), Some(&mut min_hns)) };

    let wfx = build_pcm16_stereo_format(sample_rate);
    let supported =
        unsafe { client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &wfx, None) }.is_ok();

    (supported, min_hns, default_hns)
}

fn matches_token_ci(haystack: &str, token: &str) -> bool {
    haystack.to_ascii_lowercase().contains(&token.to_ascii_lowercase())
}

fn is_um2_hardware_match(friendly_name: &str, interface_name: &str, instance_id: &str) -> bool {
    matches_token_ci(instance_id, UM2_HARDWARE_ID_TOKEN)
        || matches_token_ci(friendly_name, UM2_HARDWARE_ID_TOKEN)
        || matches_token_ci(interface_name, UM2_HARDWARE_ID_TOKEN)
}

fn is_uac1_codec_match(friendly_name: &str, interface_name: &str) -> bool {
    matches_token_ci(friendly_name, UAC1_NAME_TOKEN)
        || matches_token_ci(interface_name, UAC1_NAME_TOKEN)
}

/// Enumerates all active WASAPI endpoints for the given flow direction.
pub fn enumerate_endpoints(flow: EndpointFlow) -> Result<Vec<AudioEndpointInfo>> {
    let _com = ComGuard::init_mta()?;

    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let collection =
        unsafe { enumerator.EnumAudioEndpoints(flow.as_data_flow(), DEVICE_STATE_ACTIVE)? };
    let count = unsafe { collection.GetCount()? };

    let instance_id_key = PROPERTYKEY {
        fmtid: DEVPKEY_Device_InstanceId.fmtid,
        pid: DEVPKEY_Device_InstanceId.pid,
    };

    let mut result = Vec::with_capacity(count as usize);
    for i in 0..count {
        let Ok(device) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        let Ok(id) = read_device_id(&device) else {
            continue;
        };

        let (friendly_name, interface_name, instance_id) =
            if let Ok(store) = unsafe { device.OpenPropertyStore(STGM_READ) } {
                (
                    read_string_property(&store, &PKEY_Device_FriendlyName),
                    read_string_property(&store, &PKEY_DeviceInterface_FriendlyName),
                    read_string_property(&store, &instance_id_key),
                )
            } else {
                (String::new(), String::new(), String::new())
            };

        let (sup_48k, min_hns, default_hns) = probe_exclusive_support(&device, 48_000);
        let (sup_44k1, min_44k1, default_44k1) = probe_exclusive_support(&device, 44_100);
        let min_period_hns = if min_hns > 0 { min_hns } else { min_44k1 };
        let default_period_hns = if default_hns > 0 {
            default_hns
        } else {
            default_44k1
        };

        let is_uac1_um2_match = is_um2_hardware_match(&friendly_name, &interface_name, &instance_id)
            || is_uac1_codec_match(&friendly_name, &interface_name);

        result.push(AudioEndpointInfo {
            id,
            friendly_name,
            interface_name,
            instance_id,
            flow,
            is_uac1_um2_match,
            min_period_hns,
            default_period_hns,
            supports_exclusive_48k_16bit: sup_48k,
            supports_exclusive_44k1_16bit: sup_44k1,
        });
    }

    Ok(result)
}

/// Pure selection logic prioritizing:
/// 1. Exact ID match for `preferred`
/// 2. Case-insensitive substring match for `preferred` on friendly/interface/instance fields
/// 3. Auto-detect UM2 (`VID_08BB&PID_2902`)
/// 4. Auto-detect UAC1 (`USB Audio CODEC`)
pub fn select_best_endpoint<'a>(
    endpoints: &'a [AudioEndpointInfo],
    preferred: Option<&str>,
) -> Option<&'a AudioEndpointInfo> {
    if let Some(pref) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(exact) = endpoints.iter().find(|e| e.id.eq_ignore_ascii_case(pref)) {
            return Some(exact);
        }
        return endpoints.iter().find(|e| {
            matches_token_ci(&e.friendly_name, pref)
                || matches_token_ci(&e.interface_name, pref)
                || matches_token_ci(&e.instance_id, pref)
        });
    }

    if let Some(um2) = endpoints
        .iter()
        .find(|e| is_um2_hardware_match(&e.friendly_name, &e.interface_name, &e.instance_id))
    {
        return Some(um2);
    }

    endpoints
        .iter()
        .find(|e| is_uac1_codec_match(&e.friendly_name, &e.interface_name))
}

/// Resolves an active WASAPI endpoint by explicit ID/substring or UM2/UAC1 auto-detection.
pub fn resolve_endpoint(
    flow: EndpointFlow,
    preferred_id_or_name: Option<&str>,
) -> Result<AudioEndpointInfo> {
    let endpoints = enumerate_endpoints(flow)?;
    if let Some(found) = select_best_endpoint(&endpoints, preferred_id_or_name) {
        return Ok(found.clone());
    }

    let available = if endpoints.is_empty() {
        "none".to_string()
    } else {
        endpoints
            .iter()
            .map(|e| e.friendly_name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };

    let target = preferred_id_or_name.unwrap_or("UM2 / USB Audio CODEC");
    Err(EngineError::DeviceNotFound(format!(
        "{} endpoint matching '{target}' (available: {available})",
        flow.label()
    )))
}

/// Opens an `IMMDevice` by its exact WASAPI endpoint ID on the calling thread.
///
/// The caller must already have COM initialized on this thread.
pub(crate) fn open_device_by_id(device_id: &str) -> Result<IMMDevice> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let wide_id = HSTRING::from(device_id);
    let device = unsafe { enumerator.GetDevice(&wide_id)? };
    Ok(device)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_endpoint(
        id: &str,
        friendly_name: &str,
        interface_name: &str,
        instance_id: &str,
    ) -> AudioEndpointInfo {
        AudioEndpointInfo {
            id: id.into(),
            friendly_name: friendly_name.into(),
            interface_name: interface_name.into(),
            instance_id: instance_id.into(),
            flow: EndpointFlow::Render,
            is_uac1_um2_match: is_um2_hardware_match(friendly_name, interface_name, instance_id)
                || is_uac1_codec_match(friendly_name, interface_name),
            min_period_hns: 30_000,
            default_period_hns: 100_000,
            supports_exclusive_48k_16bit: true,
            supports_exclusive_44k1_16bit: true,
        }
    }

    #[test]
    fn pcm16_stereo_format_fields_are_exact() {
        let wfx = build_pcm16_stereo_format(48_000);
        let (tag, ch, rate, bits, align, avg, cb) = (
            wfx.wFormatTag,
            wfx.nChannels,
            wfx.nSamplesPerSec,
            wfx.wBitsPerSample,
            wfx.nBlockAlign,
            wfx.nAvgBytesPerSec,
            wfx.cbSize,
        );
        assert_eq!(tag, 1);
        assert_eq!(ch, 2);
        assert_eq!(rate, 48_000);
        assert_eq!(bits, 16);
        assert_eq!(align, 4);
        assert_eq!(avg, 192_000);
        assert_eq!(cb, 0);
    }

    #[test]
    fn selection_prefers_exact_id_then_substring_then_um2_then_uac1() {
        let eps = vec![
            mock_endpoint("id-realtek", "Speakers (Realtek)", "Realtek Audio", "HDAUDIO\\1234"),
            mock_endpoint(
                "id-generic",
                "Speakers (USB Audio CODEC )",
                "USB Audio CODEC",
                "USB\\VID_9999&PID_0001",
            ),
            mock_endpoint(
                "id-um2",
                "Speakers (2- USB Audio CODEC )",
                "2- USB Audio CODEC",
                "USB\\VID_08BB&PID_2902&MI_00\\123",
            ),
        ];

        // Auto-detect picks exact UM2 VID/PID over generic USB Audio CODEC
        assert_eq!(select_best_endpoint(&eps, None).unwrap().id, "id-um2");

        // Exact ID match wins even for non-UM2
        assert_eq!(
            select_best_endpoint(&eps, Some("id-realtek")).unwrap().id,
            "id-realtek"
        );

        // Case-insensitive substring match
        assert_eq!(
            select_best_endpoint(&eps, Some("realtek")).unwrap().id,
            "id-realtek"
        );

        // Missing explicit preference returns None (does not silently grab wrong device)
        assert!(select_best_endpoint(&eps, Some("nonexistent")).is_none());

        // Fallback to USB Audio CODEC when no VID/PID match exists
        let fallback_only = &eps[..2];
        assert_eq!(
            select_best_endpoint(fallback_only, None).unwrap().id,
            "id-generic"
        );
    }
}
