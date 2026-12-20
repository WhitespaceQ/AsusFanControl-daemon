use crate::security::{PIPE_SDDL, SecurityDescriptorGuard, to_wide_null};
use std::io::{self, Read, Write};
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
    ERROR_PIPE_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_OVERLAPPED, FlushFileBuffers, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

/// Maximum time to wait for the first byte of a request on an open connection.
pub const IDLE_READ_TIMEOUT: Duration = Duration::from_millis(5000);
/// Maximum time allowed to receive the terminating `\n` once a frame's first byte has arrived.
pub const FRAME_READ_TIMEOUT: Duration = Duration::from_millis(1000);
/// Default cap on concurrently connected clients.
pub const DEFAULT_MAX_CLIENTS: usize = 16;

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

    pub fn is_triggered(&self) -> bool {
        unsafe { WaitForSingleObject(self.inner.0, 0) == WAIT_OBJECT_0 }
    }
}

pub struct PipeStream {
    handle: HANDLE,
    io_event: HANDLE,
    shutdown: ShutdownSignal,
    timeouts: Option<(Duration, Duration)>,
    frame_started: Option<Instant>,
    timed_out: bool,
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
            timeouts: None,
            frame_started: None,
            timed_out: false,
        })
    }

    /// Enables newline-frame read timeouts, applied inside `Read::read`.
    ///
    /// At a frame boundary (nothing received since the last `\n`), a read that sees no data
    /// within `idle` reports EOF (`Ok(0)`). Once the first byte of a frame has been delivered,
    /// the terminating `\n` must arrive within `frame`, otherwise the read also reports
    /// EOF, which a line reader sees as EOF with a partial frame. After either timeout the
    /// stream skips `FlushFileBuffers` on drop, because that call blocks until the client has
    /// read all pending output and a stalled client would defeat the timeout.
    pub fn with_frame_timeouts(mut self, idle: Duration, frame: Duration) -> Self {
        self.timeouts = Some((idle, frame));
        self
    }

    pub fn timed_out(&self) -> bool {
        self.timed_out
    }

    /// Updates the frame-boundary tracking from bytes just delivered to the caller.
    fn track_frames(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        match chunk.iter().rposition(|&b| b == b'\n') {
            Some(pos) if pos + 1 == chunk.len() => self.frame_started = None,
            Some(_) => self.frame_started = Some(Instant::now()),
            None => {
                if self.frame_started.is_none() {
                    self.frame_started = Some(Instant::now());
                }
            }
        }
    }

    /// Waits for the pending overlapped operation to finish, the shutdown event to fire, or
    /// `timeout_ms` to elapse. On timeout the operation is cancelled and `ErrorKind::TimedOut`
    /// is returned, unless the operation completed with data before the cancel took effect.
    fn wait_overlapped(&self, ov: &mut OVERLAPPED, timeout_ms: u32) -> io::Result<u32> {
        let handles = [self.io_event, self.shutdown.raw_handle()];
        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) };
        if wait == WAIT_OBJECT_0 {
            let mut transferred = 0u32;
            let ok = unsafe { GetOverlappedResult(self.handle, ov, &raw mut transferred, 0) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(transferred)
        } else if wait == WAIT_OBJECT_0 + 1 {
            unsafe {
                CancelIoEx(self.handle, ov);
                let mut dummy = 0u32;
                let _ = GetOverlappedResult(self.handle, ov, &raw mut dummy, 1);
            }
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "daemon shutting down",
            ))
        } else if wait == WAIT_TIMEOUT {
            let mut transferred = 0u32;
            let completed = unsafe {
                CancelIoEx(self.handle, ov);
                GetOverlappedResult(self.handle, ov, &raw mut transferred, 1)
            };
            if completed != 0 && transferred > 0 {
                return Ok(transferred);
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "pipe read timed out",
            ))
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let (idle, frame) = match self.timeouts {
            Some(t) => t,
            None => return self.read_timeout(buf, INFINITE),
        };
        if buf.is_empty() {
            return Ok(0);
        }
        let wait = match self.frame_started {
            None => idle,
            Some(started) => frame.saturating_sub(started.elapsed()),
        };
        if !wait.is_zero() {
            let wait_ms = wait.as_millis().clamp(1, u128::from(INFINITE - 1)) as u32;
            match self.read_timeout(buf, wait_ms) {
                Ok(n) => {
                    self.track_frames(&buf[..n]);
                    return Ok(n);
                }
                Err(e) if e.kind() != io::ErrorKind::TimedOut => return Err(e),
                Err(_) => {}
            }
        }
        // Timed out: report EOF and make the close non-blocking.
        self.timed_out = true;
        Ok(0)
    }
}

impl PipeStream {
    pub fn read_timeout(&mut self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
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
                &raw mut bytes_read,
                &raw mut ov,
            )
        };

        if ok != 0 {
            return Ok(bytes_read as usize);
        }

        let err = unsafe { GetLastError() };
        match err {
            ERROR_IO_PENDING => match self.wait_overlapped(&mut ov, timeout_ms) {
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
                &raw mut written,
                &raw mut ov,
            )
        };

        if ok != 0 {
            return Ok(written as usize);
        }

        let err = unsafe { GetLastError() };
        if err == ERROR_IO_PENDING {
            let n = self.wait_overlapped(&mut ov, INFINITE)?;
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
            if !self.timed_out {
                let _ = FlushFileBuffers(self.handle);
            }
            DisconnectNamedPipe(self.handle);
            CloseHandle(self.handle);
            CloseHandle(self.io_event);
        }
    }
}

pub fn create_pipe_instance(pipe_name: &str, sddl: &str) -> io::Result<HANDLE> {
    let wide_name = to_wide_null(pipe_name);
    let mut sd = SecurityDescriptorGuard::from_sddl(sddl)?;
    let sa = sd.security_attributes();

    let handle = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            &raw const sa,
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(handle)
}

/// Waits for a client on `handle`. Returns `Ok(true)` once connected and `Ok(false)` when
/// `shutdown` fires first. The caller keeps ownership of `handle` in every case.
fn connect_instance(handle: HANDLE, shutdown: &ShutdownSignal) -> io::Result<bool> {
    let io_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if io_event.is_null() {
        return Err(io::Error::last_os_error());
    }
    let result = connect_instance_overlapped(handle, io_event, shutdown);
    unsafe {
        CloseHandle(io_event);
    }
    result
}

fn connect_instance_overlapped(
    handle: HANDLE,
    io_event: HANDLE,
    shutdown: &ShutdownSignal,
) -> io::Result<bool> {
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = io_event;

    let ok = unsafe { ConnectNamedPipe(handle, &raw mut ov) };
    if ok != 0 {
        return Ok(true);
    }

    let err = unsafe { GetLastError() };
    match err {
        ERROR_PIPE_CONNECTED => Ok(true),
        ERROR_IO_PENDING => {
            let handles = [io_event, shutdown.raw_handle()];
            let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            if wait == WAIT_OBJECT_0 {
                let mut dummy = 0u32;
                let res = unsafe { GetOverlappedResult(handle, &raw const ov, &raw mut dummy, 0) };
                if res != 0 {
                    return Ok(true);
                }
                let res_err = unsafe { GetLastError() };
                if res_err == ERROR_OPERATION_ABORTED {
                    Ok(false)
                } else {
                    Err(io::Error::from_raw_os_error(res_err as i32))
                }
            } else {
                // Shutdown fired or the wait itself failed. Either way the operation must be
                // cancelled and drained before `ov` goes out of scope.
                let wait_err = io::Error::last_os_error();
                unsafe {
                    CancelIoEx(handle, &raw const ov);
                    let mut dummy = 0u32;
                    let _ = GetOverlappedResult(handle, &raw const ov, &raw mut dummy, 1);
                }
                if wait == WAIT_OBJECT_0 + 1 {
                    Ok(false)
                } else {
                    Err(wait_err)
                }
            }
        }
        _ => Err(io::Error::from_raw_os_error(err as i32)),
    }
}

/// Counts connected clients and pending listener instances against a fixed capacity.
struct Slots {
    used: Mutex<usize>,
    released: Condvar,
    cap: usize,
}

impl Slots {
    fn new(cap: usize) -> Self {
        Self {
            used: Mutex::new(0),
            released: Condvar::new(),
            cap: cap.max(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, usize> {
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn try_acquire(slots: &Arc<Slots>) -> Option<ClientPermit> {
        let mut used = slots.lock();
        if *used < slots.cap {
            *used += 1;
            Some(ClientPermit {
                slots: Arc::clone(slots),
            })
        } else {
            None
        }
    }

    /// Blocks until a slot is free. Returns `None` once `shutdown` is signaled.
    fn acquire(slots: &Arc<Slots>, shutdown: &ShutdownSignal) -> Option<ClientPermit> {
        let mut used = slots.lock();
        loop {
            if shutdown.is_triggered() {
                return None;
            }
            if *used < slots.cap {
                *used += 1;
                return Some(ClientPermit {
                    slots: Arc::clone(slots),
                });
            }
            // The shutdown event is not a Condvar, so poll it between wake-ups.
            used = slots
                .released
                .wait_timeout(used, Duration::from_millis(100))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// Holds one unit of listener capacity. Dropping it frees the slot.
pub struct ClientPermit {
    slots: Arc<Slots>,
}

impl Drop for ClientPermit {
    fn drop(&mut self) {
        *self.slots.lock() -= 1;
        self.slots.released.notify_one();
    }
}

/// A created but not yet connected pipe instance, together with the slot it occupies.
struct PendingInstance {
    handle: HANDLE,
    permit: ClientPermit,
}

// Safety: `PendingInstance` owns its pipe HANDLE exclusively.
unsafe impl Send for PendingInstance {}

impl Drop for PendingInstance {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

impl PendingInstance {
    fn into_parts(self) -> (HANDLE, ClientPermit) {
        let this = ManuallyDrop::new(self);
        let permit = unsafe { ptr::read(&raw const this.permit) };
        (this.handle, permit)
    }
}

/// Accepts pipe clients while always keeping a replacement instance listening, up to a cap on
/// concurrently connected clients. A connected-but-idle client therefore never causes
/// `ERROR_PIPE_BUSY` for another client until the cap is reached.
pub struct PipeListener {
    pipe_name: String,
    sddl: String,
    shutdown: ShutdownSignal,
    slots: Arc<Slots>,
    idle_timeout: Duration,
    frame_timeout: Duration,
    pending: Option<PendingInstance>,
}

impl PipeListener {
    pub fn new(pipe_name: &str, shutdown: ShutdownSignal) -> Self {
        Self {
            pipe_name: pipe_name.to_owned(),
            sddl: PIPE_SDDL.to_owned(),
            shutdown,
            slots: Arc::new(Slots::new(DEFAULT_MAX_CLIENTS)),
            idle_timeout: IDLE_READ_TIMEOUT,
            frame_timeout: FRAME_READ_TIMEOUT,
            pending: None,
        }
    }

    fn new_instance(&self, permit: ClientPermit) -> io::Result<PendingInstance> {
        let handle = create_pipe_instance(&self.pipe_name, &self.sddl)?;
        Ok(PendingInstance { handle, permit })
    }

    /// Waits for the next client, returning `Ok(None)` when `shutdown` is signaled. The
    /// returned permit must be kept alive for as long as the client is being served.
    pub fn accept(&mut self) -> io::Result<Option<(PipeStream, ClientPermit)>> {
        let pending = match self.pending.take() {
            Some(pending) => pending,
            None => match Slots::acquire(&self.slots, &self.shutdown) {
                Some(permit) => self.new_instance(permit)?,
                None => return Ok(None),
            },
        };
        let (handle, permit) = pending.into_parts();

        match connect_instance(handle, &self.shutdown) {
            Ok(true) => {}
            Ok(false) => {
                unsafe { CloseHandle(handle) };
                return Ok(None);
            }
            Err(e) => {
                unsafe { CloseHandle(handle) };
                return Err(e);
            }
        }

        // Publish the replacement instance before handing this client off, so there is no
        // window in which no instance is listening. At capacity, `pending` stays empty and
        // the next `accept` blocks until a client disconnects.
        if let Some(next_permit) = Slots::try_acquire(&self.slots)
            && let Ok(instance) = self.new_instance(next_permit)
        {
            self.pending = Some(instance);
        }

        let stream = PipeStream::new(handle, self.shutdown.clone())?
            .with_frame_timeouts(self.idle_timeout, self.frame_timeout);
        Ok(Some((stream, permit)))
    }
}
