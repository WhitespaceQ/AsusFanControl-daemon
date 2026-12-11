use crate::pipe::ShutdownSignal;
use crate::server::run_server;
use asus_fan_driver::{FanDriver, MockDriver, WinIoDriver};
use asus_fan_protocol::SERVICE_NAME;
use std::ffi::OsString;
use std::time::Duration;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
    ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub pipe_name: String,
    pub mock: bool,
    pub reset_on_stop: bool,
}

pub fn create_driver(mock: bool) -> Result<Box<dyn FanDriver>, String> {
    if mock {
        Ok(Box::new(MockDriver::default()))
    } else {
        WinIoDriver::open_default()
            .map(|d| Box::new(d) as Box<dyn FanDriver>)
            .map_err(|e| e.to_string())
    }
}

static SERVICE_CFG: std::sync::OnceLock<DaemonConfig> = std::sync::OnceLock::new();

define_windows_service!(ffi_service_main, service_main);

pub fn run_windows_service(cfg: DaemonConfig) -> Result<(), windows_service::Error> {
    let _ = SERVICE_CFG.set(cfg);
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

fn service_main(_arguments: Vec<OsString>) {
    if let Err(e) = run_service_inner() {
        eprintln!("service error: {e}");
    }
}

fn run_service_inner() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = SERVICE_CFG.get().cloned().unwrap_or(DaemonConfig {
        pipe_name: asus_fan_protocol::DEFAULT_PIPE_NAME.to_string(),
        mock: false,
        reset_on_stop: true,
    });

    let shutdown = ShutdownSignal::new()?;
    let shutdown_handler = shutdown.clone();

    let status_handle =
        service_control_handler::register(SERVICE_NAME, move |control_event| match control_event {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                shutdown_handler.trigger();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        })?;

    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::StartPending,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::from_secs(5),
        process_id: None,
    })?;

    let driver = match create_driver(cfg.mock) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("failed to initialize driver: {err}");
            let _ = status_handle.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: ServiceState::Stopped,
                controls_accepted: ServiceControlAccept::empty(),
                exit_code: ServiceExitCode::ServiceSpecific(1),
                checkpoint: 0,
                wait_hint: Duration::default(),
                process_id: None,
            });
            return Err(err.into());
        }
    };

    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })?;

    let server_res = run_server(&cfg.pipe_name, driver, cfg.reset_on_stop, shutdown);

    let exit_code = match server_res {
        Ok(()) => ServiceExitCode::Win32(0),
        Err(e) => {
            eprintln!("daemon server exited with error: {e}");
            ServiceExitCode::ServiceSpecific(2)
        }
    };

    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code,
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })?;

    Ok(())
}
