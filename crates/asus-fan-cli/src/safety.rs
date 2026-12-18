use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FanSetting {
    pub(crate) fan_id: u8,
    pub(crate) percent: u8,
}

impl FromStr for FanSetting {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (id_str, pct_str) = s
            .split_once(':')
            .ok_or_else(|| format!("expected `<fanId>:<0-100>`, got `{s}`"))?;
        let fan_id = id_str
            .parse::<u8>()
            .map_err(|_| format!("invalid fanId `{id_str}`"))?;
        let percent = pct_str
            .parse::<u8>()
            .map_err(|_| format!("invalid percent `{pct_str}`"))?;
        if percent > 100 {
            return Err(format!(
                "percent {percent} is out of range (must be 0..=100)"
            ));
        }
        Ok(Self { fan_id, percent })
    }
}

pub(crate) fn parse_percent(s: &str) -> Result<u8, String> {
    let p = s
        .parse::<u8>()
        .map_err(|_| format!("invalid percent `{s}`"))?;
    if p > 100 {
        return Err(format!("percent {p} is out of range (must be 0..=100)"));
    }
    Ok(p)
}

pub(crate) fn parse_curve_temps(s: &str) -> Result<[u8; 8], String> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 8 {
        return Err(format!(
            "expected 8 comma-separated temperatures, got {}",
            parts.len()
        ));
    }
    let mut temps = [0u8; 8];
    for (i, part) in parts.iter().enumerate() {
        temps[i] = part
            .parse::<u8>()
            .map_err(|_| format!("invalid temperature `{part}`"))?;
    }
    if temps.windows(2).any(|w| w[1] <= w[0]) {
        return Err("curve temps must be strictly increasing".into());
    }
    Ok(temps)
}

pub(crate) fn parse_curve_percents(s: &str) -> Result<[u8; 8], String> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 8 {
        return Err(format!(
            "expected 8 comma-separated percentages, got {}",
            parts.len()
        ));
    }
    let mut percents = [0u8; 8];
    for (i, part) in parts.iter().enumerate() {
        percents[i] = parse_percent(part)?;
    }
    Ok(percents)
}

/// Default minimum safe manual fan speed (percent) used when `ASUS_FAN_MIN_SAFE_PCT` is not set.
pub(crate) const DEFAULT_MIN_SAFE_PERCENT: u8 = 40;

/// Minimum safe manual fan speed (percent) enforced by this CLI.
/// Modify via `ASUS_FAN_MIN_SAFE_PCT=30 cargo build --release`.
pub(crate) const MIN_SAFE_PERCENT: u8 =
    parse_min_safe_percent(option_env!("ASUS_FAN_MIN_SAFE_PCT"));

pub(crate) const fn parse_min_safe_percent(raw: Option<&str>) -> u8 {
    let bytes = match raw {
        Some(value) => value.as_bytes(),
        None => return DEFAULT_MIN_SAFE_PERCENT,
    };
    assert!(
        !bytes.is_empty(),
        "ASUS_FAN_MIN_SAFE_PCT must not be empty (expected an integer in 0..=100)"
    );
    let mut value: u32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        assert!(
            !(b < b'0' || b > b'9'),
            "ASUS_FAN_MIN_SAFE_PCT must contain only ASCII digits (expected an integer in 0..=100)"
        );
        value = value * 10 + (b - b'0') as u32;
        assert!(
            value <= 100,
            "ASUS_FAN_MIN_SAFE_PCT is out of range (expected an integer in 0..=100)"
        );
        i += 1;
    }
    value as u8
}

/// Rejects non-zero manual fan speeds below `min_safe` unless `allow_unsafe` is set.
pub(crate) fn check_manual_percent(
    percent: u8,
    min_safe: u8,
    allow_unsafe: bool,
) -> Result<(), String> {
    if percent != 0 && percent < min_safe && !allow_unsafe {
        return Err(format!(
            "requested fan speed {percent}% is below the minimum safe threshold of {min_safe}%; \
             non-zero values below {min_safe}% require --allow-unsafe-value \
             (use 0 to reset fan control to automatic mode)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fan_setting_and_rejects_bad_values() {
        assert_eq!(
            "0:50".parse::<FanSetting>().unwrap(),
            FanSetting {
                fan_id: 0,
                percent: 50
            }
        );
        assert_eq!(
            "1:0".parse::<FanSetting>().unwrap(),
            FanSetting {
                fan_id: 1,
                percent: 0
            }
        );
        assert!("0:101".parse::<FanSetting>().is_err());
        assert!("bad".parse::<FanSetting>().is_err());
        assert!(":50".parse::<FanSetting>().is_err());
    }

    #[test]
    fn build_time_threshold_parser_accepts_valid_values() {
        assert_eq!(parse_min_safe_percent(None), 40);
        assert_eq!(parse_min_safe_percent(Some("0")), 0);
        assert_eq!(parse_min_safe_percent(Some("35")), 35);
        assert_eq!(parse_min_safe_percent(Some("100")), 100);
    }

    #[test]
    #[rustfmt::skip]
    fn build_time_threshold_parser_rejects_malformed_values() {
        for bad in [
            "", "101", "1000", "abc", "-1", "+5", "4 0", " 40", "40 ", "4.5", "99999999999",
        ] {
            let result = std::panic::catch_unwind(|| parse_min_safe_percent(Some(bad)));
            assert!(result.is_err(), "expected `{bad}` to be rejected");
        }
    }
}
