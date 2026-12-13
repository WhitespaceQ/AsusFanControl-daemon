use std::sync::atomic::{AtomicBool, Ordering};
use crate::server::DriverState;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CURVE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const SHUTDOWN_CHECK_STEP: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CurveEntry {
    temps: [u8; 8],
    percents: [u8; 8],
    enabled: bool,
}

static FAN_CURVES: Mutex<Option<BTreeMap<u8, CurveEntry>>> = Mutex::new(None);
const DEFAULT_CURVE: ([u8; 8], [u8; 8]) = (
    [30, 45, 55, 65, 75, 82, 90, 95],
    [0, 30, 40, 55, 70, 85, 95, 100],
);

pub fn ensure_default_curves(fan_count: i32) {
    let mut guard = FAN_CURVES.lock().unwrap_or_else(|e| e.into_inner());
    let curves = guard.get_or_insert_with(BTreeMap::new);
    let (temps, percents) = DEFAULT_CURVE;
    for fan_index in 0..fan_count.clamp(0, i32::from(u8::MAX)) as u8 {
        curves.entry(fan_index).or_insert(CurveEntry {
            temps,
            percents,
            enabled: false,
        });
    }
}

pub fn is_curve_zeroed(temps: &[u8; 8], percents: &[u8; 8]) -> bool {
    temps.iter().all(|&t| t == 0) || percents.iter().all(|&p| p == 0)
}

pub fn get_curve(fan_index: u8) -> Option<([u8; 8], [u8; 8])> {
    FAN_CURVES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|curves| curves.get(&fan_index).map(|c| (c.temps, c.percents)))
}

pub fn set_curve(fan_index: u8, temps: [u8; 8], percents: [u8; 8]) {
    let enabled = !is_curve_zeroed(&temps, &percents);
    FAN_CURVES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(BTreeMap::new)
        .insert(
            fan_index,
            CurveEntry {
                temps,
                percents,
                enabled,
            },
        );
}

pub fn set_curve_enabled(fan_index: u8, enabled: bool) -> Result<(), String> {
    let mut guard = FAN_CURVES.lock().unwrap_or_else(|e| e.into_inner());
    if !enabled {
        if let Some(curves) = guard.as_mut() {
            if let Some(entry) = curves.get_mut(&fan_index) {
                entry.enabled = false;
            }
        }
        return Ok(());
    }

    let entry = guard
        .as_mut()
        .and_then(|curves| curves.get_mut(&fan_index))
        .ok_or_else(|| format!("no non-zero fan curve stored for fan {fan_index}"))?;

    if is_curve_zeroed(&entry.temps, &entry.percents) {
        return Err(format!("no non-zero fan curve stored for fan {fan_index}"));
    }

    entry.enabled = true;
    Ok(())
}

pub fn disable_curve(fan_index: u8) -> bool {
    let mut guard = FAN_CURVES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.as_mut().and_then(|curves| curves.get_mut(&fan_index)) {
        if entry.enabled {
            entry.enabled = false;
            return true;
        }
    }
    false
}

pub fn disable_all_curves() -> bool {
    let mut guard = FAN_CURVES.lock().unwrap_or_else(|e| e.into_inner());
    let mut any_disabled = false;
    if let Some(curves) = guard.as_mut() {
        for entry in curves.values_mut() {
            if entry.enabled {
                entry.enabled = false;
                any_disabled = true;
            }
        }
    }
    any_disabled
}

pub fn snapshot_curves() -> Vec<(u8, ([u8; 8], [u8; 8]))> {
    FAN_CURVES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|curves| {
            curves
                .iter()
                .filter(|(_, c)| c.enabled)
                .map(|(&k, c)| (k, (c.temps, c.percents)))
                .collect()
        })
        .unwrap_or_default()
}

/// Piecewise-linear interpolation across an 8-point temperature-to-duty curve.
/// Replace or extend this function (for example with hysteresis) without touching `server.rs`.
pub fn evaluate_curve(temp_c: u64, temps: &[u8; 8], percents: &[u8; 8]) -> u8 {
    let t = temp_c.min(u8::MAX as u64) as u8;
    if t <= temps[0] {
        return percents[0];
    }
    if t >= temps[7] {
        return percents[7];
    }

    for i in 1..8 {
        if t <= temps[i] {
            let span = i32::from(temps[i] - temps[i - 1]);
            if span <= 0 {
                return percents[i];
            }
            let offset = i32::from(t - temps[i - 1]);
            let p0 = i32::from(percents[i - 1]);
            let p1 = i32::from(percents[i]);
            return (p0 + ((p1 - p0) * offset) / span).clamp(0, 100) as u8;
        }
    }

    percents[7]
}

pub fn spawn_curve_loop(
    state: Arc<Mutex<DriverState>>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            {
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                guard.apply_curves_tick();
            }

            let deadline = Instant::now() + CURVE_POLL_INTERVAL;
            while !stop.load(Ordering::Acquire) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                thread::sleep(remaining.min(SHUTDOWN_CHECK_STEP));
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_clamped_and_interpolated_points() {
        let temps = [30, 40, 50, 60, 70, 80, 90, 100];
        let percents = [0, 10, 25, 40, 55, 70, 85, 100];

        assert_eq!(evaluate_curve(20, &temps, &percents), 0);
        assert_eq!(evaluate_curve(30, &temps, &percents), 0);
        assert_eq!(evaluate_curve(35, &temps, &percents), 5);
        assert_eq!(evaluate_curve(45, &temps, &percents), 17);
        assert_eq!(evaluate_curve(100, &temps, &percents), 100);
        assert_eq!(evaluate_curve(115, &temps, &percents), 100);
    }
}
