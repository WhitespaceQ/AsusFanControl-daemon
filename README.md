# AsusFanControl (Rust Daemon + Userspace CLI)

Rust port of `AsusFanControl` that eliminates the UAC + `PsExec` workaround by splitting hardware access into a `LocalSystem` (`NT AUTHORITY\SYSTEM`) Windows Service daemon and an unprivileged userspace CLI.

## Notice Before Use

AsusFanControl-daemon attempts to locate `AsusWinIO64.dll` automatically if you do not place a copy in the same directory as `asus-fan-daemon.exe`. To override this search, source `AsusWinIO64.dll` from your own installation and put it in that directory; the daemon uses your copy as long as it passes the Authenticode signature check.

`AsusWinIO64.dll` is copyrighted by ASUSTeK COMPUTER INC. This project does not redistribute `AsusWinIO64.dll` and is not affiliated with or endorsed by ASUSTeK COMPUTER INC. All trademarks and brand names belong to their respective owners.

## Architecture

- **`asus-fan-daemon`**: Runs as a Windows Service under `LocalSystem`, owns `AsusWinIO64.dll`, serializes hardware calls, serves requests over `\\.\pipe\AsusFanControl` (local-only with `PIPE_REJECT_REMOTE_CLIENTS`, accessible to authenticated local users without UAC), and protects fans across power transitions:
  - **Startup:** Resets all fans to BIOS/EC auto mode (`0%`) to clear any stale state from crashes or Fast Startup.
  - **Pre-sleep (`PBT_APMSUSPEND`):** Resets fans to auto mode synchronously before the system suspends.
  - **Wake/Resume (`PBT_APMRESUME*`):** Always re-initializes `WinIoDriver` (`ShutdownWinIo()` -> `InitializeWinIo()`), pulses auto mode (`0%`), and defaults to staying in safe `auto` mode (or restores pre-sleep manual speeds if `--resume-policy restore` is configured).
  - **Shutdown / Stop (`PRESHUTDOWN` / `STOP`):** Resets fans to auto mode (`0%`) before teardown.
- **`asus-fan-cli`**: Normal-user CLI communicating with the daemon over the Named Pipe. Supports both legacy `AsusFanControl.exe` flags and modern subcommands.

## Build

See [BUILD.md](./BUILD.md) for full build instructions, prerequisites, and troubleshooting.

## One-Time Service Installation (Elevated Terminal)

```powershell
.\asus-fan-cli.exe service install
```

This registers `AsusFanControlService` running as `LocalSystem` (auto-start, safe `--resume-policy auto` default) and starts it immediately. To opt into restoring fixed fan speeds after sleep/wake:

```powershell
.\asus-fan-cli.exe service install --resume-policy restore
```

Other service commands:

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
asus-fan-cli set 60 0 1       # set fan 0 and 1 to 60%
asus-fan-cli set 0            # turn off manual test mode (auto)
asus-fan-cli curve set 0 45,50,55,60,65,70,75,85 1,25,35,50,60,70,80,99 --allow-unsafe-value # set and enable fan curve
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
