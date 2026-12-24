use libloading::{Library, Symbol};
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;

pub const DLL_FILE_NAME: &str = "AsusWinIO64.dll";
const MULTI_FAN_DELAY: Duration = Duration::from_millis(20);

const MAX_FAN_PERCENT: u8 = 99;
const MIN_FAN_PERCENT: u8 = 20;

#[derive(Debug, Error)]
pub enum DriverError {
    #[error("failed to load {path}: {source}")]
    DllLoad {
        path: PathBuf,
        #[source]
        source: libloading::Error,
    },
    #[error("failed to resolve symbol `{symbol}` in {DLL_FILE_NAME}: {source}")]
    SymbolLoad {
        symbol: &'static str,
        #[source]
        source: libloading::Error,
    },
    #[error("invalid fan speed percent {0} (must be 0..=100)")]
    InvalidPercent(u8),
    #[error("fan index {fan_index} out of range (fan count: {fan_count})")]
    InvalidFanIndex { fan_index: u8, fan_count: i32 },
    #[error("driver returned invalid fan count: {0}")]
    InvalidFanCount(i32),
    #[error("unable to determine executable directory: {0}")]
    ExePath(#[from] std::io::Error),
}

pub trait FanDriver: Send {
    fn fan_count(&mut self) -> Result<i32, DriverError>;
    fn get_fan_speed(&mut self, fan_index: u8) -> Result<i32, DriverError>;
    fn get_fan_speeds(&mut self) -> Result<Vec<i32>, DriverError>;
    fn set_fan_speed_raw(&mut self, value: u8, fan_index: u8) -> Result<(), DriverError>;
    fn set_fan_speed_percent(&mut self, percent: u8, fan_index: u8) -> Result<(), DriverError>;
    fn set_fan_speeds_percent(&mut self, percent: u8) -> Result<(), DriverError>;
    fn cpu_temp(&mut self) -> Result<u64, DriverError>;
    fn is_mock(&self) -> bool {
        false
    }
}

pub fn percent_to_pwm(percent: u8) -> Result<u8, DriverError> {
    if percent > 100 {
        return Err(DriverError::InvalidPercent(percent));
    }
    Ok((f32::from(percent) / 100.0 * 255.0) as u8)
}

pub fn default_dll_path() -> Result<PathBuf, DriverError> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "missing parent dir"))?;
    Ok(dir.join(DLL_FILE_NAME))
}

#[derive(Copy, Clone)]
struct WinIoFns {
    initialize_win_io: unsafe extern "system" fn(),
    shutdown_win_io: unsafe extern "system" fn(),
    fan_counts: unsafe extern "system" fn() -> i32,
    set_fan_index: unsafe extern "system" fn(u8),
    fan_rpm: unsafe extern "system" fn() -> i32,
    set_fan_test_mode: unsafe extern "system" fn(u8),
    set_fan_pwm_duty: unsafe extern "system" fn(i16),
    read_cpu_temp: unsafe extern "system" fn() -> u64,
}

unsafe fn load_symbol<T: Copy>(lib: &Library, name: &'static [u8]) -> Result<T, DriverError> {
    unsafe {
        let name_str = std::str::from_utf8(&name[..name.len() - 1]).unwrap_or("<invalid>");
        let sym: Symbol<'_, T> = lib.get(name).map_err(|source| DriverError::SymbolLoad {
            symbol: name_str,
            source,
        })?;
        Ok(*sym)
    }
}

/// Safe wrapper over `AsusWinIO64.dll`.
///
/// Note: The underlying `WinIO` calls share mutable driver state (such as the selected fan index),
/// so callers must serialize all operations (enforced via `&mut self`).
pub struct WinIoDriver {
    fns: WinIoFns,
    _lib: Library,
}

// Safety: `WinIoDriver` only exposes `&mut self` methods and owns the loaded `Library` handle,
// ensuring serialized access across threads when wrapped in a Mutex or single-owner worker.
unsafe impl Send for WinIoDriver {}

impl WinIoDriver {
    pub fn open_default() -> Result<Self, DriverError> {
        let path = default_dll_path()?;
        Self::open(&path)
    }

    pub fn open(dll_path: impl AsRef<Path>) -> Result<Self, DriverError> {
        let path = dll_path.as_ref();
        let lib = unsafe { Library::new(path) }.map_err(|source| DriverError::DllLoad {
            path: path.to_path_buf(),
            source,
        })?;

        let fns = unsafe {
            WinIoFns {
                initialize_win_io: load_symbol(&lib, b"InitializeWinIo\0")?,
                shutdown_win_io: load_symbol(&lib, b"ShutdownWinIo\0")?,
                fan_counts: load_symbol(&lib, b"HealthyTable_FanCounts\0")?,
                set_fan_index: load_symbol(&lib, b"HealthyTable_SetFanIndex\0")?,
                fan_rpm: load_symbol(&lib, b"HealthyTable_FanRPM\0")?,
                set_fan_test_mode: load_symbol(&lib, b"HealthyTable_SetFanTestMode\0")?,
                set_fan_pwm_duty: load_symbol(&lib, b"HealthyTable_SetFanPwmDuty\0")?,
                read_cpu_temp: load_symbol(&lib, b"Thermal_Read_Cpu_Temperature\0")?,
            }
        };

        unsafe {
            (fns.initialize_win_io)();
        }

        Ok(Self { fns, _lib: lib })
    }

    fn validate_fan_index(&mut self, fan_index: u8) -> Result<i32, DriverError> {
        let count = self.fan_count()?;
        if count <= 0 {
            return Err(DriverError::InvalidFanCount(count));
        }
        if i32::from(fan_index) >= count {
            return Err(DriverError::InvalidFanIndex {
                fan_index,
                fan_count: count,
            });
        }
        Ok(count)
    }
}

impl Drop for WinIoDriver {
    fn drop(&mut self) {
        unsafe {
            (self.fns.shutdown_win_io)();
        }
    }
}

impl FanDriver for WinIoDriver {
    fn fan_count(&mut self) -> Result<i32, DriverError> {
        let count = unsafe { (self.fns.fan_counts)() };
        if count < 0 {
            return Err(DriverError::InvalidFanCount(count));
        }
        Ok(count)
    }

    fn get_fan_speed(&mut self, fan_index: u8) -> Result<i32, DriverError> {
        self.validate_fan_index(fan_index)?;
        unsafe {
            (self.fns.set_fan_index)(fan_index);
            Ok((self.fns.fan_rpm)())
        }
    }

    fn get_fan_speeds(&mut self) -> Result<Vec<i32>, DriverError> {
        let count = self.fan_count()?;
        let mut speeds = Vec::with_capacity(count.max(0) as usize);
        for idx in 0..count {
            let fan_index = u8::try_from(idx).map_err(|_| DriverError::InvalidFanCount(count))?;
            unsafe {
                (self.fns.set_fan_index)(fan_index);
                speeds.push((self.fns.fan_rpm)());
            }
        }
        Ok(speeds)
    }

    fn set_fan_speed_raw(&mut self, value: u8, fan_index: u8) -> Result<(), DriverError> {
        self.validate_fan_index(fan_index)?;
        let mode: u8 = u8::from(value > 0);
        unsafe {
            (self.fns.set_fan_index)(fan_index);
            (self.fns.set_fan_test_mode)(mode);
            (self.fns.set_fan_pwm_duty)(i16::from(value));
        }
        Ok(())
    }

    fn set_fan_speed_percent(&mut self, percent: u8, fan_index: u8) -> Result<(), DriverError> {
        let percent = if percent == 0 {
            0
        } else {
            percent.clamp(MIN_FAN_PERCENT, MAX_FAN_PERCENT)
        };
        let value = percent_to_pwm(percent)?;
        self.set_fan_speed_raw(value, fan_index)
    }

    fn set_fan_speeds_percent(&mut self, percent: u8) -> Result<(), DriverError> {
        let percent = if percent == 0 {
            0
        } else {
            percent.clamp(MIN_FAN_PERCENT, MAX_FAN_PERCENT)
        };
        let value = percent_to_pwm(percent)?;
        let count = self.fan_count()?;
        for idx in 0..count {
            let fan_index = u8::try_from(idx).map_err(|_| DriverError::InvalidFanCount(count))?;
            self.set_fan_speed_raw(value, fan_index)?;
            if idx + 1 < count {
                std::thread::sleep(MULTI_FAN_DELAY);
            }
        }
        Ok(())
    }

    fn cpu_temp(&mut self) -> Result<u64, DriverError> {
        Ok(unsafe { (self.fns.read_cpu_temp)() })
    }
}

/// Deterministic in-memory driver for unit tests, IPC tests, and `--mock` daemon mode.
#[derive(Debug, Clone)]
pub struct MockDriver {
    pub fans: Vec<MockFanState>,
    pub cpu_temp: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MockFanState {
    pub test_mode: bool,
    pub pwm_duty: u8,
    pub auto_rpm: i32,
}

impl Default for MockDriver {
    fn default() -> Self {
        Self::with_fans(2, 52)
    }
}

impl MockDriver {
    #[must_use]
    pub fn with_fans(count: usize, cpu_temp: u64) -> Self {
        let fans = (0..count)
            .map(|i| MockFanState {
                test_mode: false,
                pwm_duty: 0,
                auto_rpm: 2100 + (i as i32 * 150),
            })
            .collect();
        Self { fans, cpu_temp }
    }

    fn validate_index(&self, fan_index: u8) -> Result<(), DriverError> {
        let count = self.fans.len() as i32;
        if (fan_index as usize) >= self.fans.len() {
            return Err(DriverError::InvalidFanIndex {
                fan_index,
                fan_count: count,
            });
        }
        Ok(())
    }
}

impl FanDriver for MockDriver {
    fn fan_count(&mut self) -> Result<i32, DriverError> {
        Ok(self.fans.len() as i32)
    }

    fn get_fan_speed(&mut self, fan_index: u8) -> Result<i32, DriverError> {
        self.validate_index(fan_index)?;
        let fan = self.fans[fan_index as usize];
        if fan.test_mode {
            Ok(i32::from(fan.pwm_duty) * 20)
        } else {
            Ok(fan.auto_rpm)
        }
    }

    fn get_fan_speeds(&mut self) -> Result<Vec<i32>, DriverError> {
        let count = self.fans.len();
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            out.push(self.get_fan_speed(i as u8)?);
        }
        Ok(out)
    }

    fn set_fan_speed_raw(&mut self, value: u8, fan_index: u8) -> Result<(), DriverError> {
        self.validate_index(fan_index)?;
        let fan = &mut self.fans[fan_index as usize];
        fan.test_mode = value > 0;
        fan.pwm_duty = value;
        Ok(())
    }

    fn set_fan_speed_percent(&mut self, percent: u8, fan_index: u8) -> Result<(), DriverError> {
        let value = percent_to_pwm(percent)?;
        self.set_fan_speed_raw(value, fan_index)
    }

    fn set_fan_speeds_percent(&mut self, percent: u8) -> Result<(), DriverError> {
        let value = percent_to_pwm(percent)?;
        for idx in 0..self.fans.len() {
            self.set_fan_speed_raw(value, idx as u8)?;
        }
        Ok(())
    }

    fn cpu_temp(&mut self) -> Result<u64, DriverError> {
        Ok(self.cpu_temp)
    }

    fn is_mock(&self) -> bool {
        true
    }
}

/// Interior-mutable `FanDriver` wrapper over a shared driver instance.
///
/// Lets tests inspect and drive the same mock/state through an `Arc<Mutex<D>>`
/// both inside and outside a boxed `dyn FanDriver`.
pub struct SharedDriver<D> {
    inner: std::sync::Arc<std::sync::Mutex<D>>,
}

impl<D> SharedDriver<D> {
    pub fn new(inner: std::sync::Arc<std::sync::Mutex<D>>) -> Self {
        Self { inner }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, D> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl<D: FanDriver> FanDriver for SharedDriver<D> {
    fn fan_count(&mut self) -> Result<i32, DriverError> {
        self.lock().fan_count()
    }

    fn get_fan_speed(&mut self, fan_index: u8) -> Result<i32, DriverError> {
        self.lock().get_fan_speed(fan_index)
    }

    fn get_fan_speeds(&mut self) -> Result<Vec<i32>, DriverError> {
        self.lock().get_fan_speeds()
    }

    fn set_fan_speed_raw(&mut self, value: u8, fan_index: u8) -> Result<(), DriverError> {
        self.lock().set_fan_speed_raw(value, fan_index)
    }

    fn set_fan_speed_percent(&mut self, percent: u8, fan_index: u8) -> Result<(), DriverError> {
        self.lock().set_fan_speed_percent(percent, fan_index)
    }

    fn set_fan_speeds_percent(&mut self, percent: u8) -> Result<(), DriverError> {
        self.lock().set_fan_speeds_percent(percent)
    }

    fn cpu_temp(&mut self) -> Result<u64, DriverError> {
        self.lock().cpu_temp()
    }

    fn is_mock(&self) -> bool {
        self.lock().is_mock()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_to_pwm_matches_csharp_and_validates() {
        assert_eq!(percent_to_pwm(0).unwrap(), 0);
        assert_eq!(percent_to_pwm(50).unwrap(), 127);
        assert_eq!(percent_to_pwm(100).unwrap(), 255);
        assert!(matches!(
            percent_to_pwm(101),
            Err(DriverError::InvalidPercent(101))
        ));
    }

    #[test]
    fn mock_driver_controls_fans_and_validates_indices() {
        let mut drv = MockDriver::with_fans(2, 60);
        assert_eq!(drv.fan_count().unwrap(), 2);
        assert_eq!(drv.cpu_temp().unwrap(), 60);
        assert_eq!(drv.get_fan_speeds().unwrap(), vec![2100, 2250]);

        drv.set_fan_speed_percent(100, 0).unwrap();
        assert!(drv.fans[0].test_mode);
        assert_eq!(drv.fans[0].pwm_duty, 255);
        assert_eq!(drv.get_fan_speed(0).unwrap(), 5100);
        assert!(!drv.fans[1].test_mode);

        drv.set_fan_speeds_percent(0).unwrap();
        assert!(!drv.fans[0].test_mode);
        assert!(!drv.fans[1].test_mode);
        assert_eq!(drv.get_fan_speeds().unwrap(), vec![2100, 2250]);

        let err = drv.get_fan_speed(2).unwrap_err();
        assert!(matches!(
            err,
            DriverError::InvalidFanIndex {
                fan_index: 2,
                fan_count: 2
            }
        ));
    }

    #[test]
    fn missing_dll_returns_clean_error() {
        let err = WinIoDriver::open("non_existent_asus_winio.dll")
            .err()
            .unwrap();
        assert!(matches!(err, DriverError::DllLoad { .. }));
    }
}
