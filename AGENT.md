# AGENT.md

Engineering guide for AI coding agents and contributors working in the `AsusFanControl` workspace.

## 1. Repository Overview

`AsusFanControl` is a Rust workspace that wraps the proprietary native Windows x64 DLL `AsusWinIO64.dll` (`AsusSystemAnalysis`) to read CPU temperature, query fan counts/RPMs, and control fan PWM duty cycles on ASUS laptops.

Because the underlying WinIO kernel driver only accepts requests from `NT AUTHORITY\SYSTEM`, the workspace splits responsibilities into:
- **`asus-fan-daemon`:** A Windows Service running as `LocalSystem` (`NT AUTHORITY\SYSTEM`) that loads `AsusWinIO64.dll`, serializes hardware calls, handles power/shutdown transitions (`PRESHUTDOWN`, `POWER_EVENT` suspend/resume with driver re-init and safe `auto` resume default), and exposes a local-only Named Pipe (`\\.\pipe\AsusFanControl`).
- **`asus-fan-cli`:** An unprivileged userspace CLI that talks to the daemon over the Named Pipe (no `PsExec` or daily UAC elevation needed).

### Workspace Layout

- `Cargo.toml` / `Cargo.lock` — Rust workspace configuration.
- `crates/asus-fan-protocol/` — Shared JSON-lines IPC `Request`/`Response` protocol, `ResumePolicy`, validation, and bounded framing.
- `crates/asus-fan-driver/` — Safe `WinIoDriver` FFI wrapper via `libloading`, `FanDriver` trait, and `MockDriver`.
- `crates/asus-fan-daemon/` — Windows Service (`LocalSystem`, `POWER_EVENT` + `PRESHUTDOWN`) + `--console`/`--mock` debug mode + SDDL-protected Named Pipe server.
- `crates/asus-fan-cli/` — Userspace CLI (`clap`) supporting both legacy flags and modern subcommands, `--json`, and `service` management.
- `AsusWinIO64.dll` — Prebuilt native PE32+ (`x86_64`, machine `0x8664`) DLL required at runtime next to `asus-fan-daemon.exe`. **Do not delete or modify.**
- `BUILD.md` / `README.md` / `GOALS.md` — Build, usage, and architecture documentation.

---

## 2. Native Driver & FFI Constraints (`AsusWinIO64.dll`)

1. **Architecture (`x86_64` only):**
   - `AsusWinIO64.dll` is a 64-bit x86-64 (`0x8664`) Windows DLL.
   - All binaries loading it must target 64-bit Windows (`x86_64-pc-windows-gnu` or `x86_64-pc-windows-msvc`).

2. **`SYSTEM` Privilege Requirement:**
   - The underlying kernel driver rejects requests from non-`SYSTEM` processes (even elevated Administrator processes).
   - Only `asus-fan-daemon` should load `AsusWinIO64.dll`. `asus-fan-cli` must **never** depend on `asus-fan-driver` or load the DLL directly.

3. **Stateful, Non-Thread-Safe API:**
   - Functions such as `HealthyTable_SetFanIndex(index)` mutate driver-side state read/written by `HealthyTable_FanRPM()`, `HealthyTable_SetFanTestMode()`, and `HealthyTable_SetFanPwmDuty()`.
   - All calls into `WinIoDriver` are serialized via `&mut self` behind a `Mutex` in `asus-fan-daemon`.

4. **Power Transitions (`PRESHUTDOWN` & `POWER_EVENT`):**
   - Note that `ServiceControlAccept::PRESHUTDOWN` and `ServiceControlAccept::SHUTDOWN` are **mutually exclusive** in Windows SCM; use `PRESHUTDOWN` (and still match `Preshutdown | Shutdown | Stop` in the handler).
   - On `Suspend`, reset fans to auto mode (`0%`) synchronously before returning to SCM. On `Resume*`, always drop and re-initialize `WinIoDriver` (`ShutdownWinIo()` -> `InitializeWinIo()`) off the SCM callback thread, pulse auto mode (`0%`), and honor `ResumePolicy` (`auto` safe default).

5. **Exact Native FFI Mapping (Microsoft x64 ABI):**

   | Symbol | Rust Signature (`extern "system"`) | Notes |
   |---|---|---|
   | `InitializeWinIo` | `unsafe extern "system" fn()` | Called once on `WinIoDriver::open`. |
   | `ShutdownWinIo` | `unsafe extern "system" fn()` | Called deterministically in `Drop`. |
   | `HealthyTable_FanCounts` | `unsafe extern "system" fn() -> i32` | Returns number of controllable fans. |
   | `HealthyTable_SetFanIndex` | `unsafe extern "system" fn(u8)` | Selects active fan index before read/write. |
   | `HealthyTable_FanRPM` | `unsafe extern "system" fn() -> i32` | Reads RPM for selected fan index. |
   | `HealthyTable_SetFanTestMode` | `unsafe extern "system" fn(u8)` | `0x00` = auto, `0x01` = manual/test mode. |
   | `HealthyTable_SetFanPwmDuty` | `unsafe extern "system" fn(i16)` | Accepts `0..=255` duty value widened to `i16`. |
   | `Thermal_Read_Cpu_Temperature` | `unsafe extern "system" fn() -> u64` | Returns CPU temperature reading. |

---

## 3. Toolchain & Build Notes

See [BUILD.md](./BUILD.md) for full details. Quick command:

```powershell
$env:PATH = "C:\msys64\ucrt64\bin;$env:PATH"
$env:CARGO_TARGET_DIR = "$env:TEMP\afc_target"
cargo test --workspace
cargo build --release --workspace
```

### Rules for Agents

- **Hardware Safety:** Never run live `AsusWinIO64.dll` calls in automated tests; use `MockDriver` for unit and Named Pipe IPC tests.
- **IPC Security:** Keep `PIPE_REJECT_REMOTE_CLIENTS` and the explicit SDDL DACL (`D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)`) on the daemon Named Pipe.
- **Git Discipline:** Keep all changes inside `AsusFanControl/`, commit each logical change on the feature branch, and never push or touch remotes.
