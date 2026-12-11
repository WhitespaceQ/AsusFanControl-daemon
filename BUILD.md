# BUILD.md

Build, test, and packaging guide for `AsusFanControl`.

## 1. Prerequisites

- **OS:** Windows 10 / 11 (64-bit `x86_64` — required by `AsusWinIO64.dll`, which is a 64-bit PE32+ DLL).
- **Rust:** `rustc` & `cargo` (tested with `rustc 1.99.1` / `cargo 1.99.1`).
- **Toolchain specifics:**
  - **GNU target (`x86_64-pc-windows-gnu`, default on Chocolatey Rust):**
    - `windows-sys` / `libloading` generate Win32 import libraries via `dlltool.exe`, which invokes `as.exe`.
    - Chocolatey's bundled `self-contained` Rust binutils lacks `as.exe`, so prepend a full MinGW binutils `bin/` directory (such as MSYS2's `C:\msys64\ucrt64\bin`) to `PATH` before invoking `cargo`.
  - **MSVC target (`x86_64-pc-windows-msvc`):**
    - Requires Visual Studio Build Tools (C++ workload + Windows SDK) and works directly without MSYS2.

---

## 2. Building

### Windows Defender Controlled Folder Access Note
If the repository lives under `Documents\` and Windows Defender Controlled Folder Access is enabled, Cargo build scripts and linkers may fail with `No such file or directory` / `os error 2` when writing executables into `target\`. Point `CARGO_TARGET_DIR` to `%TEMP%` to avoid this:

```powershell
$env:PATH = "C:\msys64\ucrt64\bin;$env:PATH"
$env:CARGO_TARGET_DIR = "$env:TEMP\afc_target"
```

### Debug Build

```powershell
cargo build --workspace
```

### Release Build

```powershell
cargo build --release --workspace
```

Built binaries will be located at:
- `%TEMP%\afc_target\release\asus-fan-daemon.exe`
- `%TEMP%\afc_target\release\asus-fan-cli.exe`

*(Or `target\release\` if `CARGO_TARGET_DIR` is not overridden.)*

---

## 3. Running Automated Tests

All automated tests run without hardware or `SYSTEM` privileges using `MockDriver` and temporary Named Pipes:

```powershell
$env:PATH = "C:\msys64\ucrt64\bin;$env:PATH"
$env:CARGO_TARGET_DIR = "$env:TEMP\afc_target"
cargo test --workspace
```

What is covered:
- `asus-fan-protocol`: JSON-line roundtrips, percent validation (`0..=100`), oversized payload rejection (`64 KiB` cap).
- `asus-fan-driver`: percent-to-PWM mapping, `MockDriver` state/bounds validation, missing-DLL error handling.
- `asus-fan-daemon`: end-to-end Named Pipe IPC roundtrips + verification that daemon shutdown resets fans to auto mode (`0%`).
- `asus-fan-cli`: `FanSetting` (`<id>:<0-100>`) parsing, exact CLI order preservation for legacy flags, and modern subcommands.

---

## 4. Packaging & Deployment

Create a deployment directory (for example `C:\Program Files\AsusFanControl\`) and copy these three files together:

1. `asus-fan-daemon.exe`
2. `asus-fan-cli.exe`
3. `AsusWinIO64.dll` v1.0.28.0, other version *might* works (sha256: `dac0a7765bbdd3b66ed9b1222bb7fa630b5abc195e5bce4758aa05ae880b2166`)

> **Important:** `asus-fan-daemon.exe` resolves `AsusWinIO64.dll` from its own executable directory (because Windows Services run with `C:\Windows\System32` as their working directory). Keep `AsusWinIO64.dll` next to `asus-fan-daemon.exe`.

### Installing the `SYSTEM` Service (One-Time Admin Step)

From an **elevated** PowerShell / Command Prompt in the deployment folder:

```powershell
.\asus-fan-cli.exe service install
```

This registers `AsusFanControlService` running as `LocalSystem` (`NT AUTHORITY\SYSTEM`) with automatic startup and starts it immediately. Add the deployment directory to your user `PATH` if you want to invoke `asus-fan-cli` from anywhere without UAC.

### Verifying Without Hardware (`--mock`)

Terminal 1 (standard user):
```powershell
.\asus-fan-daemon.exe --console --mock
```

Terminal 2 (standard user):
```powershell
.\asus-fan-cli.exe status
.\asus-fan-cli.exe speeds
.\asus-fan-cli.exe set 50 0
.\asus-fan-cli.exe set 0
```

---

## 5. Troubleshooting

- **`error calling dlltool 'dlltool.exe': program not found` or `CreateProcess` error:**
  Ensure `C:\msys64\ucrt64\bin` (containing both `dlltool.exe` and `as.exe`) is ahead of any partial MinGW folders in `PATH`.
- **`ld: cannot open output file ... No such file or directory` / `os error 2` in `build-script-build`:**
  Set `$env:CARGO_TARGET_DIR = "$env:TEMP\afc_target"` to build outside protected `Documents\` folders.
- **`daemon is not running (pipe '\\.\pipe\AsusFanControl' not found)`:**
  Check `asus-fan-cli service status`; install or start the service from an elevated terminal (`asus-fan-cli service start`).
- **`Administrator privileges are required for this service operation`:**
  Only `service install/uninstall/start/stop` require elevation. Daily `get`/`set`/`temp`/`speeds`/`status` commands run as a standard user without UAC.
