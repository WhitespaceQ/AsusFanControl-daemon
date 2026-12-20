use std::env;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::mem::zeroed;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::process;
use std::time::SystemTime;

use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
};

pub(crate) const DLL_NAME: &str = "AsusWinIO64.dll";
// Scopes DriverStore lookup strictly to amd64 `asussci2.inf` driver packages.
const DRIVER_DIR_PREFIX: &str = "asussci2.inf_amd64_";
const DRIVER_SUBDIR: &str = "ASUSSystemAnalysis";
const MAX_FALLBACK_DEPTH: usize = 6;
const MAX_TEMP_ATTEMPTS: u32 = 64;
const RESERVED_DEVICE_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL",
    "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Returns candidate paths for `AsusWinIO64.dll` in preference order:
/// 1. `DriverStore` matches (newest-first, deterministic path tie-break).
/// 2. `ProgramFiles` and `ProgramFiles(x86)` matches (newest-first, deterministic path tie-break).
///
/// `ProgramData` is intentionally excluded because default ACL inheritance under
/// `C:\ProgramData\ASUS` can allow standard users to plant files (CVE-2022-26438).
pub(crate) fn find_asus_winio64_candidates() -> Vec<PathBuf> {
    let mut candidates = find_in_driver_store();
    candidates.extend(find_in_asus_install_dirs());
    candidates
}

fn is_valid_dest_name(dest_name: &str) -> bool {
    if dest_name.is_empty()
        || dest_name.ends_with(['.', ' '])
        || dest_name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        || dest_name.chars().any(char::is_control)
    {
        return false;
    }
    let stem = dest_name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ');
    if RESERVED_DEVICE_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return false;
    }
    let mut components = Path::new(dest_name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    )
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn empty() -> Self {
        Self { path: None }
    }

    fn arm(&mut self, path: PathBuf) {
        self.path = Some(path);
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Copies the contents of an already-opened, verified handle `src` atomically
/// into `dest_dir.join(dest_name)` using a uniquely named temporary file.
pub(crate) fn copy_handle_to_dir(
    src: &mut File,
    dest_dir: &Path,
    dest_name: &str,
) -> io::Result<PathBuf> {
    if !is_valid_dest_name(dest_name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination file name must be a single normal file name",
        ));
    }

    src.seek(SeekFrom::Start(0))?;

    let pid = process::id();
    // Declare guard before `tmp_file` so reverse drop order closes the handle
    // before `TempFileGuard::drop` unlinks the temp file.
    let mut guard = TempFileGuard::empty();
    let (tmp_path, mut tmp_file) = create_unique_temp_file(dest_dir, dest_name, pid)?;
    guard.arm(tmp_path.clone());

    io::copy(src, &mut tmp_file)?;
    tmp_file.sync_all()?;
    drop(tmp_file);

    let dest_path = dest_dir.join(dest_name);
    rename_replacing_readonly(&tmp_path, &dest_path)?;
    guard.disarm();
    Ok(dest_path)
}

fn rename_replacing_readonly(tmp_path: &Path, dest_path: &Path) -> io::Result<()> {
    match fs::rename(tmp_path, dest_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            // Avoid following symlinks so we never modify a symlink target's
            // read-only bit. (A tiny race remains if `dest_path` is swapped to
            // a symlink before the retry restore `set_permissions` call.)
            let Ok(meta) = fs::symlink_metadata(dest_path) else {
                return Err(err);
            };
            if !meta.is_file() {
                return Err(err);
            }
            let mut perms = meta.permissions();
            if !perms.readonly() {
                return Err(err);
            }
            // Windows-only: clears FILE_ATTRIBUTE_READONLY so the atomic rename can
            // replace an existing read-only DLL; does not grant POSIX world-write bits.
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            if fs::set_permissions(dest_path, perms).is_err() {
                return Err(err);
            }
            match fs::rename(tmp_path, dest_path) {
                Ok(()) => Ok(()),
                Err(retry_err) => {
                    let mut restore = meta.permissions();
                    restore.set_readonly(true);
                    let _ = fs::set_permissions(dest_path, restore);
                    Err(retry_err)
                }
            }
        }
        Err(err) => Err(err),
    }
}

fn create_unique_temp_file(
    dest_dir: &Path,
    dest_name: &str,
    pid: u32,
) -> io::Result<(PathBuf, File)> {
    for attempt in 0..MAX_TEMP_ATTEMPTS {
        let tmp_path = dest_dir.join(format!(".{dest_name}.{pid}.{attempt}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => return Ok((tmp_path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create a unique temporary file in destination directory",
    ))
}

fn file_identity(file: &File) -> io::Result<(u32, u32, u32)> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &raw mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

/// Returns `Ok(true)` if `src` and `dest_path` refer to the same underlying file
/// (including across NTFS hard links). Returns `Ok(false)` if `dest_path` does not exist.
pub(crate) fn same_file_identity(src: &File, dest_path: &Path) -> io::Result<bool> {
    let dest = match File::open(dest_path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    Ok(file_identity(src)? == file_identity(&dest)?)
}

fn windows_dir() -> PathBuf {
    env::var_os("SystemRoot")
        .or_else(|| env::var_os("windir"))
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
}

fn push_candidate(out: &mut Vec<(SystemTime, PathBuf)>, candidate: PathBuf, meta: &Metadata) {
    if !meta.is_file() {
        return;
    }
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    out.push((modified, candidate));
}

fn sort_and_strip(mut entries: Vec<(SystemTime, PathBuf)>) -> Vec<PathBuf> {
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    entries.into_iter().map(|(_, path)| path).collect()
}

/// `%SystemRoot%\System32\DriverStore\FileRepository\asussci2.inf_amd64_*\ASUSSystemAnalysis\AsusWinIO64.dll`
fn find_in_driver_store() -> Vec<PathBuf> {
    let store = windows_dir()
        .join("System32")
        .join("DriverStore")
        .join("FileRepository");

    let Ok(dir_entries) = fs::read_dir(&store) else {
        return Vec::new();
    };

    let mut matches = Vec::new();
    for entry in dir_entries.flatten() {
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();
        if !matches_driver_dir_prefix(&name) {
            continue;
        }
        let candidate = entry.path().join(DRIVER_SUBDIR).join(DLL_NAME);
        if let Ok(meta) = fs::metadata(&candidate) {
            push_candidate(&mut matches, candidate, &meta);
        }
    }
    sort_and_strip(matches)
}

/// Fallback: bounded recursive search under `%ProgramFiles%\ASUS` and `%ProgramFiles(x86)%\ASUS`.
fn find_in_asus_install_dirs() -> Vec<PathBuf> {
    let mut matches = Vec::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(root) = env::var_os(var) {
            walk(&PathBuf::from(root).join("ASUS"), 0, &mut matches);
        }
    }
    sort_and_strip(matches)
}

fn matches_driver_dir_prefix(name: &str) -> bool {
    name.get(..DRIVER_DIR_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(DRIVER_DIR_PREFIX))
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<(SystemTime, PathBuf)>) {
    if depth > MAX_FALLBACK_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // `DirEntry::metadata` does not traverse symlinks/junctions and avoids an
        // extra syscall on Windows compared with calling `fs::metadata` separately.
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_dir() {
            walk(&entry.path(), depth + 1, out);
        } else if ft.is_file()
            && entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(DLL_NAME)
        {
            push_candidate(out, entry.path(), &meta);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::ops::Deref;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    struct TestTempDir(PathBuf);

    impl Deref for TestTempDir {
        type Target = Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_temp_dir(label: &str) -> TestTempDir {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "asus-fan-cli-finder-test-{}-{}-{id}",
            process::id(),
            label
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        TestTempDir(dir)
    }

    #[test]
    fn validates_dest_name_as_single_normal_component() {
        assert!(is_valid_dest_name(DLL_NAME));
        assert!(is_valid_dest_name("console.dll"));
        assert!(!is_valid_dest_name(""));
        assert!(!is_valid_dest_name("."));
        assert!(!is_valid_dest_name(".."));
        assert!(!is_valid_dest_name("sub/AsusWinIO64.dll"));
        assert!(!is_valid_dest_name(r"sub\AsusWinIO64.dll"));
        assert!(!is_valid_dest_name(r"\AsusWinIO64.dll"));
        assert!(!is_valid_dest_name("C:AsusWinIO64.dll"));
        assert!(!is_valid_dest_name("foo:stream"));
        assert!(!is_valid_dest_name("foo\0bar"));
        assert!(!is_valid_dest_name("foo\nbar"));
        assert!(!is_valid_dest_name("foo<bar>.dll"));
        assert!(!is_valid_dest_name("foo."));
        assert!(!is_valid_dest_name("foo "));
        assert!(!is_valid_dest_name("CON"));
        assert!(!is_valid_dest_name("nul"));
        assert!(!is_valid_dest_name("com1.dll"));
        assert!(!is_valid_dest_name("lpt9.dll"));
        assert!(!is_valid_dest_name("CON .dll"));
    }

    #[test]
    fn matches_driver_dir_prefix_handles_case_short_and_utf8() {
        assert!(matches_driver_dir_prefix("asussci2.inf_amd64_abc123"));
        assert!(matches_driver_dir_prefix("ASUSSCI2.INF_AMD64_abc123"));
        assert!(!matches_driver_dir_prefix(""));
        assert!(!matches_driver_dir_prefix("asussci2.inf_"));
        assert!(!matches_driver_dir_prefix("asussci2.inf_arm64_abc123"));
        // Multi-byte UTF-8 straddling byte index 19 (DRIVER_DIR_PREFIX.len()).
        assert!(!matches_driver_dir_prefix("asussci2.inf_amd64é"));
    }

    #[test]
    fn sort_and_strip_orders_newest_first_then_by_path() {
        let older = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let newer = SystemTime::UNIX_EPOCH + Duration::from_secs(20);
        let sorted = sort_and_strip(vec![
            (older, PathBuf::from(r"C:\b.dll")),
            (newer, PathBuf::from(r"C:\z.dll")),
            (newer, PathBuf::from(r"C:\a.dll")),
        ]);
        assert_eq!(
            sorted,
            vec![
                PathBuf::from(r"C:\a.dll"),
                PathBuf::from(r"C:\z.dll"),
                PathBuf::from(r"C:\b.dll"),
            ]
        );
    }

    #[test]
    fn copy_handle_to_dir_rewinds_replaces_and_leaves_no_temp() {
        let src_dir = make_temp_dir("copy-src");
        let dst_dir = make_temp_dir("copy-dst");
        let src_path = src_dir.join("asuswinio64.dll");
        let existing_dst = dst_dir.join(DLL_NAME);

        fs::write(&src_path, b"new-dll-payload").expect("write src");
        fs::write(&existing_dst, b"old-content").expect("write dst");

        let mut src_file = File::open(&src_path).expect("open src");
        src_file.seek(SeekFrom::End(0)).expect("seek end");

        let copied = copy_handle_to_dir(&mut src_file, &dst_dir, DLL_NAME).expect("copy");
        assert_eq!(copied, existing_dst);
        assert_eq!(fs::read(&copied).expect("read dst"), b"new-dll-payload");

        let entries: Vec<_> = fs::read_dir(&*dst_dir)
            .expect("read dst_dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from(DLL_NAME)]);
    }

    #[test]
    fn copy_handle_to_dir_rejects_invalid_dest_name() {
        let dir = make_temp_dir("invalid-name");
        let src_path = dir.join("src.dll");
        fs::write(&src_path, b"abc").expect("write src");
        let mut src_file = File::open(&src_path).expect("open src");

        let err = copy_handle_to_dir(&mut src_file, &dir, r"..\escape.dll").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn copy_handle_to_dir_replaces_readonly_destination() {
        let dir = make_temp_dir("readonly");
        let src_path = dir.join("src.dll");
        let dst_path = dir.join(DLL_NAME);
        fs::write(&src_path, b"updated").expect("write src");
        fs::write(&dst_path, b"readonly-old").expect("write dst");

        let mut perms = fs::metadata(&dst_path).expect("meta").permissions();
        perms.set_readonly(true);
        fs::set_permissions(&dst_path, perms).expect("set readonly");

        let mut src_file = File::open(&src_path).expect("open src");
        let copied = copy_handle_to_dir(&mut src_file, &dir, DLL_NAME).expect("replace readonly");
        assert_eq!(fs::read(&copied).expect("read dst"), b"updated");
    }

    #[test]
    fn same_file_identity_handles_missing_hardlink_and_distinct_copy() {
        let dir = make_temp_dir("identity");
        let src_path = dir.join("src.dll");
        let link_path = dir.join("hardlink.dll");
        let copy_path = dir.join("copy.dll");
        let missing_path = dir.join("missing.dll");

        let mut f = File::create(&src_path).expect("create src");
        f.write_all(b"same-bytes").expect("write src");
        f.sync_all().expect("sync src");
        drop(f);

        fs::hard_link(&src_path, &link_path).expect("create hard link");
        fs::copy(&src_path, &copy_path).expect("copy file");

        let src_file = File::open(&src_path).expect("open src");
        assert!(!same_file_identity(&src_file, &missing_path).expect("missing"));
        assert!(same_file_identity(&src_file, &src_path).expect("same path"));
        assert!(same_file_identity(&src_file, &link_path).expect("hard link"));
        assert!(!same_file_identity(&src_file, &copy_path).expect("distinct copy"));
    }
}
