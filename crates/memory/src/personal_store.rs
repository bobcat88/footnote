//! Explicit new encrypted personal-store lifecycle. Not yet wired into application commands.
use crate::{recovery, windows_keystore};
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

const READY: &[u8] = b"footnote-personal-v1\n";
const KEY_ID: &str = "key.id";
const DB: &str = "memory.db";
const MARKER: &str = "ready";

trait Keys {
    fn insert(&self, key: &[u8; 32]) -> Result<[u8; 16]>;
    fn load(&self, id: &[u8; 16]) -> Result<Option<Zeroizing<[u8; 32]>>>;
    fn delete(&self, id: &[u8; 16]) -> Result<()>;
}

struct WindowsKeys;
impl Keys for WindowsKeys {
    fn insert(&self, key: &[u8; 32]) -> Result<[u8; 16]> {
        Ok(*windows_keystore::insert(key)?.as_bytes())
    }
    fn load(&self, id: &[u8; 16]) -> Result<Option<Zeroizing<[u8; 32]>>> {
        windows_keystore::load(&windows_keystore::KeyId::from_bytes(*id))
    }
    fn delete(&self, id: &[u8; 16]) -> Result<()> {
        windows_keystore::delete(&windows_keystore::KeyId::from_bytes(*id))
    }
}

/// The files a store creation writes. An unfinished store holding only these may be cleaned up; anything else is kept.
const OWN: &[&str] = &[
    KEY_ID,
    DB,
    "memory.db-wal",
    "memory.db-shm",
    "memory.db-journal",
];

/// Remove what an unfinished creation wrote, then the folder if it is empty. Best effort: a leftover file stays visible.
fn remove_partial(dir: &Path) {
    for name in OWN {
        let p = dir.join(name);
        let _ = fs::remove_file(&p).or_else(|_| fs::remove_dir(&p));
    }
    let _ = fs::remove_dir(dir);
}

/// A creation that crashed between writing its key and its `ready` marker (#131): no marker, only files creation writes, no
/// non-empty `memory.db` (#1175), and none touched for two minutes (so a creation still running in another process is left alone).
/// Its key is deleted from the credential store and the folder removed, so the next attempt starts clean. A completed store is never touched.
fn abandon_unfinished(dir: &Path, keys: &impl Keys) -> Result<()> {
    abandon_unfinished_at(dir, keys, std::time::SystemTime::now())
}

/// `abandon_unfinished` with the clock passed in, so the age rule can be tested.
fn abandon_unfinished_at(dir: &Path, keys: &impl Keys, now: std::time::SystemTime) -> Result<()> {
    if !dir.is_dir() || dir.join(MARKER).exists() {
        return Ok(());
    }
    let Some(recent) = now.checked_sub(std::time::Duration::from_secs(120)) else {
        bail!(
            "the system clock is too early to date an unfinished personal store; fix the clock and try again"
        );
    };
    let mut empty = true;
    for e in fs::read_dir(dir)? {
        empty = false;
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if !OWN.contains(&name.as_str()) {
            bail!(
                "{} is an unfinished personal store holding other files ({name}); remove it yourself",
                dir.display()
            );
        }
        // Creation never writes a link, so one here was placed by someone else: keep it and everything around it.
        if footnote_core::is_link(&e.path()) {
            bail!(
                "{} is an unfinished personal store holding a link ({name}); remove it yourself",
                dir.display()
            );
        }
        let meta = fs::symlink_metadata(e.path())?;
        // A missing `ready` marker beside a non-empty database, WAL or journal could be a damaged live store, not a crash (#1175).
        if matches!(name.as_str(), DB | "memory.db-wal" | "memory.db-journal")
            && meta.is_file()
            && meta.len() > 0
        {
            bail!(
                "{} is missing its ready marker but still holds a non-empty {name}; refusing to remove it or its key. Back it up and remove the folder manually if this was a failed creation",
                dir.display()
            );
        }
        if meta.modified()? > recent {
            bail!(
                "{} is being created by another process; try again in two minutes",
                dir.display()
            );
        }
    }
    if empty && fs::symlink_metadata(dir)?.modified()? > recent {
        bail!(
            "{} is being created by another process; try again in two minutes",
            dir.display()
        );
    }
    match read_exact_file::<16>(&dir.join(KEY_ID)) {
        Ok(id) => keys.delete(&id)?,
        Err(err)
            if err.chain().any(|cause| {
                cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                    matches!(
                        io.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::UnexpectedEof
                    )
                })
            }) || err.to_string() == "personal store metadata has an invalid length" => {}
        Err(err) => return Err(err),
    }
    remove_partial(dir);
    Ok(())
}

/// Run the steps after a key was written; on failure, delete the key and the partial folder (#131).
fn finish_or_undo(
    dir: &Path,
    keys: &impl Keys,
    id: [u8; 16],
    steps: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let registered = write_new(&dir.join(KEY_ID), &id);
    let key_id_exists = registered.as_ref().is_err_and(|err| {
        err.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|err| err.kind() == std::io::ErrorKind::AlreadyExists)
        })
    });
    let done = registered.and_then(|()| steps());
    if done.is_err() {
        let _ = keys.delete(&id);
        if !key_id_exists {
            remove_partial(dir);
        }
    }
    done
}

fn write_new(path: &Path, contents: &[u8]) -> Result<()> {
    footnote_core::no_links(path)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

fn read_exact_file<const N: usize>(path: &Path) -> Result<[u8; N]> {
    footnote_core::no_links(path)?;
    let mut file = footnote_core::state::open_regular_read(path)?;
    let mut result = [0_u8; N];
    file.read_exact(&mut result)?;
    let mut extra = [0_u8; 1];
    if file.read(&mut extra)? != 0 {
        bail!("personal store metadata has an invalid length");
    }
    Ok(result)
}

fn prepare_new_store(dir: &Path, keys: &impl Keys) -> Result<()> {
    footnote_core::no_links(dir)?;
    abandon_unfinished(dir, keys)?;
    footnote_core::state::create_private_dir_new(dir).context("create new personal store directory")
}

/// Private sibling staging folder for `restore_new_with`, removed on drop so failed restores leave nothing behind.
struct StagingDir(PathBuf);

impl StagingDir {
    fn create_private_in(parent: &Path) -> Result<Self> {
        footnote_core::no_links(parent)?;
        let mut raw = [0_u8; 16];
        getrandom::fill(&mut raw)
            .map_err(|err| anyhow::anyhow!("generate restore staging name: {err}"))?;
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut name = String::with_capacity(".footnote-restore-".len() + 32);
        name.push_str(".footnote-restore-");
        for byte in raw {
            name.push(char::from(HEX[usize::from(byte >> 4)]));
            name.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        let path = parent.join(name);
        footnote_core::state::create_private_dir_new(&path)
            .context("create restore staging directory")?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        // The database and the sidecars SQLite can leave beside it when a copy fails.
        remove_partial(&self.0);
    }
}

/// Create a new directory and return the recovery secret. Existing paths are never overwritten.
pub fn create_new(dir: &Path) -> Result<Zeroizing<String>> {
    create_new_with(dir, &WindowsKeys)
}

fn create_new_with(dir: &Path, keys: &impl Keys) -> Result<Zeroizing<String>> {
    prepare_new_store(dir, keys)?;
    let key = recovery::generate()?;
    let id = keys.insert(&key).inspect_err(|_| remove_partial(dir))?;
    finish_or_undo(dir, keys, id, || {
        drop(footnote_search::store::open_encrypted(
            &dir.join(DB),
            true,
            &key,
        )?);
        write_new(&dir.join(MARKER), READY)
    })?;
    Ok(recovery::encode(&key))
}

/// Open only a completed store. Missing metadata, key or database is an error, never a create request.
pub fn open_existing(dir: &Path, write: bool) -> Result<Connection> {
    open_existing_with(dir, write, &WindowsKeys)
}

/// Copy an existing protected store to a new encrypted backup file.
pub fn backup(dir: &Path, output: &Path) -> Result<()> {
    backup_with(dir, output, &WindowsKeys)
}

fn backup_with(dir: &Path, output: &Path, keys: &impl Keys) -> Result<()> {
    let key = unlock(dir, keys)?;
    // `copy_encrypted` keys the source, checks cipher status, reads `sqlite_master` and requires the current schema
    // before it writes anything, so a separate open would only repeat that work.
    footnote_search::store::copy_encrypted(&dir.join(DB), output, &key)
}

/// Restore an encrypted backup to a new store and register its recovered key locally.
pub fn restore_new(dir: &Path, backup: &Path, recovery_text: &str) -> Result<()> {
    restore_new_with(dir, backup, recovery_text, &WindowsKeys)
}

fn restore_new_with(
    dir: &Path,
    backup: &Path,
    recovery_text: &str,
    keys: &impl Keys,
) -> Result<()> {
    let key = recovery::decode(recovery_text)?;
    footnote_core::no_links(dir)?;
    // Stage the verified encrypted copy inside a private sibling folder before `prepare_new_store` runs
    // `abandon_unfinished`, so a wrong key or bad backup fails without touching `dir` and runs 2 KDFs instead of 3.
    let parent = dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staging = StagingDir::create_private_in(parent)?;
    let staged_db = staging.path().join(DB);
    footnote_search::store::copy_encrypted(backup, &staged_db, &key)?;
    prepare_new_store(dir, keys)?;
    fs::rename(&staged_db, dir.join(DB))
        .context("move restored database into personal store")
        .inspect_err(|_| remove_partial(dir))?;
    drop(staging);
    let id = keys.insert(&key).inspect_err(|_| remove_partial(dir))?;
    finish_or_undo(dir, keys, id, || write_new(&dir.join(MARKER), READY))
}

fn open_existing_with(dir: &Path, write: bool, keys: &impl Keys) -> Result<Connection> {
    let key = unlock(dir, keys)?;
    footnote_search::store::open_encrypted_existing(&dir.join(DB), write, &key)
}

/// Reveal the recovery secret only after verifying that it opens the store's database.
pub fn recovery_text(dir: &Path) -> Result<Zeroizing<String>> {
    recovery_text_with(dir, &WindowsKeys)
}

fn recovery_text_with(dir: &Path, keys: &impl Keys) -> Result<Zeroizing<String>> {
    let key = unlock(dir, keys)?;
    drop(footnote_search::store::open_encrypted_existing(
        &dir.join(DB),
        false,
        &key,
    )?);
    Ok(recovery::encode(&key))
}

fn unlock(dir: &Path, keys: &impl Keys) -> Result<Zeroizing<[u8; 32]>> {
    footnote_core::no_links(dir)?;
    if read_exact_file::<{ READY.len() }>(&dir.join(MARKER))? != READY {
        bail!("personal store is incomplete or has an unsupported version");
    }
    let id = read_exact_file::<16>(&dir.join(KEY_ID))?;
    keys.load(&id)?
        .context("personal store key is unavailable; restore it from recovery")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::HashMap};

    #[derive(Default)]
    struct FixtureKeys(RefCell<HashMap<[u8; 16], [u8; 32]>>);
    impl Keys for FixtureKeys {
        fn insert(&self, key: &[u8; 32]) -> Result<[u8; 16]> {
            let id = [0x31; 16];
            self.0.borrow_mut().insert(id, *key);
            Ok(id)
        }
        fn load(&self, id: &[u8; 16]) -> Result<Option<Zeroizing<[u8; 32]>>> {
            Ok(self.0.borrow().get(id).copied().map(Zeroizing::new))
        }
        fn delete(&self, id: &[u8; 16]) -> Result<()> {
            self.0.borrow_mut().remove(id);
            Ok(())
        }
    }

    #[test]
    fn empty_directory_is_only_abandoned_after_the_recency_window() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        let keys = FixtureKeys::default();
        fs::create_dir(&dir).unwrap();
        let now = std::time::SystemTime::now();
        assert!(abandon_unfinished_at(&dir, &keys, now).is_err());
        assert!(dir.is_dir());
        abandon_unfinished_at(&dir, &keys, now + std::time::Duration::from_secs(3600)).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn losing_key_id_creation_preserves_the_winning_store() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(KEY_ID), [9; 16]).unwrap();
        fs::write(dir.join(DB), b"winner").unwrap();
        let keys = FixtureKeys::default();
        let id = keys.insert(&[7; 32]).unwrap();
        assert!(finish_or_undo(&dir, &keys, id, || Ok(())).is_err());
        assert!(keys.load(&id).unwrap().is_none());
        assert_eq!(fs::read(dir.join(KEY_ID)).unwrap(), [9; 16]);
        assert_eq!(fs::read(dir.join(DB)).unwrap(), b"winner");
    }

    #[test]
    fn created_and_restored_directories_are_private() {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("icacls")
                .arg(tmp.path())
                .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
                .status()
                .unwrap();
            assert!(status.success());
        }
        let original = tmp.path().join("original");
        let restored = tmp.path().join("restored");
        let backup = tmp.path().join("backup.db");
        let keys = FixtureKeys::default();
        let token = create_new_with(&original, &keys).unwrap();
        let key = recovery::decode(&token).unwrap();
        footnote_search::store::copy_encrypted(&original.join(DB), &backup, &key).unwrap();
        restore_new_with(&restored, &backup, &token, &keys).unwrap();
        for dir in [&original, &restored] {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
            #[cfg(windows)]
            {
                let output = std::process::Command::new("powershell")
                    .args(["-NoProfile", "-Command", "$a = [System.IO.Directory]::GetAccessControl($env:FOOTNOTE_TEST_DIR); $user = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; if (!$a.AreAccessRulesProtected) { exit 1 }; foreach ($r in $a.Access) { $sid = $r.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value; if ($r.IsInherited -or ($r.AccessControlType -eq 'Allow' -and $sid -ne $user -and $sid -ne 'S-1-5-18')) { exit 2 } }"])
                    .env("FOOTNOTE_TEST_DIR", dir)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "ACL is not private: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }

    /// Writes the key, then breaks the next step: the database path becomes a folder, so opening it fails.
    struct BreakAfterInsert<'a>(&'a FixtureKeys, &'a Path);
    impl Keys for BreakAfterInsert<'_> {
        fn insert(&self, key: &[u8; 32]) -> Result<[u8; 16]> {
            fs::create_dir(self.1.join(DB)).unwrap();
            self.0.insert(key)
        }
        fn load(&self, id: &[u8; 16]) -> Result<Option<Zeroizing<[u8; 32]>>> {
            self.0.load(id)
        }
        fn delete(&self, id: &[u8; 16]) -> Result<()> {
            self.0.delete(id)
        }
    }

    #[test]
    fn a_failed_creation_leaves_no_credential_and_no_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        let keys = FixtureKeys::default();
        assert!(create_new_with(&dir, &BreakAfterInsert(&keys, &dir)).is_err());
        assert!(keys.0.borrow().is_empty(), "the written key was deleted");
        assert!(!dir.exists(), "the partial folder was removed");
        assert!(create_new_with(&dir, &keys).is_ok(), "a retry starts clean");
    }

    #[test]
    fn a_crashed_creation_is_cleaned_up_by_the_next_attempt_only_when_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        let keys = FixtureKeys::default();
        let orphan = keys.insert(&[7; 32]).unwrap();
        fs::create_dir(&dir).unwrap();
        // A crash after the key and its id were written, before the database and the ready marker.
        fs::write(dir.join(KEY_ID), orphan).unwrap();
        let recent = create_new_with(&dir, &keys).unwrap_err().to_string();
        assert!(recent.contains("another process"), "{recent}"); // could still be running elsewhere
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(dir.join(KEY_ID))
            .unwrap()
            .set_modified(old)
            .unwrap();
        fs::write(tmp.path().join("other"), "").unwrap();
        create_new_with(&dir, &keys).unwrap();
        // The fixture store reuses one id: the orphan's key is gone, replaced by the new store's.
        assert_ne!(
            *keys.load(&orphan).unwrap().unwrap(),
            [7; 32],
            "the orphaned key was deleted"
        );
        assert!(dir.join(MARKER).exists());

        // An unfinished folder holding anything else is never cleaned up.
        let other = tmp.path().join("kept");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("notes.md"), "mine").unwrap();
        assert!(
            create_new_with(&other, &keys)
                .unwrap_err()
                .to_string()
                .contains("other files")
        );
        assert_eq!(fs::read_to_string(other.join("notes.md")).unwrap(), "mine");
    }

    fn link_file(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    fn age(path: &Path, secs: u64) {
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    #[test]
    fn an_unfinished_folder_holding_a_link_is_never_cleaned_up() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        let keys = FixtureKeys::default();
        let outside = tmp.path().join("outside.db");
        fs::write(&outside, "not ours").unwrap();
        age(&outside, 3600); // an old target would make a followed link look abandoned
        fs::create_dir(&dir).unwrap();
        if !link_file(&outside, &dir.join(DB)) {
            return; // creating links needs a privilege this machine does not grant
        }
        let err = create_new_with(&dir, &keys).unwrap_err().to_string();
        assert!(err.contains("link"), "{err}");
        assert!(fs::symlink_metadata(dir.join(DB)).is_ok(), "link kept");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "not ours");
    }

    #[test]
    fn missing_ready_marker_with_non_empty_db_survives_init_and_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        let backup = tmp.path().join("backup.db");
        let keys = FixtureKeys::default();
        let token = create_new_with(&dir, &keys).unwrap();
        let key = recovery::decode(&token).unwrap();
        footnote_search::store::copy_encrypted(&dir.join(DB), &backup, &key).unwrap();
        let id = read_exact_file::<16>(&dir.join(KEY_ID)).unwrap();
        let db_bytes = fs::read(dir.join(DB)).unwrap();
        assert!(!db_bytes.is_empty());

        fs::remove_file(dir.join(MARKER)).unwrap();
        age(&dir.join(KEY_ID), 3600);
        age(&dir.join(DB), 3600);

        let init_err = create_new_with(&dir, &keys).unwrap_err().to_string();
        assert!(init_err.contains(DB), "{init_err}");
        assert!(
            init_err.contains("remove the folder manually"),
            "{init_err}"
        );
        assert_eq!(fs::read(dir.join(DB)).unwrap(), db_bytes);
        assert_eq!(fs::read(dir.join(KEY_ID)).unwrap(), id);
        assert_eq!(keys.load(&id).unwrap().as_deref(), Some(&*key));

        let restore_err = restore_new_with(&dir, &backup, &token, &keys)
            .unwrap_err()
            .to_string();
        assert!(restore_err.contains(DB), "{restore_err}");
        assert!(
            restore_err.contains("remove the folder manually"),
            "{restore_err}"
        );
        assert_eq!(fs::read(dir.join(DB)).unwrap(), db_bytes);
        assert_eq!(fs::read(dir.join(KEY_ID)).unwrap(), id);
        assert_eq!(keys.load(&id).unwrap().as_deref(), Some(&*key));
    }

    #[test]
    fn missing_ready_marker_with_non_empty_wal_or_journal_survives() {
        for sidecar in ["memory.db-wal", "memory.db-journal"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("personal");
            let keys = FixtureKeys::default();
            let id = keys.insert(&[7; 32]).unwrap();
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join(KEY_ID), id).unwrap();
            fs::write(dir.join(DB), b"").unwrap();
            fs::write(dir.join(sidecar), b"uncheckpointed").unwrap();
            age(&dir.join(KEY_ID), 3600);
            age(&dir.join(DB), 3600);
            age(&dir.join(sidecar), 3600);

            let err = create_new_with(&dir, &keys).unwrap_err().to_string();
            assert!(err.contains(sidecar), "{err}");
            assert!(err.contains("remove the folder manually"), "{err}");
            assert_eq!(fs::read(dir.join(sidecar)).unwrap(), b"uncheckpointed");
            assert_eq!(fs::read(dir.join(KEY_ID)).unwrap(), id);
            assert_eq!(*keys.load(&id).unwrap().unwrap(), [7; 32]);
        }
    }

    // Windows only: its `SystemTime` starts in 1601, so a representable instant can sit inside the 120 s window.
    #[cfg(windows)]
    #[test]
    fn a_clock_near_its_minimum_refuses_instead_of_panicking() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        let keys = FixtureKeys::default();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(KEY_ID), [0x31; 16]).unwrap();
        age(&dir.join(KEY_ID), 3600);
        // Windows dates start in 1601, 11_644_473_600 s before the Unix epoch; 60 s after that is inside the 120 s window.
        let now = std::time::SystemTime::UNIX_EPOCH
            .checked_sub(std::time::Duration::from_secs(11_644_473_600 - 60))
            .unwrap();
        let err = abandon_unfinished_at(&dir, &keys, now).unwrap_err();
        assert!(err.to_string().contains("clock"), "{err}");
        assert!(dir.join(KEY_ID).exists(), "nothing was removed");
    }

    #[test]
    fn initializes_reopens_and_never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        let keys = FixtureKeys::default();
        let recovery = create_new_with(&dir, &keys).unwrap();
        assert_eq!(&*recovery, &*recovery_text_with(&dir, &keys).unwrap());
        let key = recovery::decode(&recovery).unwrap();
        let c = open_existing_with(&dir, true, &keys).unwrap();
        c.execute("INSERT INTO sources (root,path,sha256,revision,status,extractor) VALUES ('','memory:fixture','hash',1,'indexed','memory')", []).unwrap();
        drop(c);
        assert!(create_new_with(&dir, &keys).is_err());
        let c =
            footnote_search::store::open_encrypted_existing(&dir.join(DB), false, &key).unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(!dir.join("memory.db.tantivy").exists());
    }

    #[test]
    fn incomplete_or_missing_components_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        let keys = FixtureKeys::default();
        fs::create_dir(&dir).unwrap();
        assert!(open_existing_with(&dir, true, &keys).is_err());
        assert!(!dir.join(DB).exists());
        write_new(&dir.join(KEY_ID), &[0x31; 16]).unwrap();
        write_new(&dir.join(MARKER), READY).unwrap();
        fs::write(dir.join(KEY_ID), [0x31; 15]).unwrap();
        assert!(open_existing_with(&dir, true, &keys).is_err());
        assert!(!dir.join(DB).exists());
        fs::write(dir.join(KEY_ID), [0x31; 16]).unwrap();
        assert!(open_existing_with(&dir, true, &keys).is_err());
        assert!(!dir.join(DB).exists());
        keys.0.borrow_mut().insert([0x31; 16], [0x42; 32]);
        assert!(open_existing_with(&dir, true, &keys).is_err());
        assert!(recovery_text_with(&dir, &keys).is_err());
        assert!(!dir.join(DB).exists());
        fs::write(dir.join(DB), b"").unwrap();
        assert!(open_existing_with(&dir, true, &keys).is_err());
        assert_eq!(fs::metadata(dir.join(DB)).unwrap().len(), 0);
        fs::write(dir.join(DB), b"not a database").unwrap();
        assert!(open_existing_with(&dir, true, &keys).is_err());
        assert_eq!(fs::read(dir.join(DB)).unwrap(), b"not a database");
    }

    #[test]
    fn unavailable_key_store_leaves_no_usable_or_plaintext_database() {
        struct Unavailable;
        impl Keys for Unavailable {
            fn insert(&self, _: &[u8; 32]) -> Result<[u8; 16]> {
                bail!("fixture store unavailable")
            }
            fn load(&self, _: &[u8; 16]) -> Result<Option<Zeroizing<[u8; 32]>>> {
                bail!("fixture store unavailable")
            }
            fn delete(&self, _: &[u8; 16]) -> Result<()> {
                bail!("fixture store unavailable")
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        assert!(create_new_with(&dir, &Unavailable).is_err());
        assert!(!dir.join(DB).exists());
        assert!(!dir.join(MARKER).exists());
        assert!(open_existing_with(&dir, true, &Unavailable).is_err());
    }

    #[test]
    fn real_windows_store_initializes_and_reopens_fixture() {
        struct Cleanup(windows_keystore::KeyId);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                windows_keystore::delete_fixture(&self.0);
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        let recovery = create_new(&dir).unwrap();
        let id =
            windows_keystore::KeyId::from_bytes(read_exact_file::<16>(&dir.join(KEY_ID)).unwrap());
        let cleanup = Cleanup(id);
        let key = recovery::decode(&recovery).unwrap();
        let c = open_existing(&dir, true).unwrap();
        c.execute("INSERT INTO sources (root,path,sha256,revision,status,extractor) VALUES ('','memory:fixture','hash',1,'indexed','memory')", []).unwrap();
        drop(c);
        let c =
            footnote_search::store::open_encrypted_existing(&dir.join(DB), false, &key).unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        drop(c);
        drop(cleanup);
        assert!(windows_keystore::load(&id).unwrap().is_none());
        assert!(open_existing(&dir, true).is_err());
    }

    #[test]
    fn backup_copies_a_store_and_a_wrong_key_leaves_nothing_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("personal");
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();
        let keys = FixtureKeys::default();
        let token = create_new_with(&dir, &keys).unwrap();
        backup_with(&dir, &out.join("good.db"), &keys).unwrap();
        let key = recovery::decode(&token).unwrap();
        footnote_search::store::open_encrypted_existing(&out.join("good.db"), false, &key).unwrap();
        // The credential store hands back a key that does not open the database.
        keys.0.borrow_mut().insert([0x31; 16], [0x42; 32]);
        assert!(backup_with(&dir, &out.join("bad.db"), &keys).is_err());
        let names: Vec<_> = fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["good.db"], "no output or temp file was left");
    }

    #[test]
    fn a_bad_recovery_key_never_touches_an_existing_unfinished_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let original = tmp.path().join("original");
        let target = tmp.path().join("restored");
        let backup = tmp.path().join("backup.db");
        let keys = FixtureKeys::default();
        let token = create_new_with(&original, &keys).unwrap();
        let key = recovery::decode(&token).unwrap();
        footnote_search::store::copy_encrypted(&original.join(DB), &backup, &key).unwrap();
        // An abandoned creation sits at the destination, old enough to be cleaned up by a restore that goes ahead.
        let orphan = keys.insert(&[7; 32]).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join(KEY_ID), orphan).unwrap();
        age(&target.join(KEY_ID), 3600);
        let wrong = recovery::encode(&[0x88; 32]);
        assert!(restore_new_with(&target, &backup, &wrong, &keys).is_err());
        assert!(target.join(KEY_ID).exists(), "the folder was left alone");
        assert_eq!(*keys.load(&orphan).unwrap().unwrap(), [7; 32]);
    }

    #[test]
    fn dropping_a_staging_folder_removes_the_database_and_its_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = StagingDir::create_private_in(tmp.path()).unwrap();
        let path = staging.path().to_path_buf();
        for name in [DB, "memory.db-journal", "memory.db-wal", "memory.db-shm"] {
            fs::write(path.join(name), b"x").unwrap();
        }
        drop(staging);
        assert!(!path.exists(), "nothing is left behind");
    }

    #[test]
    fn store_metadata_is_never_read_through_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::write(real.join(KEY_ID), [0x31; 16]).unwrap();
        let junction = tmp.path().join("junction");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&real)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J failed");
        assert!(read_exact_file::<16>(&junction.join(KEY_ID)).is_err());
        assert!(read_exact_file::<16>(&junction).is_err());
        let link = tmp.path().join("link.id");
        if link_file(&real.join(KEY_ID), &link) {
            assert!(read_exact_file::<16>(&link).is_err());
        }
    }

    #[test]
    fn restore_rejects_wrong_keys_and_existing_destinations() {
        let tmp = tempfile::tempdir().unwrap();
        let original = tmp.path().join("original");
        let target = tmp.path().join("restored");
        let backup = tmp.path().join("backup.db");
        let keys = FixtureKeys::default();
        let token = create_new_with(&original, &keys).unwrap();
        let key = recovery::decode(&token).unwrap();
        let c = open_existing_with(&original, true, &keys).unwrap();
        c.execute("INSERT INTO sources (root,path,sha256,revision,status,extractor) VALUES ('','memory:fixture','hash',1,'indexed','memory')", []).unwrap();
        drop(c);
        footnote_search::store::copy_encrypted(&original.join(DB), &backup, &key).unwrap();
        let wrong = recovery::encode(&[0x88; 32]);
        assert!(restore_new_with(&target, &backup, &wrong, &keys).is_err());
        assert!(!target.exists());
        restore_new_with(&target, &backup, &token, &keys).unwrap();
        assert!(restore_new_with(&target, &backup, &token, &keys).is_err());
        let c = open_existing_with(&target, false, &keys).unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        let leftovers: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".footnote-restore-")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "restore staging directories must be cleaned up: {leftovers:?}"
        );
    }
}
