# `uac1-asio`

A modern, low-latency, pure user-mode 64-bit Windows ASIO driver written in Rust for **USB Audio Class 1.0 (UAC1)** interfaces — built and verified on the **Behringer U-Phoria UM2** (`VID_08BB&PID_2902`, Coolaudio V2902 / TI PCM2902) over Microsoft's inbox `usbaudio.sys` driver.

No kernel-mode `.sys` driver, no Test Signing Mode, no EV code-signing certificate, no legacy Ploytec driver, and no ASIO4ALL required.

---

## Documentation Guide

1. **[Installation & Setup](Installation-and-Setup)** — Installing prebuilt [GitHub Releases](https://github.com/marcosbravin7/uac1-asio/releases) (`install.cmd` / `uninstall.cmd`), building from source, and verification.
2. **[Loopback Mode vs. Shared Mode](Loopback-Mode-and-Shared-Mode)** — Choosing the right mode, using the `uac1-panel.exe` Control Panel, and routing desktop audio at 3 ms.
3. **[DAW Setup Guide](DAW-Setup)** — Verified Ableton Live configuration, REAPER / FL Studio / standalone amp sim notes, sample rate guidance, and Driver Error Compensation.
4. **[Troubleshooting & FAQ](Troubleshooting)** — Solving mono left/right channel routing, legacy Behringer driver conflicts, file locks, and CLI diagnostics.
5. **[Architecture & Technical Design](Architecture)** — Thread model, IPC layout, clean-room Windows `x86_64` `IASIO` ABI, WASAPI alignment, DSP pipeline, and extending `AudioBackend`.
