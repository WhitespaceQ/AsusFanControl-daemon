use asus_fan_protocol::{read_message, write_message, ErrorCode, ProtocolError, Request, Response};
use std::fs::File;
use std::io::{self, BufReader};
use std::os::windows::io::FromRawHandle;
use std::ptr;
use std::thread;
use std::time::Duration;
use thiserror::Error;
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, GENERIC_READ,
    GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_NONE, OPEN_EXISTING};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error(
        "daemon is not running (pipe '{pipe}' not found). Start the service with `asus-fan-cli service start` (or `asus-fan-daemon --console` for foreground mode)."
    )]
    DaemonNotRunning { pipe: String },
    #[error("access denied connecting to daemon pipe '{pipe}': {source}")]
    AccessDenied { pipe: String, source: io::Error },
    #[error("failed to connect to daemon pipe '{pipe}': {source}")]
    Connect { pipe: String, source: io::Error },
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("daemon returned unexpected response")]
    UnexpectedResponse,
    #[error("daemon error ({code:?}): {message}")]
    Daemon { code: ErrorCode, message: String },
}

pub struct PipeClient {
    reader: BufReader<File>,
}

impl PipeClient {
    pub fn connect(pipe_name: &str) -> Result<Self, ClientError> {
        let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        let max_attempts = 10;

        for attempt in 0..max_attempts {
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
                let file = unsafe { File::from_raw_handle(handle.cast()) };
                return Ok(Self {
                    reader: BufReader::new(file),
                });
            }

            let err = unsafe { GetLastError() };
            match err {
                ERROR_PIPE_BUSY if attempt + 1 < max_attempts => {
                    unsafe {
                        WaitNamedPipeW(wide.as_ptr(), 1000);
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                ERROR_FILE_NOT_FOUND => {
                    return Err(ClientError::DaemonNotRunning {
                        pipe: pipe_name.to_string(),
                    });
                }
                ERROR_ACCESS_DENIED => {
                    return Err(ClientError::AccessDenied {
                        pipe: pipe_name.to_string(),
                        source: io::Error::from_raw_os_error(err as i32),
                    });
                }
                _ => {
                    return Err(ClientError::Connect {
                        pipe: pipe_name.to_string(),
                        source: io::Error::from_raw_os_error(err as i32),
                    });
                }
            }
        }

        Err(ClientError::Connect {
            pipe: pipe_name.to_string(),
            source: io::Error::new(io::ErrorKind::TimedOut, "named pipe remained busy"),
        })
    }

    pub fn send(&mut self, req: &Request) -> Result<Response, ClientError> {
        write_message(self.reader.get_mut(), req)?;
        let resp = read_message::<_, Response>(&mut self.reader)?
            .ok_or(ClientError::UnexpectedResponse)?;
        if let Response::Error { code, message } = resp {
            return Err(ClientError::Daemon { code, message });
        }
        Ok(resp)
    }
}
