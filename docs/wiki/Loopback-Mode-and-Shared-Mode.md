# Loopback Mode vs. Shared Mode

A common question when using WASAPI Exclusive ASIO drivers is: *"How can I hear YouTube, Spotify, or backing tracks while playing guitar or recording in my DAW?"*

`uac1-asio` offers **two** different solutions depending on whether you prioritize minimum latency or zero routing setup.

---

## Mode Comparison

| Mode | DAW Monitoring Latency | Desktop Audio (YouTube / Spotify) | Virtual / Secondary Output Needed? | Best For |
| :--- | :--- | :--- | :--- | :--- |
| **Exclusive Mode** (Loopback OFF) | **Lowest** (`144` samples / `3.00 ms` @ 48 kHz) | Muted (UM2 is locked exclusively) | No | Tracking, mixing, lowest CPU & jitter |
| **Exclusive + Loopback Mode** | **Lowest** (`144` samples / `3.00 ms` @ 48 kHz) | **Yes** (mixed cleanly into UM2 output) | Yes (e.g. VB-Cable or unused output) | Guitar/vocal practice, jamming with backing tracks |
| **Shared Mode** | Higher (`480` samples / `10.00 ms` fixed) | **Yes** (mixed natively by Windows) | No | Casual DAW sessions, multiple apps at once |

> **Why doesn't Loopback Mode increase DAW latency?**
> Desktop audio is captured on a separate background thread with its own ~25 ms buffer (unnoticeable for video/music playback). On the 3 ms Exclusive render thread, already-buffered desktop samples are simply summed into the output buffer in a few microseconds. Your **UM2 Input → DAW → UM2 Output** path stays locked at `3.00 ms`.

---

## Using the Control Panel (`uac1-panel.exe`)

Open **UAC1 ASIO Control Panel** from your DAW's **Hardware Setup** button (or run `C:\Program Files\uac1-asio\uac1-panel.exe` — or `target\release\uac1-panel.exe` when built from source).

### 1. Audio Engine
- **Input / Output:** Defaults to **Auto-detect UM2 (USB Audio CODEC)**. Use **Refresh Devices** if you plug in a device after opening the panel.
- **Mode:** Choose **Exclusive (Low Latency)** or **Shared (10 ms Non-Excl)**.
- **Sample Rate:**
  - In Exclusive Mode: **`48000 Hz (3.0 ms)`** *(recommended)* or **`44100 Hz (10.0 ms)`**.
  - In Shared Mode: automatically follows Windows' shared mix format.
- **Buffer (samples):** Select the buffer size in samples:
  - `48 kHz` Exclusive: **`144 (3.0ms)`**, `288 (6.0ms)`, `432 (9.0ms)`, `576 (12.0ms)`
  - `44.1 kHz` Exclusive: `441 (10.0ms)`, `882 (20.0ms)`, `1323 (30.0ms)`, `1764 (40.0ms)`
  - `48 kHz` Shared: `480 (10.0ms)`, `960 (20.0ms)`, `1440 (30.0ms)`, `1920 (40.0ms)`

### 2. Loopback Mode (Desktop Audio Mix-In)
- Shown when **Mode** is set to **Exclusive (Low Latency)**.
- **Enable Loopback Mode:** Turns desktop audio mix-in on or off.
- **Loopback:** Picks the secondary or virtual playback endpoint to capture via WASAPI Loopback (the UM2 output itself is automatically hidden to prevent feedback loops).
- **Live Gain (`0%–200%`):** Adjusts desktop backing-track volume **in real time** while your DAW plays — with **zero audio glitches** and without resetting the driver. Changes are persisted to `%APPDATA%\uac1-asio\config.json` automatically when you release the slider.

### 3. Levels & Status
- Displays live **IN 1**, **IN 2**, **OUT L**, and **OUT R** peak meters (dBFS), **Latency (in / out)**, and **Loopback stream** status (`ACTIVE` / `OFF`).
- When no DAW has `UAC1 ASIO` open, the header pill shows `NOT LOADED`; once streaming starts, it switches to green `STREAMING`.

### 4. Applying Changes
- Clicking **Apply & Reload Driver** atomically saves `%APPDATA%\uac1-asio\config.json` and signals the running DAW via `kAsioResetRequest` to reload with your new device, mode, sample rate, buffer size, or loopback setting.
- **Revert** discards unsaved edits; **Defaults** restores factory defaults (`Exclusive`, `48000 Hz`, `144` samples, Loopback off).

---

## Step-by-Step: Setting Up Loopback Mode

1. **Pick a secondary/virtual playback endpoint:**
   - You can install **VB-Cable** (*CABLE Input*), **or** use an existing unused playback device already present on Windows (for example, *Steam Streaming Speakers*, *Digital Output*, or a monitor's HDMI audio output).
2. **Route Windows audio to that device:**
   - Open **Windows Settings → System → Sound → Output** (or click the speaker icon in the taskbar) and select that **same** device as your default output.
   - Start playing YouTube, Spotify, or a backing track to confirm it has output.
3. **Enable Loopback Mode in `uac1-panel.exe`:**
   - Keep **Mode** on **Exclusive (Low Latency)** at **`48000 Hz`**.
   - Check **Enable Loopback Mode**.
   - Select the same playback device under **Loopback**.
   - Click **Apply & Reload Driver**.
4. **Balance your levels:**
   - Use **Live Gain** in `uac1-panel.exe` to blend backing tracks against your guitar/mic/synth.
   - A transparent soft-clipping limiter protects your UM2 output if the DAW and desktop audio sum above `0 dBFS` (linear below `0.85`, smooth saturation above `0.85`).

---

## Configuration File Location

All settings are stored as plain JSON in:

```text
%APPDATA%\uac1-asio\config.json
```

Example:

```json
{
  "input_device_id": null,
  "output_device_id": null,
  "mode": "exclusive",
  "sample_rate": 48000,
  "buffer_multiplier": 1,
  "mix_in": {
    "enabled": true,
    "loopback_device_id": "{0.0.0.00000000}.{your-endpoint-guid}",
    "gain": 0.75
  }
}
```
