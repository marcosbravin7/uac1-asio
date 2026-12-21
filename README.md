# uac1-asio

A modern, low-latency, pure user-mode 64-bit Windows ASIO driver written in Rust for **USB Audio Class 1.0 (UAC1)** interfaces — built and verified on the **Behringer U-Phoria UM2** (PCM2902 , Coolaudio V2902 chips) running over Microsoft's inbox `usbaudio.sys`. 

These cards have been neglected by behringer, as nowadays they tell you to use ASIO4ALL which isn't optimal at all for a discrete audio interface (I couldnt get anything less than 30ms of latency, actually unusable!). The last driver they made was Behringer USB Audio Driver v2.8.4 , released in I think 2010. It works substancially better than ASIO4ALL but as you can imagine it has its flaws and you have to get it from some dodgy sources.

Thats what has inspired this project, as consumers we should be able to use our hardware to it's full potential until it dies, and up to date drivers is a part of that. Shame of behringer for leaving us hanging!

---


## Installation Guide & Documentation

Download prebuilt Windows x64 binaries from **[GitHub Releases](https://github.com/marcosbravin7/uac1-asio/releases)**, or read the full guides for **[installation](github.com/marcosbravin7/uac1-asio/wiki/Installation-and-Setup)**, Loopback Mode vs. Shared Mode, DAW setup (Ableton Live, REAPER, FL Studio, standalone amp sims), troubleshooting, and technical architecture in the **[GitHub Wiki](https://github.com/marcosbravin7/uac1-asio/wiki)** (source pages in [`docs/wiki/`](docs/wiki/)).

---
## Key Technical and Architectural Decisions
For windows drivers, the only realistic choices of language where Rust or C++, and I wanted to learn a bit of it (and the agents love it!). 

Custom .sys kernel drivers are way too expensive and complicated, so it was opted to use the default built in usbaudio.sys in event-driven WASAPI, also avoiding kernel stuff.

Having a non-exclusivity mode was a huge priority for me, as I often use my DAW to monitor my instruments and play youtube/spotify/media at the same time to learn a song or practice. This mode should also have low latency to fullfill said purpose, so usual shared mode as Flex-asio offers wouldn't be sufficient. That's why it was opted to add the loopback mode, that does the typical virtual output into input. This was kinda tricky but it ended up performing amazing, adding zero extra latency!

Messing with the settings in a config file is a pain in the ass, so it was opted to make a GUI with eframe.

---

## Compatibilty

It hasn't been tested but it should work in other cards that have the same chips, like UCA202, UCA222, UFO202, older U-Phoria/Xenyx USB mixers (e.g., Xenyx Q502USB / Q802USB / Q1002USB / 302USB), Guitar Link UCG102.

Also MAYBE on Alesis MultiMix USB (16-bit models), Mackie/Alto/Peavey/Yamaha compact USB mixers that expose a 2-in/2-out USB Audio CODEC, generic eBay/AliExpress PCM290x interfaces, USB phono/cassette capture boxes, and many older USB guitar cables/headsets.

To check which of your devices are compatible run 

```powershell
.\target\release\uac1-bench.exe --list
```


## Verified Performance (Behringer UM2, Windows 11 24H2)

| Host / Mode | Sample Rate | Buffer | Latency |
| :--- | :--- | :--- | :--- |
| **Ableton Live 12** (Exclusive) | `48000 Hz` | `144` samples (`3.00 ms`) | **`4.50 ms` in / `4.00 ms` out** (`8.50 ms` total) |
| `uac1-bench` (Exclusive + Loopback) | `48000 Hz` | `144` frames (`3.00 ms`) | `7.50 ms` est. RT (excl. ~1 ms USB framing) |
| `uac1-bench` (Exclusive) | `44100 Hz` | `441` frames (`10.00 ms`) | `24.99 ms` est. RT |
| `uac1-bench` (Shared fallback) | `48000 Hz` | `480` frames (`10.00 ms`) | `30.00 ms` est. RT |

> **Why `10.00 ms` at `44.1 kHz`?** USB 1.1 Full-Speed operates on `1.000 ms` isochronous frames. `48 kHz` aligns cleanly at `48` samples/ms (`3.00 ms` = `144` frames), whereas `44.1 kHz` (`44.1` samples/ms) triggers continuous `usbaudio.sys` `DATA_DISCONTINUITY` packet drops at `3 ms` and locks cleanly at `10.00 ms` (`441` frames).

---

## Key Features

- **Low-Latency Full-Duplex WASAPI Exclusive Engine:** Dedicated `Pro Audio` MMCSS Capture and Render threads with zero heap allocations, zero locks, and zero I/O in the audio path, plus two-step `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` handling and warmup phase synchronization.
- **Loopback Mode (Desktop Audio Mix-In):** Hear YouTube, Spotify, or backing tracks simultaneously while monitoring an instrument through your DAW at `3 ms` — isolated `5 ms` polling WASAPI Loopback thread, 4-point cubic Hermite resampler, PI clock-drift controller (`±500 ppm`), clickless fade-in/out, and transparent soft-clipping limiter.
- **Control Panel UI (`uac1-panel.exe`):** Standalone `eframe`/`egui` control panel launched directly from your DAW's ASIO **Hardware Setup** button (`IASIO::controlPanel()`). Includes device pickers, Exclusive/Shared toggle, sample rate & buffer size in samples (`144 / 288 / 432 / 576` @ 48 kHz), Loopback Mode toggle, glitch-free live Mix-In Gain slider, live L/R dBFS meters & latency status, and automatic `kAsioResetRequest` on structural changes.
- **Optional WASAPI Shared Mode Fallback:** Non-exclusive `10 ms` mode where Windows natively mixes desktop audio into the UM2 without needing a secondary/virtual loopback output.
- **Clean-Room `x86_64` `IASIO` COM Server:** Binary-compatible Windows x64 `IASIO` vtable (no proprietary Steinberg ASIO SDK source files included), exposing `ASIOSTInt32LSB` and panic-safe `extern "system"` exports.

---

## Workspace Structure

```text
uac1-asio/
├── crates/
│   ├── uac1-engine/      # AudioBackend trait, WASAPI Exclusive/Shared, Loopback, DSP, IPC, config
│   ├── uac1-asio/        # cdylib: uac1_asio.dll (clean-room x64 IASIO COM driver)
│   ├── uac1-panel/       # eframe/egui Control Panel GUI (uac1-panel.exe)
│   ├── uac1-bench/       # Full-duplex stability & latency benchmark CLI
│   └── asio-test-host/   # Automated COM/ASIO lifecycle verification runner
└── scripts/
    ├── register.ps1      # Elevated regsvr32 installer (+ panel co-location check)
    └── unregister.ps1    # Elevated regsvr32 uninstaller
```

---

## Build & Install

Requires **Rust** (`x86_64-pc-windows-msvc`) and **Visual Studio Build Tools (C++ workload + Windows 11 SDK)**.

```powershell
# 1. Clone the repository
git clone https://github.com/marcosbravin7/uac1-asio.git
cd uac1-asio

# 2. Build all release binaries & run tests
cargo test --workspace
cargo build --release --workspace

# 3. Register the ASIO driver (in an Administrator PowerShell)
.\scripts\register.ps1
```

To uninstall cleanly (in an Administrator PowerShell):

```powershell
.\scripts\unregister.ps1
```

---

## Loopback Mode Setup (3 ms DAW + Desktop Audio)

1. Open your DAW's ASIO settings button (launches `uac1-panel.exe` — both `uac1_asio.dll` and `uac1-panel.exe` live side-by-side in `target\release`).
2. Keep **Mode** on **Exclusive (Low Latency)** at **`48000 Hz (3.0 ms)`** *(use **Shared Mode** instead only if you want zero loopback routing and don't mind a fixed 10 ms buffer)*.
3. Check **Enable Loopback Mode** and pick a secondary/virtual playback device (e.g., **VB-Cable** or an unused virtual endpoint such as *Steam Streaming Speakers*).
4. In Windows Sound Settings, set that **same device** as Windows' default Output device.
5. Click **Apply & Reload Driver** (your DAW resets automatically via `kAsioResetRequest`), then adjust **Live Gain** in real time with zero glitches.

---

## Testing Utilities

```powershell
# List endpoints & probe Exclusive 16-bit capabilities
.\target\release\uac1-bench.exe --list

# Audible 440 Hz tone test at 3 ms
.\target\release\uac1-bench.exe --mode tone --duration 15

# Centered live Mic/Line (1) or Hi-Z Inst (2) monitoring + loopback mix-in
.\target\release\uac1-bench.exe --mode passthrough --mono-in 1 --mix-in "Steam Streaming" --mix-gain 0.75 --duration 30

# Shared Mode fallback benchmark (10 ms)
.\target\release\uac1-bench.exe --shared --mode silence --duration 10

# Automated COM/ASIO lifecycle test (direct DLL or --registered)
.\target\release\asio-test-host.exe --duration 5 --sample-rate 48000 --subset
.\target\release\asio-test-host.exe --registered --duration 5 --subset
```

---

## License

Dual-licensed under **MIT** or **Apache-2.0**. `IASIO` COM interfaces and structs are clean-room Rust definitions implementing the binary ABI; no proprietary Steinberg ASIO SDK files are redistributed.
