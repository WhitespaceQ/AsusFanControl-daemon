# AGENT.md

Engineering guide for AI coding agents and contributors working in the `AsusFanControl` workspace.

## 1. Repository Overview

This workspace currently contains the **C# / .NET 7.0** CLI implementation of `AsusFanControl`, which wraps the proprietary native Windows x64 DLL `AsusWinIO64.dll` (`AsusSystemAnalysis`) to read CPU temperature, query fan counts/RPMs, and control fan PWM duty cycles on ASUS laptops.

A planned rewrite will port this project to **Rust**, splitting it into a **Windows Service daemon running as `NT AUTHORITY\SYSTEM`** (to satisfy the underlying kernel driver's privilege restriction) and an **unprivileged userspace CLI** communicating with the daemon over IPC.

### Current Workspace Files

- `AsusFanControl.csproj` — .NET 7.0 executable project (`OutputType: Exe`); copies `AsusWinIO64.dll` to the output directory (`PreserveNewest`).
- `Program.cs` — CLI entry point parsing `--get-fan-speeds`, `--set-fan-speeds`, `--get-fan-count`, `--get-fan-speed`, `--set-fan-speed`, and `--get-cpu-temp`.
- `AsusControl.cs` — High-level wrapper around `AsusWinIO64` (`InitializeWinIo` / `ShutdownWinIo`, fan RPM, PWM duty, CPU temperature).
- `AsusWinIO64.cs` — `[DllImport("AsusWinIO64.dll")]` P/Invoke bindings under `namespace AsusSystemAnalysis`.
- `AsusWinIO64.dll` — Prebuilt native PE32+ (`x86_64`, machine `0x8664`) DLL that communicates with the ASUS WinIO kernel driver. **Do not delete or modify.**
- `App.config`, `global.json`, `Properties/AssemblyInfo.cs` — .NET runtime/SDK configuration.

> **Git Status Note:** The workspace currently has uncommitted modifications in `App.config` and `AsusFanControl.csproj`, plus an untracked `global.json`. Do not revert or discard user changes unless explicitly asked.

---

## 2. Native Driver & FFI Constraints (`AsusWinIO64.dll`)

Any Rust implementation interacting with `AsusWinIO64.dll` MUST respect these constraints:

1. **Architecture (`x86_64` only):**
   - `AsusWinIO64.dll` is a 64-bit x86-64 (`0x8664`) Windows DLL.
   - All binaries loading it must be built for 64-bit Windows (`x86_64-pc-windows-gnu` or `x86_64-pc-windows-msvc`).

2. **`SYSTEM` Privilege Requirement:**
   - The underlying kernel driver only accepts requests from processes running as `NT AUTHORITY\SYSTEM` (even elevated Administrator processes are rejected without `SYSTEM` token, which is why the legacy workaround used `PsExec -i -s -d`).
   - Only the **daemon** (running as a Windows `LocalSystem` service) should load and call `AsusWinIO64.dll`. The CLI must **never** load the DLL directly.

3. **Stateful, Non-Thread-Safe API:**
   - Functions such as `HealthyTable_SetFanIndex(index)` mutate driver/library-side state that subsequent calls (`HealthyTable_FanRPM()`, `HealthyTable_SetFanTestMode()`, `HealthyTable_SetFanPwmDuty()`) depend on.
   - Concurrent calls will race and read/write the wrong fan index. All calls into `AsusWinIO64.dll` **must be serialized** (e.g., via a dedicated single-threaded driver worker or a `Mutex` guarding the entire driver handle).

4. **Exact C# → Rust FFI Mapping (Microsoft x64 ABI):**

   | Symbol | C# Signature (`AsusWinIO64.cs`) | Rust Signature (`extern "system"` / `"C"`) | Notes |
   |---|---|---|---|
   | `InitializeWinIo` | `void InitializeWinIo()` | `unsafe extern "system" fn()` | Must be called once before other calls. |
   | `ShutdownWinIo` | `void ShutdownWinIo()` | `unsafe extern "system" fn()` | Must be called deterministically on shutdown (`Drop`). |
   | `HealthyTable_FanCounts` | `int HealthyTable_FanCounts()` | `unsafe extern "system" fn() -> i32` | Returns number of controllable fans. |
   | `HealthyTable_SetFanIndex` | `void HealthyTable_SetFanIndex(byte index)` | `unsafe extern "system" fn(index: u8)` | Selects active fan index before read/write. |
   | `HealthyTable_FanRPM` | `int HealthyTable_FanRPM()` | `unsafe extern "system" fn() -> i32` | Reads RPM for currently selected fan index. |
   | `HealthyTable_SetFanTestMode` | `void HealthyTable_SetFanTestMode(char mode)` | `unsafe extern "system" fn(mode: u8)` | C# `DllImport` defaults to `CharSet.Ansi`, so `char` is a **1-byte** `u8` (`0x00` = auto, `0x01` = manual/test mode). |
   | `HealthyTable_SetFanPwmDuty` | `void HealthyTable_SetFanPwmDuty(short duty)` | `unsafe extern "system" fn(duty: i16)` | Accepts `0..=255` duty value widened to `i16`. |
   | `Thermal_Read_Cpu_Temperature` | `ulong Thermal_Read_Cpu_Temperature()` | `unsafe extern "system" fn() -> u64` | Returns CPU temperature reading. |

   - **Loading strategy:** No `.lib` import library is present in the repo. Prefer dynamic loading (`libloading`) at runtime from the daemon executable's directory so missing/corrupt DLL errors can be logged cleanly instead of failing at process startup.

5. **Known Bugs in the C# Reference (Do Not Port Blindly):**
   - `AsusControl.SetFanSpeeds(byte)` is `async void` with `await Task.Delay(20)`, which is not awaited by `Program.cs`, causing premature exit / incomplete fan updates. In Rust, sleep synchronously (`std::thread::sleep(Duration::from_millis(20))`) or properly `await` in the daemon worker before returning.
   - `~AsusControl()` relies on a GC finalizer to call `ShutdownWinIo()`. In Rust, implement `Drop` for deterministic cleanup.
   - `(byte)(percent / 100.0f * 255)` does not validate or clamp `percent` outside `0..=100`. Validate and reject out-of-range percentages in the protocol/CLI.
   - `Program.cs` uses `arg.StartsWith(...)` and unguarded `Split('=')[1]` / `int.Parse(...)`, which crashes on malformed flags. Use `clap` with explicit error handling.

---

## 3. Toolchain & Environment

- **Rust toolchain observed:** `rustc 1.99.1` / `cargo 1.99.1` with host target `x86_64-pc-windows-gnu`.
- **C# toolchain:** .NET 7.0 SDK (`7.0.410` in `global.json`).

### Build & Test Rules for Agents

- **Hardware Safety:** Do **not** run live `AsusWinIO64.dll` hardware calls inside automated `cargo test` runs. It interacts with live Embedded Controller (EC) registers and requires `SYSTEM` privileges.
  - Abstract the driver behind a Rust trait (e.g., `FanDriver`) and test business logic + IPC protocol against a mock driver.
  - Mark any real-DLL integration test with `#[ignore]` for explicit manual execution under `SYSTEM`.
- **Path Discipline:** Keep all created/edited project files inside `C:\Users\Asus\Documents\Code Project\AsusFanControl\AsusFanControl`.
- **IPC Security:** Because the daemon runs as `SYSTEM`, any Named Pipe server must set `PIPE_REJECT_REMOTE_CLIENTS` and an explicit Windows security descriptor (SDDL DACL) rather than relying on permissive defaults.
