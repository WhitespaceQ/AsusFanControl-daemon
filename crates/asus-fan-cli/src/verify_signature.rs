use core::ffi::c_void;
use core::mem::DropGuard;
use std::fs::{File, OpenOptions};
use std::io;
use std::iter::once;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::null_mut;

use thiserror::Error;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_NAME_ATTR_TYPE, CertGetNameStringW,
};
use windows_sys::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_FILE_INFO, WTD_CHOICE_FILE,
    WTD_DISABLE_MD2_MD4, WTD_REVOKE_WHOLECHAIN, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY,
    WTD_UI_NONE, WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain,
    WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

const MAX_ATTR_WCHARS: u32 = 4096;

/// Expected Subject RDNs for `ASUSTeK COMPUTER INC.`.
/// Each OID is a NUL-terminated ASCII string passed to `CertGetNameStringW`.
///
/// Scope and trade-offs:
/// - `CertGetNameStringW` checks only the first RDN matching each OID.
/// - Checking `CN`, `O`, and `C` without `SERIALNUMBER` (`23638777`), `2.5.4.15`,
///   or `1.3.6.1.4.1.311.60.2.1.3` stays compatible with Non-EV certificates and
///   relies on CA organization validation.
/// - Thumbprint, validity dates, issuer CA, `L`, and `S` are intentionally not
///   pinned so certificate renewals continue to pass.
/// - Any other DLL signed by `ASUSTeK COMPUTER INC.` also satisfies `CN`/`O`/`C`;
///   `service_mgr` checks a local DLL beside the daemon first (failing fast if
///   present and invalid), so ensure the daemon directory is admin-controlled.
const EXPECTED_SUBJECT_ATTRS: &[(&str, &[u8], &str)] = &[
    ("CN", b"2.5.4.3\0", "ASUSTeK COMPUTER INC."),
    ("O", b"2.5.4.10\0", "ASUSTeK COMPUTER INC."),
    ("C", b"2.5.4.6\0", "TW"),
];

#[derive(Debug, Error)]
pub enum SignatureError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("WinVerifyTrust failed with status 0x{status:08X}")]
    WinVerifyTrust { status: i32 },
    #[error("missing signer certificate data")]
    MissingSignerData,
    #[error("missing signer certificate attribute: {field}")]
    MissingSignerAttribute { field: &'static str },
    #[error("unexpected signer certificate attribute {field}: got {actual:?}")]
    UnexpectedSigner { field: &'static str, actual: String },
}

/// Opens `path` with `FILE_SHARE_READ` and verifies that it carries a valid
/// embedded Authenticode signature signed by `ASUSTeK COMPUTER INC.`.
///
/// Returning the verified open `File` handle allows callers to copy bytes
/// without reopening the path (avoiding a TOCTOU window).
pub(crate) fn verify_and_open(path: &Path) -> Result<File, SignatureError> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(SignatureError::Io)?;

    let wpath: Vec<u16> = path.as_os_str().encode_wide().chain(once(0)).collect();
    unsafe { verify_embedded(&wpath, &file)? };
    Ok(file)
}

unsafe fn base_data() -> WINTRUST_DATA {
    unsafe {
        let mut d: WINTRUST_DATA = zeroed();
        d.cbStruct = u32::try_from(size_of::<WINTRUST_DATA>()).expect("WINTRUST_DATA fits in u32");
        d.dwUIChoice = WTD_UI_NONE;
        d.fdwRevocationChecks = WTD_REVOKE_WHOLECHAIN;
        // Do not set WTD_LIFETIME_SIGNING_FLAG: timestamped signatures must remain
        // valid after certificate expiration.
        d.dwProvFlags = WTD_DISABLE_MD2_MD4;
        d
    }
}

unsafe fn verify_embedded(wpath: &[u16], file: &File) -> Result<(), SignatureError> {
    unsafe {
        let mut fi: WINTRUST_FILE_INFO = zeroed();
        fi.cbStruct =
            u32::try_from(size_of::<WINTRUST_FILE_INFO>()).expect("WINTRUST_FILE_INFO fits in u32");
        fi.pcwszFilePath = wpath.as_ptr();
        fi.hFile = file.as_raw_handle().cast();

        let mut data = base_data();
        data.dwUnionChoice = WTD_CHOICE_FILE;
        data.Anonymous.pFile = &raw mut fi;
        run_wvt(&mut data)
    }
}

/// Runs `WinVerifyTrust` (verify, inspect leaf signer Subject RDNs, then close).
unsafe fn run_wvt(data: &mut WINTRUST_DATA) -> Result<(), SignatureError> {
    unsafe {
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        data.dwStateAction = WTD_STATEACTION_VERIFY;
        let status = WinVerifyTrust(
            null_mut(),
            &raw mut action,
            core::ptr::from_mut::<WINTRUST_DATA>(data).cast(),
        );

        // Copy hWVTStateData before DropGuard mutably borrows `data`.
        let state_data = data.hWVTStateData;
        let _close_guard = DropGuard::new(data, |d| {
            let mut close_action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
            d.dwStateAction = WTD_STATEACTION_CLOSE;
            WinVerifyTrust(
                null_mut(),
                &raw mut close_action,
                core::ptr::from_mut::<WINTRUST_DATA>(d).cast(),
            );
        });

        if status != 0 {
            return Err(SignatureError::WinVerifyTrust { status });
        }

        verify_signer_subject(state_data)
    }
}

unsafe fn read_cert_attr(
    cert: *const CERT_CONTEXT,
    label: &'static str,
    oid_nul: &[u8],
) -> Result<String, SignatureError> {
    unsafe {
        let oid_ptr: *const c_void = oid_nul.as_ptr().cast();
        let needed = CertGetNameStringW(cert, CERT_NAME_ATTR_TYPE, 0, oid_ptr, null_mut(), 0);
        // Return count includes the terminating NUL; <= 1 means absent or failure.
        if needed <= 1 || needed > MAX_ATTR_WCHARS {
            return Err(SignatureError::MissingSignerAttribute { field: label });
        }

        let mut buf = vec![0u16; needed as usize];
        let written = CertGetNameStringW(
            cert,
            CERT_NAME_ATTR_TYPE,
            0,
            oid_ptr,
            buf.as_mut_ptr(),
            needed,
        );
        if written <= 1 || written as usize > buf.len() || buf[written as usize - 1] != 0 {
            return Err(SignatureError::MissingSignerAttribute { field: label });
        }

        String::from_utf16(&buf[..written as usize - 1])
            .map_err(|_| SignatureError::MissingSignerAttribute { field: label })
    }
}

fn validate_subject_attr(
    label: &'static str,
    actual: String,
    expected: &str,
) -> Result<(), SignatureError> {
    if actual != expected {
        return Err(SignatureError::UnexpectedSigner {
            field: label,
            actual,
        });
    }
    Ok(())
}

unsafe fn verify_signer_subject(state_data: HANDLE) -> Result<(), SignatureError> {
    unsafe {
        if state_data.is_null() {
            return Err(SignatureError::MissingSignerData);
        }

        let prov_data = WTHelperProvDataFromStateData(state_data);
        if prov_data.is_null() {
            return Err(SignatureError::MissingSignerData);
        }

        let signer = WTHelperGetProvSignerFromChain(prov_data, 0, 0, 0);
        if signer.is_null() {
            return Err(SignatureError::MissingSignerData);
        }

        let prov_cert = WTHelperGetProvCertFromChain(signer, 0);
        if prov_cert.is_null() || (*prov_cert).pCert.is_null() {
            return Err(SignatureError::MissingSignerData);
        }

        let cert = (*prov_cert).pCert;
        for &(label, oid_nul, expected) in EXPECTED_SUBJECT_ATTRS {
            let actual = read_cert_attr(cert, label, oid_nul)?;
            validate_subject_attr(label, actual, expected)?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const TRUST_E_NOSIGNATURE: i32 = i32::from_ne_bytes(0x800B_0100u32.to_ne_bytes());

    struct TestTempFile(PathBuf);

    impl Drop for TestTempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn expected_subject_attrs_match_asus_identity() {
        let expected: &[(&str, &[u8], &str)] = &[
            ("CN", b"2.5.4.3\0", "ASUSTeK COMPUTER INC."),
            ("O", b"2.5.4.10\0", "ASUSTeK COMPUTER INC."),
            ("C", b"2.5.4.6\0", "TW"),
        ];
        assert_eq!(EXPECTED_SUBJECT_ATTRS, expected);
    }

    #[test]
    fn validate_subject_attr_enforces_exact_match() {
        for &(label, _oid, expected) in EXPECTED_SUBJECT_ATTRS {
            assert!(validate_subject_attr(label, expected.to_string(), expected).is_ok());

            for bad in [
                expected.to_ascii_lowercase(),
                format!("{expected} "),
                format!(" {expected}"),
                format!("{expected}\0"),
                format!("Evil {expected}"),
                format!("{expected} Evil"),
            ] {
                let err = validate_subject_attr(label, bad.clone(), expected).unwrap_err();
                assert!(
                    matches!(
                        err,
                        SignatureError::UnexpectedSigner { field, ref actual }
                        if field == label && actual == &bad
                    ),
                    "unexpected error for {label}={bad:?}: {err:?}"
                );
            }
        }
    }

    #[test]
    fn rejects_unsigned_file_with_wvt_error() {
        let temp = TestTempFile(
            std::env::temp_dir().join(format!("asus-fan-cli-unsigned-{}.dll", std::process::id())),
        );
        std::fs::write(&temp.0, b"not a signed dll").expect("write temp file");
        let err = verify_and_open(&temp.0).unwrap_err();
        assert!(
            matches!(err, SignatureError::WinVerifyTrust { status } if status != 0),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn rejects_microsoft_signed_system_dll() {
        let root = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let kernel32 = root.join("System32").join("kernel32.dll");
        match verify_and_open(&kernel32) {
            Ok(_) => panic!("Microsoft-signed kernel32.dll must not verify"),
            Err(SignatureError::UnexpectedSigner { field: "CN", .. }) => {}
            Err(SignatureError::WinVerifyTrust { status }) if status == TRUST_E_NOSIGNATURE => {
                eprintln!(
                    "skipping CN mismatch assertion: {} has no embedded signature",
                    kernel32.display()
                );
            }
            Err(err) => panic!(
                "expected UnexpectedSigner(CN) or TRUST_E_NOSIGNATURE for kernel32.dll, got: {err:?}"
            ),
        }
    }

    #[test]
    fn accepts_real_driverstore_asus_winio64_if_present() {
        let matches = crate::finder::find_asus_winio64_candidates();
        if let Some(candidate) = matches.first() {
            let file = verify_and_open(candidate)
                .unwrap_or_else(|e| panic!("expected {} to verify, got {e}", candidate.display()));
            assert!(file.metadata().expect("metadata").len() > 0);
        }
    }
}
