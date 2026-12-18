use crate::cli::{Cli, Command, CurveAction, LegacyFlag, ServiceAction};
use crate::client::PipeClient;
use crate::service_mgr::{
    install_service, is_access_denied, query_service_state, start_service, stop_service,
    uninstall_service,
};
use asus_fan_protocol::{Request, Response, ResumePolicy, SERVICE_NAME};
use serde::Serialize;
use std::env;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::LazyLock;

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

const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");
static PROGRAM_NAME: LazyLock<String> = LazyLock::new(|| {
    resolve_program_name(env::args_os().next().as_deref(), env!("CARGO_BIN_NAME"))
});

fn is_safe_program_name(name: &str) -> bool {
    !name.starts_with('-')
        && name.as_bytes().iter().any(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn resolve_program_name(arg0: Option<&OsStr>, fallback: &str) -> String {
    arg0.and_then(|arg| Path::new(arg).file_name())
        .and_then(OsStr::to_str)
        .filter(|name| is_safe_program_name(name))
        .unwrap_or(fallback)
        .to_owned()
}

/// Rejects daemon connections whose reported version differs from `cli_version`.
fn check_daemon_version(daemon_version: &str, cli_version: &str) -> Result<(), String> {
    let program_name = PROGRAM_NAME.as_str();
    if daemon_version != cli_version {
        return Err(format!(
            "daemon version (v{daemon_version}) does not match CLI version (v{cli_version})\n\
            Please use a matching version of asus-fan-cli and asus-fan-daemon.\n\
            Uninstall current daemon by running {program_name} service uninstall\n"
        ));
    }
    Ok(())
}

/// Connects to the daemon pipe, sends `Request::Ping` (`Status`), and verifies the version matches.
fn connect_client(pipe: &str) -> Result<(PipeClient, Response), String> {
    connect_client_with(pipe, PipeClient::connect, PipeClient::send)
}

fn connect_client_with<Client, ConnectErr, SendErr>(
    pipe: &str,
    connect: impl FnOnce(&str) -> Result<Client, ConnectErr>,
    send: impl FnOnce(&mut Client, &Request) -> Result<Response, SendErr>,
) -> Result<(Client, Response), String>
where
    ConnectErr: ToString,
    SendErr: ToString,
{
    let mut client = connect(pipe).map_err(|e| e.to_string())?;
    let status = send(&mut client, &Request::Ping).map_err(|e| e.to_string())?;
    match &status {
        Response::Pong { version, .. } => check_daemon_version(version, CLI_VERSION)?,
        Response::Error { code, message } => {
            return Err(format!(
                "daemon error during version check ({code:?}): {message}"
            ));
        }
        _ => return Err("unexpected response to Ping during version check".into()),
    }
    Ok((client, status))
}

pub(crate) fn run_legacy(cli: &Cli, order: &[LegacyFlag]) -> Result<(), String> {
    let (mut client, _) = connect_client(&cli.pipe)?;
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
    let map_err = |e: crate::service_mgr::ServiceMgrError| {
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

pub(crate) fn run_subcommand(cmd: Command, pipe: &str, json: bool) -> Result<(), String> {
    if let Command::Service { action } = cmd {
        return run_service_action(action, pipe, json);
    }

    let (mut client, status) = connect_client(pipe)?;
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
        Command::Status => match status {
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
        Command::Curve { action } => run_curve_action(&mut client, action, json)?,
    }
    Ok(())
}

fn run_curve_action(
    client: &mut PipeClient,
    action: CurveAction,
    json: bool,
) -> Result<(), String> {
    match action {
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
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use asus_fan_protocol::ErrorCode;

    struct FakeClient {
        id: u8,
    }

    fn make_pong(version: &str) -> Response {
        Response::Pong {
            version: version.to_string(),
            fan_count: 2,
            mock_mode: true,
            resume_policy: ResumePolicy::Auto,
        }
    }

    #[test]
    fn connect_client_returns_client_and_pong_when_version_matches() {
        let mut seen_pipe = None;
        let mut send_count = 0usize;
        let expected_status = make_pong(CLI_VERSION);

        let result = connect_client_with(
            r"\\.\pipe\test-pipe",
            |pipe: &str| {
                seen_pipe = Some(pipe.to_string());
                Ok::<_, String>(FakeClient { id: 1 })
            },
            |client: &mut FakeClient, req: &Request| {
                assert_eq!(req, &Request::Ping);
                send_count += 1;
                client.id = 99;
                Ok::<_, String>(expected_status.clone())
            },
        );

        let (client, status) = result.unwrap_or_else(|e| panic!("expected Ok, got Err({e})"));

        assert_eq!(seen_pipe.as_deref(), Some(r"\\.\pipe\test-pipe"));
        assert_eq!(send_count, 1);
        assert_eq!(client.id, 99);
        assert_eq!(status, expected_status);
    }

    #[test]
    fn connect_client_propagates_connect_error_without_sending() {
        let mut send_called = false;

        let result = connect_client_with(
            r"\\.\pipe\missing",
            |_pipe: &str| Err::<FakeClient, _>("pipe not found"),
            |_client: &mut FakeClient, _req: &Request| {
                send_called = true;
                Ok::<_, String>(make_pong(CLI_VERSION))
            },
        );

        assert_eq!(result.err().as_deref(), Some("pipe not found"));
        assert!(!send_called);
    }

    #[test]
    fn connect_client_propagates_send_error() {
        let result = connect_client_with(
            r"\\.\pipe\test-pipe",
            |_pipe: &str| Ok::<_, String>(FakeClient { id: 1 }),
            |_client: &mut FakeClient, req: &Request| {
                assert_eq!(req, &Request::Ping);
                Err::<Response, _>("broken pipe")
            },
        );

        assert_eq!(result.err().as_deref(), Some("broken pipe"));
    }

    #[test]
    fn connect_client_rejects_unexpected_response_variant() {
        let result = connect_client_with(
            r"\\.\pipe\test-pipe",
            |_pipe: &str| Ok::<_, String>(FakeClient { id: 1 }),
            |_client: &mut FakeClient, req: &Request| {
                assert_eq!(req, &Request::Ping);
                Ok::<_, String>(Response::Ok)
            },
        );

        assert_eq!(
            result.err().as_deref(),
            Some("unexpected response to Ping during version check")
        );
    }

    #[test]
    fn connect_client_propagates_daemon_error_response() {
        let result = connect_client_with(
            r"\\.\pipe\test-pipe",
            |_pipe: &str| Ok::<_, String>(FakeClient { id: 1 }),
            |_client: &mut FakeClient, req: &Request| {
                assert_eq!(req, &Request::Ping);
                Ok::<_, String>(Response::Error {
                    code: ErrorCode::DriverError,
                    message: "driver unavailable".into(),
                })
            },
        );

        assert_eq!(
            result.err().as_deref(),
            Some("daemon error during version check (DriverError): driver unavailable")
        );
    }

    #[test]
    fn connect_client_propagates_version_mismatch_with_correct_arg_order() {
        let bad_version = format!("{CLI_VERSION}-mismatch");

        let result = connect_client_with(
            r"\\.\pipe\test-pipe",
            |_pipe: &str| Ok::<_, String>(FakeClient { id: 1 }),
            |_client: &mut FakeClient, req: &Request| {
                assert_eq!(req, &Request::Ping);
                Ok::<_, String>(make_pong(&bad_version))
            },
        );

        let err = result.err().expect("expected version mismatch error");
        assert!(err.contains(&format!("daemon version (v{bad_version})")));
        assert!(err.contains(&format!("CLI version (v{CLI_VERSION})")));
    }

    #[test]
    fn connect_client_ignores_non_version_pong_metadata() {
        let pong = Response::Pong {
            version: CLI_VERSION.to_string(),
            fan_count: 0,
            mock_mode: false,
            resume_policy: ResumePolicy::Restore,
        };

        let result = connect_client_with(
            r"\\.\pipe\test-pipe",
            |_pipe: &str| Ok::<_, String>(FakeClient { id: 1 }),
            |_client: &mut FakeClient, _req: &Request| Ok::<_, String>(pong.clone()),
        );

        assert_eq!(result.ok().map(|(_, status)| status), Some(pong));
    }

    #[test]
    fn daemon_version_check_accepts_matching_and_rejects_mismatched_versions() {
        assert!(check_daemon_version(CLI_VERSION, CLI_VERSION).is_ok());
        assert!(check_daemon_version("0.4.0-beta", "0.4.0-beta").is_ok());

        let err = check_daemon_version("0.3.0", "0.4.0-beta").unwrap_err();
        assert!(err.contains("v0.3.0"), "{err}");
        assert!(err.contains("v0.4.0-beta"), "{err}");
        assert!(err.contains("matching version"), "{err}");
    }
}
