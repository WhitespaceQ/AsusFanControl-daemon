use crate::safety::{
    FanSetting, MIN_SAFE_PERCENT, check_manual_percent, parse_curve_percents, parse_curve_temps,
    parse_percent,
};
use asus_fan_protocol::{DEFAULT_PIPE_NAME, ResumePolicy};
use clap::{ArgMatches, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "asus-fan-cli",
    version,
    about = "Userspace CLI client for AsusFanControl SYSTEM daemon"
)]
pub(crate) struct Cli {
    /// Named pipe path for communicating with the daemon.
    #[arg(long, global = true, default_value = DEFAULT_PIPE_NAME)]
    pub(crate) pipe: String,

    /// Output results as JSON.
    #[arg(long, global = true)]
    pub(crate) json: bool,

    /// Allow non-zero fan speeds below the minimum safe threshold.
    #[arg(
        long,
        global = true,
        help = format!(
            "Allow non-zero fan speeds below the minimum safe threshold ({MIN_SAFE_PERCENT}%)."
        )
    )]
    pub(crate) allow_unsafe_value: bool,

    // --- Legacy flags matching original AsusFanControl.exe ---
    /// [Legacy] Print speeds for all fans.
    #[arg(long)]
    pub(crate) get_fan_speeds: bool,

    /// [Legacy] Set speed (0-100, 0 turns off test mode) for all fans.
    #[arg(long, value_name = "0-100", value_parser = parse_percent)]
    pub(crate) set_fan_speeds: Option<u8>,

    /// [Legacy] Print controllable fan count.
    #[arg(long)]
    pub(crate) get_fan_count: bool,

    /// [Legacy] Print speed for specific fan ID(s), comma-separated.
    #[arg(long, value_name = "fanId[,fanId...]", value_delimiter = ',')]
    pub(crate) get_fan_speed: Option<Vec<u8>>,

    /// [Legacy] Set speed for specific fan(s): fanId:0-100 (comma-separated).
    #[arg(long, value_name = "fanId:0-100[,...]", value_delimiter = ',')]
    pub(crate) set_fan_speed: Option<Vec<FanSetting>>,

    /// [Legacy] Print current CPU temperature.
    #[arg(long)]
    pub(crate) get_cpu_temp: bool,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

impl Cli {
    pub(crate) fn has_legacy_flags(&self) -> bool {
        self.get_fan_speeds
            || self.set_fan_speeds.is_some()
            || self.get_fan_count
            || self.get_fan_speed.is_some()
            || self.set_fan_speed.is_some()
            || self.get_cpu_temp
    }

    /// Validates every requested manual fan speed (subcommand and legacy flags) against
    /// `min_safe` before any request is sent, so a rejected invocation changes nothing.
    pub(crate) fn check_fan_speed_safety(&self, min_safe: u8) -> Result<(), String> {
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
pub(crate) enum LegacyFlag {
    GetFanSpeeds,
    SetFanSpeeds,
    GetFanCount,
    GetFanSpeed,
    SetFanSpeed,
    GetCpuTemp,
}

pub(crate) fn legacy_flag_order(matches: &ArgMatches) -> Vec<LegacyFlag> {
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
pub(crate) enum Command {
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
pub(crate) enum CurveAction {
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
pub(crate) enum ServiceAction {
    /// Install `AsusFanControlService` running as `LocalSystem` (requires Administrator).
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
    /// Stop and uninstall `AsusFanControlService` (requires Administrator).
    Uninstall,
    /// Start `AsusFanControlService` (requires Administrator).
    Start,
    /// Stop `AsusFanControlService` (requires Administrator).
    Stop,
    /// Query Windows service state and daemon pipe reachability.
    Status,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches};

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

        assert!(
            Cli::try_parse_from([
                "asus-fan-cli",
                "curve",
                "set",
                "0",
                "40,40,55,65,75,82,90,100",
                "0,15,30,45,60,75,90,100",
            ])
            .is_err()
        );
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
