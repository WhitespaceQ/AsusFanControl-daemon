use crate::server::DriverState;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CURVE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const SHUTDOWN_CHECK_STEP: Duration = Duration::from_millis(100);

const DEFAULT_HYSTERESIS_C: u8 = 3;
const MINIMUM_FAN_SPEED: u8 = 0;
const MAX_DUTY_STEP_UP: u8 = 5;
const MAX_DUTY_STEP_DOWN: u8 = 2;

static FAN_CURVES: Mutex<Option<BTreeMap<u8, CurveEntry>>> = Mutex::new(None);
const DEFAULT_CURVE: ([u8; 8], [u8; 8]) = (
    [40, 50, 55, 60, 65, 70, 75, 85],
    [1, 25, 35, 50, 60, 70, 85, 99],
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CurveEntry {
    temps: [u8; 8],
    percents: [u8; 8],
    enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CurveCache {
    temps: [u8; 8],
    percents: [u8; 8],
    lut: [u8; 256],
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CurveState {
    held_temp: Option<u8>,
    last_duty: Option<u8>,
    cache: Option<CurveCache>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FanCurveSnapshot {
    pub fan_index: u8,
    pub temps: [u8; 8],
    pub percents: [u8; 8],
}

pub fn ensure_default_curves(fan_count: i32) {
    let mut guard = FAN_CURVES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|curves| curves.get(&fan_index).map(|c| (c.temps, c.percents)))
}

pub fn set_curve(fan_index: u8, temps: [u8; 8], percents: [u8; 8]) {
    let enabled = !is_curve_zeroed(&temps, &percents);
    FAN_CURVES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    let mut guard = FAN_CURVES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    let mut guard = FAN_CURVES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = guard.as_mut().and_then(|curves| curves.get_mut(&fan_index)) {
        if entry.enabled {
            entry.enabled = false;
            return true;
        }
    }
    false
}

pub fn disable_all_curves() -> bool {
    let mut guard = FAN_CURVES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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

pub fn snapshot_curves() -> Vec<FanCurveSnapshot> {
    FAN_CURVES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map_or_default(|curves| {
            curves
                .iter()
                .filter(|(_, c)| c.enabled)
                .map(|(&k, c)| FanCurveSnapshot {
                    fan_index: k,
                    temps: c.temps,
                    percents: c.percents,
                })
                .collect()
        })
}

impl CurveState {
    pub fn evaluate(&mut self, temp_c: u64, temps: &[u8; 8], percents: &[u8; 8]) -> u8 {
        self.evaluate_with_limits(
            temp_c,
            temps,
            percents,
            MAX_DUTY_STEP_UP,
            MAX_DUTY_STEP_DOWN,
        )
    }
    fn evaluate_with_limits(
        &mut self,
        temp_c: u64,
        temps: &[u8; 8],
        percents: &[u8; 8],
        max_step_up: u8,
        max_step_down: u8,
    ) -> u8 {
        let lut = match &mut self.cache {
            Some(c) if c.temps == *temps && c.percents == *percents => &c.lut,
            slot => {
                let inserted = slot.insert(CurveCache {
                    temps: *temps,
                    percents: *percents,
                    lut: build_smooth_lut(temps, percents),
                });
                &inserted.lut
            }
        };

        let t = temp_c.min(u64::from(u8::MAX)) as u8;
        let deadband = DEFAULT_HYSTERESIS_C.saturating_sub(1);

        let effective_temp = match self.held_temp {
            None => t,
            Some(prev) if t > prev => t,
            Some(prev) if prev > t => {
                if prev - t > deadband {
                    t + deadband
                } else {
                    prev
                }
            }
            Some(prev) => prev,
        };

        let target_duty = lut[effective_temp as usize];
        let duty = match self.last_duty {
            None => target_duty,
            Some(prev) if target_duty > prev => {
                let stepped = prev.saturating_add(max_step_up).min(target_duty);
                apply_min_speed(stepped)
            }
            Some(prev) if target_duty < prev => {
                let stepped = prev.saturating_sub(max_step_down).max(target_duty);
                let floored = apply_min_speed(stepped);
                if target_duty == 0 && floored > stepped {
                    0
                } else {
                    floored
                }
            }
            Some(prev) => prev,
        };
        self.held_temp = Some(effective_temp);
        self.last_duty = Some(duty);
        duty
    }
}

fn apply_min_speed(duty: u8) -> u8 {
    if duty == 0 {
        0
    } else {
        duty.clamp(MINIMUM_FAN_SPEED, 100)
    }
}

/// Precomputes a 256-entry lookup table using Fritsch-Carlson monotone piecewise
/// cubic interpolation so transitions are smooth without overshooting segment bounds.
fn build_smooth_lut(temps: &[u8; 8], percents: &[u8; 8]) -> [u8; 256] {
    debug_assert!(
        temps.windows(2).all(|w| w[0] <= w[1]),
        "temps must be sorted in non-decreasing order"
    );

    let clamp_duty = |p: u8| apply_min_speed(p.min(100));
    let mut lut = [0u8; 256];

    let min_temp = temps[0] as usize;
    let max_temp = temps[7] as usize;
    lut[..=min_temp].fill(clamp_duty(percents[0]));
    if max_temp < 255 {
        lut[(max_temp + 1)..].fill(clamp_duty(percents[7]));
    }

    let mut dx = [0.0f32; 7];
    let mut delta = [0.0f32; 7];
    for k in 0..7 {
        let span = temps[k + 1].saturating_sub(temps[k]) as f32;
        dx[k] = span;
        if span > 0.0 {
            let p0 = percents[k].min(100) as f32;
            let p1 = percents[k + 1].min(100) as f32;
            delta[k] = (p1 - p0) / span;
        }
    }

    let mut m = [0.0f32; 8];
    m[0] = delta[0];
    m[7] = delta[6];
    for i in 1..7 {
        if delta[i - 1] == 0.0 || delta[i] == 0.0 || (delta[i - 1] * delta[i]) < 0.0 {
            m[i] = 0.0;
        } else {
            let w1 = 2.0 * dx[i] + dx[i - 1];
            let w2 = dx[i] + 2.0 * dx[i - 1];
            m[i] = (w1 + w2) / (w1 / delta[i - 1] + w2 / delta[i]);
        }
    }

    for k in 0..7 {
        if delta[k] == 0.0 {
            // Already zeroed above; kept as a local division-by-zero guard.
            m[k] = 0.0;
            m[k + 1] = 0.0;
        } else {
            let alpha = m[k] / delta[k];
            let beta = m[k + 1] / delta[k];
            let sq_sum = alpha * alpha + beta * beta;
            if sq_sum > 9.0 {
                let tau = 3.0 / sq_sum.sqrt();
                m[k] *= tau;
                m[k + 1] *= tau;
            }
        }
    }

    for k in 0..7 {
        let t0 = temps[k] as usize;
        let t1 = temps[k + 1] as usize;
        if t1 < t0 {
            continue;
        }
        if t1 == t0 {
            lut[t1] = clamp_duty(percents[k + 1]);
            continue;
        }

        let p0 = percents[k].min(100) as f32;
        let p1 = percents[k + 1].min(100) as f32;
        let seg_min = p0.min(p1);
        let seg_max = p0.max(p1);
        let span = dx[k];
        let m0_scaled = span * m[k];
        let m1_scaled = span * m[k + 1];

        for (offset, slot) in lut[(t0 + 1)..=t1].iter_mut().enumerate() {
            let u = (offset + 1) as f32 / span;
            let u2 = u * u;
            let u3 = u2 * u;

            let h00 = 2.0 * u3 - 3.0 * u2 + 1.0;
            let h10 = u3 - 2.0 * u2 + u;
            let h01 = -2.0 * u3 + 3.0 * u2;
            let h11 = u3 - u2;

            let val = h00 * p0 + h10 * m0_scaled + h01 * p1 + h11 * m1_scaled;
            let bounded = val.clamp(seg_min, seg_max).clamp(0.0, 100.0);
            *slot = clamp_duty((bounded + 0.5) as u8);
        }
    }

    lut
}

pub fn spawn_curve_loop(state: Arc<Mutex<DriverState>>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            {
                let mut guard = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    fn curve_state_applies_hysteresis_on_cooling() {
        let (temps, percents) = (
            [30, 45, 55, 65, 75, 82, 90, 95],
            [0, 30, 40, 55, 70, 85, 95, 100],
        );
        let mut state = CurveState::default();

        // Initial sample applies immediately: temps[2] = 55 C -> 40%.
        assert_eq!(
            state.evaluate_with_limits(55, &temps, &percents, 100, 100),
            40
        );
        // Rising temperature to 60 C applies immediately without slew limiting: 60 C -> 47%.
        assert_eq!(
            state.evaluate_with_limits(60, &temps, &percents, 100, 100),
            47
        );
        // Drops smaller than DEFAULT_HYSTERESIS_C (3 C) hold at 60 C -> 47%.
        assert_eq!(
            state.evaluate_with_limits(59, &temps, &percents, 100, 100),
            47
        );
        assert_eq!(
            state.evaluate_with_limits(58, &temps, &percents, 100, 100),
            47
        );
        // Drop of DEFAULT_HYSTERESIS_C (60 - 57 = 3 > 2) steps down to 59 C -> 46%.
        assert_eq!(
            state.evaluate_with_limits(57, &temps, &percents, 100, 100),
            46
        );
        // Further drop (59 - 55 = 4 > 2) steps down to 57 C -> 43%.
        assert_eq!(
            state.evaluate_with_limits(55, &temps, &percents, 100, 100),
            43
        );
        // Input above u8::MAX saturates to 255 -> 100%.
        assert_eq!(
            state.evaluate_with_limits(300, &temps, &percents, 100, 100),
            100
        );
        // Drop within deadband from held_temp (255 - 253 = 2) holds at 255 -> 100%.
        assert_eq!(
            state.evaluate_with_limits(253, &temps, &percents, 100, 100),
            100
        );
        // Drop of 3 C from held_temp (255 - 252 = 3 > 2) steps down to 254 -> 100%.
        assert_eq!(
            state.evaluate_with_limits(252, &temps, &percents, 100, 100),
            100
        );
    }

    #[test]
    fn curve_state_limits_duty_slew_rate() {
        let (temps, percents) = (
            [30, 45, 55, 65, 75, 82, 90, 95],
            [0, 30, 40, 55, 70, 85, 95, 100],
        );
        let mut state = CurveState::default();

        // Initial sample applies immediately: 55 C -> 40%.
        assert_eq!(state.evaluate_with_limits(55, &temps, &percents, 5, 2), 40);
        // Rising target (60 C -> 47%) ramps by MAX_DUTY_STEP_UP (+5%/s): 40 -> 45 -> 47%.
        assert_eq!(state.evaluate_with_limits(60, &temps, &percents, 5, 2), 45);
        assert_eq!(state.evaluate_with_limits(60, &temps, &percents, 5, 2), 47);
        // Dropping to 55 C steps held_temp to 57 C (target 43%) and slews by MAX_DUTY_STEP_DOWN (-2%/s): 47 -> 45 -> 43%.
        assert_eq!(state.evaluate_with_limits(55, &temps, &percents, 5, 2), 45);
        assert_eq!(state.evaluate_with_limits(55, &temps, &percents, 5, 2), 43);
        // Custom per-call limits apply the passed step bounds (75 C -> 70% at +10%/s, then -3%/s).
        assert_eq!(state.evaluate_with_limits(75, &temps, &percents, 10, 3), 53);
        assert_eq!(state.evaluate_with_limits(55, &temps, &percents, 10, 3), 50);
    }

    #[test]
    fn curve_cache_lut_is_256_bytes() {
        // Fails to compile if `CurveCache.lut` changes from `[u8; 256]`
        // (for example, to `[u8; 101]`, `Vec<u8>`, or `Box<[u8; 256]>`).
        let _: fn(CurveCache) -> [u8; 256] = |c| c.lut;

        // Exercise the upper clamped indices (`255` and `u64::MAX`) against the 256-entry table.
        let temps = [30, 45, 55, 65, 75, 82, 90, 95];
        let percents = [0, 30, 40, 55, 70, 85, 95, 100];
        let mut state = CurveState::default();
        let at_255 = state.evaluate(u64::from(u8::MAX), &temps, &percents);
        let at_max = state.evaluate(u64::MAX, &temps, &percents);
        assert_eq!(at_max, at_255);
    }

    #[test]
    fn build_smooth_lut_updates_duplicate_temperature_knots() {
        let temps = [30, 30, 55, 55, 70, 80, 95, 95];
        let percents = [0, 25, 40, 60, 75, 85, 90, 100];
        let lut = build_smooth_lut(&temps, &percents);

        assert_eq!(lut[29], 0);
        assert_eq!(lut[30], 25);
        assert_eq!(lut[55], 60);
        assert_eq!(lut[95], 100);
        assert_eq!(lut[96], 100);
    }

    #[test]
    fn build_smooth_lut_is_monotonic_and_bounded_between_knots() {
        let temps = [20, 30, 45, 55, 70, 80, 95, 110];
        let percents = [0, 5, 20, 45, 50, 80, 90, 100];
        let lut = build_smooth_lut(&temps, &percents);

        assert_eq!(lut[0], percents[0]);
        assert_eq!(lut[temps[0] as usize], percents[0]);
        assert_eq!(lut[temps[7] as usize], percents[7]);
        assert_eq!(lut[255], percents[7]);

        for i in 0..7 {
            let min_percent = percents[i].min(percents[i + 1]);
            let max_percent = percents[i].max(percents[i + 1]);
            for temp in temps[i]..=temps[i + 1] {
                let duty = lut[temp as usize];
                assert!(
                    (min_percent..=max_percent).contains(&duty),
                    "{duty}% at {temp} C escaped knot bounds {min_percent}%..={max_percent}%"
                );
            }
        }

        assert!(
            lut.windows(2).all(|pair| pair[0] <= pair[1]),
            "increasing curve duties must not decrease as temperature rises"
        );
    }
}
