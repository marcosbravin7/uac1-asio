# Installation & Setup

## Prerequisites

1. **Operating System:** Windows 10 or Windows 11 (`x86_64` / 64-bit).
2. **Inbox USB Audio Driver (`usbaudio.sys`):**
   - `uac1-asio` intentionally targets Microsoft's built-in `usbaudio.sys` driver, which exposes the UM2 as **`Speakers (... USB Audio CODEC )`** and **`Microphone (... USB Audio CODEC )`**.
   - If a legacy vendor driver such as **BEHRINGER USB AUDIO 2.8.40** (Ploytec / `usb-audio.de`) is bound to your USB port, uninstall it or switch the device back to `USB Audio Device` in **Device Manager** (or plug the UM2 into another USB port that uses `usbaudio.sys`).
3. **Build Toolchain (when building from source):**
   - **Rust** (`x86_64-pc-windows-msvc` stable toolchain)
   - **Visual Studio 2022 Build Tools** with the **Desktop development with C++** workload and **Windows 11 SDK**

---

## 1. Build from Source

Clone the repository and run tests + release build:

```powershell
git clone https://github.com/marcosbravin7/uac1-asio.git
cd uac1-asio

cargo test --workspace
cargo build --release --workspace
```

This produces four release binaries inside `target\release\`:

| File | Purpose |
| :--- | :--- |
| `uac1_asio.dll` | 64-bit `IASIO` COM driver DLL loaded by DAWs |
| `uac1-panel.exe` | Control Panel GUI launched by the DAW's **Hardware Setup** button |
| `uac1-bench.exe` | Hardware capability probe & full-duplex latency/stability benchmark CLI |
| `asio-test-host.exe` | Automated COM/ASIO lifecycle verification runner |

> **Important:** Always keep `uac1-panel.exe` in the **same folder** as `uac1_asio.dll`. That is how `IASIO::controlPanel()` locates and launches it.

---

## 2. Register the Driver

Open **PowerShell as Administrator** and run:

```powershell
.\scripts\register.ps1
```

You can also pass `-Build` to build release binaries first, or `-DllPath` to register a custom folder:

```powershell
.\scripts\register.ps1 -Build
.\scripts\register.ps1 -DllPath "C:\Program Files\uac1-asio\uac1_asio.dll"
```

### What `register.ps1` Does

`register.ps1` calls `regsvr32.exe /s` on `uac1_asio.dll`, which invokes `DllRegisterServer()` to write **two standard Windows Registry keys** (it does **not** install any kernel drivers or copy files):

1. `HKLM\SOFTWARE\ASIO\UAC1 ASIO`
   - `CLSID` = `{9D4B6E1A-3C7F-4A28-9E51-7F2B8C4D10A2}`
   - `Description` = `UAC1 ASIO`
2. `HKLM\SOFTWARE\Classes\CLSID\{9D4B6E1A-3C7F-4A28-9E51-7F2B8C4D10A2}\InprocServer32`
   - `(default)` = full path to `uac1_asio.dll`
   - `ThreadingModel` = `Both`

Finally, the script reads back both registry keys and verifies that `uac1-panel.exe` sits alongside `uac1_asio.dll`.

---

## 3. Optional: Permanent Install Folder

If you prefer not to keep the driver registered inside your source checkout:

1. Create a folder such as `C:\Program Files\uac1-asio\`.
2. Copy **both** `target\release\uac1_asio.dll` and `target\release\uac1-panel.exe` into it.
3. Run in **Administrator PowerShell**:

```powershell
.\scripts\register.ps1 -DllPath "C:\Program Files\uac1-asio\uac1_asio.dll"
```

*(Whenever you update the driver later, close all DAWs and `uac1-panel.exe`, copy both updated files over, and you're done — no re-registration needed if the path didn't change.)*

---

## 4. Verify the Installation

```powershell
# 1. Confirm UM2 auto-detection and Exclusive 16-bit period support
.\target\release\uac1-bench.exe --list

# 2. Optional audible 440 Hz tone check at 3 ms (no input cable needed)
.\target\release\uac1-bench.exe --mode tone --duration 10

# 3. Verify registered COM CoCreateInstance lifecycle (exact DAW load path)
.\target\release\asio-test-host.exe --registered --duration 5 --subset
```

Every check should report `PASS` with `0` errors and `DllCanUnloadNow: S_OK (0 leaked objects)`.

---

## 5. Uninstall Cleanly

Close all DAWs and `uac1-panel.exe`, then run in **Administrator PowerShell**:

```powershell
.\scripts\unregister.ps1
```

If you registered from a custom folder, pass `-DllPath`:

```powershell
.\scripts\unregister.ps1 -DllPath "C:\Program Files\uac1-asio\uac1_asio.dll"
```

This runs `regsvr32.exe /u /s` and verifies both `HKLM\SOFTWARE\ASIO\UAC1 ASIO` and `HKLM\SOFTWARE\Classes\CLSID\{9D4B6E1A-3C7F-4A28-9E51-7F2B8C4D10A2}` are removed.
