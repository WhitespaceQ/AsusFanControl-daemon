use crate::finder::{
    copy_handle_to_dir, find_asus_winio64_candidates, same_file_identity, DLL_NAME,
};
use crate::verify_signature::{verify_and_open, SignatureError};
use asus_fan_protocol::{ResumePolicy, SERVICE_NAME};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;
use windows_service::service::{
    ServiceAccess, ServiceErrorControl, ServiceInfo, ServiceStartType, ServiceState, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

const SERVICE_DISPLAY_NAME: &str = "AsusFanControl Daemon";
const SERVICE_DESCRIPTION: &str =
    "Runs as SYSTEM to bridge userspace AsusFanControl CLI requests to AsusWinIO64.dll.";
const DAEMON_EXE_NAME: &str = "asus-fan-daemon.exe";

#[derive(Debug, Error)]
pub enum ServiceMgrError {
    #[error("daemon executable not found at {0}")]
    DaemonExeNotFound(PathBuf),
    #[error("required driver DLL not found at {0} (place AsusWinIO64.dll alongside asus-fan-daemon.exe, install the ASUS drivers, or pass --mock)")]
    DllNotFound(PathBuf),
    #[error("failed to open driver DLL at {0}: {1}")]
    DllAccessFailed(PathBuf, #[source] io::Error),
    #[error("driver DLL at {0} failed signature verification: {1}")]
    DllSignatureInvalid(PathBuf, #[source] SignatureError),
    #[error("Windows service manager error: {0}")]
    WinService(#[from] windows_service::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("timed out waiting for service to reach state {0:?}")]
    Timeout(ServiceState),
}

pub fn is_access_denied(err: &ServiceMgrError) -> bool {
    matches!(
        err,
        ServiceMgrError::WinService(windows_service::Error::Winapi(io_err))
            if io_err.raw_os_error() == Some(5)
    )
}

pub fn default_daemon_path() -> Result<PathBuf, ServiceMgrError> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "missing CLI parent directory")
    })?;
    Ok(dir.join(DAEMON_EXE_NAME))
}

pub fn install_service(
    daemon_path: Option<PathBuf>,
    mock: bool,
    resume_policy: ResumePolicy,
    start_after_install: bool,
) -> Result<PathBuf, ServiceMgrError> {
    let exe_path = match daemon_path {
        Some(p) => p,
        None => default_daemon_path()?,
    };
    let exe_path = std::fs::canonicalize(&exe_path)
        .map_err(|_| ServiceMgrError::DaemonExeNotFound(exe_path.clone()))?;

    if !mock {
        let daemon_dir = daemon_dir(&exe_path);
        let local_dll = daemon_dir.join(DLL_NAME);

        let mut candidates = find_asus_winio64_candidates();
        let local_lossy = local_dll.to_string_lossy();
        if local_dll.is_file()
            && !candidates
                .iter()
                .any(|p| p.to_string_lossy().eq_ignore_ascii_case(&local_lossy))
        {
            candidates.push(local_dll.clone());
        }

        let mut last_failure: Option<(PathBuf, SignatureError)> = None;
        let mut resolved = false;

        for candidate in candidates {
            match verify_and_open(&candidate) {
                Ok(mut verified_file) => {
                    if same_file_identity(&verified_file, &local_dll)? {
                        eprintln!(
                            "Signature check passed for {} (already in place)",
                            candidate.display()
                        );
                    } else if contents_equal(&mut verified_file, &local_dll)? {
                        eprintln!(
                            "Signature check passed for {} (local copy already matches, skipped copy)",
                            candidate.display()
                        );
                    } else {
                        eprintln!("Found {}", candidate.display());
                        let copied = copy_handle_to_dir(&mut verified_file, daemon_dir, DLL_NAME)?;
                        eprintln!(
                            "Signature check passed for {} (copied to {})",
                            candidate.display(),
                            copied.display()
                        );
                    }
                    resolved = true;
                    break;
                }
                Err(err) => {
                    eprintln!("Skipping {}: {err}", candidate.display());
                    last_failure = Some((candidate, err));
                }
            }
        }

        if !resolved {
            return match last_failure {
                Some((path, SignatureError::Io(err))) => {
                    Err(ServiceMgrError::DllAccessFailed(path, err))
                }
                Some((path, err)) => Err(ServiceMgrError::DllSignatureInvalid(path, err)),
                None => Err(ServiceMgrError::DllNotFound(local_dll)),
            };
        }
    }

    let manager =
        ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CREATE_SERVICE)?;

    let mut launch_arguments = Vec::<OsString>::new();
    if mock {
        launch_arguments.push(OsString::from("--mock"));
    }
    if resume_policy == ResumePolicy::Restore {
        launch_arguments.push(OsString::from("--resume-policy"));
        launch_arguments.push(OsString::from("restore"));
    }

    let service_info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(SERVICE_DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe_path.clone(),
        launch_arguments,
        dependencies: vec![],
        account_name: None, // LocalSystem (NT AUTHORITY\SYSTEM)
        account_password: None,
    };

    let service = manager.create_service(
        &service_info,
        ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS,
    )?;
    service.set_description(SERVICE_DESCRIPTION)?;
    let _ = service.set_preshutdown_timeout(Duration::from_secs(5));

    if start_after_install {
        service.start(&[] as &[&str])?;
        wait_for_state(&service, ServiceState::Running, Duration::from_secs(10))?;
    }

    Ok(exe_path)
}

pub fn uninstall_service() -> Result<(), ServiceMgrError> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = manager.open_service(
        SERVICE_NAME,
        ServiceAccess::STOP | ServiceAccess::QUERY_STATUS | ServiceAccess::DELETE,
    )?;

    let status = service.query_status()?;
    if status.current_state != ServiceState::Stopped {
        let _ = service.stop();
        let _ = wait_for_state(&service, ServiceState::Stopped, Duration::from_secs(10));
    }

    service.delete()?;
    Ok(())
}

pub fn start_service() -> Result<(), ServiceMgrError> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = manager.open_service(
        SERVICE_NAME,
        ServiceAccess::START | ServiceAccess::QUERY_STATUS,
    )?;
    let status = service.query_status()?;
    if status.current_state == ServiceState::Running {
        return Ok(());
    }
    service.start(&[] as &[&str])?;
    wait_for_state(&service, ServiceState::Running, Duration::from_secs(10))?;
    Ok(())
}

pub fn stop_service() -> Result<(), ServiceMgrError> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = manager.open_service(
        SERVICE_NAME,
        ServiceAccess::STOP | ServiceAccess::QUERY_STATUS,
    )?;
    let status = service.query_status()?;
    if status.current_state == ServiceState::Stopped {
        return Ok(());
    }
    service.stop()?;
    wait_for_state(&service, ServiceState::Stopped, Duration::from_secs(10))?;
    Ok(())
}

pub fn query_service_state() -> Result<ServiceState, ServiceMgrError> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS)?;
    Ok(service.query_status()?.current_state)
}

fn daemon_dir(exe_path: &Path) -> &Path {
    exe_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn read_chunk(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        filled += n;
    }
    Ok(filled)
}

/// Returns `Ok(true)` if `dest_path` exists and has the exact same length and
/// byte contents as `src`. Returns `Ok(false)` if `dest_path` does not exist.
fn contents_equal(src: &mut File, dest_path: &Path) -> io::Result<bool> {
    let mut dest = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(dest_path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };

    if src.metadata()?.len() != dest.metadata()?.len() {
        return Ok(false);
    }

    src.seek(SeekFrom::Start(0))?;
    dest.seek(SeekFrom::Start(0))?;

    let mut src_buf = [0u8; 8192];
    let mut dest_buf = [0u8; 8192];
    loop {
        let src_n = read_chunk(src, &mut src_buf)?;
        let dest_n = read_chunk(&mut dest, &mut dest_buf)?;
        if src_n != dest_n || src_buf[..src_n] != dest_buf[..dest_n] {
            return Ok(false);
        }
        if src_n == 0 {
            return Ok(true);
        }
    }
}

fn wait_for_state(
    service: &windows_service::service::Service,
    target: ServiceState,
    timeout: Duration,
) -> Result<(), ServiceMgrError> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = service.query_status()?;
        if status.current_state == target {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(ServiceMgrError::Timeout(target));
        }
        thread::sleep(Duration::from_millis(150));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Deref;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestTempDir(PathBuf);

    impl Deref for TestTempDir {
        type Target = Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_temp_dir(label: &str) -> TestTempDir {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "asus-fan-cli-svcmgr-test-{}-{}-{id}",
            std::process::id(),
            label
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TestTempDir(dir)
    }

    #[test]
    fn daemon_dir_handles_bare_filename_and_nested_path() {
        assert_eq!(daemon_dir(Path::new("asus-fan-daemon.exe")), Path::new("."));
        assert_eq!(
            daemon_dir(Path::new(r"C:\bin\asus-fan-daemon.exe")),
            Path::new(r"C:\bin")
        );
    }

    #[test]
    fn contents_equal_handles_missing_lengths_multichunk_and_rewind() {
        let dir = make_temp_dir("contents-equal");
        let a_path = dir.join("a.bin");
        let b_path = dir.join("b.bin");
        let c_path = dir.join("c.bin");
        let short_path = dir.join("short.bin");
        let missing_path = dir.join("missing.bin");

        let mut payload = vec![0x5Au8; 20_000];
        payload[19_999] = 0xA5;
        let mut altered = payload.clone();
        altered[12_345] = 0x00;

        std::fs::write(&a_path, &payload).expect("write a");
        std::fs::write(&b_path, &payload).expect("write b");
        std::fs::write(&c_path, &altered).expect("write c");
        std::fs::write(&short_path, b"short").expect("write short");

        let mut a = File::open(&a_path).expect("open a");
        assert!(!contents_equal(&mut a, &missing_path).expect("missing"));
        assert!(!contents_equal(&mut a, &short_path).expect("short"));
        a.seek(SeekFrom::End(0)).expect("seek end");
        assert!(contents_equal(&mut a, &b_path).expect("equal"));
        assert!(!contents_equal(&mut a, &c_path).expect("altered"));
    }

    #[test]
    fn error_messages_include_mock_and_signature_reason() {
        let not_found = ServiceMgrError::DllNotFound(PathBuf::from(r"C:\bin\AsusWinIO64.dll"));
        let msg = not_found.to_string();
        assert!(msg.contains("--mock"), "{msg}");
        assert!(
            msg.contains("install the ASUS drivers, or pass --mock"),
            "{msg}"
        );

        let access_failed = ServiceMgrError::DllAccessFailed(
            PathBuf::from(r"C:\bin\AsusWinIO64.dll"),
            io::Error::new(io::ErrorKind::PermissionDenied, "sharing violation"),
        );
        let msg = access_failed.to_string();
        assert!(
            msg.contains(
                "failed to open driver DLL at C:\\bin\\AsusWinIO64.dll: sharing violation"
            ),
            "{msg}"
        );

        let invalid = ServiceMgrError::DllSignatureInvalid(
            PathBuf::from(r"C:\bin\AsusWinIO64.dll"),
            SignatureError::WinVerifyTrust {
                status: i32::from_ne_bytes(0x800B_0100u32.to_ne_bytes()),
            },
        );
        let msg = invalid.to_string();
        assert!(
            msg.contains(
                "failed signature verification: WinVerifyTrust failed with status 0x800B0100"
            ),
            "{msg}"
        );
    }
}
