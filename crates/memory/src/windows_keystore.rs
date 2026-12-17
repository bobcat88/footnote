//! Experimental per-user Windows Credential Manager storage for personal database keys.
//! The random identifier is not the key; callers must persist it separately with database metadata.
use anyhow::{Context, Result, bail};
use std::ptr;
use windows_sys::Win32::{
    Foundation::ERROR_NOT_FOUND,
    Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW, CredWriteW,
    },
};
use zeroize::{Zeroize, Zeroizing};

const TARGET_PREFIX: &[u8; 27] = b"Footnote/PersonalMemory/v1/";
const HEX: &[u8; 16] = b"0123456789abcdef";
/// The prefix, 32 hex digits for the 16 id bytes, and the terminating NUL.
const TARGET_LEN: usize = TARGET_PREFIX.len() + 32 + 1;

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

/// Read one key. Missing entries are distinct from an inaccessible or malformed key store.
pub fn load(id: &KeyId) -> Result<Option<Zeroizing<[u8; 32]>>> {
    let target = id.target();
    let mut raw = ptr::null_mut();
    // SAFETY: `target` is a NUL-terminated wide string that outlives the call, and `raw` is a
    // valid out-pointer; `CredFree` owns the allocation returned on success.
    let ok = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut raw) };
    if ok == 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            return Ok(None);
        }
        return Err(error).context("cannot read the Windows credential store");
    }
    if raw.is_null() {
        bail!("Windows credential store returned an invalid credential");
    }
    let credential = Credential(raw);
    // SAFETY: `raw` was checked non-null after `CredReadW` succeeded and `credential` keeps it
    // alive for the duration of this borrow.
    let value = unsafe { &*credential.0 };
    if value.CredentialBlobSize != 32 || value.CredentialBlob.is_null() {
        bail!("stored personal memory key has an invalid length");
    }
    let mut key = Zeroizing::new([0_u8; 32]);
    // SAFETY: `value.CredentialBlob` was checked non-null with `CredentialBlobSize == 32`, and
    // `CredReadW` guarantees the blob points to 32 readable bytes within `credential.0`.
    unsafe { key.copy_from_slice(std::slice::from_raw_parts(value.CredentialBlob, 32)) };
    Ok(Some(key))
}

/// Store a key under a fresh random identifier. No existing identifier is intentionally replaced.
pub fn insert(key: &[u8; 32]) -> Result<KeyId> {
    let mut id = [0_u8; 16];
    getrandom::fill(&mut id).map_err(|e| anyhow::anyhow!("OS entropy unavailable: {e}"))?;
    let id = KeyId(id);
    if load(&id)?.is_some() {
        bail!("random key identifier already exists; no key was replaced");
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
    // SAFETY: `credential.TargetName` is NUL-terminated and `credential.CredentialBlob` points
    // to 32 readable bytes of `key`; both outlive the synchronous `CredWriteW` call.
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(std::io::Error::last_os_error())
            .context("cannot write the Windows credential store");
    }
    Ok(id)
}

/// Remove a key from the credential store; a key already gone is not an error. Used to undo a store creation that failed
/// after its key was written, so no orphaned credential is left behind (#131).
pub(crate) fn delete(id: &KeyId) -> Result<()> {
    let target = id.target();
    // SAFETY: `target` is a NUL-terminated wide string that outlives the call.
    if unsafe {
        windows_sys::Win32::Security::Credentials::CredDeleteW(
            target.as_ptr(),
            CRED_TYPE_GENERIC,
            0,
        )
    } == 0
    {
        let e = std::io::Error::last_os_error();
        // ERROR_NOT_FOUND: nothing to delete.
        if e.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
            return Err(e).context("cannot delete the Windows credential");
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn delete_fixture(id: &KeyId) {
    let _ = delete(id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write;
    use windows_sys::Win32::Security::Credentials::CredDeleteW;

    struct Cleanup(KeyId);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let target = self.0.target();
            // SAFETY: `target` is a NUL-terminated wide string that outlives `CredDeleteW`.
            unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) };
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
    fn deleting_a_key_removes_it_and_a_second_delete_is_not_an_error() {
        let id = insert(&Zeroizing::new([0x2a; 32])).unwrap();
        let _cleanup = Cleanup(id);
        delete(&id).unwrap();
        assert!(load(&id).unwrap().is_none());
        delete(&id).unwrap();
    }

    #[test]
    fn windows_store_round_trips_a_temporary_key() {
        let original = Zeroizing::new([0x63; 32]);
        let id = insert(&original).unwrap();
        let cleanup = Cleanup(id);
        let loaded = load(&id).unwrap().unwrap();
        assert_eq!(&*original, &*loaded);
        let copied_id = KeyId::from_bytes(*id.as_bytes());
        assert_eq!(&*load(&copied_id).unwrap().unwrap(), &*original);
        drop(cleanup);
        assert!(load(&id).unwrap().is_none());
    }

    #[test]
    fn malformed_credential_is_rejected() {
        let id = insert(&[0x74; 32]).unwrap();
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
        // SAFETY: `credential.TargetName` is NUL-terminated and `credential.CredentialBlob` points
        // to the 1-byte `invalid` buffer; both outlive the synchronous `CredWriteW` call.
        assert_ne!(unsafe { CredWriteW(&credential, 0) }, 0);
        assert!(load(&id).is_err());
        drop(cleanup);
        assert!(load(&id).unwrap().is_none());
    }

    #[test]
    fn stored_key_and_recovery_text_restore_a_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.db");
        let backup = dir.path().join("backup.db");
        let restored = dir.path().join("restored.db");
        let key = crate::recovery::generate().unwrap();
        let id = insert(&key).unwrap();
        let cleanup = Cleanup(id);
        let local = load(&id).unwrap().unwrap();
        let c = footnote_search::store::open_encrypted(&source, true, &local).unwrap();
        c.execute("INSERT INTO sources (root,path,sha256,revision,status,extractor) VALUES ('','memory:fixture','hash',1,'indexed','memory')", []).unwrap();
        drop(c);
        footnote_search::store::copy_encrypted(&source, &backup, &local).unwrap();
        let recovered = crate::recovery::decode(&crate::recovery::encode(&key)).unwrap();
        footnote_search::store::copy_encrypted(&backup, &restored, &recovered).unwrap();
        let restored_id = insert(&recovered).unwrap();
        let restored_cleanup = Cleanup(restored_id);
        let restored_key = load(&restored_id).unwrap().unwrap();
        let c = footnote_search::store::open_encrypted(&restored, false, &restored_key).unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        drop(restored_cleanup);
        drop(cleanup);
        assert!(load(&restored_id).unwrap().is_none());
        assert!(load(&id).unwrap().is_none());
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
        assert_eq!(
            &*load(&KeyId::from_bytes(bytes)).unwrap().unwrap(),
            &[0x35; 32]
        );
    }

    #[test]
    fn credential_survives_a_process_restart() {
        let id = insert(&[0x35; 32]).unwrap();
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
        assert!(
            child.status.success(),
            "fixture child failed: {}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        drop(cleanup);
        assert!(load(&id).unwrap().is_none());
    }
}
