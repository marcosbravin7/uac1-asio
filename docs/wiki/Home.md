# `uac1-asio`

A modern, low-latency, pure user-mode 64-bit Windows ASIO driver written in Rust for **USB Audio Class 1.0 (UAC1)** interfaces — built and verified on the **Behringer U-Phoria UM2** (`VID_08BB&PID_2902`, Coolaudio V2902 / TI PCM2902) over Microsoft's inbox `usbaudio.sys` driver.

No kernel-mode `.sys` driver, no Test Signing Mode, no EV code-signing certificate, no legacy Ploytec driver, and no ASIO4ALL required.

---

## Key Capabilities

- **3 ms Low-Latency Full-Duplex Monitoring:** Drives native `16-bit PCM / 2ch / 48 kHz` directly over event-driven **WASAPI Exclusive** (`144` samples = `3.00 ms`), bypassing Windows' `10 ms` Shared Mode floor on UAC1 devices.
- **Loopback Mode (Desktop Audio Mix-In):** Hear YouTube, Spotify, or backing tracks simultaneously while monitoring an instrument through your DAW at `3 ms` — with **zero** added latency on the instrument path and a transparent soft-clipping limiter.
- **Optional Shared Mode Fallback:** Non-exclusive `10 ms` mode when you want Windows to share the UM2 natively without setting up a loopback output.
- **Native Control Panel (`uac1-panel.exe`):** Standalone dark-themed GUI launched straight from your DAW's **Hardware Setup** button, with device pickers, buffer selection in samples, live Mix-In Gain slider, live L/R dBFS meters, and automatic DAW reload on settings changes.
- **Multi-DAW Support:** Registers system-wide under `HKLM\SOFTWARE\ASIO\UAC1 ASIO` so Ableton Live, REAPER, FL Studio, Cubase, Studio One, Bitwig, and standalone amp sims discover it automatically.

---

## Verified Performance (Behringer U-Phoria UM2, Windows 11 24H2)

| Host / Mode | Sample Rate | Buffer | Latency | Result |
| :--- | :--- | :--- | :--- | :--- |
| **Ableton Live** (Exclusive) | `48000 Hz` | `144` samples (`3.00 ms`) | **`4.50 ms` in / `4.00 ms` out** (`8.50 ms` total) | Clean live monitoring |
| `uac1-bench` (Exclusive + Loopback) | `48000 Hz` | `144` samples (`3.00 ms`) | `7.50 ms` est. RT (excl. ~1 ms USB framing) | **`0 / 0 / 0` XRuns** (cap / ren / lb) |
| `uac1-bench` (Exclusive) | `44100 Hz` | `441` samples (`10.00 ms`) | `24.99 ms` est. RT | **`0 / 0` XRuns** (cap / ren) |
| `uac1-bench` (Shared Mode) | `48000 Hz` | `480` samples (`10.00 ms`) | `30.00 ms` est. RT | **`0 / 0` XRuns** (cap / ren) |
| `asio-test-host` (full + 3-ch subset) | `48000 Hz` | `144` samples (`3.00 ms`) | `216 / 144` frames reported | **`0/0/0/0` errors**, `DllCanUnloadNow = S_OK` |

---

## Documentation Guide

1. **[Installation & Setup](Installation-and-Setup)** — Prerequisites, building from source, registering/unregistering `uac1_asio.dll`, and optional permanent install location.
2. **[Loopback Mode vs. Shared Mode](Loopback-Mode-and-Shared-Mode)** — Choosing the right mode, using the `uac1-panel.exe` Control Panel, and routing desktop audio at 3 ms.
3. **[DAW Setup Guide](DAW-Setup)** — Verified Ableton Live configuration, REAPER / FL Studio / standalone amp sim notes, sample rate guidance, and Driver Error Compensation.
4. **[Troubleshooting & FAQ](Troubleshooting)** — Solving mono left/right channel routing, legacy Behringer driver conflicts, file locks, and CLI diagnostics.
5. **[Architecture & Technical Design](Architecture)** — Thread model, IPC layout, clean-room Windows `x86_64` `IASIO` ABI, WASAPI alignment, DSP pipeline, and extending `AudioBackend`.
