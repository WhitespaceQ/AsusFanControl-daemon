use crate::pipe::ShutdownSignal;
use crate::server::{
    DEFAULT_RESUME_SETTLE_DELAY, DriverFactory, DriverState, run_server_with_state,
};
use asus_fan_driver::{FanDriver, MockDriver, WinIoDriver};
use asus_fan_protocol::{ResumePolicy, SERVICE_NAME};
use std::ffi::OsString;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;
use windows_service::service::{
    PowerEventParam, ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState,
    ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub pipe_name: String,
    pub mock: bool,
    pub reset_on_stop: bool,
    pub resume_policy: ResumePolicy,
}

pub fn make_driver_factory(mock: bool) -> DriverFactory {
    if mock {
        Arc::new(|| Ok(Box::new(MockDriver::default()) as Box<dyn FanDriver>))
    } else {
        Arc::new(|| WinIoDriver::open_default().map(|d| Box::new(d) as Box<dyn FanDriver>))
    }
}

static SERVICE_CFG: OnceLock<DaemonConfig> = OnceLock::new();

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
        resume_policy: ResumePolicy::Auto,
    });

    let shutdown = ShutdownSignal::new()?;
    let shutdown_handler = shutdown.clone();
    let state_slot: Arc<OnceLock<Arc<Mutex<DriverState>>>> = Arc::new(OnceLock::new());
    let state_for_handler = Arc::clone(&state_slot);

    let status_handle =
        service_control_handler::register(
            SERVICE_NAME,
            move |control_event| match control_event {
                ServiceControl::Stop | ServiceControl::Preshutdown | ServiceControl::Shutdown => {
                    shutdown_handler.trigger();
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::PowerEvent(param) => {
                    if let Some(state) = state_for_handler.get() {
                        match param {
                            PowerEventParam::Suspend => {
                                // Reset fans to auto synchronously before OS completes suspend.
                                let mut guard = state
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                guard.on_suspend();
                            }
                            PowerEventParam::ResumeAutomatic
                            | PowerEventParam::ResumeSuspend
                            | PowerEventParam::ResumeCritical => {
                                // Re-initialize driver & apply resume policy off the SCM callback thread.
                                let state_cloned = Arc::clone(state);
                                thread::spawn(move || {
                                    let mut guard = state_cloned
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    guard.on_resume();
                                });
                            }
                            _ => {}
                        }
                    }
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            },
        )?;

    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::StartPending,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::from_secs(5),
        process_id: None,
    })?;

    let factory = make_driver_factory(cfg.mock);
    let state = match DriverState::open(
        factory,
        cfg.reset_on_stop,
        cfg.resume_policy,
        DEFAULT_RESUME_SETTLE_DELAY,
    ) {
        Ok(s) => Arc::new(Mutex::new(s)),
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
    let _ = state_slot.set(Arc::clone(&state));

    status_handle.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Running,
        // Note: PRESHUTDOWN and SHUTDOWN are mutually exclusive in Windows SCM.
        controls_accepted: ServiceControlAccept::STOP
            | ServiceControlAccept::PRESHUTDOWN
            | ServiceControlAccept::POWER_EVENT,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })?;

    let server_res = run_server_with_state(&cfg.pipe_name, state, shutdown);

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
