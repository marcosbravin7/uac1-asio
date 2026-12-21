# Architecture & Technical Design

`uac1-asio` is a pure user-mode Windows ASIO driver written in Rust (`x86_64-pc-windows-msvc`). It bridges 64-bit `IASIO` hosts directly to Microsoft's inbox `usbaudio.sys` driver via WASAPI, eliminating any need for a custom kernel `.sys` driver or driver signing.

---

## System & Thread Architecture

```mermaid
flowchart LR
    subgraph DAW["DAW Host Process (x86_64)"]
        Host["DAW Audio & UI"]
        subgraph DLL["uac1_asio.dll (COM InprocServer32, Both)"]
            COM["IASIO COM Frontend (24-slot vtable)"]
            Watch["Config Watcher Thread (kAsioResetRequest)"]
            subgraph Engine["uac1-engine"]
                Cap["Capture Thread (MMCSS: Pro Audio)"]
                CapRB["rtrb SPSC capture_rb (i16)"]
                Ren["Render / Master ASIO Thread (MMCSS: Pro Audio)"]
                Loop["Loopback Thread (5 ms poll, normal priority)"]
                LoopRB["rtrb SPSC loopback_rb (f32)"]
            end
        end
    end

    subgraph IPC["Session-Local IPC & Config"]
        SHM["Shared Memory (Local\\uac1_asio_telemetry_v1)"]
        EVT["Auto-Reset Event (Local\\uac1_asio_config_changed_v1)"]
        CFG["config.json (%APPDATA%\\uac1-asio)"]
    end

    subgraph Panel["uac1-panel.exe (Standalone eframe/egui GUI)"]
        UI["Control Panel (Devices, Mode, Live Gain, Meters)"]
    end

    Host <-->|"IASIO / bufferSwitchTimeInfo"| COM
    COM -->|"start / stop"| Engine
    Cap -->|"wait-free push"| CapRB
    CapRB -->|"wait-free pop"| Ren
    Ren <-->|"zero-alloc callback"| COM
    Loop -->|"wait-free push"| LoopRB
    LoopRB -->|"non-blocking mix + soft-clip"| Ren
    Ren -.->|"relaxed atomics"| SHM
    SHM -.->|"30 Hz read"| UI
    UI -.->|"live gain atomic"| SHM
    UI -->|"atomic write"| CFG
    UI -->|"SetEvent"| EVT
    EVT --> Watch
    Watch -.->|"kAsioResetRequest"| Host
```

---

## Crate Layout

```text
uac1-asio/
├── .github/workflows/
│   └── release.yml       # Tag-triggered Windows x64 static-CRT release workflow
├── crates/
│   ├── uac1-engine/      # AudioBackend trait, WASAPI Exclusive/Shared, Loopback, DSP, IPC, config
│   ├── uac1-asio/        # cdylib: uac1_asio.dll (clean-room x64 IASIO COM driver)
│   ├── uac1-panel/       # eframe/egui Control Panel GUI (uac1-panel.exe)
│   ├── uac1-bench/       # Full-duplex stability & latency benchmark CLI
│   └── asio-test-host/   # Automated COM/ASIO lifecycle verification runner
├── scripts/
│   ├── register.ps1      # Elevated regsvr32 installer (+ panel co-location check)
│   ├── unregister.ps1    # Elevated regsvr32 uninstaller
│   └── release/
│       ├── install.cmd   # End-user installer bundled in release zips
│       └── uninstall.cmd # End-user uninstaller bundled in release zips
└── docs/wiki/            # GitHub Wiki documentation pages
```

---

## Key Engineering Details

### 1. Real-Time Audio Thread Safety
- **Zero** heap allocations (`Vec::push`, `Box`, `String`, `format!`), **zero** locks (`Mutex`/`RwLock`), and **zero** file/console I/O inside `capture_thread_main`, `render_thread_main`, or `AsioAudioCallback::process`.
- Separate **Capture** and **Render** threads ensure `IAudioCaptureClient` packets are drained immediately even while a heavy VST plugin executes inside the DAW's `bufferSwitchTimeInfo`.
- Both threads initialize their own MTA COM apartment (`CoInitializeEx(COINIT_MULTITHREADED)`) and boost priority via MMCSS (`AvSetMmThreadCharacteristicsW("Pro Audio")`), avoiding cross-thread COM marshaling.

### 2. WASAPI Exclusive Alignment & Warmup Sync
- **Two-step `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` (`0x88890019`) handling:** queries `GetBufferSize()`, drops and re-activates a fresh `IAudioClient`, computes aligned `REFERENCE_TIME` (`((10_000_000.0 * frames / rate) + 0.5) as i64`), and re-initializes.
- **Period selection:** `48000 Hz` uses the minimum hardware period (`3.00 ms` / `144` frames, exact 48 samples per 1 ms USB frame); `44100 Hz` uses `10.00 ms` (`441` frames) to prevent `usbaudio.sys` `DATA_DISCONTINUITY` packet drops.
- **Steady-state warmup gate:** outputs silence until 6 consecutive render wakeups fall inside `[0.5T, 1.5T]`, then performs a single phase-aware ring-buffer trim before enabling audio and telemetry — eliminating startup spin-up XRuns.
- **Granular XRun tracking:** separates `DATA_DISCONTINUITY`, ring overrun, ring underflow, and clock-drift trims in `TelemetryBlock` (`#[repr(C)]`, `Ordering::Relaxed`).

### 3. Clean-Room Windows `x86_64` `IASIO` COM ABI
- Zero proprietary Steinberg ASIO SDK source or header files are included.
- Exact 24-slot `IAsioVtbl` (`IUnknown` + 21 ASIO methods) with compile-time `size_of` and `offset_of!` tests:
  - `NATIVE_INT64 == 0`: `AsioSamples` / `AsioTimeStamp` split into `{ hi: u32, lo: u32 }` (high word first).
  - `#pragma pack(push, 4)` struct layouts (`AsioBufferInfo` = 24 B, `AsioChannelInfo` = 52 B, `AsioClockSource` = 48 B, `AsioCallbacks` = 32 B, `AsioTimeInfo` = 48 B, `AsioTimeCode` = 84 B, `AsioTime` = 148 B).
- **COM conventions:** `ThreadingModel = "Both"`, `QueryInterface` accepts both `IID_IUnknown` and `CLSID_UAC1_ASIO`, and every exported `extern "system"` function is wrapped in `std::panic::catch_unwind`.
- **Host compatibility:** exposes `ASIOSTInt32LSB` (bit-exact `i16 ↔ i32` left-justified shift with rounding/saturation), supports arbitrary channel subsets in `createBuffers`, keeps `Box<[i32]>` double buffers pinned until after threads join, and implements `outputReady()` / `getSamplePosition()` 100% lock-free.

### 4. Loopback Mode DSP Pipeline
- Normal-priority background thread (`uac1-loopback`) polls WASAPI Shared Loopback every `5 ms` (avoiding `LOOPBACK | EVENTCALLBACK` virtual-cable quirks) and auto-recovers silently on disconnect or format change.
- Decodes `Float32`, `Pcm16`, `Pcm24`, `Pcm32`, mono-to-stereo, and multichannel (front L/R) without allocating.
- 4-point Catmull-Rom cubic Hermite streaming resampler handles `44.1 ↔ 48 ↔ 96 kHz` conversion plus a gentle PI fill-level controller (`±500 ppm` max trim, `< 0.87 cents`) targeting a `25 ms` ring-buffer fill.
- `18 ms` burst priming with linear fade-in/fade-out prevents clicks when desktop audio starts/pauses.
- `C¹`-continuous soft-clipping limiter passes `|x| <= 0.85` unchanged and smoothly saturates hotter sums into `[-1.0, 1.0]`.

### 5. Session-Local IPC & Shared Mode Fallback
- Uses `Local\` kernel objects so zero Administrator privileges are required at runtime:
  - `Local\uac1_asio_telemetry_v1` — shared-memory telemetry + live `live_mix_gain` atomic.
  - `Local\uac1_asio_config_changed_v1` — auto-reset event monitored by `uac1-asio-cfgwatch` to issue `kAsioResetRequest`.
  - `Local\uac1_asio_panel_mutex_v1` — enforces single-instance `uac1-panel.exe` and focuses the existing window on repeat launches.
- `WasapiSharedBackend` implements the same `AudioBackend` trait, enabling future backends (such as a direct **WinUSB** isochronous 1–2 ms backend) to plug in without rewriting the COM layer, mixer, or Control Panel UI.
