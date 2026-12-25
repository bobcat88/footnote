//! Experimental per-user Windows Credential Manager storage for personal database keys.
//! The random identifier is not the key; callers must persist it separately with database metadata.
use anyhow::{Context, Result, bail};
use std::{
    ptr,
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_BUSY, ERROR_LOCK_VIOLATION, ERROR_NOT_FOUND,
        ERROR_RETRY, ERROR_SHARING_VIOLATION, ERROR_TIMEOUT, HANDLE, WAIT_ABANDONED, WAIT_FAILED,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
        CredReadW, CredWriteW,
    },
    System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
};
use zeroize::{Zeroize, Zeroizing};

/// Win32 `RPC_S_SERVER_TOO_BUSY` (`winerror.h`): LSASS RPC server is too busy to complete the
/// request; not re-exported by `Win32::Foundation` without `Win32_System_Rpc`.
const RPC_S_SERVER_TOO_BUSY: u32 = 1723;

const TARGET_PREFIX: &[u8; 27] = b"Footnote/PersonalMemory/v1/";
const HEX: &[u8; 16] = b"0123456789abcdef";
/// The prefix, 32 hex digits for the 16 id bytes, and the terminating NUL.
const TARGET_LEN: usize = TARGET_PREFIX.len() + 32 + 1;

/// Session-local named mutex serializing Footnote's Credential Manager operations across threads
/// and processes. Windows Credential Manager (`CredWriteW` / `CredReadW` / `CredDeleteW` for
/// persisted credentials) can lose updates or leave zombie credentials when multiple threads or
/// processes mutate the user's store concurrently. `Local\` scopes the mutex to the caller's logon
/// session so separate Windows users never collide.
const MUTEX_NAME_BYTES: &[u8] = b"Local\\Footnote.WindowsKeystore.v1\0";
const MUTEX_NAME: [u16; MUTEX_NAME_BYTES.len()] = {
    let mut out = [0_u16; MUTEX_NAME_BYTES.len()];
    let mut i = 0;
    while i < MUTEX_NAME_BYTES.len() {
        out[i] = MUTEX_NAME_BYTES[i] as u16;
        i += 1;
    }
    out
};
const MUTEX_WAIT_TIMEOUT_MS: u32 = 30_000;

/// Bounded exponential backoff (310 ms total across 5 retries) for transient Windows Credential
/// Manager / DPAPI / LSASS contention errors under concurrent or heavy system load.
const RETRY_DELAYS_MS: &[u64] = &[10, 20, 40, 80, 160];

static PROCESS_LOCK: Mutex<()> = Mutex::new(());

fn format_win32_failure(operation: &str, code: Option<i32>, attempts: usize) -> String {
    let code_text = match code {
        Some(raw) => {
            let unsigned = raw as u32;
            format!("Win32 error {unsigned} ({unsigned:#010x})")
        }
        None => "Win32 error unknown".to_string(),
    };
    if attempts > 1 {
        format!(
            "Windows credential store {operation} failed after {attempts} attempts ({code_text})"
        )
    } else {
        format!("Windows credential store {operation} failed ({code_text})")
    }
}

/// Transient contention, sharing, lock, or LSASS RPC busy errors that Windows Credential Manager
/// can surface under parallel load (concurrent processes or antivirus scans touching the DPAPI
/// credential store).
fn is_transient_win32_error(code: Option<i32>) -> bool {
    let Some(raw) = code else {
        return false;
    };
    let code = raw as u32;
    matches!(
        code,
        ERROR_ACCESS_DENIED
            | ERROR_SHARING_VIOLATION
            | ERROR_LOCK_VIOLATION
            | ERROR_BUSY
            | ERROR_RETRY
            | ERROR_TIMEOUT
            | RPC_S_SERVER_TOO_BUSY
    )
}

fn retry_transient<T, F, S>(operation: &str, mut op: F, mut sleep: S) -> Result<T>
where
    F: FnMut() -> std::result::Result<T, std::io::Error>,
    S: FnMut(Duration),
{
    let mut attempt = 1_usize;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(err) => {
                let code = err.raw_os_error();
                if is_transient_win32_error(code)
                    && let Some(&delay_ms) = RETRY_DELAYS_MS.get(attempt - 1)
                {
                    sleep(Duration::from_millis(delay_ms));
                    attempt += 1;
                    continue;
                }
                return Err(err).with_context(|| format_win32_failure(operation, code, attempt));
            }
        }
    }
}

fn retry_win32<T, F>(operation: &str, op: F) -> Result<T>
where
    F: FnMut() -> std::result::Result<T, std::io::Error>,
{
    retry_transient(operation, op, std::thread::sleep)
}

struct NamedMutexHandle(HANDLE);

impl Drop for NamedMutexHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid non-null mutex handle returned by `CreateMutexW` and
        // exclusively owned by this wrapper.
        unsafe { CloseHandle(self.0) };
    }
}

struct HeldNamedMutex(NamedMutexHandle);

impl Drop for HeldNamedMutex {
    fn drop(&mut self) {
        // SAFETY: `self.0.0` is a valid mutex handle owned by the current thread after
        // `WaitForSingleObject` returned `WAIT_OBJECT_0` or `WAIT_ABANDONED`.
        unsafe { ReleaseMutex(self.0.0) };
    }
}

struct KeystoreGuard {
    // Declared first so the named OS mutex is released and closed before releasing `PROCESS_LOCK`.
    _named: Option<HeldNamedMutex>,
    _process: MutexGuard<'static, ()>,
}

impl KeystoreGuard {
    fn acquire() -> Result<Self> {
        let process = PROCESS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: `MUTEX_NAME` is a NUL-terminated UTF-16 string with `'static` lifetime;
        // `lpMutexAttributes` is null for the default security descriptor.
        let raw = unsafe { CreateMutexW(ptr::null(), 0, MUTEX_NAME.as_ptr()) };
        if raw.is_null() {
            let err = std::io::Error::last_os_error();
            let code = err.raw_os_error();
            if code == Some(ERROR_ACCESS_DENIED as i32) {
                // Another process in this session (e.g. elevated vs non-elevated) owns the named
                // mutex with a tighter DACL; fall back to process-local serialization + retries.
                return Ok(Self {
                    _named: None,
                    _process: process,
                });
            }
            return Err(err).with_context(|| format_win32_failure("CreateMutexW", code, 1));
        }
        let handle = NamedMutexHandle(raw);
        // SAFETY: `handle.0` is a valid mutex handle alive for the entire synchronous wait.
        let status = unsafe { WaitForSingleObject(handle.0, MUTEX_WAIT_TIMEOUT_MS) };
        match status {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self {
                _named: Some(HeldNamedMutex(handle)),
                _process: process,
            }),
            WAIT_TIMEOUT => bail!(
                "{}",
                format_win32_failure("WaitForSingleObject", Some(WAIT_TIMEOUT as i32), 1)
            ),
            WAIT_FAILED => {
                // Capture `GetLastError` before `handle` drops and invokes `CloseHandle`.
                let err = std::io::Error::last_os_error();
                let code = err.raw_os_error();
                drop(handle);
                Err(err).with_context(|| format_win32_failure("WaitForSingleObject", code, 1))
            }
            other => bail!(
                "Windows credential store WaitForSingleObject returned unexpected status {other} ({other:#010x})"
            ),
        }
    }
}

/// A randomly generated identifier, safe to store separately from the secret key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct KeyId([u8; 16]);

impl KeyId {
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// The credential's wide target name, NUL terminated. Its length is fixed, so it lives on the stack.
    fn target(&self) -> [u16; TARGET_LEN] {
        let mut name = [0_u16; TARGET_LEN];
        for (dest, &c) in name.iter_mut().zip(TARGET_PREFIX) {
            *dest = u16::from(c);
        }
        let digits = &mut name[TARGET_PREFIX.len()..TARGET_LEN - 1];
        for (pair, &byte) in digits.as_chunks_mut::<2>().0.iter_mut().zip(&self.0) {
            pair[0] = u16::from(HEX[usize::from(byte >> 4)]);
            pair[1] = u16::from(HEX[usize::from(byte & 0x0f)]);
        }
        name
    }
}

struct Credential(*mut CREDENTIALW);

impl Drop for Credential {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid non-null `CREDENTIALW` pointer returned by `CredReadW` and
        // exclusively owned by this `Credential` wrapper; `CredentialBlob` points within that
        // allocation for `CredentialBlobSize` bytes when non-null and non-zero.
        unsafe {
            let credential = &mut *self.0;
            if !credential.CredentialBlob.is_null() && credential.CredentialBlobSize > 0 {
                std::slice::from_raw_parts_mut(
                    credential.CredentialBlob,
                    credential.CredentialBlobSize as usize,
                )
                .zeroize();
            }
            CredFree(self.0.cast());
        }
    }
}

fn load_locked(id: &KeyId) -> Result<Option<Zeroizing<[u8; 32]>>> {
    let target = id.target();
    let Some(raw) = retry_win32("CredReadW", || {
        let mut raw = ptr::null_mut();
        // SAFETY: `target` is a NUL-terminated wide string that outlives the call, and `raw` is a
        // valid out-pointer; `CredFree` owns the allocation returned on success.
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut raw) } == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
                return Ok(None);
            }
            return Err(error);
        }
        Ok(Some(raw))
    })?
    else {
        return Ok(None);
    };
    if raw.is_null() {
        bail!(
            "Windows credential store CredReadW succeeded with a null credential pointer (Win32 error 0 (0x00000000))"
        );
    }
    let credential = Credential(raw);
    // SAFETY: `raw` was checked non-null after `CredReadW` succeeded and `credential` keeps it
    // alive for the duration of this borrow.
    let value = unsafe { &*credential.0 };
    if value.CredentialBlobSize != 32 || value.CredentialBlob.is_null() {
        bail!(
            "Windows credential store CredReadW returned an invalid personal memory key (blob_size={}, blob_null={}, expected=32)",
            value.CredentialBlobSize,
            value.CredentialBlob.is_null()
        );
    }
    let mut key = Zeroizing::new([0_u8; 32]);
    // SAFETY: `value.CredentialBlob` was checked non-null with `CredentialBlobSize == 32`, and
    // `CredReadW` guarantees the blob points to 32 readable bytes within `credential.0`.
    unsafe { key.copy_from_slice(std::slice::from_raw_parts(value.CredentialBlob, 32)) };
    Ok(Some(key))
}

/// Read one key. Missing entries are distinct from an inaccessible or malformed key store.
pub fn load(id: &KeyId) -> Result<Option<Zeroizing<[u8; 32]>>> {
    let _guard = KeystoreGuard::acquire()?;
    load_locked(id)
}

/// Store a key under a fresh random identifier. No existing identifier is intentionally replaced.
pub fn insert(key: &[u8; 32]) -> Result<KeyId> {
    let mut id = [0_u8; 16];
    getrandom::fill(&mut id)
        .map_err(|e| anyhow::anyhow!("OS entropy unavailable before CredWriteW: {e}"))?;
    let id = KeyId(id);
    let _guard = KeystoreGuard::acquire()?;
    if load_locked(&id)?.is_some() {
        bail!(
            "Windows credential store CredWriteW aborted: random key identifier already exists; no key was replaced"
        );
    }
    let mut target = id.target();
    let credential = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        CredentialBlobSize: 32,
        CredentialBlob: key.as_ptr().cast_mut(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    retry_win32("CredWriteW", || {
        // SAFETY: `credential.TargetName` is NUL-terminated and `credential.CredentialBlob` points
        // to 32 readable bytes of `key`; both outlive the synchronous `CredWriteW` call.
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })?;
    Ok(id)
}

/// Remove a key from the credential store; a key already gone is not an error. Used to undo a store creation that failed
/// after its key was written, so no orphaned credential is left behind (#131).
pub(crate) fn delete(id: &KeyId) -> Result<()> {
    let _guard = KeystoreGuard::acquire()?;
    let target = id.target();
    retry_win32("CredDeleteW", || {
        // SAFETY: `target` is a NUL-terminated wide string that outlives the call.
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            let error = std::io::Error::last_os_error();
            // ERROR_NOT_FOUND: nothing to delete.
            if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
                return Ok(());
            }
            return Err(error);
        }
        Ok(())
    })
}

#[cfg(test)]
pub(crate) fn delete_fixture(id: &KeyId) {
    let _ = delete(id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write;
    use windows_sys::Win32::Foundation::ERROR_NO_SUCH_LOGON_SESSION;

    struct Cleanup(KeyId);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Err(err) = delete(&self.0)
                && !std::thread::panicking()
            {
                panic!("cleanup delete failed: {err:#}");
            }
        }
    }

    #[test]
    fn target_is_the_prefixed_lowercase_hex_name_with_a_trailing_nul() {
        let id = KeyId::from_bytes([
            0x00, 0x01, 0x0a, 0x0f, 0x10, 0x7f, 0x80, 0xab, 0xcd, 0xef, 0xff, 0x12, 0x34, 0x56,
            0x78, 0x9e,
        ]);
        let expected: Vec<u16> = "Footnote/PersonalMemory/v1/00010a0f107f80abcdefff123456789e"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        assert_eq!(id.target().as_slice(), expected.as_slice());
        assert_eq!(id.target().len(), 60);
    }

    #[test]
    fn win32_error_message_includes_operation_and_code() {
        let single = format_win32_failure("CredWriteW", Some(ERROR_SHARING_VIOLATION as i32), 1);
        assert!(single.contains("CredWriteW"), "{single}");
        assert!(single.contains("32"), "{single}");
        assert!(single.contains("0x00000020"), "{single}");
        assert!(!single.contains("attempts"), "{single}");

        let retried = format_win32_failure("CredDeleteW", Some(RPC_S_SERVER_TOO_BUSY as i32), 6);
        assert!(retried.contains("CredDeleteW"), "{retried}");
        assert!(retried.contains("6 attempts"), "{retried}");
        assert!(retried.contains("1723"), "{retried}");
        assert!(retried.contains("0x000006bb"), "{retried}");

        let hresult = format_win32_failure("CredReadW", Some(0x8007_0005_u32 as i32), 1);
        assert!(hresult.contains("CredReadW"), "{hresult}");
        assert!(hresult.contains("0x80070005"), "{hresult}");
    }

    #[test]
    fn transient_retry_retries_contention_and_fails_fast_on_permanent_errors() {
        let mut sleeps = Vec::new();
        let mut calls = 0_usize;
        let value = retry_transient(
            "CredWriteW",
            || {
                calls += 1;
                match calls {
                    1 => Err(std::io::Error::from_raw_os_error(
                        ERROR_SHARING_VIOLATION as i32,
                    )),
                    2 => Err(std::io::Error::from_raw_os_error(
                        RPC_S_SERVER_TOO_BUSY as i32,
                    )),
                    _ => Ok(42_u32),
                }
            },
            |d| sleeps.push(d),
        )
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(calls, 3);
        assert_eq!(
            sleeps,
            vec![Duration::from_millis(10), Duration::from_millis(20)]
        );

        let mut exhausted_sleeps = Vec::new();
        let mut exhausted_calls = 0_usize;
        let err = retry_transient::<(), _, _>(
            "CredWriteW",
            || {
                exhausted_calls += 1;
                Err(std::io::Error::from_raw_os_error(ERROR_BUSY as i32))
            },
            |d| exhausted_sleeps.push(d),
        )
        .unwrap_err();
        assert_eq!(exhausted_calls, 1 + RETRY_DELAYS_MS.len());
        assert_eq!(exhausted_sleeps.len(), RETRY_DELAYS_MS.len());
        let msg = format!("{err:#}");
        assert!(msg.contains("CredWriteW"), "{msg}");
        assert!(msg.contains("6 attempts"), "{msg}");
        assert!(msg.contains("170"), "{msg}");
        assert!(msg.contains("0x000000aa"), "{msg}");

        let mut permanent_sleeps = Vec::new();
        let mut permanent_calls = 0_usize;
        let err = retry_transient::<(), _, _>(
            "CredReadW",
            || {
                permanent_calls += 1;
                Err(std::io::Error::from_raw_os_error(
                    ERROR_NO_SUCH_LOGON_SESSION as i32,
                ))
            },
            |d| permanent_sleeps.push(d),
        )
        .unwrap_err();
        assert_eq!(permanent_calls, 1);
        assert!(permanent_sleeps.is_empty());
        let msg = format!("{err:#}");
        assert!(msg.contains("CredReadW"), "{msg}");
        assert!(msg.contains("1312"), "{msg}");
        assert!(msg.contains("0x00000520"), "{msg}");
        assert!(!msg.contains("attempts"), "{msg}");
    }

    #[test]
    fn deleting_a_key_removes_it_and_a_second_delete_is_not_an_error() {
        let id =
            insert(&Zeroizing::new([0x2a; 32])).unwrap_or_else(|e| panic!("insert failed: {e:#}"));
        let _cleanup = Cleanup(id);
        delete(&id).unwrap_or_else(|e| panic!("first delete failed: {e:#}"));
        assert!(
            load(&id)
                .unwrap_or_else(|e| panic!("load after delete failed: {e:#}"))
                .is_none()
        );
        delete(&id).unwrap_or_else(|e| panic!("second delete failed: {e:#}"));
    }

    #[test]
    fn windows_store_round_trips_a_temporary_key() {
        let original = Zeroizing::new([0x63; 32]);
        let id = insert(&original).unwrap_or_else(|e| panic!("insert failed: {e:#}"));
        let cleanup = Cleanup(id);
        let loaded = load(&id)
            .unwrap_or_else(|e| panic!("load after insert failed: {e:#}"))
            .expect(
                "CredReadW returned ERROR_NOT_FOUND (1168 / 0x00000490) right after CredWriteW",
            );
        assert_eq!(&*original, &*loaded);
        let copied_id = KeyId::from_bytes(*id.as_bytes());
        let reloaded = load(&copied_id)
            .unwrap_or_else(|e| panic!("reload by copied KeyId failed: {e:#}"))
            .expect("CredReadW returned ERROR_NOT_FOUND (1168 / 0x00000490) on copied KeyId");
        assert_eq!(&*reloaded, &*original);
        drop(cleanup);
        let after_delete = load(&id).unwrap_or_else(|e| panic!("load after delete failed: {e:#}"));
        assert!(
            after_delete.is_none(),
            "CredReadW still returned a key after CredDeleteW succeeded"
        );
    }

    #[test]
    fn malformed_credential_is_rejected() {
        let id = insert(&[0x74; 32]).unwrap_or_else(|e| panic!("insert failed: {e:#}"));
        let cleanup = Cleanup(id);
        let mut target = id.target();
        let mut invalid = [0_u8; 1];
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: 1,
            CredentialBlob: invalid.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        let guard = KeystoreGuard::acquire().unwrap_or_else(|e| panic!("lock failed: {e:#}"));
        retry_win32("CredWriteW", || {
            // SAFETY: `credential.TargetName` is NUL-terminated and `credential.CredentialBlob` points
            // to the 1-byte `invalid` buffer; both outlive the synchronous `CredWriteW` call.
            if unsafe { CredWriteW(&credential, 0) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("overwrite malformed fixture failed: {e:#}"));
        drop(guard);
        let err = load(&id).expect_err("malformed 1-byte credential must be rejected");
        assert!(
            format!("{err:#}").contains("CredReadW"),
            "malformed credential error should name CredReadW: {err:#}"
        );
        drop(cleanup);
        assert!(
            load(&id)
                .unwrap_or_else(|e| panic!("load after delete failed: {e:#}"))
                .is_none()
        );
    }

    #[test]
    fn stored_key_and_recovery_text_restore_a_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.db");
        let backup = dir.path().join("backup.db");
        let restored = dir.path().join("restored.db");
        let key = crate::recovery::generate().unwrap();
        let id = insert(&key).unwrap_or_else(|e| panic!("insert failed: {e:#}"));
        let cleanup = Cleanup(id);
        let local = load(&id)
            .unwrap_or_else(|e| panic!("load failed: {e:#}"))
            .expect("CredReadW returned ERROR_NOT_FOUND (1168 / 0x00000490) for fixture key");
        let c = footnote_search::store::open_encrypted(&source, true, &local).unwrap();
        c.execute("INSERT INTO sources (root,path,sha256,revision,status,extractor) VALUES ('','memory:fixture','hash',1,'indexed','memory')", []).unwrap();
        drop(c);
        footnote_search::store::copy_encrypted(&source, &backup, &local).unwrap();
        let recovered = crate::recovery::decode(&crate::recovery::encode(&key)).unwrap();
        footnote_search::store::copy_encrypted(&backup, &restored, &recovered).unwrap();
        let restored_id =
            insert(&recovered).unwrap_or_else(|e| panic!("restored insert failed: {e:#}"));
        let restored_cleanup = Cleanup(restored_id);
        let restored_key = load(&restored_id)
            .unwrap_or_else(|e| panic!("restored load failed: {e:#}"))
            .expect("CredReadW returned ERROR_NOT_FOUND (1168 / 0x00000490) for restored key");
        let c = footnote_search::store::open_encrypted(&restored, false, &restored_key).unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        drop(restored_cleanup);
        drop(cleanup);
        assert!(
            load(&restored_id)
                .unwrap_or_else(|e| panic!("load after restored delete failed: {e:#}"))
                .is_none()
        );
        assert!(
            load(&id)
                .unwrap_or_else(|e| panic!("load after delete failed: {e:#}"))
                .is_none()
        );
    }

    #[test]
    fn parallel_threads_round_trip_distinct_keys_cleanly() {
        let handles: Vec<_> = (0..6_u8)
            .map(|worker| {
                std::thread::spawn(move || {
                    for round in 0..5_u8 {
                        let expected = Zeroizing::new([worker.wrapping_mul(31).wrapping_add(round); 32]);
                        let id = insert(&expected)
                            .unwrap_or_else(|e| panic!("worker {worker} round {round} insert: {e:#}"));
                        let cleanup = Cleanup(id);
                        let loaded = load(&id)
                            .unwrap_or_else(|e| panic!("worker {worker} round {round} load: {e:#}"))
                            .unwrap_or_else(|| {
                                panic!(
                                    "worker {worker} round {round}: CredReadW returned ERROR_NOT_FOUND (1168 / 0x00000490) right after CredWriteW"
                                )
                            });
                        assert_eq!(&*loaded, &*expected);
                        drop(cleanup);
                        let after = load(&id).unwrap_or_else(|e| {
                            panic!("worker {worker} round {round} post-delete load: {e:#}")
                        });
                        assert!(
                            after.is_none(),
                            "worker {worker} round {round}: CredReadW still returned a key after CredDeleteW"
                        );
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn child_reads_fixture_credential() {
        let Some(encoded) = std::env::var_os("FOOTNOTE_TEST_CREDENTIAL_ID") else {
            return;
        };
        let encoded = encoded.to_str().unwrap();
        assert_eq!(encoded.len(), 32);
        let mut bytes = [0_u8; 16];
        for (i, value) in bytes.iter_mut().enumerate() {
            *value = u8::from_str_radix(&encoded[i * 2..i * 2 + 2], 16).unwrap();
        }
        let loaded = load(&KeyId::from_bytes(bytes))
            .unwrap_or_else(|e| panic!("child load failed: {e:#}"))
            .expect("child CredReadW returned ERROR_NOT_FOUND (1168 / 0x00000490)");
        assert_eq!(&*loaded, &[0x35; 32]);
    }

    #[test]
    fn credential_survives_a_process_restart() {
        let id = insert(&[0x35; 32]).unwrap_or_else(|e| panic!("insert failed: {e:#}"));
        let cleanup = Cleanup(id);
        let mut encoded = String::new();
        for b in id.as_bytes() {
            write!(&mut encoded, "{b:02x}").unwrap();
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "windows_keystore::tests::child_reads_fixture_credential",
            ])
            .env("FOOTNOTE_TEST_CREDENTIAL_ID", encoded)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        let stderr = String::from_utf8_lossy(&child.stderr);
        assert!(
            child.status.success(),
            "fixture child failed (status={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            child.status.code(),
        );
        assert!(
            stdout.contains("1 passed"),
            "fixture child did not report 1 passed\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        drop(cleanup);
        let after_delete = load(&id).unwrap_or_else(|e| panic!("load after delete failed: {e:#}"));
        assert!(
            after_delete.is_none(),
            "CredReadW still returned a key after CredDeleteW succeeded"
        );
    }
}
