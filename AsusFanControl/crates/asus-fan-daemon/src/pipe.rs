use crate::security::{to_wide_null, SecurityDescriptorGuard, PIPE_SDDL};
use std::io::{self, Read, Write};
use std::ptr;
use std::sync::Arc;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    FlushFileBuffers, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE,
};

#[derive(Clone)]
pub struct ShutdownSignal {
    inner: Arc<EventHandle>,
}

struct EventHandle(HANDLE);

// Safety: Win32 Event HANDLEs are thread-safe to signal and wait on across threads.
unsafe impl Send for EventHandle {}
unsafe impl Sync for EventHandle {}

impl Drop for EventHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

impl ShutdownSignal {
    pub fn new() -> io::Result<Self> {
        // Manual-reset, initially non-signaled.
        let handle = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            inner: Arc::new(EventHandle(handle)),
        })
    }

    pub fn trigger(&self) {
        unsafe {
            SetEvent(self.inner.0);
        }
    }

    pub fn raw_handle(&self) -> HANDLE {
        self.inner.0
    }
}

pub struct PipeStream {
    handle: HANDLE,
    io_event: HANDLE,
    shutdown: ShutdownSignal,
}

// Safety: `PipeStream` owns its pipe HANDLE and dedicated `io_event` HANDLE exclusively.
unsafe impl Send for PipeStream {}

impl PipeStream {
    fn new(handle: HANDLE, shutdown: ShutdownSignal) -> io::Result<Self> {
        let io_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if io_event.is_null() {
            unsafe {
                DisconnectNamedPipe(handle);
                CloseHandle(handle);
            }
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            io_event,
            shutdown,
        })
    }

    fn wait_overlapped(&self, ov: &mut OVERLAPPED) -> io::Result<u32> {
        let handles = [self.io_event, self.shutdown.raw_handle()];
        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if wait == WAIT_OBJECT_0 {
            let mut transferred = 0u32;
            let ok = unsafe { GetOverlappedResult(self.handle, ov, &mut transferred, 0) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(transferred)
        } else if wait == WAIT_OBJECT_0 + 1 {
            unsafe {
                CancelIoEx(self.handle, ov);
                let mut dummy = 0u32;
                let _ = GetOverlappedResult(self.handle, ov, &mut dummy, 1);
            }
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "daemon shutting down",
            ))
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let to_read = buf.len().min(u32::MAX as usize) as u32;
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = self.io_event;

        let mut bytes_read = 0u32;
        let ok = unsafe {
            ReadFile(
                self.handle,
                buf.as_mut_ptr(),
                to_read,
                &mut bytes_read,
                &mut ov,
            )
        };

        if ok != 0 {
            return Ok(bytes_read as usize);
        }

        let err = unsafe { GetLastError() };
        match err {
            ERROR_IO_PENDING => match self.wait_overlapped(&mut ov) {
                Ok(n) => Ok(n as usize),
                Err(e) if e.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) => Ok(0),
                Err(e) => Err(e),
            },
            ERROR_BROKEN_PIPE | ERROR_NO_DATA => Ok(0),
            _ => Err(io::Error::from_raw_os_error(err as i32)),
        }
    }
}

impl Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let to_write = buf.len().min(u32::MAX as usize) as u32;
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = self.io_event;

        let mut written = 0u32;
        let ok = unsafe {
            WriteFile(
                self.handle,
                buf.as_ptr(),
                to_write,
                &mut written,
                &mut ov,
            )
        };

        if ok != 0 {
            return Ok(written as usize);
        }

        let err = unsafe { GetLastError() };
        if err == ERROR_IO_PENDING {
            let n = self.wait_overlapped(&mut ov)?;
            Ok(n as usize)
        } else {
            Err(io::Error::from_raw_os_error(err as i32))
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let ok = unsafe { FlushFileBuffers(self.handle) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_BROKEN_PIPE && err != ERROR_NO_DATA {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }
        Ok(())
    }
}

impl Drop for PipeStream {
    fn drop(&mut self) {
        unsafe {
            let _ = FlushFileBuffers(self.handle);
            DisconnectNamedPipe(self.handle);
            CloseHandle(self.handle);
            CloseHandle(self.io_event);
        }
    }
}

pub fn create_pipe_instance(pipe_name: &str, sddl: &str) -> io::Result<HANDLE> {
    let wide_name = to_wide_null(pipe_name);
    let mut sd = SecurityDescriptorGuard::from_sddl(sddl)?;
    let mut sa = sd.security_attributes();

    let handle = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            &mut sa,
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(handle)
}

/// Waits for a client connection on a newly created pipe instance, returning `Ok(None)` when
/// `shutdown` is signaled.
pub fn accept_client(pipe_name: &str, shutdown: &ShutdownSignal) -> io::Result<Option<PipeStream>> {
    accept_client_with_sddl(pipe_name, PIPE_SDDL, shutdown)
}

pub fn accept_client_with_sddl(
    pipe_name: &str,
    sddl: &str,
    shutdown: &ShutdownSignal,
) -> io::Result<Option<PipeStream>> {
    let handle = create_pipe_instance(pipe_name, sddl)?;
    let io_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if io_event.is_null() {
        unsafe { CloseHandle(handle) };
        return Err(io::Error::last_os_error());
    }

    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = io_event;

    let ok = unsafe { ConnectNamedPipe(handle, &mut ov) };
    let connected = if ok != 0 {
        true
    } else {
        let err = unsafe { GetLastError() };
        match err {
            ERROR_PIPE_CONNECTED => true,
            ERROR_IO_PENDING => {
                let handles = [io_event, shutdown.raw_handle()];
                let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                if wait == WAIT_OBJECT_0 {
                    let mut dummy = 0u32;
                    let res = unsafe { GetOverlappedResult(handle, &mut ov, &mut dummy, 0) };
                    if res == 0 {
                        let res_err = unsafe { GetLastError() };
                        unsafe {
                            CloseHandle(io_event);
                            CloseHandle(handle);
                        }
                        if res_err == ERROR_OPERATION_ABORTED {
                            return Ok(None);
                        }
                        return Err(io::Error::from_raw_os_error(res_err as i32));
                    }
                    true
                } else if wait == WAIT_OBJECT_0 + 1 {
                    unsafe {
                        CancelIoEx(handle, &ov);
                        let mut dummy = 0u32;
                        let _ = GetOverlappedResult(handle, &ov, &mut dummy, 1);
                    }
                    false
                } else {
                    let wait_err = io::Error::last_os_error();
                    unsafe {
                        CloseHandle(io_event);
                        CloseHandle(handle);
                    }
                    return Err(wait_err);
                }
            }
            _ => {
                unsafe {
                    CloseHandle(io_event);
                    CloseHandle(handle);
                }
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }
    };

    unsafe {
        CloseHandle(io_event);
    }

    if !connected {
        unsafe {
            CloseHandle(handle);
        }
        return Ok(None);
    }

    Ok(Some(PipeStream::new(handle, shutdown.clone())?))
}
