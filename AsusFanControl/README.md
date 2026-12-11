# AsusFanControl (Rust Daemon + Userspace CLI)

Rust port of `AsusFanControl` that eliminates the UAC + `PsExec` workaround by splitting hardware access into a `LocalSystem` (`NT AUTHORITY\SYSTEM`) Windows Service daemon and an unprivileged userspace CLI.

## Architecture

- **`asus-fan-daemon`**: Runs as a Windows Service under `LocalSystem`, owns `AsusWinIO64.dll`, serializes hardware calls, automatically resets fans to auto mode (`0%`) on service stop/shutdown, and serves requests over `\\.\pipe\AsusFanControl` (local-only with `PIPE_REJECT_REMOTE_CLIENTS`, accessible to authenticated local users without UAC).
- **`asus-fan-cli`**: Normal-user CLI communicating with the daemon over the Named Pipe. Supports both legacy `AsusFanControl.exe` flags and modern subcommands.

## Build

Ensure a full MinGW binutils `bin/` (such as `C:\msys64\ucrt64\bin`) is on `PATH` for `x86_64-pc-windows-gnu`. If `Documents\` is protected by Windows Controlled Folder Access, point `CARGO_TARGET_DIR` to `%TEMP%`:

```powershell
$env:PATH = "C:\msys64\ucrt64\bin;$env:PATH"
$env:CARGO_TARGET_DIR = "$env:TEMP\afc_target"
cargo build --release --workspace
```

Place `asus-fan-daemon.exe`, `asus-fan-cli.exe`, and `AsusWinIO64.dll` together in your installation directory (for example, `C:\Program Files\AsusFanControl\`).

## One-Time Service Installation (Elevated Terminal)

```powershell
.\asus-fan-cli.exe service install
```

This registers `AsusFanControlService` running as `LocalSystem` (auto-start) and starts it immediately. Other service commands:

```powershell
.\asus-fan-cli.exe service status
.\asus-fan-cli.exe service stop
.\asus-fan-cli.exe service start
.\asus-fan-cli.exe service uninstall
```

## Daily Usage (Standard Non-Admin Terminal)

### Modern Subcommands

```powershell
asus-fan-cli status
asus-fan-cli count
asus-fan-cli temp
asus-fan-cli speeds
asus-fan-cli get 0 1
asus-fan-cli set 75           # set all fans to 75%
asus-fan-cli set 60 0         # set fan 0 to 60%
asus-fan-cli set 0            # turn off manual test mode (auto)
asus-fan-cli --json speeds    # JSON output
```

### Legacy Flag Compatibility

```powershell
asus-fan-cli --get-fan-count
asus-fan-cli --get-cpu-temp
asus-fan-cli --get-fan-speeds
asus-fan-cli --get-fan-speed=0,1
asus-fan-cli --set-fan-speeds=50
asus-fan-cli --set-fan-speed=0:50,1:75
asus-fan-cli --set-fan-speeds=0
```

## Foreground Mock Testing (No Hardware / No Admin)

```powershell
asus-fan-daemon.exe --console --mock
asus-fan-cli.exe status
```
