mod curve;
mod pipe;
mod security;
mod server;
mod service;
mod task_scheduler;

use crate::pipe::ShutdownSignal;
use crate::server::{DEFAULT_RESUME_SETTLE_DELAY, DriverState, run_server_with_state};
use crate::service::{DaemonConfig, make_driver_factory, run_windows_service};
use asus_fan_protocol::{DEFAULT_PIPE_NAME, ResumePolicy};
use clap::Parser;
use std::sync::{Arc, Mutex, OnceLock};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
};
use windows_sys::core::BOOL;

#[derive(Debug, Parser)]
#[command(
    name = "asus-fan-daemon",
    version,
    about = "SYSTEM daemon for AsusFanControl"
)]
struct Args {
    /// Run in foreground console mode instead of Windows Service Control Manager.
    #[arg(long)]
    console: bool,

    /// Use an in-memory mock driver instead of loading AsusWinIO64.dll.
    #[arg(long)]
    mock: bool,

    /// Named pipe path to listen on.
    #[arg(long, default_value = DEFAULT_PIPE_NAME)]
    pipe: String,

    /// Disable resetting all fans to auto mode (0%) when the daemon stops.
    #[arg(long)]
    no_reset_on_stop: bool,

    /// Behavior after waking from sleep/hibernation: `auto` (safe default) or `restore`.
    #[arg(long, default_value = "auto")]
    resume_policy: ResumePolicy,
}

static CONSOLE_SHUTDOWN: OnceLock<ShutdownSignal> = OnceLock::new();

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT => {
            if let Some(sig) = CONSOLE_SHUTDOWN.get() {
                sig.trigger();
            }
            1
        }
        _ => 0,
    }
}

fn run_console(cfg: DaemonConfig) -> Result<(), Box<dyn std::error::Error>> {
    let shutdown = ShutdownSignal::new()?;
    let _ = CONSOLE_SHUTDOWN.set(shutdown.clone());
    unsafe {
        SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
    }

    let factory = make_driver_factory(cfg.mock);
    let state = Arc::new(Mutex::new(DriverState::open(
        factory,
        cfg.reset_on_stop,
        cfg.resume_policy,
        DEFAULT_RESUME_SETTLE_DELAY,
    )?));
    eprintln!(
        "asus-fan-daemon listening on {} (mock={}, reset_on_stop={}, resume_policy={})",
        cfg.pipe_name, cfg.mock, cfg.reset_on_stop, cfg.resume_policy
    );
    run_server_with_state(&cfg.pipe_name, state, shutdown)?;
    eprintln!("asus-fan-daemon stopped cleanly.");
    Ok(())
}

fn main() {
    let args = Args::parse();
    let cfg = DaemonConfig {
        pipe_name: args.pipe,
        mock: args.mock,
        reset_on_stop: !args.no_reset_on_stop,
        resume_policy: args.resume_policy,
    };

    if args.console {
        if let Err(e) = run_console(cfg) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    } else if let Err(e) = run_windows_service(cfg) {
        eprintln!(
            "failed to start Windows service dispatcher (hint: pass --console for interactive testing): {e}"
        );
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::to_wide_null;
    use crate::server::DriverFactory;
    use asus_fan_driver::{FanDriver, MockDriver};
    use asus_fan_protocol::{ErrorCode, Request, Response, read_message, write_message};
    use std::fs::File;
    use std::io::BufReader;
    use std::os::windows::io::FromRawHandle;
    use std::ptr;
    use std::thread;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{
        ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE, GetLastError, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_NONE, OPEN_EXISTING};
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

    struct SharedMock(Arc<Mutex<MockDriver>>);

    impl FanDriver for SharedMock {
        fn fan_count(&mut self) -> Result<i32, asus_fan_driver::DriverError> {
            self.0.lock().unwrap().fan_count()
        }
        fn get_fan_speed(&mut self, fan_index: u8) -> Result<i32, asus_fan_driver::DriverError> {
            self.0.lock().unwrap().get_fan_speed(fan_index)
        }
        fn get_fan_speeds(&mut self) -> Result<Vec<i32>, asus_fan_driver::DriverError> {
            self.0.lock().unwrap().get_fan_speeds()
        }
        fn set_fan_speed_raw(
            &mut self,
            value: u8,
            fan_index: u8,
        ) -> Result<(), asus_fan_driver::DriverError> {
            self.0.lock().unwrap().set_fan_speed_raw(value, fan_index)
        }
        fn set_fan_speed_percent(
            &mut self,
            percent: u8,
            fan_index: u8,
        ) -> Result<(), asus_fan_driver::DriverError> {
            self.0
                .lock()
                .unwrap()
                .set_fan_speed_percent(percent, fan_index)
        }
        fn set_fan_speeds_percent(
            &mut self,
            percent: u8,
        ) -> Result<(), asus_fan_driver::DriverError> {
            self.0.lock().unwrap().set_fan_speeds_percent(percent)
        }
        fn cpu_temp(&mut self) -> Result<u64, asus_fan_driver::DriverError> {
            self.0.lock().unwrap().cpu_temp()
        }
        fn is_mock(&self) -> bool {
            true
        }
    }

    fn connect_test_pipe(pipe_name: &str) -> File {
        let wide = to_wide_null(pipe_name);
        for _ in 0..40 {
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_NONE,
                    ptr::null(),
                    OPEN_EXISTING,
                    0,
                    ptr::null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                return unsafe { File::from_raw_handle(handle.cast()) };
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_PIPE_BUSY {
                unsafe { WaitNamedPipeW(wide.as_ptr(), 1000) };
            } else {
                thread::sleep(Duration::from_millis(25));
            }
        }
        panic!("timed out connecting to test pipe {pipe_name}");
    }

    #[test]
    fn named_pipe_ipc_and_shutdown_failsafe() {
        let pipe_name = format!(r"\\.\pipe\AsusFanControlTest_{}", std::process::id());
        let mock_state = Arc::new(Mutex::new(MockDriver::with_fans(2, 58)));
        let mock_for_factory = Arc::clone(&mock_state);
        let factory: DriverFactory = Arc::new(move || {
            Ok(Box::new(SharedMock(Arc::clone(&mock_for_factory))) as Box<dyn FanDriver>)
        });
        let state = Arc::new(Mutex::new(
            DriverState::open(factory, true, ResumePolicy::Auto, Duration::ZERO).unwrap(),
        ));
        let shutdown = ShutdownSignal::new().unwrap();
        let server_shutdown = shutdown.clone();
        let server_pipe = pipe_name.clone();
        let server_state = Arc::clone(&state);

        let server_thread = thread::spawn(move || {
            run_server_with_state(&server_pipe, server_state, server_shutdown).unwrap();
        });

        let stream = connect_test_pipe(&pipe_name);
        let mut reader = BufReader::new(stream);

        let send = |reader: &mut BufReader<File>, req: Request| -> Response {
            write_message(reader.get_mut(), &req).unwrap();
            read_message::<_, Response>(reader).unwrap().unwrap()
        };

        assert!(matches!(
            send(&mut reader, Request::Ping),
            Response::Pong {
                fan_count: 2,
                mock_mode: true,
                resume_policy: ResumePolicy::Auto,
                ..
            }
        ));
        assert_eq!(
            send(&mut reader, Request::GetFanCount),
            Response::FanCount { count: 2 }
        );
        assert_eq!(
            send(&mut reader, Request::GetCpuTemp),
            Response::CpuTemp { temp: 58 }
        );
        assert_eq!(
            send(
                &mut reader,
                Request::SetFanSpeed {
                    fan_index: 0,
                    percent: 100
                }
            ),
            Response::Ok
        );
        assert_eq!(
            send(&mut reader, Request::GetFanSpeed { fan_index: 0 }),
            Response::FanSpeed {
                fan_index: 0,
                rpm: 5100
            }
        );
        assert!(matches!(
            send(&mut reader, Request::GetFanSpeed { fan_index: 9 }),
            Response::Error {
                code: ErrorCode::InvalidFanIndex,
                ..
            }
        ));

        // Verify mock fan 0 is currently in manual test mode before shutdown.
        assert!(mock_state.lock().unwrap().fans[0].test_mode);

        drop(reader);
        shutdown.trigger();
        server_thread.join().unwrap();

        // Failsafe must have reset all fans to auto mode (test_mode = false, pwm = 0).
        let guard = mock_state.lock().unwrap();
        assert!(!guard.fans[0].test_mode);
        assert_eq!(guard.fans[0].pwm_duty, 0);
        assert!(!guard.fans[1].test_mode);
    }
}
