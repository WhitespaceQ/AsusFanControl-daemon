# GOALS.md

Migration and architecture plan for porting `AsusFanControl` from C# (.NET 7.0) to Rust with a `SYSTEM`-privileged daemon and an unprivileged userspace CLI.

## 1. Problem Statement & Goals

### Current Pain Point
The underlying ASUS WinIO kernel driver (`AsusWinIO64.dll`) rejects requests unless the calling process runs as `NT AUTHORITY\SYSTEM`. Currently, running the tool requires a UAC-elevated batch script invoking `PsExec -i -s -d`.

### Target Architecture Goals
1. **Eliminate `PsExec` & UAC prompts for daily usage:** Run a persistent Windows Service daemon under `LocalSystem` (`NT AUTHORITY\SYSTEM`) that owns all communication with `AsusWinIO64.dll`.
2. **Unprivileged Userspace CLI:** Provide a fast, single-binary Rust CLI callable from any normal user shell/script that communicates with the daemon over a Windows Named Pipe.
3. **Feature Parity + Bug Fixes:** Preserve all existing capabilities from `Program.cs` and `AsusControl.cs` while fixing the C# `async void` delay bug, non-deterministic `ShutdownWinIo()`, lack of input validation, and unserialized driver access.
4. **Safe & Testable Design:** Decouple FFI calls from service/protocol logic via traits so unit and IPC tests run without hardware or `SYSTEM` privileges.

---

## 2. Proposed Rust Workspace Structure

```text
AsusFanControl/
├── AGENT.md
├── GOALS.md
├── .gitignore
├── AsusWinIO64.dll                # Existing native x64 DLL (bundled alongside daemon)
├── Cargo.toml                     # Cargo workspace manifest
├── crates/
│   ├── asus-fan-protocol/         # Shared IPC messages, validation, Named Pipe framing
│   ├── asus-fan-driver/           # Safe wrapper + trait around AsusWinIO64.dll (libloading)
│   ├── asus-fan-daemon/           # Windows Service (LocalSystem) + Named Pipe server + driver actor
│   └── asus-fan-cli/              # Userspace CLI (clap) + service management commands
└── legacy/                        # C# files moved here once Rust feature parity is achieved
```

---

## 3. Component Design

### 3.1 `asus-fan-protocol`
- Defines typed `Request` and `Response` enums serialized as newline-delimited JSON (easy to debug, versionable, zero ambiguity):
  - `Ping` / `Status` -> `{ driver_loaded, fan_count }`
  - `GetFanCount` -> `FanCount(i32)`
  - `GetFanSpeed { fan_index: u8 }` -> `FanSpeed { fan_index: u8, rpm: i32 }`
  - `GetFanSpeeds` -> `FanSpeeds(Vec<i32>)`
  - `SetFanSpeed { fan_index: u8, percent: u8 }` -> `Ok` (validates `percent <= 100`)
  - `SetFanSpeeds { percent: u8 }` -> `Ok` (validates `percent <= 100`)
  - `GetCpuTemp` -> `CpuTemp(u64)`
  - Error responses with structured codes (`InvalidArgument`, `InvalidFanIndex`, `DriverError`, `InternalError`).
- Defines constant pipe name: `\\.\pipe\AsusFanControl`.

### 3.2 `asus-fan-driver`
- Defines a `FanDriver` trait (`fan_count`, `get_fan_speed`, `set_fan_speed`, `set_fan_speeds`, `cpu_temp`) so higher layers are testable with a `MockDriver`.
- `WinIoDriver`:
  - Loads `AsusWinIO64.dll` via `libloading::Library` (resolving relative to the daemon executable path so `LocalSystem` services running from `C:\Windows\System32` still find the DLL next to the binary).
  - Calls `InitializeWinIo()` on construction and `ShutdownWinIo()` in `Drop`.
  - Wraps raw `unsafe` FFI calls with bounds checking (`fan_index < fan_count`, `percent <= 100`).
  - Converts `percent` (`0..=100`) to PWM duty `(percent as f32 / 100.0 * 255.0) as u8` (matching C# truncation semantics while enforcing `0..=100` bounds).
  - Executes `set_fan_speeds` synchronously with `std::thread::sleep(Duration::from_millis(20))` between fans (fixing the C# `async void` bug).

### 3.3 `asus-fan-daemon`
- **Service Mode:** Integrates with the Windows Service Control Manager (`windows-service` crate) as `AsusFanControlService`, configured to run as `LocalSystem` (`NT AUTHORITY\SYSTEM`) with auto-start.
- **Console Debug Mode:** Supports `--console` flag so developers can test the daemon interactively (e.g., under `PsExec -s` or with `--mock`) without SCM registration.
- **Serialized Driver Worker:** Runs a single-owner driver loop (or `Mutex<Box<dyn FanDriver + Send>>`) so `HealthyTable_SetFanIndex` and subsequent read/write calls never interleave across concurrent CLI clients.
- **Graceful Shutdown & Failsafe:** On `SERVICE_CONTROL_STOP` / `SERVICE_CONTROL_SHUTDOWN` (or Ctrl+C in console mode), automatically resets all fans to automatic mode (`0%` / test mode off) before calling `ShutdownWinIo()` via `Drop`.
- **Named Pipe Security:**
  - Creates the pipe with `PIPE_REJECT_REMOTE_CLIENTS` so only local processes can connect.
  - Applies an explicit Windows Security Descriptor (SDDL DACL) granting full access to `SYSTEM` (`SY`) and `BUILTIN\Administrators` (`BA`), and read/write access to `Authenticated Users` (`AU`) / `Interactive Users` (`IU`) so standard userspace CLI calls work without UAC.

### 3.4 `asus-fan-cli`
- Uses `clap` for robust argument parsing and help text.
- **Legacy Flag Parity:** Supports the exact flags from `Program.cs` (including comma-separated multi-target syntax and multiple flags per invocation):
  - `--get-fan-speeds`
  - `--set-fan-speeds=<0-100>`
  - `--get-fan-count`
  - `--get-fan-speed=<id[,id...]>`
  - `--set-fan-speed=<id:0-100[,id:0-100...]>`
  - `--get-cpu-temp`
- **Modern Subcommands & Ergonomics:**
  - `get [fan_id...]` / `speeds` / `count` / `set <percent> [fan_id...]` / `temp` / `status`
  - `--json` output mode for scripting/integrations.
  - Clear actionable diagnostics if the daemon service is not installed/started.
  - Service management subcommands (`service install`, `service uninstall`, `service start`, `service stop`, `service status`) — only these require one-time Administrator elevation; normal fan/temp commands do not.

---

## 4. Phased Execution Plan

### Phase 1: Workspace, Protocol & Driver FFI
- Initialize Cargo workspace (`Cargo.toml` + `crates/`).
- Implement `asus-fan-protocol` with unit tests for request/response serialization and validation.
- Implement `asus-fan-driver` (`FanDriver` trait, `WinIoDriver` via `libloading`, `MockDriver` for tests).
- Verify compilation on `x86_64-pc-windows-gnu` and pass all unit tests.

### Phase 2: `SYSTEM` Daemon & Secure Named Pipe IPC
- Implement Named Pipe server with explicit SDDL DACL and `PIPE_REJECT_REMOTE_CLIENTS` (using `windows-sys`).
- Implement serialized driver dispatcher with shutdown failsafe (reset fans to auto mode on stop).
- Implement Windows Service entry point (`windows-service` crate) + `--console` / `--mock` dev mode.
- Add end-to-end IPC integration tests using `MockDriver` and a temporary pipe name.

### Phase 3: Userspace CLI & Service Installer
- Implement `asus-fan-cli` Named Pipe client and `clap` CLI covering all legacy flags + modern subcommands + `--json`.
- Implement `service install/uninstall/start/stop/status` (using SCM / `windows-service`, configuring `LocalSystem` and verifying `AsusWinIO64.dll` next to the daemon binary).
- Verify CLI output matches expected human-readable format and clean exit codes.

### Phase 4: Verification & Legacy Cutover
- Run automated unit + IPC tests (`cargo test`).
- Archive legacy C# files into `legacy/` once Rust feature parity is verified.
- Document build, install, and usage instructions.

---

## 5. Confirmed Decisions

1. **Named Pipe Access Policy:** Allow normal userspace CLI calls without UAC (`Interactive Users` / `Authenticated Users` read/write DACL, with `PIPE_REJECT_REMOTE_CLIENTS` enabled).
2. **Shutdown Failsafe Behavior:** Yes — stopping/shutting down the daemon automatically resets all fans to automatic mode (`0%` / `HealthyTable_SetFanTestMode(0x00)`).
3. **CLI Interface Style:** Yes — support both legacy flags (`--get-fan-speeds`, `--set-fan-speed=...`, etc.) and modern subcommands (`get`, `set`, `temp`, `service ...`), plus `--json`.
4. **Legacy C# Files:** Move C# source/project files into `legacy/` after Rust feature parity is achieved.
