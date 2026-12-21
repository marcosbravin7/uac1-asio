# DAW Setup Guide

Once installed via `install.cmd` (from [GitHub Releases](https://github.com/marcosbravin7/uac1-asio/releases)) or `.\scripts\register.ps1` (when building from source), **`UAC1 ASIO`** appears in every 64-bit Windows ASIO host automatically.

---

## Ableton Live (Verified)

1. Open **Options → Preferences → Audio**.
2. Configure:
   - **Driver Type:** `ASIO`
   - **Audio Device:** `UAC1 ASIO`
   - **In/Out Sample Rate:** `48000` *(recommended for `3.00 ms` / `144` samples)*
   - **Buffer Size:** `144` samples (managed via **Hardware Setup**)
3. Click **Input Config** and enable the channels you need:
   - Mono **`1`** → `UM2 In 1 (Mic/Line)` (XLR/TRS combo jack)
   - Mono **`2`** → `UM2 In 2 (Inst)` (Hi-Z 1/4" instrument jack)
   - Stereo **`1/2`** (if recording both simultaneously)
4. Click **Output Config** and enable Stereo **`1/2`** (`UM2 Out 1 (L)` / `UM2 Out 2 (R)`).
5. To monitor a mic or guitar centered in both ears:
   - Create an **Audio** track, set **Audio From** to **Ext. In → `1`** (Mic/Line) or **`2`** (Inst), set **Monitor** to **In**, and arm the track.
6. Click **Hardware Setup** whenever you want to launch `uac1-panel.exe` to change modes, buffers, or Loopback Mode **Live Gain**.

### Understanding Ableton's Latency Readout

At **`48000 Hz` / `144` samples** (High Quality), Ableton Live reports:

- **Input Latency:** `4.50 ms` (`216` frames reported by `uac1-asio` = `3.00 ms` capture buffer + `1.50 ms` phase-separation margin)
- **Output Latency:** `4.00 ms` (`3.00 ms` render buffer + ~`1.00 ms` Ableton display margin)
- **Overall:** `8.50 ms` (true analog-in to analog-out adds ~2–3 ms for USB 1.1 framing and ADC/DAC filters, totaling ~10–12 ms — comparable to standing ~3.4 m / 11 ft from a guitar amp).

> **Sample-Accurate Overdubs:** If you record tight overdubs, connect a patch cable from UM2 Output to Input, run a quick click-track recording test, and set Ableton's **Driver Error Compensation** to match the residual ~2–3 ms hardware delay.

---

## REAPER

1. Open **Options → Preferences → Audio → Device**.
2. Set **Audio system:** `ASIO`, **ASIO Driver:** `UAC1 ASIO`.
3. Enable inputs **`UM2 In 1 (Mic/Line)`** through **`UM2 In 2 (Inst)`** and outputs **`UM2 Out 1 (L)`** through **`UM2 Out 2 (R)`**.
4. Set **Request sample rate:** `48000` (check the box).
5. Click **ASIO Configuration...** to open `uac1-panel.exe`.

---

## FL Studio

1. Open **Options → Audio settings**.
2. Select **`UAC1 ASIO`** from the **Device** dropdown.
3. Click **Show ASIO panel** to open `uac1-panel.exe` and configure buffer size or Loopback Mode.
4. On a Mixer insert, choose **In 1** (`UM2 In 1 (Mic/Line)`) or **In 2** (`UM2 In 2 (Inst)`) as a mono input.

---

## Standalone Amp Sims & Other Hosts

`UAC1 ASIO` also works directly in standalone 64-bit apps such as **Neural DSP Archetype**, **Guitar Rig**, **AmpliTube**, **Cubase**, **Studio One**, and **Bitwig**.

- Remember: in **Exclusive Mode (3 ms)**, only **one** DAW/host can own the UM2 at a time. Close or switch audio off in one host before opening another.
- If you want two audio apps open simultaneously without Loopback Mode, switch `uac1-panel.exe` to **Shared Mode (10 ms Non-Excl)**.

---

## Choosing a Sample Rate (`48000 Hz` vs. `44100 Hz`)

| Sample Rate | Exclusive Buffer | Why |
| :--- | :--- | :--- |
| **`48000 Hz`** *(Recommended)* | **`144` samples (`3.00 ms`)** | Exact integer `48` samples per `1.000 ms` USB 1.1 frame — **0 XRuns**, lowest latency |
| `44100 Hz` | `441` samples (`10.00 ms`) | Fractional `44.1` samples/ms causes `usbaudio.sys` `DATA_DISCONTINUITY` crackling at 3 ms; `10.00 ms` is the smallest clean integer-ms multiple |
