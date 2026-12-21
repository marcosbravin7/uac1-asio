# AGENTS.md — `uac1-asio`

This document captures the architectural decisions, hardware measurements, constraints, and implementation plan for **`uac1-asio`**, a modern, low-latency user-mode Windows ASIO driver designed for **USB Audio Class 1.0 (UAC1)** interfaces—specifically targeting the **Behringer U-Phoria UM2** (`VID_08BB&PID_2902`, Coolaudio V2902 / TI PCM2902).

---

## 1. Project Goals

1. **Low-Latency DAW Monitoring & Recording:**
   Deliver clean, crackle-free, low-latency full-duplex audio for recording and real-time monitoring (e.g., guitar amp sims / VST effects) in Windows DAWs, replacing ASIO4ALL and obsolete legacy drivers.
2. **Optional Non-Exclusivity ("Practice Mode"):**
   Allow playing desktop audio (YouTube, Spotify, backing tracks) while simultaneously monitoring an instrument through a DAW at low latency.
3. **Zero Kernel-Mode / Driver-Signing Friction:**
   Pure user-mode Windows ASIO COM DLL (`x86_64`) running over Microsoft's inbox `usbaudio.sys`. No custom `.sys` kernel driver, no Test Signing Mode, no EV code-signing certificate required.
4. **Clean User Experience:**
   Auto-detect UAC1 devices (`USB Audio CODEC` / `VID_08BB&PID_2902`), expose a clean Control Panel UI via `IASIO::controlPanel()`, and require zero manual config file editing.

---

## 2. Verified Hardware & Environment Findings

These measurements were taken directly on the target machine (Windows 11 24H2, Build `10.0.26100`):

* **Target Hardware:** Behringer U-Phoria UM2 (`USB\VID_08BB&PID_2902`, TI PCM2902 / Coolaudio V2902, USB 1.1 Full-Speed, 1 ms USB frames, 16-bit, 2-in / 2-out, 44.1 / 48 kHz).
* **Windows Inbox Driver:** `usbaudio.sys` (`10.0.26100.10248`), exposing `Speakers (... USB Audio CODEC )` and `Microphone (... USB Audio CODEC )`.
  * *Note:* Legacy `BEHRINGER USB AUDIO 2.8.40` (`usb-audio.de` / Ploytec) was previously bound to another USB port on this machine. `uac1-asio` intentionally targets Windows' modern inbox `usbaudio.sys` driver.
* **Measured WASAPI Capabilities on the UM2:**
  * **WASAPI Shared (`IAudioClient3`):** `usbaudio.sys` hard-locks `Default = Fundamental = Min = Max = 480 frames (10.00 ms)` at 48 kHz (32-bit float mix format). Shared Mode alone **cannot** go below 10 ms per direction on UAC1.
  * **WASAPI Exclusive (`IAudioClient`):** Both Render and Capture support **16-bit PCM, 2 channels, 48000 Hz and 44100 Hz**, with `MinimumDevicePeriod = 3.00 ms` (144 frames @ 48 kHz, ~6–9 ms estimated round-trip).
* **Installed Toolchain:** Rust (`cargo`, `rustc`) and `.NET` (`dotnet`). Primary implementation language is **Rust** (`x86_64-pc-windows-msvc`).

---

## 3. Architectural Decisions

### Selected Architecture: User-Mode Rust ASIO DLL over WASAPI Exclusive + Loopback Mix-In

```
┌──────────────────────────────────────────────────────────────────────┐
│  DAW (REAPER, Ableton, FL Studio, etc.)                              │
│    ↕  IASIO COM Interface (x64)                                      │
├──────────────────────────────────────────────────────────────────────┤
│  uac1_asio.dll (Rust cdylib)                                         │
│                                                                      │
│  ┌──────────────────────┐        ┌────────────────────────────────┐  │
│  │ ASIO COM Frontend    │◄──────►│ Audio Engine (Pro Audio MMCSS) │  │
│  │ - IASIO vtable       │        │ - WASAPI Exclusive Render 3ms  │  │
│  │ - Control Panel IPC  │        │ - WASAPI Exclusive Capture 3ms │  │
│  └──────────────────────┘        │ - Native 16-bit PCM (no resamp)│  │
│                                  └───────────────▲────────────────┘  │
│                                                  │ Lock-free SPSC    │
│                                  ┌───────────────┴────────────────┐  │
│                                  │ Optional Desktop Mix-In Thread │  │
│                                  │ - WASAPI Loopback capture from │  │
│                                  │   secondary/virtual output dev │  │
│                                  │ - Gain + soft-clip limiter     │  │
│                                  └────────────────────────────────┘  │
└──────────────────────────────────────────────────────────────────────┘
                                       ↕
                  Windows Inbox `usbaudio.sys` (UM2)
```

### Key Design Choices

1. **WASAPI Exclusive as the Primary Engine:**
   * Uses `AUDCLNT_SHAREMODE_EXCLUSIVE` + `AUDCLNT_STREAMFLAGS_EVENTCALLBACK`.
   * Matches the UM2's native format (`16-bit PCM, 2ch, 48000 Hz` default, `44100 Hz` optional) so Windows performs zero resampling or format conversion.
   * **Must handle `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` (`0x88890019`):** Perform the standard Windows two-step initialization (query `GetBufferSize()`, compute aligned `REFERENCE_TIME`, re-activate and re-initialize `IAudioClient`).
   * Dedicated real-time audio worker thread boosted via **MMCSS** (`AvSetMmThreadCharacteristicsW("Pro Audio")`).
   * **Shared Mode Fallback:** Provide an optional Shared Mode setting (10 ms) for casual use without exclusive locking.

2. **Solving Non-Exclusivity at 3 ms ("Practice Mode" / Desktop Mix-In):**
   * Because WASAPI Exclusive locks the UM2 from other Windows apps (like Chrome/YouTube), `uac1-asio` includes an optional **Desktop Mix-In** feature.
   * The user sets a virtual/secondary playback device (e.g., VB-Cable or an unused virtual endpoint) as Windows' default audio output.
   * `uac1-asio` captures that endpoint via **WASAPI Loopback** (`AUDCLNT_STREAMFLAGS_LOOPBACK`) on a separate non-blocking thread, converts/resamples if needed into a lock-free SPSC ring buffer, and **sums it directly into the UM2's 3 ms Exclusive output buffer** (with configurable gain and a soft-clipping limiter to prevent digital clipping).
   * Result: **3 ms DAW monitoring + YouTube/Spotify playback simultaneously.**

3. **Backend Abstraction (Future-Proofing for WinUSB):**
   * Keep the hardware I/O layer behind a clean Rust `AudioBackend` trait.
   * This allows adding a future **WinUSB direct USB 1.1 isochronous backend** (1–2 ms USB frames) without rewriting the ASIO COM layer, loopback mixer, or Control Panel UI.

4. **Control Panel & Configuration:**
   * Persist settings in `%APPDATA%\uac1-asio\config.json`.
   * `IASIO::controlPanel()` launches a lightweight native settings UI (either a helper `.exe` or Win32 dialog) exposing:
     * Input & Output device pickers (defaulting to UM2 / `USB Audio CODEC`).
     * Mode toggle: **Exclusive (Low Latency)** vs. **Shared**.
     * Sample rate (`48000 Hz` / `44100 Hz`) and buffer size selection.
     * Desktop Mix-In toggle, loopback source device picker, and mix-in gain slider.
     * Live diagnostics: actual achieved buffer frames, reported I/O latency, and XRun (underrun/overrun) counter.

---

## 4. Phased Implementation Plan

### Phase 0 — 3 ms Stability Benchmark CLI (`crates/uac1-bench`)
* **Goal:** Prove that 3 ms full-duplex WASAPI Exclusive on this UM2 and USB port is rock-solid and crackle-free *before* writing COM/ASIO boilerplate.
* **Deliverables:**
  * Enumerate active audio endpoints and locate the UM2 (`USB Audio CODEC`).
  * Initialize both Capture and Render in event-driven WASAPI Exclusive mode at `48000 Hz / 16-bit / 2ch` with minimum device period (`3.00 ms`, handling buffer alignment).
  * Run a real-time pass-through (input → output) on a `Pro Audio` MMCSS thread for a configurable duration.
  * Report achieved buffer size (frames & ms), estimated round-trip latency, timing jitter (min/avg/max callback delta), and XRun count.

### Phase 1 — Core ASIO COM Driver (`crates/uac1-asio`)
* **Goal:** Working 64-bit ASIO driver selectable in DAWs (REAPER, Ableton, FL Studio, etc.).
* **Deliverables:**
  * Clean-room Rust `IASIO` COM vtable & data structures (`x86_64` ABI).
  * COM server exports: `DllGetClassObject`, `DllCanUnloadNow`, `DllRegisterServer`, `DllUnregisterServer`.
  * Registry registration under `HKLM\SOFTWARE\ASIO\UAC1 ASIO` and `HKCR\CLSID\{...}`.
  * Full-duplex WASAPI Exclusive engine bridged to `ASIOCallbacks::bufferSwitch` / `bufferSwitchTimeInfo`.
  * Double-buffered ASIO sample buffers (`ASIOSTInt16LSB` or `ASIOSTInt32LSB` — prefer `ASIOSTInt32LSB` shifted from 16-bit if better supported across DAWs, or verify `ASIOSTInt16LSB` compatibility).
  * Graceful handling of `AUDCLNT_E_DEVICE_INVALIDATED` (notify DAW via `kAsioResetRequest` instead of crashing).
  * Minimal CLI host test tool (`crates/asio-test-host`) to load the DLL and verify lifecycle (`init` → `getChannels` → `createBuffers` → `start` → `stop` → `disposeBuffers`) without needing to open a full DAW on every edit.

### Phase 2 — Practice Mode (Desktop Audio Loopback Mix-In)
* **Goal:** Hear YouTube/desktop audio while monitoring an instrument in a DAW at 3 ms.
* **Deliverables:**
  * Separate WASAPI Loopback capture thread targeting a user-selected playback endpoint.
  * Lock-free SPSC ring buffer (e.g., `rtrb`) feeding the Exclusive render loop.
  * Sample-rate conversion (if loopback device isn't 48 kHz) and float32-to-int16 summing with gain control and soft clipping.
  * Verified zero impact on ASIO callback stability (if loopback underruns, it silently adds 0—never blocks the ASIO thread).

### Phase 3 — Control Panel UI, Shared Fallback & Packaging
* **Goal:** Polished daily-driver experience.
* **Deliverables:**
  * Control panel UI launched from `IASIO::controlPanel()` (updating `config.json` and signaling the driver to trigger `kAsioResetRequest` when settings change).
  * Optional WASAPI Shared Mode backend toggle.
  * Simple install/uninstall script (`register.ps1` / `unregister.ps1`) for `regsvr32`.

---

## 5. Critical Engineering Rules for Agents

1. **Real-Time Audio Thread Safety (Non-Negotiable):**
   * **NEVER** allocate on the heap (`Vec::push`, `Box`, `String`, `format!`), acquire a `Mutex`/`RwLock`, perform file/console I/O, or call blocking Win32 APIs inside the WASAPI/ASIO audio callback loop.
   * Use pre-allocated buffers, lock-free SPSC ring buffers (`rtrb` or `ringbuf`), and `std::sync::atomic` for telemetry and gain/config updates.
2. **COM & ABI Correctness:**
   * On `x86_64` Windows, `thiscall` and `stdcall` both map to the standard Microsoft x64 calling convention (`extern "system"`). (If 32-bit `i686` is ever added later, note that `IASIO` historically uses `thiscall`, not `stdcall`, on 32-bit x86.)
   * Initialize COM (`CoInitializeEx(COINIT_MULTITHREADED)`) inside the dedicated audio worker thread; do not assume the DAW's calling thread apartment matches.
   * Never unwind panics across FFI/COM boundaries—wrap every exported `extern "system"` method in `std::panic::catch_unwind`.
3. **ASIO Spec & Licensing:**
   * Do not copy proprietary Steinberg ASIO SDK source/header files into the repository. Define the binary-compatible `IASIO` COM vtable, structs, and constants cleanly in Rust.
4. **Workspace Structure (Suggested Cargo Workspace):**
   ```text
   uac1-asio/
   ├── AGENTS.md
   ├── Cargo.toml                  # Cargo workspace root
   ├── crates/
   │   ├── uac1-engine/            # AudioBackend trait, WASAPI Exclusive/Shared, Loopback mixer
   │   ├── uac1-asio/              # cdylib: IASIO COM DLL (uac1_asio.dll)
   │   ├── uac1-bench/             # Phase 0: 3 ms full-duplex stability & latency benchmark CLI
   │   ├── uac1-panel/             # Control Panel GUI (launched by IASIO::controlPanel)
   │   └── asio-test-host/         # Automated COM/ASIO lifecycle test runner
   └── scripts/
       ├── register.ps1
       └── unregister.ps1
   ```
5. **Key Rust Crates to Prefer:**
   * `windows` (official Microsoft Win32/COM bindings for WASAPI, MMCSS, Registry, COM).
   * `rtrb` (wait-free real-time SPSC ring buffer).
   * `serde` + `serde_json` (config persistence).
   * `eframe` / `egui` or native Win32 (for lightweight `uac1-panel` GUI).
