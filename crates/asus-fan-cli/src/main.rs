mod client;
mod cli;
mod safety;
mod service_mgr;

use crate::cli::{legacy_flag_order, Cli, Command, CurveAction, LegacyFlag, ServiceAction};
use crate::client::PipeClient;
use crate::safety::MIN_SAFE_PERCENT;
use crate::service_mgr::{
    install_service, is_access_denied, query_service_state, start_service, stop_service,
    uninstall_service,
};
use asus_fan_protocol::{Request, Response, ResumePolicy, SERVICE_NAME};
use clap::{CommandFactory, FromArgMatches};
use serde::Serialize;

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
                                .map(std::string::ToString::to_string)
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
                    "service_error": svc_state.as_ref().err().map(std::string::ToString::to_string),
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
                        .map(std::string::ToString::to_string)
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
