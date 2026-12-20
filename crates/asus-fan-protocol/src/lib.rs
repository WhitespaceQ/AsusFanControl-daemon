use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fmt;
use std::io::{self, BufRead, Write};
use std::str::FromStr;
use thiserror::Error;

pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\AsusFanControl";
pub const SERVICE_NAME: &str = "AsusFanControlService";
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumePolicy {
    /// Safe default: reset fans to BIOS/EC automatic mode before sleep and leave them in auto after wake.
    #[default]
    Auto,
    /// Opt-in: re-initialize driver + pulse auto on wake, then restore pre-sleep manual fan speeds.
    Restore,
}

impl fmt::Display for ResumePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResumePolicy::Auto => f.write_str("auto"),
            ResumePolicy::Restore => f.write_str("restore"),
        }
    }
}

impl FromStr for ResumePolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(ResumePolicy::Auto),
            "restore" => Ok(ResumePolicy::Restore),
            _ => Err(format!(
                "invalid resume policy `{s}` (expected `auto` or `restore`)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Ping,
    GetFanCount,
    GetFanSpeed {
        fan_index: u8,
    },
    GetFanSpeeds,
    SetFanSpeed {
        fan_index: u8,
        percent: u8,
    },
    SetFanSpeeds {
        percent: u8,
    },
    GetCpuTemp,
    GetFanCurve {
        fan_index: u8,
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

impl Request {
    pub fn validate(&self) -> Result<(), (ErrorCode, String)> {
        match self {
            Request::SetFanSpeed { percent, .. } | Request::SetFanSpeeds { percent } => {
                if *percent > 100 {
                    return Err((
                        ErrorCode::InvalidArgument,
                        format!("fan speed percent {percent} is out of range (must be 0..=100)"),
                    ));
                }
            }
            Request::SetFanCurve {
                temps, percents, ..
            } => {
                if temps.windows(2).any(|w| w[1] <= w[0]) {
                    return Err((
                        ErrorCode::InvalidArgument,
                        "curve temps must be strictly increasing".into(),
                    ));
                }
                if let Some(&percent) = percents.iter().find(|&&p| p > 100) {
                    return Err((
                        ErrorCode::InvalidArgument,
                        format!("fan speed percent {percent} is out of range (must be 0..=100)"),
                    ));
                }
            }
            Request::Ping
            | Request::GetFanCount
            | Request::GetFanSpeed { .. }
            | Request::GetFanSpeeds
            | Request::GetFanCurve { .. }
            | Request::SetFanCurveEnabled { .. }
            | Request::GetCpuTemp => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArgument,
    InvalidFanIndex,
    DriverError,
    InternalError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Pong {
        version: String,
        fan_count: i32,
        mock_mode: bool,
        #[serde(default)]
        resume_policy: ResumePolicy,
    },
    FanCount {
        count: i32,
    },
    FanSpeed {
        fan_index: u8,
        rpm: i32,
    },
    FanSpeeds {
        rpms: Vec<i32>,
    },
    Ok,
    CpuTemp {
        temp: u64,
    },
    FanCurve {
        fan_index: u8,
        temps: [u8; 8],
        percents: [u8; 8],
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("message exceeded maximum allowed size of {0} bytes")]
    MessageTooLarge(usize),
    #[error("unexpected EOF while reading message")]
    UnexpectedEof,
}

pub fn write_message<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<(), ProtocolError> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()?;
    Ok(())
}

pub fn read_message<R: BufRead, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<T>, ProtocolError> {
    let mut buf = Vec::new();
    let mut total = 0usize;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if total == 0 {
                return Ok(None);
            }
            return Err(ProtocolError::UnexpectedEof);
        }

        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > MAX_MESSAGE_BYTES {
                return Err(ProtocolError::MessageTooLarge(MAX_MESSAGE_BYTES));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(take);
            break;
        } else {
            let len = available.len();
            if total + len > MAX_MESSAGE_BYTES {
                return Err(ProtocolError::MessageTooLarge(MAX_MESSAGE_BYTES));
            }
            buf.extend_from_slice(available);
            total += len;
            reader.consume(len);
        }
    }

    if buf.ends_with(b"\r") {
        buf.pop();
    }

    let parsed = serde_json::from_slice(&buf)?;
    Ok(Some(parsed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn roundtrip_requests_and_responses() {
        let reqs = vec![
            Request::Ping,
            Request::GetFanCount,
            Request::GetFanSpeed { fan_index: 1 },
            Request::GetFanSpeeds,
            Request::SetFanSpeed {
                fan_index: 0,
                percent: 75,
            },
            Request::SetFanSpeeds { percent: 0 },
            Request::GetCpuTemp,
            Request::GetFanCurve { fan_index: 0 },
            Request::SetFanCurve {
                fan_index: 0,
                temps: [30, 45, 55, 65, 75, 82, 90, 100],
                percents: [0, 15, 30, 45, 60, 75, 90, 100],
            },
            Request::SetFanCurveEnabled {
                fan_index: 0,
                enabled: true,
            },
        ];

        let mut wire = Vec::new();
        for req in &reqs {
            write_message(&mut wire, req).unwrap();
        }

        let mut cursor = Cursor::new(wire);
        let mut decoded = Vec::new();
        while let Some(req) = read_message::<_, Request>(&mut cursor).unwrap() {
            decoded.push(req);
        }
        assert_eq!(reqs, decoded);

        let resps = vec![
            Response::Pong {
                version: "0.1.0".into(),
                fan_count: 2,
                mock_mode: true,
                resume_policy: ResumePolicy::Auto,
            },
            Response::FanCount { count: 2 },
            Response::FanSpeed {
                fan_index: 0,
                rpm: 2400,
            },
            Response::FanSpeeds {
                rpms: vec![2400, 2600],
            },
            Response::Ok,
            Response::CpuTemp { temp: 54 },
            Response::FanCurve {
                fan_index: 0,
                temps: [30, 45, 55, 65, 75, 82, 90, 100],
                percents: [0, 15, 30, 45, 60, 75, 90, 100],
            },
            Response::Error {
                code: ErrorCode::InvalidFanIndex,
                message: "bad fan".into(),
            },
        ];

        let mut wire = Vec::new();
        for resp in &resps {
            write_message(&mut wire, resp).unwrap();
        }

        let mut cursor = Cursor::new(wire);
        let mut decoded = Vec::new();
        while let Some(resp) = read_message::<_, Response>(&mut cursor).unwrap() {
            decoded.push(resp);
        }
        assert_eq!(resps, decoded);
    }

    #[test]
    fn rejects_invalid_percent() {
        assert!(
            Request::SetFanSpeed {
                fan_index: 0,
                percent: 100
            }
            .validate()
            .is_ok()
        );

        let err = Request::SetFanSpeed {
            fan_index: 0,
            percent: 101,
        }
        .validate()
        .unwrap_err();
        assert_eq!(err.0, ErrorCode::InvalidArgument);

        let err = Request::SetFanSpeeds { percent: 255 }
            .validate()
            .unwrap_err();
        assert_eq!(err.0, ErrorCode::InvalidArgument);
    }

    #[test]
    fn validates_fan_curve() {
        let valid = Request::SetFanCurve {
            fan_index: 0,
            temps: [30, 45, 55, 65, 75, 82, 90, 100],
            percents: [0, 15, 30, 45, 60, 75, 90, 100],
        };
        assert!(valid.validate().is_ok());

        let non_increasing = Request::SetFanCurve {
            fan_index: 0,
            temps: [40, 40, 55, 65, 75, 82, 90, 100],
            percents: [0, 15, 30, 45, 60, 75, 90, 100],
        };
        assert_eq!(
            non_increasing.validate().unwrap_err(),
            (
                ErrorCode::InvalidArgument,
                "curve temps must be strictly increasing".into()
            )
        );

        let bad_percent = Request::SetFanCurve {
            fan_index: 0,
            temps: [30, 45, 55, 65, 75, 82, 90, 100],
            percents: [0, 15, 30, 45, 60, 75, 90, 101],
        };
        assert_eq!(
            bad_percent.validate().unwrap_err().0,
            ErrorCode::InvalidArgument
        );

        let mut bad_len = Cursor::new(
            b"{\"type\":\"set_fan_curve\",\"fan_index\":0,\"temps\":[30,45],\"percents\":[0,15]}\n"
                .to_vec(),
        );
        assert!(matches!(
            read_message::<_, Request>(&mut bad_len).unwrap_err(),
            ProtocolError::Json(_)
        ));
    }

    #[test]
    fn rejects_oversized_message() {
        let huge = vec![b'a'; MAX_MESSAGE_BYTES + 10];
        let mut cursor = Cursor::new(huge);
        let err = read_message::<_, Request>(&mut cursor).unwrap_err();
        assert!(matches!(err, ProtocolError::MessageTooLarge(_)));
    }

    #[test]
    fn parses_resume_policy_case_insensitively_and_rejects_unknown_values() {
        assert_eq!("auto".parse::<ResumePolicy>().unwrap(), ResumePolicy::Auto);
        assert_eq!("AUTO".parse::<ResumePolicy>().unwrap(), ResumePolicy::Auto);
        assert_eq!(
            "restore".parse::<ResumePolicy>().unwrap(),
            ResumePolicy::Restore
        );
        assert_eq!(
            "Restore".parse::<ResumePolicy>().unwrap(),
            ResumePolicy::Restore
        );
        assert!(" restore ".parse::<ResumePolicy>().is_err());
        assert!("".parse::<ResumePolicy>().is_err());
        assert!("invalid".parse::<ResumePolicy>().is_err());
    }

    #[test]
    fn reads_crlf_messages_and_rejects_unterminated_frames() {
        let mut crlf = Cursor::new(b"{\"type\":\"ping\"}\r\n".to_vec());
        assert_eq!(
            read_message::<_, Request>(&mut crlf).unwrap(),
            Some(Request::Ping)
        );
        assert_eq!(read_message::<_, Request>(&mut crlf).unwrap(), None);

        let mut unterminated = Cursor::new(b"{\"type\":\"ping\"}".to_vec());
        assert!(matches!(
            read_message::<_, Request>(&mut unterminated).unwrap_err(),
            ProtocolError::UnexpectedEof
        ));
    }
}
