# Troubleshooting & FAQ

## Mic or guitar only plays on the Left (or Right) ear

That is normal raw stereo behavior on the Behringer UM2:
- **Input 1 (XLR/TRS Mic/Line)** is hard-wired to the **Left** channel.
- **Input 2 (1/4" Hi-Z `INST 2`)** is hard-wired to the **Right** channel.

**Fix:**
- **In a DAW:** select a **mono** input (`Ext. In 1` or `Ext. In 2`), not stereo `1/2`, so your track pans to both L & R speakers/headphones.
- **In `uac1-bench`:** pass `--mono-in 1` or `--mono-in 2`:
  ```powershell
  .\target\release\uac1-bench.exe --mode passthrough --mono-in 1 --gain 0.8 --duration 30
  ```

---

## Driver does not show up in my DAW

1. Confirm you ran **`install.cmd`** (from the release zip) via **Run as administrator**, or `.\scripts\register.ps1` in an **Administrator PowerShell** when building from source (standard privileges cannot write to `HKLM\SOFTWARE\ASIO`).
2. Confirm your DAW is **64-bit (`x86_64`)**. `uac1_asio.dll` is currently 64-bit only.
3. Verify the registry keys exist:
   ```powershell
   Get-ItemProperty "HKLM:\SOFTWARE\ASIO\UAC1 ASIO"
   Get-ItemProperty "HKLM:\SOFTWARE\Classes\CLSID\{9D4B6E1A-3C7F-4A28-9E51-7F2B8C4D10A2}\InprocServer32"
   ```
4. Confirm the UM2 is plugged in and appears as **`USB Audio CODEC`** in Windows Sound Settings (or run `.\target\release\uac1-bench.exe --list` if built from source).

---

## Windows SmartScreen says "Windows protected your PC"

Prebuilt binaries from [GitHub Releases](https://github.com/marcosbravin7/uac1-asio/releases) are unsigned open-source builds produced by GitHub Actions (no paid EV code-signing certificate).
- Click **More info → Run anyway** to run `install.cmd` / `uninstall.cmd`.
- Optionally verify the downloaded zip matches the published checksum in `SHA256SUMS.txt`:
  ```powershell
  Get-FileHash .\uac1-asio-vX.Y.Z-win64.zip -Algorithm SHA256
  ```

---

## "Hardware Setup" button does not open the Control Panel

`uac1_asio.dll` looks for **`uac1-panel.exe` in the exact same directory** as the DLL.
- If you installed via `install.cmd`, both files are placed in `C:\Program Files\uac1-asio\` automatically.
- If you moved `uac1_asio.dll` manually, copy `uac1-panel.exe` into the same folder.
- If building from source and you haven't built it yet, run `cargo build --release -p uac1-panel`.

---

## Legacy Behringer `2.8.40` driver conflict

If the UM2 appears as *BEHRINGER USB AUDIO* instead of **`USB Audio CODEC`**:
- Plug the UM2 into a different USB port (Windows often binds `usbaudio.sys` there), **or**
- Uninstall the legacy `BEHRINGER USB AUDIO 2.8.40` driver / switch the device in **Device Manager** to **USB Audio Device** (`usbaudio.sys`).

---

## `Access is denied (os error 5)` or file-copy error when updating / rebuilding

Windows locks `.dll` and `.exe` files while a process is using them.
- Close your **DAW** before updating via `install.cmd` or rebuilding `uac1_asio.dll`.
- Close **UAC1 ASIO Control Panel** before updating via `install.cmd` or rebuilding `uac1-panel.exe`.

---

## Loopback Mode has no sound (or sounds silent)

1. Confirm **Mode** is **Exclusive (Low Latency)** and **Enable Loopback Mode** is checked, then click **Apply & Reload Driver**.
2. Confirm **Windows Settings → System → Sound → Output** is set to the **exact same secondary/virtual endpoint** selected in **Loopback**.
3. Check the **Levels & Status** card in `uac1-panel.exe`: **Loopback stream** should show green **`ACTIVE`**.
4. Confirm **Live Gain** is above `0%` (default is `75%`).
5. Never disable the selected loopback endpoint in Windows Sound Control Panel; if unplugged or disabled, `uac1-asio` degrades gracefully so your DAW still opens the UM2 cleanly.

---

## Why does `44100 Hz` use `10.00 ms` instead of `3.00 ms`?

USB 1.1 Full-Speed transfers audio in strict **`1.000 ms`** frames:
- At **`48000 Hz`**: `48` samples/frame exact → `3.00 ms` (`144` frames) is completely glitch-free.
- At **`44100 Hz`**: `44.1` samples/frame fractional → `3 ms` (`132` frames) triggers continuous `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY` flags and audible crackling from `usbaudio.sys`. Using `10.00 ms` (`441` frames) is the smallest exact integer-millisecond multiple and runs with `0` XRuns.

---

## Diagnostic CLI Cookbook

> **Note:** `uac1-bench.exe` and `asio-test-host.exe` are developer tools available when building from source — they are not included in the minimal end-user release zip.

All commands run from the repo root (no Administrator privileges required):

```powershell
# List all active Capture/Render endpoints and probe Exclusive 16-bit support
.\target\release\uac1-bench.exe --list

# Quiet timing & XRun stress test at 48 kHz (3.00 ms)
.\target\release\uac1-bench.exe --mode silence --duration 15

# Audible -12 dBFS 440 Hz tone check
.\target\release\uac1-bench.exe --mode tone --duration 15

# Live monitoring centered on Input 1 + desktop loopback mix-in
.\target\release\uac1-bench.exe --mode passthrough --mono-in 1 --mix-in "Steam Streaming" --mix-gain 0.75 --duration 30

# Shared Mode fallback benchmark (10.00 ms)
.\target\release\uac1-bench.exe --shared --mode silence --duration 10

# Automated COM/ASIO lifecycle test (unregistered direct DLL or registered COM)
.\target\release\asio-test-host.exe --duration 5 --sample-rate 48000 --subset
.\target\release\asio-test-host.exe --registered --duration 5 --subset
```
