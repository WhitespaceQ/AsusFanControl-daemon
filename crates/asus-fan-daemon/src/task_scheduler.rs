use std::borrow::Cow;
use std::env;
use std::error::Error;
use std::fmt::{self, Write as _};
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, LookupAccountSidW, PSID, SID_NAME_USE, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};

const CLI_BINARY_NAME: &str = "asus-fan-cli.exe";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_TASK_PATH_CHARS: usize = 260;
const MAX_COMMAND_FIELD_UTF16_UNITS: usize = 32_767;
const MAX_WIN_PATH_UTF16_UNITS: usize = 260;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub(crate) enum TaskSchedulerError {
    Io(io::Error),
    InvalidInput(String),
    InvalidEnvironment(String),
    InvalidOutput(String),
    CommandFailed {
        program: &'static str,
        status: Option<i32>,
        stderr: String,
        stdout: String,
    },
}

impl fmt::Display for TaskSchedulerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::InvalidEnvironment(msg) => write!(f, "invalid environment: {msg}"),
            Self::InvalidOutput(msg) => write!(f, "invalid command output: {msg}"),
            Self::CommandFailed {
                program,
                status,
                stderr,
                stdout,
            } => write!(
                f,
                "{program} failed (exit={status:?}); stderr={stderr:?}; stdout={stdout:?}"
            ),
        }
    }
}

impl Error for TaskSchedulerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct LocalMemGuard(*mut u16);

impl Drop for LocalMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                LocalFree(self.0.cast());
            }
        }
    }
}

/// Creates or replaces the `\Set fan {fan_index} curve at start-up` Windows scheduled task.
///
/// Formats `fan_index`, `temps`, and `percents` into `<Arguments>` (`$FUNCTION_ARGS$`)
/// after XML validation and escaping, targeting the sibling `asus-fan-cli.exe` binary.
pub(crate) fn create_or_edit_task_scheduler<const N: usize>(
    fan_index: u8,
    temps: [u8; N],
    percents: [u8; N],
) -> Result<(), TaskSchedulerError> {
    if N == 0 {
        return Err(TaskSchedulerError::InvalidInput(
            "curve arrays must not be empty".to_string(),
        ));
    }

    let task_uri = format!(r"\Set fan {fan_index} curve at start-up");
    let task_delay = 5u8.saturating_add(fan_index).to_string();

    let command_args = format_curve_args(fan_index, &temps, &percents);
    let arguments = validate_and_escape_xml_text(&command_args, "command_args", false)?;

    let exe_path = resolve_cli_exe()?;
    let exe_utf8 = exe_path.to_str().ok_or_else(|| {
        TaskSchedulerError::InvalidEnvironment("CLI executable path is not valid UTF-8".to_string())
    })?;
    let exe_normalized = normalize_windows_exe_path(exe_utf8);
    if exe_normalized.chars().count() > MAX_TASK_PATH_CHARS {
        return Err(TaskSchedulerError::InvalidEnvironment(format!(
            "executable path exceeds Task Scheduler pathType limit of {MAX_TASK_PATH_CHARS} characters"
        )));
    }
    let command = validate_and_escape_xml_text(&exe_normalized, "command", false)?;

    let sep_units = usize::from(!command_args.is_empty());
    let combined_utf16_len = exe_normalized
        .encode_utf16()
        .count()
        .saturating_add(sep_units)
        .saturating_add(command_args.encode_utf16().count())
        .saturating_add(1);
    if combined_utf16_len > MAX_COMMAND_FIELD_UTF16_UNITS {
        return Err(TaskSchedulerError::InvalidInput(format!(
            "command line (including terminating NUL) exceeds {MAX_COMMAND_FIELD_UTF16_UNITS} UTF-16 code units"
        )));
    }

    let (author_raw, sid_raw) = query_current_user_and_sid()?;
    let author = validate_and_escape_xml_text(&author_raw, "author", false)?;
    validate_sid(&sid_raw)?;
    let user_id = validate_and_escape_xml_text(&sid_raw, "user_id", false)?;

    let date = format_utc_iso8601_now()?;
    let xml = build_task_xml(
        &task_uri,
        &task_delay,
        &date,
        &author,
        &user_id,
        &command,
        &arguments,
    );
    let xml_utf16le = encode_utf16le_with_bom(&xml);

    let temp_file = write_unique_temp_xml(&xml_utf16le)?;
    register_task_xml(&task_uri, &temp_file.0)
}

fn resolve_cli_exe() -> Result<PathBuf, TaskSchedulerError> {
    let daemon_exe = env::current_exe().map_err(TaskSchedulerError::Io)?;
    let exe_dir = daemon_exe.parent().ok_or_else(|| {
        TaskSchedulerError::InvalidEnvironment(format!(
            "current executable has no parent directory: {}",
            daemon_exe.display()
        ))
    })?;

    let cli_exe = exe_dir.join(CLI_BINARY_NAME);
    if !cli_exe.is_file() {
        return Err(TaskSchedulerError::InvalidEnvironment(format!(
            "sibling CLI binary not found at {}",
            cli_exe.display()
        )));
    }
    Ok(cli_exe)
}

fn format_curve_args(fan_index: u8, temps: &[u8], percents: &[u8]) -> String {
    let temps_csv = join_u8_csv(temps);
    let percents_csv = join_u8_csv(percents);
    format!("curve set {fan_index} {temps_csv} {percents_csv} --allow-unsafe-value")
}

fn join_u8_csv(values: &[u8]) -> String {
    let mut out = String::with_capacity(values.len().saturating_mul(4));
    for (i, val) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{val}");
    }
    out
}

fn system32_exe(exe_name: &str) -> Result<PathBuf, TaskSchedulerError> {
    let root = env::var_os("SystemRoot")
        .or_else(|| env::var_os("WINDIR"))
        .ok_or_else(|| {
            TaskSchedulerError::InvalidEnvironment(
                "neither SystemRoot nor WINDIR environment variable is set".to_string(),
            )
        })?;
    let root_path = PathBuf::from(root);
    if !root_path.is_absolute() {
        return Err(TaskSchedulerError::InvalidEnvironment(format!(
            "SystemRoot/WINDIR is not an absolute path: {}",
            root_path.display()
        )));
    }
    #[cfg(target_pointer_width = "32")]
    {
        let sysnative = root_path.join("Sysnative").join(exe_name);
        if sysnative.exists() {
            return Ok(sysnative);
        }
    }
    Ok(root_path.join("System32").join(exe_name))
}

fn query_current_user_and_sid() -> Result<(String, String), TaskSchedulerError> {
    let session_id = unsafe { WTSGetActiveConsoleSessionId() };
    if session_id == u32::MAX {
        return Err(TaskSchedulerError::InvalidEnvironment(
            "no active console session (WTSGetActiveConsoleSessionId returned 0xFFFFFFFF)"
                .to_string(),
        ));
    }

    let mut raw_token: HANDLE = ptr::null_mut();
    let ok = unsafe { WTSQueryUserToken(session_id, &mut raw_token) };
    if ok == 0 {
        return Err(TaskSchedulerError::Io(io::Error::last_os_error()));
    }
    let token = HandleGuard(raw_token);

    // First call: determine required buffer size for TokenUser.
    let mut needed: u32 = 0;
    let first = unsafe { GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut needed) };
    if first != 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
    {
        return Err(TaskSchedulerError::Io(io::Error::last_os_error()));
    }

    let mut buf = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
    let second = unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if second == 0 {
        return Err(TaskSchedulerError::Io(io::Error::last_os_error()));
    }

    let token_user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let sid_ptr: PSID = token_user.User.Sid;

    let sid = sid_to_string(sid_ptr)?;
    let author = sid_to_account_name(sid_ptr).unwrap_or_else(|_| sid.clone());
    Ok((author, sid))
}

fn sid_to_string(sid: PSID) -> Result<String, TaskSchedulerError> {
    let mut wide_ptr: *mut u16 = ptr::null_mut();
    let ok = unsafe { ConvertSidToStringSidW(sid, &mut wide_ptr) };
    if ok == 0 || wide_ptr.is_null() {
        return Err(TaskSchedulerError::Io(io::Error::last_os_error()));
    }
    let _guard = LocalMemGuard(wide_ptr);

    let mut len = 0usize;
    unsafe {
        while *wide_ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(wide_ptr, len);
        String::from_utf16(slice).map_err(|e| {
            TaskSchedulerError::InvalidOutput(format!(
                "ConvertSidToStringSidW returned invalid UTF-16: {e}"
            ))
        })
    }
}

fn sid_to_account_name(sid: PSID) -> Result<String, TaskSchedulerError> {
    let mut name_len: u32 = 0;
    let mut domain_len: u32 = 0;
    let mut sid_use: SID_NAME_USE = 0;

    let first = unsafe {
        LookupAccountSidW(
            ptr::null(),
            sid,
            ptr::null_mut(),
            &mut name_len,
            ptr::null_mut(),
            &mut domain_len,
            &mut sid_use,
        )
    };
    if first != 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
    {
        return Err(TaskSchedulerError::Io(io::Error::last_os_error()));
    }

    let mut name_buf = vec![0u16; name_len as usize];
    let mut domain_buf = vec![0u16; domain_len as usize];

    let ok = unsafe {
        LookupAccountSidW(
            ptr::null(),
            sid,
            name_buf.as_mut_ptr(),
            &mut name_len,
            domain_buf.as_mut_ptr(),
            &mut domain_len,
            &mut sid_use,
        )
    };
    if ok == 0 {
        return Err(TaskSchedulerError::Io(io::Error::last_os_error()));
    }

    let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
    let domain = String::from_utf16_lossy(&domain_buf[..domain_len as usize]);
    if domain.is_empty() {
        Ok(name)
    } else {
        Ok(format!(r"{domain}\{name}"))
    }
}

fn validate_sid(sid: &str) -> Result<(), TaskSchedulerError> {
    let rest = sid.strip_prefix("S-").ok_or_else(|| {
        TaskSchedulerError::InvalidOutput(format!("SID does not start with 'S-': {sid:?}"))
    })?;

    // Revision + identifier authority + 1..=15 sub-authorities => 3..=17 segments.
    let segments: Vec<&str> = rest.split('-').collect();
    if !(3..=17).contains(&segments.len()) {
        return Err(TaskSchedulerError::InvalidOutput(format!(
            "SID segment count out of bounds ({}): {sid:?}",
            segments.len()
        )));
    }

    for seg in &segments {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return Err(TaskSchedulerError::InvalidOutput(format!(
                "SID contains empty or non-digit segment: {sid:?}"
            )));
        }
        if seg.len() > 1 && seg.starts_with('0') {
            return Err(TaskSchedulerError::InvalidOutput(format!(
                "SID contains leading zero segment: {sid:?}"
            )));
        }
    }

    if segments[0] != "1" {
        return Err(TaskSchedulerError::InvalidOutput(format!(
            "unexpected SID revision '{}': {sid:?}",
            segments[0]
        )));
    }

    let authority: u64 = segments[1].parse().map_err(|_| {
        TaskSchedulerError::InvalidOutput(format!("SID identifier authority overflow: {sid:?}"))
    })?;
    if authority > (1u64 << 48) - 1 {
        return Err(TaskSchedulerError::InvalidOutput(format!(
            "SID identifier authority exceeds 48 bits: {sid:?}"
        )));
    }

    for sub in &segments[2..] {
        sub.parse::<u32>().map_err(|_| {
            TaskSchedulerError::InvalidOutput(format!("SID sub-authority exceeds u32: {sid:?}"))
        })?;
    }

    Ok(())
}

fn normalize_windows_exe_path(path: &str) -> Cow<'_, str> {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return Cow::Borrowed(path);
    };
    let bytes = rest.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2] == b'\\'
        && rest.encode_utf16().count() < MAX_WIN_PATH_UTF16_UNITS
    {
        return Cow::Borrowed(rest);
    }
    if let Some(unc_rest) = rest.strip_prefix(r"UNC\") {
        let candidate = format!(r"\\{unc_rest}");
        if candidate.encode_utf16().count() < MAX_WIN_PATH_UTF16_UNITS {
            return Cow::Owned(candidate);
        }
    }
    Cow::Borrowed(path)
}

fn validate_and_escape_xml_text(
    value: &str,
    field: &str,
    allow_empty: bool,
) -> Result<String, TaskSchedulerError> {
    if !allow_empty && value.is_empty() {
        return Err(TaskSchedulerError::InvalidInput(format!(
            "{field} must not be empty"
        )));
    }

    if value.encode_utf16().count() > MAX_COMMAND_FIELD_UTF16_UNITS {
        return Err(TaskSchedulerError::InvalidInput(format!(
            "{field} exceeds {MAX_COMMAND_FIELD_UTF16_UNITS} UTF-16 code units"
        )));
    }

    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(
            ch,
            '\u{0000}'..='\u{001F}' | '\u{007F}'..='\u{009F}' | '\u{FFFE}' | '\u{FFFF}'
        ) {
            return Err(TaskSchedulerError::InvalidInput(format!(
                "{field} contains disallowed control or non-XML character: U+{:04X}",
                u32::from(ch)
            )));
        }
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }

    Ok(escaped)
}

fn format_utc_iso8601_now() -> Result<String, TaskSchedulerError> {
    let dur = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| {
        TaskSchedulerError::InvalidOutput(format!("system clock before Unix epoch: {e}"))
    })?;

    let total_secs = dur.as_secs();
    let days = total_secs / 86_400;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let hundred_ns = dur.subsec_nanos() / 100;

    // Civil date conversion for non-negative Unix days (Howard Hinnant's civil_from_days).
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + u64::from(month <= 2);

    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{hundred_ns:07}Z"
    ))
}

fn build_task_xml(
    task_uri: &str,
    task_delay: &str,
    date: &str,
    author: &str,
    user_id: &str,
    command: &str,
    arguments: &str,
) -> String {
    let raw = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Date>{date}</Date>
    <Author>{author}</Author>
    <URI>{task_uri}</URI>
  </RegistrationInfo>
  <Triggers>
    <BootTrigger>
      <Enabled>true</Enabled>
      <Delay>PT{task_delay}M</Delay>
    </BootTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user_id}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>true</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>true</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT1H</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{arguments}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    );
    raw.replace("\r\n", "\n").replace('\n', "\r\n")
}

fn encode_utf16le_with_bom(s: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2usize.saturating_add(s.len().saturating_mul(2)));
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in s.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn write_unique_temp_xml(bytes: &[u8]) -> Result<TempFileGuard, TaskSchedulerError> {
    let temp_dir = env::temp_dir();
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| {
            TaskSchedulerError::InvalidOutput(format!("system clock before Unix epoch: {e}"))
        })?
        .as_nanos();

    for attempt in 0..16u32 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let filename = format!("task-scheduler-{pid}-{nanos}-{seq}-{attempt}.xml");
        let path = temp_dir.join(filename);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let guard = TempFileGuard(path);
                file.write_all(bytes).map_err(TaskSchedulerError::Io)?;
                file.flush().map_err(TaskSchedulerError::Io)?;
                drop(file);
                return Ok(guard);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(TaskSchedulerError::Io(e)),
        }
    }

    Err(TaskSchedulerError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique temporary XML file after 16 attempts",
    )))
}

fn register_task_xml(task_uri: &str, xml_path: &Path) -> Result<(), TaskSchedulerError> {
    let schtasks_path = system32_exe("schtasks.exe")?;
    let output = Command::new(&schtasks_path)
        .args(["/Create", "/TN", task_uri, "/XML"])
        .arg(xml_path)
        .arg("/F")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(TaskSchedulerError::Io)?;

    if !output.status.success() {
        return Err(TaskSchedulerError::CommandFailed {
            program: "schtasks.exe",
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            stdout: String::from_utf8_lossy(&output.stdout).trim().to_string(),
        });
    }

    Ok(())
}
