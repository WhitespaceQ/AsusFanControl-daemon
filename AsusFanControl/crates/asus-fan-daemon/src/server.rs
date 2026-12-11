use crate::pipe::{accept_client, PipeStream, ShutdownSignal};
use asus_fan_driver::{DriverError, FanDriver};
use asus_fan_protocol::{read_message, write_message, ErrorCode, Request, Response};
use std::io::BufReader;
use std::sync::{Arc, Mutex};
use std::thread;

pub struct DriverState {
    driver: Box<dyn FanDriver>,
    mock_mode: bool,
    reset_on_stop: bool,
}

impl DriverState {
    pub fn new(driver: Box<dyn FanDriver>, reset_on_stop: bool) -> Self {
        let mock_mode = driver.is_mock();
        Self {
            driver,
            mock_mode,
            reset_on_stop,
        }
    }

    pub fn handle_request(&mut self, req: Request) -> Response {
        if let Err((code, message)) = req.validate() {
            return Response::Error { code, message };
        }

        match req {
            Request::Ping => match self.driver.fan_count() {
                Ok(fan_count) => Response::Pong {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    fan_count,
                    mock_mode: self.mock_mode,
                },
                Err(e) => driver_err_to_response(e),
            },
            Request::GetFanCount => match self.driver.fan_count() {
                Ok(count) => Response::FanCount { count },
                Err(e) => driver_err_to_response(e),
            },
            Request::GetFanSpeed { fan_index } => match self.driver.get_fan_speed(fan_index) {
                Ok(rpm) => Response::FanSpeed { fan_index, rpm },
                Err(e) => driver_err_to_response(e),
            },
            Request::GetFanSpeeds => match self.driver.get_fan_speeds() {
                Ok(rpms) => Response::FanSpeeds { rpms },
                Err(e) => driver_err_to_response(e),
            },
            Request::SetFanSpeed { fan_index, percent } => {
                match self.driver.set_fan_speed_percent(percent, fan_index) {
                    Ok(()) => Response::Ok,
                    Err(e) => driver_err_to_response(e),
                }
            }
            Request::SetFanSpeeds { percent } => {
                match self.driver.set_fan_speeds_percent(percent) {
                    Ok(()) => Response::Ok,
                    Err(e) => driver_err_to_response(e),
                }
            }
            Request::GetCpuTemp => match self.driver.cpu_temp() {
                Ok(temp) => Response::CpuTemp { temp },
                Err(e) => driver_err_to_response(e),
            },
        }
    }

    pub fn shutdown_failsafe(&mut self) {
        if self.reset_on_stop {
            if let Err(e) = self.driver.set_fan_speeds_percent(0) {
                eprintln!("warning: failed to reset fans to auto mode on shutdown: {e}");
            }
        }
    }
}

fn driver_err_to_response(err: DriverError) -> Response {
    let code = match &err {
        DriverError::InvalidPercent(_) => ErrorCode::InvalidArgument,
        DriverError::InvalidFanIndex { .. } => ErrorCode::InvalidFanIndex,
        DriverError::DllLoad { .. }
        | DriverError::SymbolLoad { .. }
        | DriverError::InvalidFanCount(_)
        | DriverError::ExePath(_) => ErrorCode::DriverError,
    };
    Response::Error {
        code,
        message: err.to_string(),
    }
}

fn serve_client(stream: PipeStream, state: Arc<Mutex<DriverState>>) {
    let mut reader = BufReader::new(stream);
    loop {
        match read_message::<_, Request>(&mut reader) {
            Ok(Some(req)) => {
                let resp = {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.handle_request(req)
                };
                if let Err(e) = write_message(reader.get_mut(), &resp) {
                    eprintln!("pipe write error: {e}");
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                let err_resp = Response::Error {
                    code: ErrorCode::InvalidArgument,
                    message: format!("invalid request: {e}"),
                };
                let _ = write_message(reader.get_mut(), &err_resp);
                break;
            }
        }
    }
}

pub fn run_server(
    pipe_name: &str,
    driver: Box<dyn FanDriver>,
    reset_on_stop: bool,
    shutdown: ShutdownSignal,
) -> std::io::Result<()> {
    let state = Arc::new(Mutex::new(DriverState::new(driver, reset_on_stop)));
    let mut workers = Vec::new();

    loop {
        match accept_client(pipe_name, &shutdown) {
            Ok(Some(stream)) => {
                // Reap finished worker handles so long-running daemon stays bounded.
                workers.retain(|h: &thread::JoinHandle<()>| !h.is_finished());
                let state_cloned = Arc::clone(&state);
                workers.push(thread::spawn(move || serve_client(stream, state_cloned)));
            }
            Ok(None) => {
                // Shutdown event signaled.
                break;
            }
            Err(e) => {
                eprintln!("accept_client error on {pipe_name}: {e}");
                break;
            }
        }
    }

    for handle in workers {
        let _ = handle.join();
    }

    {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.shutdown_failsafe();
    }

    Ok(())
}
