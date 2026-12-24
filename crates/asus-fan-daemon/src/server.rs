use crate::curve;
use crate::pipe::{PipeListener, PipeStream, ShutdownSignal};
use crate::task_scheduler::{create_or_edit_task_scheduler, delete_task_scheduler};
use asus_fan_driver::{DriverError, FanDriver};
use asus_fan_protocol::{ErrorCode, Request, Response, ResumePolicy, read_message, write_message};
use std::collections::BTreeMap;
use std::io::BufReader;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub type DriverFactory = Arc<dyn Fn() -> Result<Box<dyn FanDriver>, DriverError> + Send + Sync>;

const RESUME_DEDUP_WINDOW: Duration = Duration::from_secs(5);
pub const DEFAULT_RESUME_SETTLE_DELAY: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
enum DesiredFanState {
    Auto,
    All(u8),
    PerFan(BTreeMap<u8, u8>),
}

impl DesiredFanState {
    fn set_one(&mut self, fan_index: u8, percent: u8, fan_count: usize) {
        match self {
            DesiredFanState::Auto => {
                if percent > 0 {
                    let mut map = BTreeMap::new();
                    map.insert(fan_index, percent);
                    *self = DesiredFanState::PerFan(map);
                }
            }
            DesiredFanState::All(prev) => {
                if *prev != percent {
                    // Materialize the implicit all-fans target so later per-fan
                    // overrides keep track of every fan for resume restore.
                    let mut map = BTreeMap::new();
                    for idx in 0..fan_count.min(usize::from(u8::MAX) + 1) {
                        if let Ok(idx) = u8::try_from(idx) {
                            map.insert(idx, *prev);
                        }
                    }
                    if percent == 0 {
                        map.remove(&fan_index);
                    } else {
                        map.insert(fan_index, percent);
                    }
                    *self = if map.is_empty() {
                        DesiredFanState::Auto
                    } else {
                        DesiredFanState::PerFan(map)
                    };
                }
            }
            DesiredFanState::PerFan(map) => {
                if percent == 0 {
                    map.remove(&fan_index);
                } else {
                    map.insert(fan_index, percent);
                }
                if map.is_empty() {
                    *self = DesiredFanState::Auto;
                }
            }
        }
    }

    fn set_all(&mut self, percent: u8) {
        *self = if percent == 0 {
            DesiredFanState::Auto
        } else {
            DesiredFanState::All(percent)
        };
    }
}

pub struct DriverState {
    driver: Option<Box<dyn FanDriver>>,
    factory: DriverFactory,
    mock_mode: bool,
    reset_on_stop: bool,
    resume_policy: ResumePolicy,
    resume_settle_delay: Duration,
    desired_state: DesiredFanState,
    curve_states: BTreeMap<u8, curve::CurveState>,
    suspended: bool,
    last_resume_at: Option<Instant>,
}

impl DriverState {
    pub fn open(
        factory: DriverFactory,
        reset_on_stop: bool,
        resume_policy: ResumePolicy,
        resume_settle_delay: Duration,
    ) -> Result<Self, DriverError> {
        let driver = (factory)()?;
        let mock_mode = driver.is_mock();
        let mut state = Self {
            driver: Some(driver),
            factory,
            mock_mode,
            reset_on_stop,
            resume_policy,
            resume_settle_delay,
            desired_state: DesiredFanState::Auto,
            curve_states: BTreeMap::new(),
            suspended: false,
            last_resume_at: None,
        };
        state.on_startup();
        if let Ok(fan_count) = state
            .driver_mut()
            .and_then(asus_fan_driver::FanDriver::fan_count)
        {
            curve::ensure_default_curves(fan_count);
        }
        Ok(state)
    }

    fn driver_mut(&mut self) -> Result<&mut dyn FanDriver, DriverError> {
        if self.driver.is_none() {
            let new_driver = (self.factory)()?;
            self.mock_mode = new_driver.is_mock();
            self.driver = Some(new_driver);
        }
        Ok(self.driver.as_mut().expect("driver initialized").as_mut())
    }

    fn reset_hardware_to_auto(&mut self) -> Result<(), DriverError> {
        self.driver_mut()?.set_fan_speeds_percent(0)
    }

    fn reinit_driver(&mut self) -> Result<(), DriverError> {
        // Explicitly drop old driver (`ShutdownWinIo`) before opening a fresh one (`InitializeWinIo`).
        drop(self.driver.take());
        let new_driver = (self.factory)()?;
        self.mock_mode = new_driver.is_mock();
        self.driver = Some(new_driver);
        Ok(())
    }

    /// Ensures the EC begins in a clean auto state even after a crash or Fast Startup.
    pub fn on_startup(&mut self) {
        if let Err(e) = self.reset_hardware_to_auto() {
            eprintln!("warning: failed to reset fans to auto mode on startup: {e}");
        }
        self.desired_state = DesiredFanState::Auto;
        self.curve_states.clear();
    }

    /// Runs before the OS enters sleep/hibernation (`PBT_APMSUSPEND`).
    /// Resets fans to BIOS/EC auto mode while keeping `desired_state` for optional restore.
    pub fn on_suspend(&mut self) {
        self.suspended = true;
        if let Err(e) = self.reset_hardware_to_auto() {
            eprintln!("warning: failed to reset fans to auto mode on suspend: {e}");
        }
    }

    /// Runs after the OS wakes from sleep/hibernation (`PBT_APMRESUME*`).
    /// Always re-initializes the driver and pulses auto mode, then applies `resume_policy`.
    pub fn on_resume(&mut self) {
        if !self.suspended
            && let Some(prev) = self.last_resume_at
            && prev.elapsed() < RESUME_DEDUP_WINDOW
        {
            return;
        }
        self.suspended = false;
        self.last_resume_at = Some(Instant::now());
        self.curve_states.clear();

        if let Err(e) = self.reinit_driver() {
            eprintln!("error: failed to re-initialize driver on resume: {e}");
            self.desired_state = DesiredFanState::Auto;
            return;
        }

        if let Err(e) = self.reset_hardware_to_auto() {
            eprintln!("warning: failed to pulse auto mode on resume: {e}");
        }

        match self.resume_policy {
            ResumePolicy::Auto => {
                self.desired_state = DesiredFanState::Auto;
            }
            ResumePolicy::Restore => {
                let target = self.desired_state.clone();
                if target == DesiredFanState::Auto {
                    return;
                }
                if !self.resume_settle_delay.is_zero() {
                    thread::sleep(self.resume_settle_delay);
                }
                let apply_res = match &target {
                    DesiredFanState::Auto => Ok(()),
                    DesiredFanState::All(pct) => self
                        .driver_mut()
                        .and_then(|d| d.set_fan_speeds_percent(*pct)),
                    DesiredFanState::PerFan(map) => self.driver_mut().and_then(|d| {
                        for (&fan_idx, &pct) in map {
                            d.set_fan_speed_percent(pct, fan_idx)?;
                        }
                        Ok(())
                    }),
                };
                if let Err(e) = apply_res {
                    eprintln!(
                        "warning: failed to restore fan speeds on resume ({e}); falling back to auto mode"
                    );
                    let _ = self.reset_hardware_to_auto();
                    self.desired_state = DesiredFanState::Auto;
                }
            }
        }
    }

    pub fn handle_request(&mut self, req: Request) -> Response {
        if let Err((code, message)) = req.validate() {
            return Response::Error { code, message };
        }

        let mock_mode = self.mock_mode;
        let resume_policy = self.resume_policy;

        match req {
            Request::Ping => match self
                .driver_mut()
                .and_then(asus_fan_driver::FanDriver::fan_count)
            {
                Ok(fan_count) => Response::Pong {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    fan_count,
                    mock_mode,
                    resume_policy,
                },
                Err(e) => driver_err_to_response(e),
            },
            Request::GetFanCount => match self
                .driver_mut()
                .and_then(asus_fan_driver::FanDriver::fan_count)
            {
                Ok(count) => Response::FanCount { count },
                Err(e) => driver_err_to_response(e),
            },
            Request::GetFanSpeed { fan_index } => {
                match self.driver_mut().and_then(|d| d.get_fan_speed(fan_index)) {
                    Ok(rpm) => Response::FanSpeed { fan_index, rpm },
                    Err(e) => driver_err_to_response(e),
                }
            }
            Request::GetFanSpeeds => match self
                .driver_mut()
                .and_then(asus_fan_driver::FanDriver::get_fan_speeds)
            {
                Ok(rpms) => Response::FanSpeeds { rpms },
                Err(e) => driver_err_to_response(e),
            },
            Request::GetFanCurve { fan_index } => {
                match self
                    .driver_mut()
                    .and_then(asus_fan_driver::FanDriver::fan_count)
                {
                    Ok(fan_count) if i32::from(fan_index) >= fan_count => Response::Error {
                        code: ErrorCode::InvalidFanIndex,
                        message: format!(
                            "invalid fan index {fan_index} (fan count is {fan_count})"
                        ),
                    },
                    Ok(_) => {
                        let (temps, percents) =
                            curve::get_curve(fan_index).unwrap_or(([0; 8], [0; 8]));
                        Response::FanCurve {
                            fan_index,
                            temps,
                            percents,
                        }
                    }
                    Err(e) => driver_err_to_response(e),
                }
            }
            Request::SetFanCurve {
                fan_index,
                temps,
                percents,
            } => match self
                .driver_mut()
                .and_then(asus_fan_driver::FanDriver::fan_count)
            {
                Ok(fan_count) if i32::from(fan_index) >= fan_count => Response::Error {
                    code: ErrorCode::InvalidFanIndex,
                    message: format!("invalid fan index {fan_index} (fan count is {fan_count})"),
                },
                Ok(_) => {
                    curve::set_curve(fan_index, temps, percents);
                    self.curve_states.remove(&fan_index);
                    if let Err(err) = create_or_edit_task_scheduler(fan_index, temps, percents) {
                        eprintln!("failed to register startup task: {err}");
                    }
                    Response::Ok
                }
                Err(e) => driver_err_to_response(e),
            },
            Request::SetFanCurveEnabled { fan_index, enabled } => {
                match self
                    .driver_mut()
                    .and_then(asus_fan_driver::FanDriver::fan_count)
                {
                    Ok(fan_count) if i32::from(fan_index) >= fan_count => Response::Error {
                        code: ErrorCode::InvalidFanIndex,
                        message: format!(
                            "invalid fan index {fan_index} (fan count is {fan_count})"
                        ),
                    },
                    Ok(fan_count) => {
                        if let Err(message) = curve::set_curve_enabled(fan_index, enabled) {
                            return Response::Error {
                                code: ErrorCode::InvalidArgument,
                                message,
                            };
                        }
                        self.curve_states.remove(&fan_index);
                        if enabled {
                            self.apply_curves_tick();
                            Response::Ok
                        } else {
                            match self
                                .driver_mut()
                                .and_then(|d| d.set_fan_speed_percent(0, fan_index))
                            {
                                Ok(()) => {
                                    self.desired_state.set_one(
                                        fan_index,
                                        0,
                                        usize::try_from(fan_count).unwrap_or(0),
                                    );
                                    if let Err(err) = delete_task_scheduler(fan_index) {
                                        eprintln!("failed to delete startup task: {err}");
                                    }
                                    Response::Ok
                                }
                                Err(e) => driver_err_to_response(e),
                            }
                        }
                    }
                    Err(e) => driver_err_to_response(e),
                }
            }
            Request::SetFanSpeed { fan_index, percent } => {
                let result = match self
                    .driver_mut()
                    .and_then(asus_fan_driver::FanDriver::fan_count)
                {
                    Ok(fan_count) => self
                        .driver_mut()
                        .and_then(|d| d.set_fan_speed_percent(percent, fan_index))
                        .map(|()| fan_count),
                    Err(e) => Err(e),
                };
                match result {
                    Ok(fan_count) => {
                        if curve::disable_curve(fan_index) {
                            eprintln!(
                                "notice: disabled fan curve for fan {fan_index} due to manual SetFanSpeed"
                            );
                        }
                        self.curve_states.remove(&fan_index);
                        self.desired_state.set_one(
                            fan_index,
                            percent,
                            usize::try_from(fan_count).unwrap_or(0),
                        );
                        Response::Ok
                    }
                    Err(e) => driver_err_to_response(e),
                }
            }
            Request::SetFanSpeeds { percent } => {
                match self
                    .driver_mut()
                    .and_then(|d| d.set_fan_speeds_percent(percent))
                {
                    Ok(()) => {
                        if curve::disable_all_curves() {
                            eprintln!("notice: disabled all fan curves due to manual SetFanSpeeds");
                        }
                        self.curve_states.clear();
                        self.desired_state.set_all(percent);
                        Response::Ok
                    }
                    Err(e) => driver_err_to_response(e),
                }
            }
            Request::GetCpuTemp => match self
                .driver_mut()
                .and_then(asus_fan_driver::FanDriver::cpu_temp)
            {
                Ok(temp) => Response::CpuTemp { temp },
                Err(e) => driver_err_to_response(e),
            },
        }
    }

    pub fn apply_curves_tick(&mut self) {
        if self.suspended {
            return;
        }
        let curves = curve::snapshot_curves();
        if curves.is_empty() {
            self.curve_states.clear();
            return;
        }
        let Ok(fan_count) = self
            .driver_mut()
            .and_then(asus_fan_driver::FanDriver::fan_count)
        else {
            return;
        };
        let Ok(temp) = self
            .driver_mut()
            .and_then(asus_fan_driver::FanDriver::cpu_temp)
        else {
            return;
        };
        for curve::FanCurveSnapshot {
            fan_index,
            temps,
            percents,
        } in curves
        {
            if i32::from(fan_index) >= fan_count {
                continue;
            }
            let target = self
                .curve_states
                .entry(fan_index)
                .or_default()
                .evaluate(temp, &temps, &percents);
            if matches!(&self.desired_state, DesiredFanState::PerFan(map) if map.get(&fan_index) == Some(&target))
                || (target == 0 && self.desired_state == DesiredFanState::Auto)
            {
                continue;
            }
            if let Ok(()) = self
                .driver_mut()
                .and_then(|d| d.set_fan_speed_percent(target, fan_index))
            {
                self.desired_state.set_one(
                    fan_index,
                    target,
                    usize::try_from(fan_count).unwrap_or(0),
                );
            }
        }
    }

    pub fn shutdown_failsafe(&mut self) {
        if self.reset_on_stop {
            if let Err(e) = self.reset_hardware_to_auto() {
                eprintln!("warning: failed to reset fans to auto mode on shutdown: {e}");
            }
            self.desired_state = DesiredFanState::Auto;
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
                    let mut guard = state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.handle_request(req)
                };
                if let Err(e) = write_message(reader.get_mut(), &resp) {
                    eprintln!("pipe write error: {e}");
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                eprintln!("client read error, closing connection: {e:?}");
                // After an idle or frame timeout the pipe is closed without a reply frame.
                if !reader.get_ref().timed_out() {
                    let err_resp = Response::Error {
                        code: ErrorCode::InvalidArgument,
                        message: format!("invalid request: {e}"),
                    };
                    let _ = write_message(reader.get_mut(), &err_resp);
                }
                break;
            }
        }
    }
}

pub fn run_server_with_state(
    pipe_name: &str,
    state: Arc<Mutex<DriverState>>,
    shutdown: ShutdownSignal,
) -> std::io::Result<()> {
    let mut workers = Vec::new();
    // Keeps a replacement pipe instance listening while clients are connected, up to `DEFAULT_MAX_CLIENTS`
    let mut listener = PipeListener::new(pipe_name, shutdown.clone());
    let curve_stop = Arc::new(AtomicBool::new(false));
    let curve_worker = curve::spawn_curve_loop(Arc::clone(&state), Arc::clone(&curve_stop));

    loop {
        match listener.accept() {
            Ok(Some((stream, permit))) => {
                // Reap finished worker handles so long-running daemon stays bounded.
                workers.retain(|h: &thread::JoinHandle<()>| !h.is_finished());
                let state_cloned = Arc::clone(&state);
                workers.push(thread::spawn(move || {
                    // The permit frees this client's capacity slot when the thread ends.
                    let _permit = permit;
                    serve_client(stream, state_cloned);
                }));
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

    curve_stop.store(true, Ordering::Release);
    let _ = curve_worker.join();

    {
        let mut guard = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.shutdown_failsafe();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use asus_fan_driver::MockDriver;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingMock {
        state: Arc<Mutex<MockDriver>>,
    }

    impl FanDriver for CountingMock {
        fn fan_count(&mut self) -> Result<i32, DriverError> {
            self.state.lock().unwrap().fan_count()
        }
        fn get_fan_speed(&mut self, fan_index: u8) -> Result<i32, DriverError> {
            self.state.lock().unwrap().get_fan_speed(fan_index)
        }
        fn get_fan_speeds(&mut self) -> Result<Vec<i32>, DriverError> {
            self.state.lock().unwrap().get_fan_speeds()
        }
        fn set_fan_speed_raw(&mut self, value: u8, fan_index: u8) -> Result<(), DriverError> {
            self.state
                .lock()
                .unwrap()
                .set_fan_speed_raw(value, fan_index)
        }
        fn set_fan_speed_percent(&mut self, percent: u8, fan_index: u8) -> Result<(), DriverError> {
            self.state
                .lock()
                .unwrap()
                .set_fan_speed_percent(percent, fan_index)
        }
        fn set_fan_speeds_percent(&mut self, percent: u8) -> Result<(), DriverError> {
            self.state.lock().unwrap().set_fan_speeds_percent(percent)
        }
        fn cpu_temp(&mut self) -> Result<u64, DriverError> {
            self.state.lock().unwrap().cpu_temp()
        }
        fn is_mock(&self) -> bool {
            true
        }
    }

    fn make_counting_factory(
        mock: Arc<Mutex<MockDriver>>,
        init_count: Arc<AtomicUsize>,
    ) -> DriverFactory {
        Arc::new(move || {
            init_count.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(CountingMock {
                state: Arc::clone(&mock),
            }))
        })
    }

    #[test]
    fn startup_resets_wedged_ec_to_auto() {
        let mut initial = MockDriver::with_fans(2, 50);
        initial.set_fan_speed_percent(80, 0).unwrap();
        assert!(initial.fans[0].test_mode);

        let mock = Arc::new(Mutex::new(initial));
        let inits = Arc::new(AtomicUsize::new(0));
        let _state = DriverState::open(
            make_counting_factory(Arc::clone(&mock), Arc::clone(&inits)),
            true,
            ResumePolicy::Auto,
            Duration::ZERO,
        )
        .unwrap();

        assert_eq!(inits.load(Ordering::SeqCst), 1);
        assert!(!mock.lock().unwrap().fans[0].test_mode);
        assert_eq!(mock.lock().unwrap().fans[0].pwm_duty, 0);
    }

    #[test]
    fn suspend_and_resume_auto_always_reinits_and_stays_auto() {
        let mock = Arc::new(Mutex::new(MockDriver::with_fans(2, 50)));
        let inits = Arc::new(AtomicUsize::new(0));
        let mut state = DriverState::open(
            make_counting_factory(Arc::clone(&mock), Arc::clone(&inits)),
            true,
            ResumePolicy::Auto,
            Duration::ZERO,
        )
        .unwrap();

        assert_eq!(
            state.handle_request(Request::SetFanSpeed {
                fan_index: 0,
                percent: 75
            }),
            Response::Ok
        );
        assert!(mock.lock().unwrap().fans[0].test_mode);

        state.on_suspend();
        assert!(!mock.lock().unwrap().fans[0].test_mode);
        assert_eq!(mock.lock().unwrap().fans[0].pwm_duty, 0);

        // Paired ResumeAutomatic + ResumeSuspend should only re-init once.
        state.on_resume();
        state.on_resume();
        assert_eq!(inits.load(Ordering::SeqCst), 2);
        assert!(!mock.lock().unwrap().fans[0].test_mode);
        assert_eq!(state.desired_state, DesiredFanState::Auto);
    }

    #[test]
    fn suspend_and_resume_restore_reinits_and_reapplies_saved_speeds() {
        let mock = Arc::new(Mutex::new(MockDriver::with_fans(2, 50)));
        let inits = Arc::new(AtomicUsize::new(0));
        let mut state = DriverState::open(
            make_counting_factory(Arc::clone(&mock), Arc::clone(&inits)),
            true,
            ResumePolicy::Restore,
            Duration::ZERO,
        )
        .unwrap();

        assert_eq!(
            state.handle_request(Request::SetFanSpeed {
                fan_index: 1,
                percent: 100
            }),
            Response::Ok
        );
        assert!(mock.lock().unwrap().fans[1].test_mode);

        state.on_suspend();
        assert!(!mock.lock().unwrap().fans[1].test_mode);

        state.on_resume();
        assert_eq!(inits.load(Ordering::SeqCst), 2);
        assert!(!mock.lock().unwrap().fans[0].test_mode);
        assert!(mock.lock().unwrap().fans[1].test_mode);
        assert_eq!(mock.lock().unwrap().fans[1].pwm_duty, 255);
    }

    #[test]
    fn desired_state_preserves_unmodified_fans_after_all_to_single_override() {
        let mock = Arc::new(Mutex::new(MockDriver::with_fans(3, 50)));
        let inits = Arc::new(AtomicUsize::new(0));
        let mut state = DriverState::open(
            make_counting_factory(Arc::clone(&mock), Arc::clone(&inits)),
            true,
            ResumePolicy::Auto,
            Duration::ZERO,
        )
        .unwrap();

        assert_eq!(
            state.handle_request(Request::SetFanSpeeds { percent: 50 }),
            Response::Ok
        );
        assert_eq!(state.desired_state, DesiredFanState::All(50));

        assert_eq!(
            state.handle_request(Request::SetFanSpeed {
                fan_index: 0,
                percent: 75
            }),
            Response::Ok
        );
        assert_eq!(
            state.desired_state,
            DesiredFanState::PerFan(BTreeMap::from([(0, 75), (1, 50), (2, 50)]))
        );

        assert_eq!(
            state.handle_request(Request::SetFanSpeed {
                fan_index: 0,
                percent: 0
            }),
            Response::Ok
        );
        assert_eq!(
            state.desired_state,
            DesiredFanState::PerFan(BTreeMap::from([(1, 50), (2, 50)]))
        );

        assert_eq!(
            state.handle_request(Request::SetFanSpeed {
                fan_index: 1,
                percent: 0
            }),
            Response::Ok
        );
        assert_eq!(
            state.handle_request(Request::SetFanSpeed {
                fan_index: 2,
                percent: 0
            }),
            Response::Ok
        );
        assert_eq!(state.desired_state, DesiredFanState::Auto);
    }

    #[test]
    fn restore_after_all_to_single_override_reapplies_every_fan() {
        let mock = Arc::new(Mutex::new(MockDriver::with_fans(3, 50)));
        let inits = Arc::new(AtomicUsize::new(0));
        let mut state = DriverState::open(
            make_counting_factory(Arc::clone(&mock), Arc::clone(&inits)),
            true,
            ResumePolicy::Restore,
            Duration::ZERO,
        )
        .unwrap();

        assert_eq!(
            state.handle_request(Request::SetFanSpeeds { percent: 50 }),
            Response::Ok
        );
        assert_eq!(
            state.handle_request(Request::SetFanSpeed {
                fan_index: 0,
                percent: 75
            }),
            Response::Ok
        );

        state.on_suspend();
        assert!(mock.lock().unwrap().fans.iter().all(|fan| !fan.test_mode));

        state.on_resume();
        let guard = mock.lock().unwrap();
        assert!(guard.fans[0].test_mode);
        assert_eq!(guard.fans[0].pwm_duty, 191);
        assert!(guard.fans[1].test_mode);
        assert_eq!(guard.fans[1].pwm_duty, 127);
        assert!(guard.fans[2].test_mode);
        assert_eq!(guard.fans[2].pwm_duty, 127);
    }
}
