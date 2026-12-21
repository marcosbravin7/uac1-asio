//! Lock-free Windows IPC between `uac1_asio.dll` and `uac1-panel.exe`.
//!
//! Uses session-local (`Local\`) kernel objects so zero Administrator rights
//! are required:
//! - Shared Memory (`Local\uac1_asio_telemetry_v1`) maps [`SharedTelemetry`]
//!   for 30 Hz live meters/diagnostics and glitch-free live Mix-In Gain writes.
//! - Auto-reset Event (`Local\uac1_asio_config_changed_v1`) signals the running
//!   ASIO driver to issue `kAsioResetRequest` when structural config changes.
//! - Named Mutex (`Local\uac1_asio_panel_mutex_v1`) enforces single-instance UI.

use core::mem::size_of;
use core::ops::Deref;
use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent,
};
use windows::core::HSTRING;

use crate::config::EngineMode;
use crate::devices::OwnedHandle;
use crate::error::{EngineError, Result};
use crate::telemetry::{DriverState, TelemetryBlock};

pub const TELEMETRY_SHM_NAME: &str = r"Local\uac1_asio_telemetry_v1";
pub const CONFIG_CHANGED_EVENT_NAME: &str = r"Local\uac1_asio_config_changed_v1";
pub const PANEL_MUTEX_NAME: &str = r"Local\uac1_asio_panel_mutex_v1";

const SHM_MAGIC: u32 = 0x5541_4331; // "UAC1"
const SHM_VERSION: u32 = 1;

/// C-compatible shared-memory layout mapped by `uac1_asio.dll` and `uac1-panel.exe`.
#[repr(C)]
pub struct SharedTelemetry {
    pub magic: AtomicU32,
    pub version: AtomicU32,
    pub owner_pid: AtomicU32,
    pub active_mode: AtomicU32,
    pub telemetry: TelemetryBlock,
}

impl SharedTelemetry {
    fn initialize_in_place(&self) {
        self.magic.store(0, Ordering::Release);
        self.version.store(SHM_VERSION, Ordering::Relaxed);
        self.owner_pid.store(0, Ordering::Relaxed);
        self.active_mode.store(0, Ordering::Relaxed);
        self.telemetry.set_state(DriverState::Stopped);
        self.telemetry.sample_rate.store(0, Ordering::Relaxed);
        self.telemetry.hw_period_frames.store(0, Ordering::Relaxed);
        self.telemetry.callback_frames.store(0, Ordering::Relaxed);
        self.telemetry
            .input_latency_frames
            .store(0, Ordering::Relaxed);
        self.telemetry
            .output_latency_frames
            .store(0, Ordering::Relaxed);
        self.telemetry.reset_stats();
        self.telemetry.set_live_mix_gain(0.75);
        self.magic.store(SHM_MAGIC, Ordering::Release);
    }
}

/// Owned mapping + view of a [`SharedTelemetry`] named shared-memory section.
pub struct SharedTelemetryRegion {
    _mapping: OwnedHandle,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    is_owner: bool,
}

// Safety: `SharedTelemetry` consists exclusively of `AtomicU32` / `AtomicU64`
// fields and the backing file mapping remains alive for the lifetime of `view`.
unsafe impl Send for SharedTelemetryRegion {}
unsafe impl Sync for SharedTelemetryRegion {}

impl SharedTelemetryRegion {
    /// Creates (or re-opens and claims ownership of) a named shared-memory region.
    pub fn create_or_open_owner(name: &str) -> Result<Self> {
        let wide = HSTRING::from(name);
        let size = size_of::<SharedTelemetry>() as u32;
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                size,
                &wide,
            )?
        };
        let mapping = OwnedHandle(handle);
        let view = unsafe { MapViewOfFile(mapping.0, FILE_MAP_ALL_ACCESS, 0, 0, size as usize) };
        if view.Value.is_null() {
            return Err(EngineError::InvalidConfig(
                "MapViewOfFile returned null for shared telemetry".into(),
            ));
        }

        let region = Self {
            _mapping: mapping,
            view,
            is_owner: true,
        };
        let shared = region.shared();
        if shared.magic.load(Ordering::Acquire) != SHM_MAGIC
            || shared.version.load(Ordering::Acquire) != SHM_VERSION
        {
            shared.initialize_in_place();
        }
        shared
            .owner_pid
            .store(std::process::id(), Ordering::Release);
        Ok(region)
    }

    /// Opens an existing named shared-memory region as a non-owning viewer (`uac1-panel.exe`).
    pub fn open_existing(name: &str) -> Option<Self> {
        let wide = HSTRING::from(name);
        let handle = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, &wide) }.ok()?;
        let mapping = OwnedHandle(handle);
        let view = unsafe {
            MapViewOfFile(
                mapping.0,
                FILE_MAP_ALL_ACCESS,
                0,
                0,
                size_of::<SharedTelemetry>(),
            )
        };
        if view.Value.is_null() {
            return None;
        }
        let region = Self {
            _mapping: mapping,
            view,
            is_owner: false,
        };
        let shared = region.shared();
        if shared.magic.load(Ordering::Acquire) != SHM_MAGIC
            || shared.version.load(Ordering::Acquire) != SHM_VERSION
        {
            return None;
        }
        Some(region)
    }

    /// Returns a reference to the mapped [`SharedTelemetry`] header + block.
    #[inline]
    pub fn shared(&self) -> &SharedTelemetry {
        // Safety: View is valid for at least `size_of::<SharedTelemetry>()` bytes
        // and Windows maps file mappings on page-aligned addresses.
        unsafe { &*(self.view.Value as *const SharedTelemetry) }
    }

    /// Returns a reference to the inner [`TelemetryBlock`].
    #[inline]
    pub fn telemetry(&self) -> &TelemetryBlock {
        &self.shared().telemetry
    }

    /// Returns the PID of the currently attached driver host (`0` if none).
    #[inline]
    pub fn owner_pid(&self) -> u32 {
        self.shared().owner_pid.load(Ordering::Acquire)
    }

    /// Updates the reported active engine mode (`Exclusive` or `Shared`).
    #[inline]
    pub fn set_active_mode(&self, mode: EngineMode) {
        let val = match mode {
            EngineMode::Exclusive => 0,
            EngineMode::Shared => 1,
        };
        self.shared().active_mode.store(val, Ordering::Relaxed);
    }

    /// Reads the reported active engine mode.
    #[inline]
    pub fn active_mode(&self) -> EngineMode {
        match self.shared().active_mode.load(Ordering::Relaxed) {
            1 => EngineMode::Shared,
            _ => EngineMode::Exclusive,
        }
    }
}

impl Drop for SharedTelemetryRegion {
    fn drop(&mut self) {
        if self.is_owner && !self.view.Value.is_null() {
            let shared = self.shared();
            shared.telemetry.set_state(DriverState::Stopped);
            shared.telemetry.set_mix_in_active(false);
            shared.owner_pid.store(0, Ordering::Release);
        }
        if !self.view.Value.is_null() {
            unsafe {
                let _ = UnmapViewOfFile(self.view);
            }
        }
    }
}

/// Telemetry destination backed either by an in-process [`TelemetryBlock`] or
/// a cross-process [`SharedTelemetryRegion`].
#[derive(Clone)]
pub enum TelemetrySink {
    Local(Arc<TelemetryBlock>),
    Shared(Arc<SharedTelemetryRegion>),
}

impl TelemetrySink {
    /// Creates an in-process local telemetry sink (used by `uac1-bench` and tests).
    pub fn local() -> Self {
        Self::Local(Arc::new(TelemetryBlock::new()))
    }

    /// Creates or attaches to `Local\uac1_asio_telemetry_v1`, falling back to
    /// local memory if Windows denies creating the mapping.
    pub fn shared_or_local() -> Self {
        match SharedTelemetryRegion::create_or_open_owner(TELEMETRY_SHM_NAME) {
            Ok(region) => Self::Shared(Arc::new(region)),
            Err(_) => Self::local(),
        }
    }

    /// Publishes the active engine mode when backed by shared memory.
    #[inline]
    pub fn set_active_mode(&self, mode: EngineMode) {
        if let Self::Shared(region) = self {
            region.set_active_mode(mode);
        }
    }
}

impl Default for TelemetrySink {
    fn default() -> Self {
        Self::local()
    }
}

impl Deref for TelemetrySink {
    type Target = TelemetryBlock;

    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Local(block) => block,
            Self::Shared(region) => region.telemetry(),
        }
    }
}

/// Creates (or opens) the auto-reset event signaling configuration reloads.
pub fn create_config_changed_event() -> Result<OwnedHandle> {
    create_named_config_event(CONFIG_CHANGED_EVENT_NAME)
}

/// Creates (or opens) an auto-reset named config-changed event.
pub fn create_named_config_event(name: &str) -> Result<OwnedHandle> {
    let wide = HSTRING::from(name);
    let handle = unsafe { CreateEventW(None, false, false, &wide)? };
    Ok(OwnedHandle(handle))
}

/// Signals the running ASIO driver that `config.json` has changed.
/// Returns `true` if a listener had the event open and was signaled.
pub fn signal_config_changed() -> bool {
    signal_named_config_event(CONFIG_CHANGED_EVENT_NAME)
}

/// Signals a named auto-reset event if it currently exists.
pub fn signal_named_config_event(name: &str) -> bool {
    let wide = HSTRING::from(name);
    let Ok(handle) = (unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &wide) }) else {
        return false;
    };
    let guard = OwnedHandle(handle);
    unsafe { SetEvent(guard.0) }.is_ok()
}

/// Single-instance guard for `uac1-panel.exe`.
pub struct PanelInstanceGuard {
    _handle: OwnedHandle,
    pub already_running: bool,
}

impl PanelInstanceGuard {
    /// Acquires the session-local panel mutex.
    pub fn acquire() -> Result<Self> {
        let wide = HSTRING::from(PANEL_MUTEX_NAME);
        let handle = unsafe { CreateMutexW(None, false, &wide)? };
        let already_running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        Ok(Self {
            _handle: OwnedHandle(handle),
            already_running,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::WaitForMultipleObjects;

    fn unique_name(label: &str) -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!(r"Local\uac1_test_{label}_{}_{nanos}", std::process::id())
    }

    #[test]
    fn shared_telemetry_owner_and_viewer_sync_atomics() {
        let name = unique_name("shm");
        let owner = SharedTelemetryRegion::create_or_open_owner(&name).unwrap();
        assert_eq!(owner.owner_pid(), std::process::id());

        owner.set_active_mode(EngineMode::Shared);
        owner.telemetry().set_state(DriverState::Running);
        owner.telemetry().set_live_mix_gain(0.5);

        let viewer = SharedTelemetryRegion::open_existing(&name).expect("viewer should open");
        assert_eq!(viewer.owner_pid(), std::process::id());
        assert_eq!(viewer.active_mode(), EngineMode::Shared);
        assert_eq!(viewer.telemetry().snapshot().state, DriverState::Running);

        // Viewer writes live mix-in gain -> owner sees it immediately.
        viewer.telemetry().set_live_mix_gain(1.35);
        assert!((owner.telemetry().live_mix_gain() - 1.35).abs() < 1e-6);

        drop(owner);
        assert_eq!(viewer.owner_pid(), 0);
        assert_eq!(viewer.telemetry().snapshot().state, DriverState::Stopped);
    }

    #[test]
    fn config_changed_event_wakes_waiter() {
        let name = unique_name("evt");
        let evt = create_named_config_event(&name).unwrap();
        assert!(signal_named_config_event(&name));
        let wait = unsafe { WaitForMultipleObjects(&[evt.0], false, 200) };
        assert_eq!(wait, WAIT_OBJECT_0);
    }
}
