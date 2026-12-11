use asus_fan_protocol::{ResumePolicy, SERVICE_NAME};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;
use windows_service::service::{
    ServiceAccess, ServiceErrorControl, ServiceInfo, ServiceStartType, ServiceState, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

const SERVICE_DISPLAY_NAME: &str = "AsusFanControl Daemon";
const SERVICE_DESCRIPTION: &str =
    "Runs as SYSTEM to bridge userspace AsusFanControl CLI requests to AsusWinIO64.dll.";
const DAEMON_EXE_NAME: &str = "asus-fan-daemon.exe";
const DLL_FILE_NAME: &str = "AsusWinIO64.dll";

#[derive(Debug, Error)]
pub enum ServiceMgrError {
    #[error("daemon executable not found at {0}")]
    DaemonExeNotFound(PathBuf),
    #[error("required driver DLL not found at {0} (place AsusWinIO64.dll alongside asus-fan-daemon.exe or pass --mock)")]
    DllNotFound(PathBuf),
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
        let dll_path = exe_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(DLL_FILE_NAME);
        if !dll_path.exists() {
            return Err(ServiceMgrError::DllNotFound(dll_path));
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
