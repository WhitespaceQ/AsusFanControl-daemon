mod client;
mod service_mgr;

use crate::client::PipeClient;
use crate::service_mgr::{
    install_service, is_access_denied, query_service_state, start_service, stop_service,
    uninstall_service,
};
use asus_fan_protocol::{Request, Response, ResumePolicy, DEFAULT_PIPE_NAME, SERVICE_NAME};
use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand};
use serde::Serialize;
use std::path::PathBuf;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FanSetting {
    fan_id: u8,
    percent: u8,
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

fn parse_percent(s: &str) -> Result<u8, String> {
    let p = s
        .parse::<u8>()
        .map_err(|_| format!("invalid percent `{s}`"))?;
    if p > 100 {
        return Err(format!("percent {p} is out of range (must be 0..=100)"));
    }
    Ok(p)
}

fn parse_curve_temps(s: &str) -> Result<[u8; 8], String> {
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

fn parse_curve_percents(s: &str) -> Result<[u8; 8], String> {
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
const DEFAULT_MIN_SAFE_PERCENT: u8 = 40;

/// Minimum safe manual fan speed (percent) enforced by this CLI.
/// Modify via `ASUS_FAN_MIN_SAFE_PCT=30 cargo build --release`.
const MIN_SAFE_PERCENT: u8 = parse_min_safe_percent(option_env!("ASUS_FAN_MIN_SAFE_PCT"));

const fn parse_min_safe_percent(raw: Option<&str>) -> u8 {
    let bytes = match raw {
        Some(value) => value.as_bytes(),
        None => return DEFAULT_MIN_SAFE_PERCENT,
    };
    if bytes.is_empty() {
        panic!("ASUS_FAN_MIN_SAFE_PCT must not be empty (expected an integer in 0..=100)");
    }
    let mut value: u32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < b'0' || b > b'9' {
            panic!("ASUS_FAN_MIN_SAFE_PCT must contain only ASCII digits (expected an integer in 0..=100)");
        }
        value = value * 10 + (b - b'0') as u32;
        if value > 100 {
            panic!("ASUS_FAN_MIN_SAFE_PCT is out of range (expected an integer in 0..=100)");
        }
        i += 1;
    }
    value as u8
}

/// Rejects non-zero manual fan speeds below `min_safe` unless `allow_unsafe` is set.
fn check_manual_percent(percent: u8, min_safe: u8, allow_unsafe: bool) -> Result<(), String> {
    if percent != 0 && percent < min_safe && !allow_unsafe {
        return Err(format!(
            "requested fan speed {percent}% is below the minimum safe threshold of {min_safe}%; \
             non-zero values below {min_safe}% require --allow-unsafe-value \
             (use 0 to reset fan control to automatic mode)"
        ));
    }
    Ok(())
}

#[derive(Debug, Parser)]
#[command(
    name = "asus-fan-cli",
    version,
    about = "Userspace CLI client for AsusFanControl SYSTEM daemon"
)]
struct Cli {
    /// Named pipe path for communicating with the daemon.
    #[arg(long, global = true, default_value = DEFAULT_PIPE_NAME)]
    pipe: String,

    /// Output results as JSON.
    #[arg(long, global = true)]
    json: bool,

    /// Allow non-zero fan speeds below the minimum safe threshold.
    #[arg(
        long,
        global = true,
        help = format!(
            "Allow non-zero fan speeds below the minimum safe threshold ({MIN_SAFE_PERCENT}%)."
        )
    )]
    allow_unsafe_value: bool,

    // --- Legacy flags matching original AsusFanControl.exe ---
    /// [Legacy] Print speeds for all fans.
    #[arg(long)]
    get_fan_speeds: bool,

    /// [Legacy] Set speed (0-100, 0 turns off test mode) for all fans.
    #[arg(long, value_name = "0-100", value_parser = parse_percent)]
    set_fan_speeds: Option<u8>,

    /// [Legacy] Print controllable fan count.
    #[arg(long)]
    get_fan_count: bool,

    /// [Legacy] Print speed for specific fan ID(s), comma-separated.
    #[arg(long, value_name = "fanId[,fanId...]", value_delimiter = ',')]
    get_fan_speed: Option<Vec<u8>>,

    /// [Legacy] Set speed for specific fan(s): fanId:0-100 (comma-separated).
    #[arg(long, value_name = "fanId:0-100[,...]", value_delimiter = ',')]
    set_fan_speed: Option<Vec<FanSetting>>,

    /// [Legacy] Print current CPU temperature.
    #[arg(long)]
    get_cpu_temp: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

impl Cli {
    fn has_legacy_flags(&self) -> bool {
        self.get_fan_speeds
            || self.set_fan_speeds.is_some()
            || self.get_fan_count
            || self.get_fan_speed.is_some()
            || self.set_fan_speed.is_some()
            || self.get_cpu_temp
    }

    /// Validates every requested manual fan speed (subcommand and legacy flags) against
    /// `min_safe` before any request is sent, so a rejected invocation changes nothing.
    fn check_fan_speed_safety(&self, min_safe: u8) -> Result<(), String> {
        let allow = self.allow_unsafe_value;
        if let Some(percent) = self.set_fan_speeds {
            check_manual_percent(percent, min_safe, allow)?;
        }
        if let Some(settings) = &self.set_fan_speed {
            for setting in settings {
                check_manual_percent(setting.percent, min_safe, allow)?;
            }
        }
        if let Some(Command::Set { percent, .. }) = &self.command {
            check_manual_percent(*percent, min_safe, allow)?;
        }
        if let Some(Command::Curve {
            action: CurveAction::Set { percents, .. },
        }) = &self.command
        {
            for &percent in percents {
                check_manual_percent(percent, min_safe, allow)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacyFlag {
    GetFanSpeeds,
    SetFanSpeeds,
    GetFanCount,
    GetFanSpeed,
    SetFanSpeed,
    GetCpuTemp,
}

fn legacy_flag_order(matches: &ArgMatches) -> Vec<LegacyFlag> {
    let candidates = [
        ("get_fan_speeds", LegacyFlag::GetFanSpeeds),
        ("set_fan_speeds", LegacyFlag::SetFanSpeeds),
        ("get_fan_count", LegacyFlag::GetFanCount),
        ("get_fan_speed", LegacyFlag::GetFanSpeed),
        ("set_fan_speed", LegacyFlag::SetFanSpeed),
        ("get_cpu_temp", LegacyFlag::GetCpuTemp),
    ];

    let mut ordered = Vec::new();
    for (id, flag) in candidates {
        if let Some(mut indices) = matches.indices_of(id) {
            if let Some(first_idx) = indices.next() {
                if matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine) {
                    ordered.push((first_idx, flag));
                }
            }
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    ordered.into_iter().map(|(_, flag)| flag).collect()
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show speeds (RPM) of all fans.
    Speeds,
    /// Show number of controllable fans.
    Count,
    /// Show CPU temperature.
    Temp,
    /// Get fan speed(s) for specific fan ID(s), or all fans if omitted.
    Get { fan_ids: Vec<u8> },
    /// Set fan speed percentage (0 = auto/test mode off) for specific fan(s) or all fans.
    Set {
        #[arg(value_parser = parse_percent)]
        percent: u8,
        fan_ids: Vec<u8>,
    },
    /// Ping the daemon and show runtime status.
    Status,
    /// Install, start, stop, or query the Windows SYSTEM service (requires admin for changes).
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Get or set 8-point temperature-to-speed fan curves.
    Curve {
        #[command(subcommand)]
        action: CurveAction,
    },
}

#[derive(Debug, Subcommand)]
enum CurveAction {
    /// Show the active 8-point fan curve for specific fan ID(s), or all fans if omitted.
    Get { fan_ids: Vec<u8> },
    /// Set an 8-point fan curve for a single fan (e.g. `curve set 0 30,45,55,65,75,82,90,100 0,15,30,45,60,75,90,100`).
    Set {
        fan_id: u8,
        #[arg(value_parser = parse_curve_temps)]
        temps: [u8; 8],
        #[arg(value_parser = parse_curve_percents)]
        percents: [u8; 8],
    },
    /// Enable the stored fan curve for specific fan ID(s), or all fans if omitted.
    Enable { fan_ids: Vec<u8> },
    /// Disable the fan curve and return specific fan ID(s) (or all fans) to automatic mode.
    Disable { fan_ids: Vec<u8> },
}

#[derive(Debug, Subcommand)]
enum ServiceAction {
    /// Install AsusFanControlService running as LocalSystem (requires Administrator).
    Install {
        /// Path to asus-fan-daemon.exe (defaults to alongside asus-fan-cli.exe).
        #[arg(long)]
        daemon_path: Option<PathBuf>,
        /// Configure service to run in --mock mode (no AsusWinIO64.dll required).
        #[arg(long)]
        mock: bool,
        /// Wake behavior after sleep/hibernation: `auto` (safe default) or `restore`.
        #[arg(long, default_value = "auto")]
        resume_policy: ResumePolicy,
        /// Install without starting the service immediately.
        #[arg(long)]
        no_start: bool,
    },
    /// Stop and uninstall AsusFanControlService (requires Administrator).
    Uninstall,
    /// Start AsusFanControlService (requires Administrator).
    Start,
    /// Stop AsusFanControlService (requires Administrator).
    Stop,
    /// Query Windows service state and daemon pipe reachability.
    Status,
}

#[derive(Debug, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum JsonItem {
    FanSpeeds {
        rpms: Vec<i32>,
    },
    FanCount {
        count: i32,
    },
    FanSpeed {
        fan_index: u8,
        rpm: i32,
    },
    SetFanSpeeds {
        percent: u8,
        test_mode_off: bool,
    },
    SetFanSpeed {
        fan_index: u8,
        percent: u8,
        test_mode_off: bool,
    },
    CpuTemp {
        temp: u64,
    },
    DaemonStatus {
        version: String,
        fan_count: i32,
        mock_mode: bool,
        resume_policy: ResumePolicy,
    },
    FanCurve {
        fan_index: u8,
        temps: [u8; 8],
        percents: [u8; 8],
    },
    SetFanCurve {
        fan_index: u8,
        temps: [u8; 8],
        percents: [u8; 8],
    },
    SetFanCurveEnabled {
        fan_index: u8,
        enabled: bool,
    },
}

fn print_json<T: Serialize>(value: &T) {
    println!("{}", serde_json::to_string_pretty(value).unwrap());
}

fn run_legacy(cli: &Cli, order: &[LegacyFlag]) -> Result<(), String> {
    let mut client = PipeClient::connect(&cli.pipe).map_err(|e| e.to_string())?;
    let mut json_items = Vec::new();

    for flag in order {
        match flag {
            LegacyFlag::GetFanSpeeds => {
                match client
                    .send(&Request::GetFanSpeeds)
                    .map_err(|e| e.to_string())?
                {
                    Response::FanSpeeds { rpms } => {
                        if cli.json {
                            json_items.push(JsonItem::FanSpeeds { rpms });
                        } else {
                            let joined = rpms
                                .iter()
                                .map(|r| r.to_string())
                                .collect::<Vec<_>>()
                                .join(" ");
                            println!("Current fan speeds: {joined} RPM");
                        }
                    }
                    _ => return Err("unexpected response for GetFanSpeeds".into()),
                }
            }
            LegacyFlag::SetFanSpeeds => {
                if let Some(percent) = cli.set_fan_speeds {
                    client
                        .send(&Request::SetFanSpeeds { percent })
                        .map_err(|e| e.to_string())?;
                    if cli.json {
                        json_items.push(JsonItem::SetFanSpeeds {
                            percent,
                            test_mode_off: percent == 0,
                        });
                    } else if percent == 0 {
                        println!("Test mode turned off");
                    } else {
                        println!("New fan speeds: {percent}%");
                    }
                }
            }
            LegacyFlag::GetFanSpeed => {
                if let Some(ref fan_ids) = cli.get_fan_speed {
                    for &fan_index in fan_ids {
                        match client
                            .send(&Request::GetFanSpeed { fan_index })
                            .map_err(|e| e.to_string())?
                        {
                            Response::FanSpeed { fan_index, rpm } => {
                                if cli.json {
                                    json_items.push(JsonItem::FanSpeed { fan_index, rpm });
                                } else {
                                    println!("Current fan speed for fan {fan_index}: {rpm} RPM");
                                }
                            }
                            _ => return Err("unexpected response for GetFanSpeed".into()),
                        }
                    }
                }
            }
            LegacyFlag::GetFanCount => {
                match client
                    .send(&Request::GetFanCount)
                    .map_err(|e| e.to_string())?
                {
                    Response::FanCount { count } => {
                        if cli.json {
                            json_items.push(JsonItem::FanCount { count });
                        } else {
                            println!("Fan count: {count}");
                        }
                    }
                    _ => return Err("unexpected response for GetFanCount".into()),
                }
            }
            LegacyFlag::SetFanSpeed => {
                if let Some(ref settings) = cli.set_fan_speed {
                    for setting in settings {
                        client
                            .send(&Request::SetFanSpeed {
                                fan_index: setting.fan_id,
                                percent: setting.percent,
                            })
                            .map_err(|e| e.to_string())?;
                        if cli.json {
                            json_items.push(JsonItem::SetFanSpeed {
                                fan_index: setting.fan_id,
                                percent: setting.percent,
                                test_mode_off: setting.percent == 0,
                            });
                        } else if setting.percent == 0 {
                            println!("Test mode turned off for fan {}", setting.fan_id);
                        } else {
                            println!(
                                "New fan speed for fan {}: {}%",
                                setting.fan_id, setting.percent
                            );
                        }
                    }
                }
            }
            LegacyFlag::GetCpuTemp => {
                match client
                    .send(&Request::GetCpuTemp)
                    .map_err(|e| e.to_string())?
                {
                    Response::CpuTemp { temp } => {
                        if cli.json {
                            json_items.push(JsonItem::CpuTemp { temp });
                        } else {
                            println!("Current CPU temp: {temp}");
                        }
                    }
                    _ => return Err("unexpected response for GetCpuTemp".into()),
                }
            }
        }
    }

    if cli.json {
        print_json(&json_items);
    }

    Ok(())
}

fn run_service_action(action: ServiceAction, pipe: &str, json: bool) -> Result<(), String> {
    let map_err = |e: service_mgr::ServiceMgrError| {
        if is_access_denied(&e) {
            "Administrator privileges are required for this service operation. Re-run from an elevated terminal.".to_string()
        } else {
            e.to_string()
        }
    };

    match action {
        ServiceAction::Install {
            daemon_path,
            mock,
            resume_policy,
            no_start,
        } => {
            let exe =
                install_service(daemon_path, mock, resume_policy, !no_start).map_err(map_err)?;
            if json {
                print_json(&serde_json::json!({
                    "service": SERVICE_NAME,
                    "installed": true,
                    "started": !no_start,
                    "resume_policy": resume_policy,
                    "executable": exe,
                }));
            } else {
                println!(
                    "Installed service `{SERVICE_NAME}` ({}) as LocalSystem (resume_policy={resume_policy}){}",
                    exe.display(),
                    if no_start { "" } else { " and started it." }
                );
            }
        }
        ServiceAction::Uninstall => {
            uninstall_service().map_err(map_err)?;
            if json {
                print_json(&serde_json::json!({
                    "service": SERVICE_NAME,
                    "uninstalled": true,
                }));
            } else {
                println!("Uninstalled service `{SERVICE_NAME}`.");
            }
        }
        ServiceAction::Start => {
            start_service().map_err(map_err)?;
            if json {
                print_json(&serde_json::json!({
                    "service": SERVICE_NAME,
                    "state": "Running",
                }));
            } else {
                println!("Started service `{SERVICE_NAME}`.");
            }
        }
        ServiceAction::Stop => {
            stop_service().map_err(map_err)?;
            if json {
                print_json(&serde_json::json!({
                    "service": SERVICE_NAME,
                    "state": "Stopped",
                }));
            } else {
                println!("Stopped service `{SERVICE_NAME}`.");
            }
        }
        ServiceAction::Status => {
            let svc_state = query_service_state().map(|s| format!("{s:?}"));
            let ping = PipeClient::connect(pipe).and_then(|mut c| c.send(&Request::Ping));
            if json {
                print_json(&serde_json::json!({
                    "service": SERVICE_NAME,
                    "service_state": svc_state.as_ref().ok(),
                    "service_error": svc_state.as_ref().err().map(|e| e.to_string()),
                    "pipe": pipe,
                    "daemon_reachable": ping.is_ok(),
                    "resume_policy": match &ping {
                        Ok(Response::Pong { resume_policy, .. }) => Some(*resume_policy),
                        _ => None,
                    },
                }));
            } else {
                match svc_state {
                    Ok(state) => println!("Service `{SERVICE_NAME}` state: {state}"),
                    Err(e) => println!("Service `{SERVICE_NAME}` query failed: {e}"),
                }
                match ping {
                    Ok(Response::Pong {
                        version,
                        fan_count,
                        mock_mode,
                        resume_policy,
                    }) => println!(
                        "Daemon pipe `{pipe}` reachable (v{version}, fans={fan_count}, mock={mock_mode}, resume_policy={resume_policy})"
                    ),
                    Ok(_) => println!("Daemon pipe `{pipe}` reachable"),
                    Err(e) => println!("Daemon pipe `{pipe}` unreachable: {e}"),
                }
            }
        }
    }
    Ok(())
}

fn run_subcommand(cmd: Command, pipe: &str, json: bool) -> Result<(), String> {
    if let Command::Service { action } = cmd {
        return run_service_action(action, pipe, json);
    }

    let mut client = PipeClient::connect(pipe).map_err(|e| e.to_string())?;
    match cmd {
        Command::Speeds => match client
            .send(&Request::GetFanSpeeds)
            .map_err(|e| e.to_string())?
        {
            Response::FanSpeeds { rpms } => {
                if json {
                    print_json(&JsonItem::FanSpeeds { rpms });
                } else {
                    let joined = rpms
                        .iter()
                        .map(|r| r.to_string())
                        .collect::<Vec<_>>()
                        .join(" ");
                    println!("Current fan speeds: {joined} RPM");
                }
            }
            _ => return Err("unexpected response for Speeds".into()),
        },
        Command::Count => match client
            .send(&Request::GetFanCount)
            .map_err(|e| e.to_string())?
        {
            Response::FanCount { count } => {
                if json {
                    print_json(&JsonItem::FanCount { count });
                } else {
                    println!("Fan count: {count}");
                }
            }
            _ => return Err("unexpected response for Count".into()),
        },
        Command::Temp => match client
            .send(&Request::GetCpuTemp)
            .map_err(|e| e.to_string())?
        {
            Response::CpuTemp { temp } => {
                if json {
                    print_json(&JsonItem::CpuTemp { temp });
                } else {
                    println!("Current CPU temp: {temp}");
                }
            }
            _ => return Err("unexpected response for Temp".into()),
        },
        Command::Get { fan_ids } => {
            if fan_ids.is_empty() {
                return run_subcommand(Command::Speeds, pipe, json);
            }
            let mut items = Vec::new();
            for fan_index in fan_ids {
                match client
                    .send(&Request::GetFanSpeed { fan_index })
                    .map_err(|e| e.to_string())?
                {
                    Response::FanSpeed { fan_index, rpm } => {
                        if json {
                            items.push(JsonItem::FanSpeed { fan_index, rpm });
                        } else {
                            println!("Current fan speed for fan {fan_index}: {rpm} RPM");
                        }
                    }
                    _ => return Err("unexpected response for Get".into()),
                }
            }
            if json {
                print_json(&items);
            }
        }
        Command::Set { percent, fan_ids } => {
            if fan_ids.is_empty() {
                client
                    .send(&Request::SetFanSpeeds { percent })
                    .map_err(|e| e.to_string())?;
                if json {
                    print_json(&JsonItem::SetFanSpeeds {
                        percent,
                        test_mode_off: percent == 0,
                    });
                } else if percent == 0 {
                    println!("Test mode turned off");
                } else {
                    println!("New fan speeds: {percent}%");
                }
            } else {
                let mut items = Vec::new();
                for fan_index in fan_ids {
                    client
                        .send(&Request::SetFanSpeed { fan_index, percent })
                        .map_err(|e| e.to_string())?;
                    if json {
                        items.push(JsonItem::SetFanSpeed {
                            fan_index,
                            percent,
                            test_mode_off: percent == 0,
                        });
                    } else if percent == 0 {
                        println!("Test mode turned off for fan {fan_index}");
                    } else {
                        println!("New fan speed for fan {fan_index}: {percent}%");
                    }
                }
                if json {
                    print_json(&items);
                }
            }
        }
        Command::Status => match client.send(&Request::Ping).map_err(|e| e.to_string())? {
            Response::Pong {
                version,
                fan_count,
                mock_mode,
                resume_policy,
            } => {
                if json {
                    print_json(&JsonItem::DaemonStatus {
                        version,
                        fan_count,
                        mock_mode,
                        resume_policy,
                    });
                } else {
                    println!(
                        "Daemon running on `{pipe}` (v{version}, fan_count={fan_count}, mock={mock_mode}, resume_policy={resume_policy})"
                    );
                }
            }
            _ => return Err("unexpected response for Status".into()),
        },
        Command::Service { .. } => unreachable!(),
        Command::Curve { action } => match action {
            CurveAction::Get { fan_ids } => {
                let target_ids = if fan_ids.is_empty() {
                    match client
                        .send(&Request::GetFanCount)
                        .map_err(|e| e.to_string())?
                    {
                        Response::FanCount { count } => (0..count.max(0) as u8).collect(),
                        _ => return Err("unexpected response for Curve Get".into()),
                    }
                } else {
                    fan_ids
                };
                let mut items = Vec::new();
                for fan_index in target_ids {
                    match client
                        .send(&Request::GetFanCurve { fan_index })
                        .map_err(|e| e.to_string())?
                    {
                        Response::FanCurve {
                            fan_index,
                            temps,
                            percents,
                        } => {
                            if json {
                                items.push(JsonItem::FanCurve {
                                    fan_index,
                                    temps,
                                    percents,
                                });
                            } else {
                                let pairs = temps
                                    .iter()
                                    .zip(percents.iter())
                                    .map(|(t, p)| format!("{t}C:{p}%"))
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                println!("Fan {fan_index} curve: {pairs}");
                            }
                        }
                        _ => return Err("unexpected response for Curve Get".into()),
                    }
                }
                if json {
                    print_json(&items);
                }
            }
            CurveAction::Set {
                fan_id,
                temps,
                percents,
            } => {
                client
                    .send(&Request::SetFanCurve {
                        fan_index: fan_id,
                        temps,
                        percents,
                    })
                    .map_err(|e| e.to_string())?;
                if json {
                    print_json(&JsonItem::SetFanCurve {
                        fan_index: fan_id,
                        temps,
                        percents,
                    });
                } else {
                    let pairs = temps
                        .iter()
                        .zip(percents.iter())
                        .map(|(t, p)| format!("{t}C:{p}%"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    println!("New fan curve for fan {fan_id}: {pairs}");
                }
            }
            other @ (CurveAction::Enable { .. } | CurveAction::Disable { .. }) => {
                let (enabled, fan_ids) = match other {
                    CurveAction::Enable { fan_ids } => (true, fan_ids),
                    CurveAction::Disable { fan_ids } => (false, fan_ids),
                    _ => unreachable!(),
                };
                let target_ids = if fan_ids.is_empty() {
                    match client
                        .send(&Request::GetFanCount)
                        .map_err(|e| e.to_string())?
                    {
                        Response::FanCount { count } => (0..count.max(0) as u8).collect(),
                        _ => return Err("unexpected response for Curve".into()),
                    }
                } else {
                    fan_ids
                };
                let mut items = Vec::new();
                for fan_index in target_ids {
                    client
                        .send(&Request::SetFanCurveEnabled { fan_index, enabled })
                        .map_err(|e| e.to_string())?;
                    if json {
                        items.push(JsonItem::SetFanCurveEnabled { fan_index, enabled });
                    } else if enabled {
                        println!("Enabled fan curve for fan {fan_index}");
                    } else {
                        println!("Disabled fan curve for fan {fan_index} (auto mode)");
                    }
                }
                if json {
                    print_json(&items);
                }
            }
        },
    }
    Ok(())
}

fn main() {
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    if cli.command.is_some() && cli.has_legacy_flags() {
        eprintln!("error: cannot mix subcommands with legacy flags");
        std::process::exit(2);
    }

    if let Err(err) = cli.check_fan_speed_safety(MIN_SAFE_PERCENT) {
        eprintln!("error: {err}");
        std::process::exit(2);
    }

    let result = match cli.command {
        Some(cmd) => run_subcommand(cmd, &cli.pipe, cli.json),
        None if cli.has_legacy_flags() => {
            let order = legacy_flag_order(&matches);
            run_legacy(&cli, &order)
        }
        None => {
            let _ = Cli::command().print_help();
            println!();
            std::process::exit(1);
        }
    };

    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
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
    fn parses_legacy_flags_in_exact_order() {
        let matches = Cli::command()
            .try_get_matches_from([
                "asus-fan-cli",
                "--set-fan-speed=0:40,1:80",
                "--get-fan-speed=0,1",
                "--get-fan-count",
                "--get-cpu-temp",
            ])
            .unwrap();
        let cli = Cli::from_arg_matches(&matches).unwrap();
        let order = legacy_flag_order(&matches);

        assert!(cli.has_legacy_flags());
        assert_eq!(
            order,
            vec![
                LegacyFlag::SetFanSpeed,
                LegacyFlag::GetFanSpeed,
                LegacyFlag::GetFanCount,
                LegacyFlag::GetCpuTemp,
            ]
        );
        assert_eq!(
            cli.set_fan_speed,
            Some(vec![
                FanSetting {
                    fan_id: 0,
                    percent: 40
                },
                FanSetting {
                    fan_id: 1,
                    percent: 80
                },
            ])
        );
        assert_eq!(cli.get_fan_speed, Some(vec![0, 1]));
    }

    fn safety(args: &[&str], min_safe: u8) -> Result<(), String> {
        let mut argv = vec!["asus-fan-cli"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv)
            .unwrap()
            .check_fan_speed_safety(min_safe)
    }

    #[test]
    fn auto_reset_never_needs_the_override_flag() {
        assert!(safety(&["set", "0"], 40).is_ok());
        assert!(safety(&["set", "0", "0", "1"], 40).is_ok());
        assert!(safety(&["set", "0"], 100).is_ok());
        assert!(safety(&["--set-fan-speeds=0"], 40).is_ok());
        assert!(safety(&["--set-fan-speed=0:0,1:0"], 40).is_ok());
    }

    #[test]
    fn rejects_unsafe_manual_values_without_flag() {
        for pct in ["1", "20", "39"] {
            let err = safety(&["set", pct], 40).unwrap_err();
            assert!(err.contains("--allow-unsafe-value"), "{err}");
            assert!(err.contains(&format!("{MIN_SAFE_PERCENT}%")), "{err}");
        }
        assert!(safety(&["set", "20", "0", "1"], 40).is_err());
        assert!(safety(&["--set-fan-speeds=20"], 40).is_err());
        assert!(safety(&["--set-fan-speed=0:80,1:20"], 40).is_err());
    }

    #[test]
    fn accepts_values_at_or_above_threshold() {
        for pct in ["40", "50", "100"] {
            assert!(safety(&["set", pct], 40).is_ok());
        }
        assert!(safety(&["set", "50", "0", "1"], 40).is_ok());
        assert!(safety(&["--set-fan-speeds=40"], 40).is_ok());
        assert!(safety(&["--set-fan-speed=0:40,1:100"], 40).is_ok());
    }

    #[test]
    fn override_flag_allows_unsafe_values_in_any_position() {
        assert!(safety(&["set", "20", "--allow-unsafe-value"], 40).is_ok());
        assert!(safety(&["--allow-unsafe-value", "set", "20"], 40).is_ok());
        assert!(safety(&["set", "20", "0", "1", "--allow-unsafe-value"], 40).is_ok());
        assert!(safety(&["--set-fan-speeds=20", "--allow-unsafe-value"], 40).is_ok());
        assert!(safety(&["--set-fan-speed=0:20,1:5", "--allow-unsafe-value"], 40).is_ok());
    }

    #[test]
    fn custom_threshold_is_honoured() {
        assert!(safety(&["set", "59"], 60).is_err());
        assert!(safety(&["set", "60"], 60).is_ok());
        assert!(safety(&["set", "1"], 0).is_ok());
        assert!(safety(&["set", "1"], 1).is_ok());
        assert!(safety(&["set", "0"], 60).is_ok());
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

    #[test]
    fn help_documents_override_auto_reset_and_threshold() {
        let root = Cli::command().render_long_help().to_string();
        assert!(root.contains("--allow-unsafe-value"), "{root}");
        assert!(root.contains(&format!("{MIN_SAFE_PERCENT}%")), "{root}");

        let set_help = Cli::command()
            .try_get_matches_from(["asus-fan-cli", "set", "--help"])
            .unwrap_err()
            .to_string();
        assert!(set_help.contains("--allow-unsafe-value"), "{set_help}");
        assert!(
            set_help.contains(&format!("{MIN_SAFE_PERCENT}%")),
            "{set_help}"
        );
    }

    #[test]
    fn parses_modern_subcommands_and_resume_policy() {
        let cli = Cli::try_parse_from(["asus-fan-cli", "--json", "set", "65", "0", "1"]).unwrap();
        assert!(cli.json);
        assert!(!cli.has_legacy_flags());
        assert!(matches!(
            cli.command,
            Some(Command::Set {
                percent: 65,
                ref fan_ids
            }) if fan_ids == &[0, 1]
        ));

        let svc_default = Cli::try_parse_from(["asus-fan-cli", "service", "install"]).unwrap();
        assert!(matches!(
            svc_default.command,
            Some(Command::Service {
                action: ServiceAction::Install {
                    mock: false,
                    resume_policy: ResumePolicy::Auto,
                    ..
                }
            })
        ));

        let svc_restore = Cli::try_parse_from([
            "asus-fan-cli",
            "service",
            "install",
            "--mock",
            "--resume-policy",
            "restore",
        ])
        .unwrap();
        assert!(matches!(
            svc_restore.command,
            Some(Command::Service {
                action: ServiceAction::Install {
                    mock: true,
                    resume_policy: ResumePolicy::Restore,
                    ..
                }
            })
        ));
    }

    #[test]
    fn parses_and_validates_curve_subcommands() {
        let get_cli = Cli::try_parse_from(["asus-fan-cli", "curve", "get", "0"]).unwrap();
        assert!(matches!(
            get_cli.command,
            Some(Command::Curve {
                action: CurveAction::Get { ref fan_ids }
            }) if fan_ids == &[0]
        ));

        let set_cli = Cli::try_parse_from([
            "asus-fan-cli",
            "curve",
            "set",
            "0",
            "30,45,55,65,75,82,90,100",
            "0,15,30,45,60,75,90,100",
        ])
        .unwrap();
        assert!(matches!(
            set_cli.command,
            Some(Command::Curve {
                action: CurveAction::Set {
                    fan_id: 0,
                    temps: [30, 45, 55, 65, 75, 82, 90, 100],
                    percents: [0, 15, 30, 45, 60, 75, 90, 100],
                }
            })
        ));
        assert!(set_cli.check_fan_speed_safety(40).is_err());

        let safe_cli = Cli::try_parse_from([
            "asus-fan-cli",
            "--allow-unsafe-value",
            "curve",
            "set",
            "0",
            "30,45,55,65,75,82,90,100",
            "0,15,30,45,60,75,90,100",
        ])
        .unwrap();
        assert!(safe_cli.check_fan_speed_safety(40).is_ok());

        assert!(Cli::try_parse_from([
            "asus-fan-cli",
            "curve",
            "set",
            "0",
            "40,40,55,65,75,82,90,100",
            "0,15,30,45,60,75,90,100",
        ])
        .is_err());
    }

    #[test]
    fn parses_and_validates_curve_subcommands_enable_disable() {
        let enable_cli = Cli::try_parse_from(["asus-fan-cli", "curve", "enable", "0"]).unwrap();
        assert!(matches!(
            enable_cli.command,
            Some(Command::Curve {
                action: CurveAction::Enable { ref fan_ids }
            }) if fan_ids == &[0]
        ));

        let disable_cli = Cli::try_parse_from(["asus-fan-cli", "curve", "disable"]).unwrap();
        assert!(matches!(
            disable_cli.command,
            Some(Command::Curve {
                action: CurveAction::Disable { ref fan_ids }
            }) if fan_ids.is_empty()
        ));
    }
}
