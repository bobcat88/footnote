//! Shared per-session `"already shown"` log across hooks and MCP (#60).
//!
//! Two binding modes:
//! 1. Explicit session file (`FOOTNOTE_CONTEXT_SESSION_FILE`, e.g. Codex wrapper):
//!    when this variable is set, binding fails closed if the file is missing,
//!    unreadable, or mismatched — it never silently falls back to PID binding.
//! 2. Automatic parent-process join key (when `FOOTNOTE_CONTEXT_SESSION_FILE` is
//!    unset): binds hooks and MCP through `(parent_pid, parent_start, project,
//!    canonical_cwd, db)` stored in `<state>/memory-hook/proc-<hash>.json`.
//!
//! Security invariants:
//! - Concurrent agent sessions have distinct `(parent_pid, parent_start)` and never
//!   share a shown-log.
//! - Switching project or working directory changes the key and never reads another
//!   project's shown-log.
//! - `personal` (and `global`/`user`) scope items are never written to or readable
//!   from the shared shown-log.
//! - Partial/truncated excerpts are never recorded as shown and never suppress full
//!   `footnote_get`.
use anyhow::Result;
use footnote_core::Sha256;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// Maximum entries kept in one session's shown-log (bounded disk footprint).
const MAX_SHOWN_ENTRIES: usize = 512;
/// Maximum cached doc site keys kept in one session's shown-log.
const MAX_SHOWN_DOCS: usize = 128;
/// Maximum size accepted when reading a binding file.
const MAX_BINDING_BYTES: usize = 8192;
/// Age after which orphaned `proc-*.json` and `proc-*.lock` files are pruned (best-effort, bounded).
pub(crate) const PROCESS_FILE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Stale files one pass removes. Fresh ones never count, so they cannot keep a pass from reaching stale ones.
const MAX_PRUNE_REMOVALS: usize = 32;

/// Kernel-verified identity of an ancestor process: PID plus immutable creation timestamp
/// so PID reuse after exit can never collide with an earlier session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct ProcessIdentity {
    pub(crate) pid: u32,
    pub(crate) start_time: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum BindingKind {
    SessionFile { session: String },
    Process { parent_pid: u32, parent_start: u64 },
}

/// Wire format of `FOOTNOTE_CONTEXT_SESSION_FILE` written by host wrappers.
#[derive(Deserialize)]
struct RawFileBinding {
    session: String,
    project: String,
    cwd: PathBuf,
    #[serde(default)]
    conversation_id: Option<String>,
}

/// Validated session-context binding shared between hooks and MCP.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Binding {
    #[serde(flatten)]
    kind: BindingKind,
    project: String,
    cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conversation_id: Option<String>,
}

/// Environment variables checked (in priority order) to isolate concurrent
/// conversations/threads sharing the same parent process and workspace.
/// `CLAUDE_CODE_SESSION_ID` is left out on purpose: `/clear` changes it, so a handoff saved before would never be delivered.
const CONVERSATION_ID_ENV_VARS: &[&str] = &[
    "FOOTNOTE_CONVERSATION_ID",
    "T3_THREAD_ID",
    "T3CODE_THREAD_ID",
    "CLAUDE_SESSION_ID",
    "CODEX_THREAD_ID",
    "FOOTNOTE_SESSION",
];

fn conversation_id_from_env_with<F>(mut get_var: F) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    for name in CONVERSATION_ID_ENV_VARS {
        if let Some(val) = get_var(name) {
            let trimmed = val.trim();
            if !trimmed.is_empty()
                && trimmed.chars().count() <= 256
                && !trimmed.chars().any(char::is_control)
            {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn normalize_project(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed == "user" {
        "global".to_string()
    } else {
        trimmed
    }
}

fn is_valid_project(project: &str) -> bool {
    !project.is_empty()
        && project.chars().count() <= 200
        && !project.chars().any(char::is_control)
        && !matches!(project, "global" | "user" | "personal")
}

impl Binding {
    /// Whether the caller explicitly requested file-based binding via env.
    /// When true, binding must fail closed and never fall back to parent-process binding.
    #[must_use]
    pub(crate) fn has_explicit_env() -> bool {
        std::env::var_os("FOOTNOTE_CONTEXT_SESSION_FILE").is_some()
    }

    /// Load an explicit session binding from `FOOTNOTE_CONTEXT_SESSION_FILE`.
    #[must_use]
    pub(crate) fn load() -> Option<Self> {
        let path = PathBuf::from(std::env::var_os("FOOTNOTE_CONTEXT_SESSION_FILE")?);
        Self::load_from_path(&path)
    }

    fn load_from_path(path: &Path) -> Option<Self> {
        if !path.is_absolute() || footnote_core::no_links(path).is_err() {
            return None;
        }
        let file = footnote_core::state::open_regular_read(path).ok()?;
        if file.metadata().ok()?.len() > MAX_BINDING_BYTES as u64 {
            return None;
        }
        let mut bytes = Vec::new();
        file.take((MAX_BINDING_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > MAX_BINDING_BYTES {
            return None;
        }
        let raw: RawFileBinding = serde_json::from_slice(&bytes).ok()?;
        Self {
            kind: BindingKind::SessionFile {
                session: raw.session,
            },
            project: raw.project,
            cwd: raw.cwd,
            conversation_id: raw.conversation_id.or_else(Self::conversation_id_from_env),
        }
        .validate()
    }

    /// Resolve the active conversation/thread discriminator using `get_var`.
    #[must_use]
    pub(crate) fn conversation_id_from_env_with<F>(get_var: F) -> Option<String>
    where
        F: FnMut(&str) -> Option<String>,
    {
        conversation_id_from_env_with(get_var)
    }

    /// Resolve the active conversation/thread discriminator from process environment.
    #[must_use]
    pub(crate) fn conversation_id_from_env() -> Option<String> {
        Self::conversation_id_from_env_with(|name| std::env::var(name).ok())
    }

    /// Construct a validated parent-process binding for `(proc, project, cwd)`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_process(proc: ProcessIdentity, project: &str, cwd: &Path) -> Option<Self> {
        Self::from_process_with_conversation(proc, project, cwd, None)
    }

    /// Construct a validated parent-process binding for `(proc, project, cwd, conversation_id)`.
    #[must_use]
    pub(crate) fn from_process_with_conversation(
        proc: ProcessIdentity,
        project: &str,
        cwd: &Path,
        conversation_id: Option<&str>,
    ) -> Option<Self> {
        let abs_cwd = if cwd.is_absolute() {
            cwd.to_path_buf()
        } else {
            std::path::absolute(cwd).ok()?
        };
        Self {
            kind: BindingKind::Process {
                parent_pid: proc.pid,
                parent_start: proc.start_time,
            },
            project: normalize_project(project),
            cwd: abs_cwd,
            conversation_id: conversation_id.map(str::to_string),
        }
        .validate()
    }

    /// Resolve the binding for an MCP client process (`serve --mcp` or `mcp` proxy).
    /// Honors `FOOTNOTE_CONTEXT_SESSION_FILE` exclusively when set; otherwise binds
    /// to the immediate parent agent process `(ppid, start_time, project, cwd)` and
    /// any active conversation/thread env discriminator.
    #[must_use]
    pub(crate) fn load_for_mcp(project: Option<&str>, cwd: &Path) -> Option<Self> {
        if Self::has_explicit_env() {
            return Self::load();
        }
        let project = project?;
        let parent = current_parent_process()?;
        let conv_id = Self::conversation_id_from_env();
        Self::from_process_with_conversation(parent, project, cwd, conv_id.as_deref())
    }

    /// Resolve bindings for a hook invocation.
    /// - If `FOOTNOTE_CONTEXT_SESSION_FILE` is set, returns at most that one explicit
    ///   binding (failing closed if missing or mismatched).
    /// - Otherwise returns the immediate parent process binding, plus the grandparent
    ///   binding when the hook was invoked via a transient shell wrapper (`cmd.exe`,
    ///   `sh`, `bash`, `pwsh`, etc.) so shell-wrapped hooks join direct-spawned MCP.
    #[must_use]
    pub(crate) fn for_hook(session: &str, project: &str, cwd: &Path) -> Vec<Self> {
        if Self::has_explicit_env() {
            return Self::load()
                .filter(|b| b.accepts(session, project, cwd))
                .into_iter()
                .collect();
        }
        let mut out = Vec::with_capacity(2);
        let Some(parent) = current_parent_process() else {
            return out;
        };
        let conv_id = Self::conversation_id_from_env();
        if let Some(b) =
            Self::from_process_with_conversation(parent, project, cwd, conv_id.as_deref())
        {
            out.push(b);
        }
        if let Some(grandparent) = hook_shell_grandparent(parent)
            && grandparent != parent
            && let Some(b) =
                Self::from_process_with_conversation(grandparent, project, cwd, conv_id.as_deref())
        {
            out.push(b);
        }
        out
    }

    /// Validate a binding (used both locally and after deserializing from the daemon handshake).
    #[must_use]
    pub(crate) fn validate(mut self) -> Option<Self> {
        let project = normalize_project(&self.project);
        if !is_valid_project(&project) || !self.cwd.is_absolute() {
            return None;
        }
        if footnote_core::no_links(&self.cwd).is_err() {
            return None;
        }
        match &self.kind {
            BindingKind::SessionFile { session } => {
                if !valid_session(session) {
                    return None;
                }
            }
            BindingKind::Process {
                parent_pid,
                parent_start,
            } => {
                if *parent_pid == 0 || *parent_start == 0 {
                    return None;
                }
            }
        }
        if let Some(raw_conv) = self.conversation_id.take() {
            let trimmed = raw_conv.trim();
            if !trimmed.is_empty() {
                if trimmed.chars().count() > 256 || trimmed.chars().any(char::is_control) {
                    return None;
                }
                self.conversation_id = Some(trimmed.to_string());
            }
        }
        self.project = project;
        self.cwd = self.cwd.canonicalize().ok()?;
        Some(self)
    }

    #[must_use]
    pub(crate) fn accepts(&self, session: &str, project: &str, cwd: &Path) -> bool {
        let project_ok = self.project == normalize_project(project);
        let cwd_ok = cwd.canonicalize().is_ok_and(|c| c == self.cwd);
        let id_ok = match &self.kind {
            BindingKind::SessionFile { session: expected } => expected == session,
            BindingKind::Process { .. } => true,
        };
        id_ok && project_ok && cwd_ok
    }

    #[must_use]
    pub(crate) fn session(&self) -> Option<&str> {
        match &self.kind {
            BindingKind::SessionFile { session } => Some(session.as_str()),
            BindingKind::Process { .. } => None,
        }
    }

    #[must_use]
    pub(crate) fn is_process(&self) -> bool {
        matches!(self.kind, BindingKind::Process { .. })
    }

    #[must_use]
    pub(crate) fn project(&self) -> &str {
        &self.project
    }

    #[must_use]
    pub(crate) fn for_project(&self, project: &str) -> bool {
        self.project == normalize_project(project)
    }

    #[must_use]
    pub(crate) fn key(&self, db: &Path) -> Option<[u8; 32]> {
        let db = canonical_db(db)?;
        let mut hash = Sha256::new();
        let mut feed = |field: &[u8]| {
            hash.update((field.len() as u64).to_le_bytes());
            hash.update(field);
        };
        match &self.kind {
            BindingKind::SessionFile { session } => {
                feed(b"file");
                feed(session.as_bytes());
            }
            BindingKind::Process {
                parent_pid,
                parent_start,
            } => {
                feed(b"proc");
                feed(&parent_pid.to_le_bytes());
                feed(&parent_start.to_le_bytes());
            }
        }
        feed(self.project.as_bytes());
        feed(self.cwd.as_os_str().as_encoded_bytes());
        feed(db.as_os_str().as_encoded_bytes());
        if let Some(conv_id) = self.conversation_id.as_deref().filter(|s| !s.is_empty()) {
            feed(b"conv");
            feed(conv_id.as_bytes());
        }
        Some(hash.finalize())
    }

    /// Deterministic private state stem, JSON filename, and lock filename for process-bound shown-logs.
    #[must_use]
    fn process_filenames(&self, db: &Path) -> Option<(String, String, String)> {
        if !self.is_process() {
            return None;
        }
        let key = self.key(db)?;
        let hex = footnote_core::hex_lower(&key[..16]);
        let stem = format!("proc-{hex}");
        let json_name = format!("{stem}.json");
        let lock_name = format!("{stem}.lock");
        Some((stem, json_name, lock_name))
    }
}

/// `db.canonicalize()`, remembered for the last database: one hook asks for the same key on every binding and write.
/// A failure is not remembered.
fn canonical_db(db: &Path) -> Option<PathBuf> {
    static LAST: std::sync::Mutex<Option<(PathBuf, PathBuf)>> = std::sync::Mutex::new(None);
    let mut last = LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((asked, found)) = last.as_ref()
        && asked == db
    {
        return Some(found.clone());
    }
    let found = db.canonicalize().ok()?;
    *last = Some((db.to_path_buf(), found.clone()));
    Some(found)
}

/// Whether `db` is an encrypted store, also when reached through a link: its memory text must not leave it as plaintext
/// or as a guessable digest in a state file (#1134).
pub(crate) fn encrypted_store(db: &Path) -> bool {
    crate::app::personal_dir(db).is_some()
        || canonical_db(db).is_some_and(|canon| crate::app::personal_dir(&canon).is_some())
}

pub(crate) fn valid_session(session: &str) -> bool {
    session.len() == 36
        && session.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn is_zero_epoch(n: &u64) -> bool {
    *n == 0
}

/// Complete, project-scoped memories already delivered in this bound session.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Delivery {
    key: [u8; 32],
    project: String,
    /// Hook session ID that owns this delivery record (empty if initialized by MCP first).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    session: String,
    /// Monotonic counter incremented by `SessionStart` resets so a stale pre-reset writer
    /// cannot resurrect cleared entries or pollute a fresh post-reset session (#165).
    #[serde(default, skip_serializing_if = "is_zero_epoch")]
    reset_epoch: u64,
    shown: BTreeMap<i64, [u8; 32]>,
    /// Cached Library doc site keys already hinted in this session.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    shown_docs: std::collections::BTreeSet<String>,
    /// True when two distinct hook session IDs shared the same parent process (#798).
    /// Fails closed: readers return `None` and writers keep it ambiguous.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ambiguous: bool,
    /// Of an encrypted store: `shown` holds ids with zeroed digests, so hooks still skip them by id (#1134).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sealed: bool,
}

impl Delivery {
    #[must_use]
    pub(crate) fn new(binding: &Binding, db: &Path) -> Option<Self> {
        Self::new_for_session(binding, db, "")
    }

    #[must_use]
    pub(crate) fn new_for_session(binding: &Binding, db: &Path, session: &str) -> Option<Self> {
        if !is_valid_project(&binding.project) {
            return None;
        }
        Some(Self {
            key: binding.key(db)?,
            project: binding.project.clone(),
            session: session.to_string(),
            reset_epoch: 0,
            shown: BTreeMap::new(),
            shown_docs: std::collections::BTreeSet::new(),
            ambiguous: false,
            sealed: encrypted_store(db),
        })
    }

    #[must_use]
    pub(crate) fn is_ambiguous(&self) -> bool {
        self.ambiguous
    }

    #[must_use]
    pub(crate) fn matches(&self, binding: &Binding, db: &Path) -> bool {
        binding.for_project(&self.project)
            && binding.key(db) == Some(self.key)
            // A record an earlier release wrote for an encrypted store holds digests: never carry it forward.
            && (self.sealed || !encrypted_store(db))
    }

    /// What `shown` keeps of a delivered text. All zeroes matches no text, so `mark` sends a sealed hit again.
    fn digest(&self, text: &str) -> [u8; 32] {
        if self.sealed {
            [0; 32]
        } else {
            Sha256::digest(text)
        }
    }

    /// Whether a hook running under `session` may inherit MCP/hook entries from this record.
    /// Prevents two distinct hook `session_id`s sharing a parent host process from bleeding into
    /// each other while still letting MCP calls (written before or after hooks) sync with the
    /// active session.
    #[must_use]
    pub(crate) fn belongs_to_hook_session(&self, session: &str) -> bool {
        self.session.is_empty() || self.session == session
    }

    pub(crate) fn set_session(&mut self, session: &str) {
        self.session = session.to_string();
    }

    #[must_use]
    pub(crate) fn reset_epoch(&self) -> u64 {
        self.reset_epoch
    }

    pub(crate) fn set_reset_epoch(&mut self, epoch: u64) {
        self.reset_epoch = epoch;
    }

    pub(crate) fn shown_ids(&self) -> impl Iterator<Item = i64> + '_ {
        self.shown.keys().copied()
    }

    pub(crate) fn shown_docs(&self) -> impl Iterator<Item = &str> + '_ {
        self.shown_docs.iter().map(String::as_str)
    }

    #[cfg_attr(not(feature = "library"), allow(dead_code))]
    pub(crate) fn note_doc(&mut self, site: &str) -> bool {
        let key = site.trim().to_ascii_lowercase();
        if key.is_empty()
            || key.chars().count() > 128
            || key.chars().any(char::is_control)
            || self.shown_docs.contains(&key)
            || self.shown_docs.len() >= MAX_SHOWN_DOCS
        {
            return false;
        }
        self.shown_docs.insert(key)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn has_shown_doc(&self, site: &str) -> bool {
        let key = site.trim().to_ascii_lowercase();
        self.shown_docs.contains(&key)
    }

    /// Record a hook-rendered memory if and only if it belongs to this project scope
    /// (never `personal` or `global`) and the rendered text is complete (untruncated).
    pub(crate) fn note(&mut self, hit: &Value, delivered: &str) {
        let Some(scope) = hit["scope"].as_str() else {
            return;
        };
        if normalize_project(scope) != self.project || !is_valid_project(&self.project) {
            return;
        }
        if hit["text"].as_str() != Some(delivered) || delivered.is_empty() {
            return;
        }
        let Some(id) = hit["id"].as_i64() else {
            return;
        };
        if self.shown.contains_key(&id) || self.shown.len() < MAX_SHOWN_ENTRIES {
            self.shown.insert(id, self.digest(delivered));
        }
    }

    /// Record a complete, SQLite-verified project memory returned by MCP so subsequent
    /// hooks and MCP calls in the same session do not repeat it.
    pub(crate) fn note_verified(&mut self, id: i64, scope: &str, text: &str) -> bool {
        if normalize_project(scope) != self.project
            || !is_valid_project(&self.project)
            || text.is_empty()
        {
            return false;
        }
        if !self.shown.contains_key(&id) && self.shown.len() >= MAX_SHOWN_ENTRIES {
            return false;
        }
        let digest = self.digest(text);
        if self.shown.get(&id) == Some(&digest) {
            return false;
        }
        self.shown.insert(id, digest);
        true
    }

    /// Merge shown entries from another matching `Delivery` (preserving bounded capacity).
    pub(crate) fn merge_from(&mut self, other: &Self) -> bool {
        if self.project != other.project {
            return false;
        }
        let mut changed = false;
        for (&id, &digest) in &other.shown {
            let digest = if self.sealed { [0; 32] } else { digest };
            if self.shown.get(&id) == Some(&digest) {
                continue;
            }
            if self.shown.contains_key(&id) || self.shown.len() < MAX_SHOWN_ENTRIES {
                self.shown.insert(id, digest);
                changed = true;
            }
        }
        for site in &other.shown_docs {
            if self.shown_docs.len() >= MAX_SHOWN_DOCS {
                break;
            }
            changed |= self.shown_docs.insert(site.clone());
        }
        changed
    }

    /// Replace `hit` with `{"id": id, "already_shown": true}` when this exact memory
    /// (matching both ID and SHA-256 of its current text) was already delivered in full.
    pub(crate) fn mark(&self, hit: &mut Value) -> bool {
        if let (Some(id), Some(text), Some(path)) = (
            hit["id"].as_i64(),
            hit["text"].as_str(),
            hit["path"].as_str(),
        ) && path.starts_with(footnote_search::store::MEMORY_PREFIX)
            && (hit["status"].is_null() || hit["status"] == "indexed")
            && self
                .shown
                .get(&id)
                .is_some_and(|hash| *hash == Sha256::digest(text))
        {
            *hit = json!({"id": id, "already_shown": true});
            return true;
        }
        false
    }
}

/// A real encrypted store for tests (`FixtureKeys` is private to `footnote-memory`); dropping it deletes its
/// credential, as `tests/personal_cli.rs` does.
#[cfg(all(test, feature = "encryption", windows))]
pub(crate) struct EncryptedStore {
    pub(crate) db: PathBuf,
}

#[cfg(all(test, feature = "encryption", windows))]
impl EncryptedStore {
    pub(crate) fn create(dir: &Path) -> Result<Self> {
        footnote_memory::personal_store::create_new(dir)?;
        Ok(Self {
            db: dir.join("memory.db"),
        })
    }
}

#[cfg(all(test, feature = "encryption", windows))]
impl Drop for EncryptedStore {
    fn drop(&mut self) {
        use windows_sys::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CredDeleteW};
        let Ok(id) = fs::read(self.db.with_file_name("key.id")) else {
            return;
        };
        let target = format!(
            "Footnote/PersonalMemory/v1/{}",
            footnote_core::hex_lower(&id)
        );
        let wide: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 name that lives through the call.
        unsafe { CredDeleteW(wide.as_ptr(), CRED_TYPE_GENERIC, 0) };
    }
}

pub(crate) use crate::atomic::{
    FileLock, lock_file_exclusive, lock_file_shared_if_exists, persist_temp,
};

fn read_process_delivery_unlocked(path: &Path, binding: &Binding, db: &Path) -> Option<Delivery> {
    if footnote_core::no_links(path).is_err() {
        return None;
    }
    let bytes = footnote_core::bounded_read(path).ok()?;
    let delivery: Delivery = serde_json::from_slice(&bytes).ok()?;
    delivery.matches(binding, db).then_some(delivery)
}

fn write_process_delivery_unlocked(dir: &Path, path: &Path, delivery: &Delivery) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temp, delivery)?;
    persist_temp(temp, path)
}

/// Read a process-bound delivery record from `<state>/memory-hook/proc-<hash>.json`.
#[must_use]
pub(crate) fn load_process_delivery(dir: &Path, binding: &Binding, db: &Path) -> Option<Delivery> {
    let (_, filename, lock_filename) = binding.process_filenames(db)?;
    if encrypted_store(db) {
        scrub_legacy_process_files(dir);
    }
    let path = dir.join(filename);
    if !path.exists() {
        return None;
    }
    let _lock = lock_file_shared_if_exists(&dir.join(lock_filename));
    read_process_delivery_unlocked(&path, binding, db).filter(|d| !d.is_ambiguous())
}

/// Atomically persist a process-bound delivery record in private `<state>/memory-hook/`,
/// serializing concurrent read-merge-write cycles per binding while respecting session resets.
pub(crate) fn save_process_delivery(
    dir: &Path,
    binding: &Binding,
    db: &Path,
    delivery: &Delivery,
) -> Result<()> {
    let Some((stem, filename, lock_filename)) = binding.process_filenames(db) else {
        return Ok(());
    };
    if !delivery.matches(binding, db) {
        return Ok(());
    }
    crate::state::ensure_private_dir(dir)?;
    let path = dir.join(&filename);
    let lock_path = dir.join(&lock_filename);
    let wrote = {
        let _lock = lock_file_exclusive(&lock_path)?;
        let to_write = match read_process_delivery_unlocked(&path, binding, db) {
            None => Some(delivery.clone()),
            Some(mut current) => {
                if current.ambiguous || delivery.reset_epoch < current.reset_epoch {
                    None
                } else if !delivery.session.is_empty()
                    && !current.belongs_to_hook_session(&delivery.session)
                {
                    let cleared = Delivery {
                        key: current.key,
                        project: current.project,
                        session: String::new(),
                        reset_epoch: current.reset_epoch.saturating_add(1),
                        shown: BTreeMap::new(),
                        shown_docs: std::collections::BTreeSet::new(),
                        ambiguous: true,
                        sealed: current.sealed,
                    };
                    Some(cleared)
                } else {
                    let mut changed = current.merge_from(delivery);
                    if current.session.is_empty() && !delivery.session.is_empty() {
                        current.set_session(&delivery.session);
                        changed = true;
                    }
                    if delivery.reset_epoch > current.reset_epoch {
                        current.reset_epoch = delivery.reset_epoch;
                        changed = true;
                    }
                    changed.then_some(current)
                }
            }
        };
        if let Some(updated) = to_write {
            write_process_delivery_unlocked(dir, &path, &updated)?;
            true
        } else {
            false
        }
    };
    if wrote {
        prune_process_files_if_due(dir, &stem);
    }
    Ok(())
}

/// Reset a process-bound delivery record at `SessionStart`, bumping its monotonic reset epoch so
/// concurrent stale pre-reset writers cannot resurrect cleared entries (#165).
pub(crate) fn reset_process_delivery(
    dir: &Path,
    binding: &Binding,
    db: &Path,
    delivery: &Delivery,
) -> Result<()> {
    let Some((_, filename, lock_filename)) = binding.process_filenames(db) else {
        return Ok(());
    };
    if !delivery.matches(binding, db) {
        return Ok(());
    }
    crate::state::ensure_private_dir(dir)?;
    let path = dir.join(&filename);
    let lock_path = dir.join(&lock_filename);
    {
        let _lock = lock_file_exclusive(&lock_path)?;
        let existing = read_process_delivery_unlocked(&path, binding, db);
        let next_epoch = existing
            .as_ref()
            .map_or(1, |e| e.reset_epoch.saturating_add(1));
        let fresh = if let Some(e) = existing.filter(|e| {
            e.ambiguous
                || (!e.session.is_empty()
                    && !delivery.session.is_empty()
                    && e.session != delivery.session)
        }) {
            Delivery {
                key: e.key,
                project: e.project,
                session: String::new(),
                reset_epoch: next_epoch,
                shown: BTreeMap::new(),
                shown_docs: std::collections::BTreeSet::new(),
                ambiguous: true,
                sealed: e.sealed,
            }
        } else {
            let mut d = delivery.clone();
            d.reset_epoch = next_epoch;
            d
        };
        write_process_delivery_unlocked(dir, &path, &fresh)?;
    }
    Ok(())
}

/// Mutate the latest on-disk process-bound delivery record under an exclusive per-binding lock.
pub(crate) fn update_process_delivery(
    dir: &Path,
    binding: &Binding,
    db: &Path,
    f: impl FnOnce(&mut Delivery) -> bool,
) -> Result<()> {
    let Some((stem, filename, lock_filename)) = binding.process_filenames(db) else {
        return Ok(());
    };
    crate::state::ensure_private_dir(dir)?;
    let path = dir.join(&filename);
    let lock_path = dir.join(&lock_filename);
    let wrote = {
        let _lock = lock_file_exclusive(&lock_path)?;
        let Some(mut delivery) = read_process_delivery_unlocked(&path, binding, db)
            .or_else(|| Delivery::new(binding, db))
        else {
            return Ok(());
        };
        if delivery.ambiguous {
            return Ok(());
        }
        if f(&mut delivery) {
            write_process_delivery_unlocked(dir, &path, &delivery)?;
            true
        } else {
            false
        }
    };
    if wrote {
        prune_process_files_if_due(dir, &stem);
    }
    Ok(())
}

fn is_stale_regular_file(path: &Path, now: SystemTime) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_file()
            && meta
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > PROCESS_FILE_TTL)
    })
}

pub(crate) fn try_lock_existing(lock_path: &Path) -> Option<FileLock> {
    if footnote_core::no_links(lock_path).is_err() {
        return None;
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = footnote_core::state::retry_windows_sharing(
        Duration::from_secs(1),
        || opts.open(lock_path),
        footnote_core::state::is_windows_sharing_or_lock_error,
    )
    .ok()?;
    let meta = file.metadata().ok()?;
    if footnote_core::is_link_meta(&meta) || !meta.is_file() {
        return None;
    }
    file.try_lock().ok()?;
    let guard = footnote_core::state::FileUnlockGuard(file);
    if !crate::atomic::matches_lock_path(&guard.0, lock_path).ok()? {
        return None;
    }
    Some(guard)
}

pub(crate) fn remove_stale_pair(
    json_path: &Path,
    lock_path: &Path,
    remove_json: bool,
    now: SystemTime,
) {
    if fs::symlink_metadata(lock_path).is_ok() {
        let Some(guard) = try_lock_existing(lock_path) else {
            return;
        };
        if (remove_json && !is_stale_regular_file(json_path, now))
            || (!remove_json
                && (!is_stale_regular_file(lock_path, now)
                    || fs::symlink_metadata(json_path).is_ok()))
        {
            return;
        }
        if remove_json {
            let _ = fs::remove_file(json_path);
        }
        let _ = fs::remove_file(lock_path);
        drop(guard);
    } else if remove_json && is_stale_regular_file(json_path, now) {
        let Ok(guard) = lock_file_exclusive(lock_path) else {
            return;
        };
        if is_stale_regular_file(json_path, now) {
            let _ = fs::remove_file(json_path);
            let _ = fs::remove_file(lock_path);
        }
        drop(guard);
    }
}

const PRUNE_STAMP: &str = ".proc-prune.stamp";
const SCRUB_STAMP: &str = ".proc-scrub-v2.stamp";

/// Whether a delivery record is unsealed or contains a non-zero digest.
fn is_legacy_plaintext_delivery(v: &serde_json::Value) -> bool {
    let real_digest = v["shown"].as_object().is_some_and(|m| {
        m.values().any(|d| {
            d.as_array()
                .is_some_and(|a| a.iter().any(|b| b.as_u64() != Some(0)))
        })
    });
    v["sealed"] != true || real_digest
}

fn is_legacy_plaintext_record(bytes: &[u8]) -> bool {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return false;
    };
    is_legacy_plaintext_delivery(&v)
}

fn has_legacy_session_delivery(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| v.get("delivery").cloned())
        .is_some_and(|d| !d.is_null() && is_legacy_plaintext_delivery(&d))
}

/// Remove only an unsealed `delivery` field from a session file under its exclusive lock.
fn scrub_session_delivery(dir: &Path, path: &Path) -> bool {
    let Ok(_lock) = lock_file_exclusive(&path.with_extension("lock")) else {
        return false;
    };
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    }
    let Ok(bytes) = footnote_core::bounded_read(path) else {
        return false;
    };
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return true;
    };
    let Some(obj) = v.as_object_mut() else {
        return true;
    };
    if !obj
        .get("delivery")
        .is_some_and(|d| !d.is_null() && is_legacy_plaintext_delivery(d))
    {
        return true;
    }
    obj.remove("delivery");
    let Ok(mut temp) = tempfile::NamedTempFile::new_in(dir) else {
        return false;
    };
    if serde_json::to_writer(&mut temp, &v).is_err() {
        return false;
    }
    persist_temp(temp, path).is_ok()
}

/// Once per state directory, with an encrypted store active: remove `proc-*.json` records and unsealed `delivery`
/// fields in session files (#1143, #1177). Best-effort: a locked, vanished or unreadable file is left, and the stamp
/// is not written, so the next recall tries again.
pub(crate) fn scrub_legacy_process_files(dir: &Path) {
    let stamp = dir.join(SCRUB_STAMP);
    if fs::symlink_metadata(&stamp).is_ok() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut done = true;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".json") || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let Ok(bytes) = footnote_core::bounded_read(&path) else {
            done = false;
            continue;
        };
        if name.starts_with("proc-") {
            if is_legacy_plaintext_record(&bytes) && fs::remove_file(&path).is_err() {
                done = false;
            }
        } else if has_legacy_session_delivery(&bytes) && !scrub_session_delivery(dir, &path) {
            done = false;
        }
    }
    if done {
        stamp_prune(&stamp);
    }
}

/// Prune now and remember when, whatever the stamp says: `SessionStart`, once after all its bindings are reset.
pub(crate) fn prune_process_files(dir: &Path) {
    // Every file just reset is fresh, so no stem needs keeping.
    if !prune_stale_process_files(dir, "") {
        stamp_prune(&dir.join(PRUNE_STAMP));
    }
}

fn stamp_prune(stamp: &Path) {
    if footnote_core::no_links(stamp).is_ok() {
        // lint-ignore: let-underscore-write - a lost stamp only makes the next write prune again
        let _ = fs::write(stamp, b"");
    }
}

/// `prune_stale_process_files`, at most once per `PROCESS_FILE_TTL`: it lists the whole directory.
fn prune_process_files_if_due(dir: &Path, keep_stem: &str) {
    let stamp = dir.join(PRUNE_STAMP);
    let recent = fs::symlink_metadata(&stamp)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|age| age < PROCESS_FILE_TTL);
    if !recent && !prune_stale_process_files(dir, keep_stem) {
        stamp_prune(&stamp);
    }
}

/// Remove up to `MAX_PRUNE_REMOVALS` stale process files. Returns `true` when capped before finishing the directory.
fn prune_stale_process_files(dir: &Path, keep_stem: &str) -> bool {
    let now = SystemTime::now();
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        if removed >= MAX_PRUNE_REMOVALS {
            return true;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("proc-") {
            continue;
        }
        let (stem, is_json) = if let Some(stem) = name_str.strip_suffix(".json") {
            (stem, true)
        } else if let Some(stem) = name_str.strip_suffix(".lock") {
            (stem, false)
        } else {
            continue;
        };
        // The listing's own metadata skips fresh files without a second stat on Windows; removal checks again.
        let listed_stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|age| age > PROCESS_FILE_TTL);
        if stem == keep_stem || !listed_stale {
            continue;
        }
        let path = entry.path();
        if !is_stale_regular_file(&path, now) {
            continue;
        }
        if is_json {
            remove_stale_pair(&path, &dir.join(format!("{stem}.lock")), true, now);
        } else {
            let json_path = dir.join(format!("{stem}.json"));
            if fs::symlink_metadata(&json_path).is_err() {
                remove_stale_pair(&json_path, &path, false, now);
            } else if is_stale_regular_file(&json_path, now) {
                remove_stale_pair(&json_path, &path, true, now);
            }
        }
        if fs::symlink_metadata(&path).is_err() {
            removed += 1;
        }
    }
    false
}

fn is_transient_shell_name(name: &str) -> bool {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .trim()
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "sh" | "sh.exe"
            | "bash"
            | "bash.exe"
            | "dash"
            | "zsh"
            | "cmd"
            | "cmd.exe"
            | "powershell"
            | "powershell.exe"
            | "pwsh"
            | "pwsh.exe"
    )
}

#[cfg(windows)]
mod proc_os {
    use super::{ProcessIdentity, is_transient_shell_name};
    use std::ffi::c_void;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME, HANDLE},
        System::Threading::{
            GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
    };

    #[repr(C)]
    struct ProcessBasicInformation {
        exit_status: isize,
        peb_base_address: *mut c_void,
        affinity_mask: usize,
        base_priority: isize,
        unique_process_id: usize,
        inherited_from_unique_process_id: usize,
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationProcess(
            process_handle: HANDLE,
            process_information_class: u32,
            process_information: *mut c_void,
            process_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    fn parent_pid_of_handle(handle: HANDLE) -> Option<u32> {
        let mut pbi = ProcessBasicInformation {
            exit_status: 0,
            peb_base_address: std::ptr::null_mut(),
            affinity_mask: 0,
            base_priority: 0,
            unique_process_id: 0,
            inherited_from_unique_process_id: 0,
        };
        let mut ret_len = 0u32;
        // SAFETY: `pbi` matches Windows `PROCESS_BASIC_INFORMATION` (`class = 0`) and lives through the call.
        let status = unsafe {
            NtQueryInformationProcess(
                handle,
                0,
                (&raw mut pbi).cast::<c_void>(),
                std::mem::size_of::<ProcessBasicInformation>() as u32,
                &raw mut ret_len,
            )
        };
        if status != 0 {
            return None;
        }
        let pid = u32::try_from(pbi.inherited_from_unique_process_id).ok()?;
        (pid > 4).then_some(pid)
    }

    fn start_time_of_handle(handle: HANDLE) -> Option<u64> {
        let mut creation = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exit = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut user = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        // SAFETY: All four `FILETIME` pointers are valid writable stack structs.
        let ok = unsafe {
            GetProcessTimes(
                handle,
                &raw mut creation,
                &raw mut exit,
                &raw mut kernel,
                &raw mut user,
            )
        };
        if ok == 0 {
            return None;
        }
        let ts = ((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64);
        (ts > 0).then_some(ts)
    }

    fn exe_name_of_handle(handle: HANDLE) -> Option<String> {
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` is writable for `len` u16 elements.
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &raw mut len) };
        if ok == 0 || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }

    fn inspect_pid(pid: u32) -> Option<(ProcessIdentity, Option<u32>, Option<String>)> {
        if pid <= 4 {
            return None;
        }
        // SAFETY: `OpenProcess` with read-only limited query right; handle is always closed below.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let start_time = start_time_of_handle(handle);
        let ppid = parent_pid_of_handle(handle);
        let exe = exe_name_of_handle(handle);
        // SAFETY: `handle` is non-null and owned by this function.
        unsafe { CloseHandle(handle) };
        Some((
            ProcessIdentity {
                pid,
                start_time: start_time?,
            },
            ppid,
            exe,
        ))
    }

    type Inspected = (ProcessIdentity, Option<u32>, Option<String>);

    /// Our parent as first inspected: its identity, parent and image name cannot change while we run.
    static PARENT: std::sync::OnceLock<Option<Inspected>> = std::sync::OnceLock::new();

    fn parent() -> Option<&'static Inspected> {
        PARENT
            .get_or_init(|| {
                // SAFETY: `GetCurrentProcess` returns a pseudo-handle that requires no closing.
                inspect_pid(parent_pid_of_handle(unsafe { GetCurrentProcess() })?)
            })
            .as_ref()
    }

    pub(super) fn current_parent_process() -> Option<ProcessIdentity> {
        parent().map(|(id, _, _)| *id)
    }

    pub(super) fn hook_shell_grandparent(of: ProcessIdentity) -> Option<ProcessIdentity> {
        let (verified, gppid, exe) = match parent().filter(|(id, _, _)| id.pid == of.pid) {
            Some(known) => known.clone(),
            None => inspect_pid(of.pid)?,
        };
        if verified.start_time != of.start_time {
            return None;
        }
        if !exe.as_deref().is_some_and(is_transient_shell_name) {
            return None;
        }
        let (gp, _, _) = inspect_pid(gppid?)?;
        Some(gp)
    }
}

#[cfg(target_os = "linux")]
mod proc_os {
    use super::{ProcessIdentity, is_transient_shell_name};
    use std::fs;

    fn parse_proc_stat(pid_str: &str) -> Option<(String, u32, u64)> {
        let raw = fs::read_to_string(format!("/proc/{pid_str}/stat")).ok()?;
        let open = raw.find('(')?;
        let close = raw.rfind(')')?;
        if close <= open {
            return None;
        }
        let comm = raw[open + 1..close].to_string();
        let fields: Vec<&str> = raw[close + 1..].split_whitespace().collect();
        // After `comm`: field 0 = state, field 1 = ppid, field 19 = starttime (22nd field overall).
        let ppid: u32 = fields.get(1)?.parse().ok()?;
        let start_time: u64 = fields.get(19)?.parse().ok()?;
        (start_time > 0).then_some((comm, ppid, start_time))
    }

    /// Our parent's `stat` as first read, with its PID.
    static PARENT: std::sync::OnceLock<(u32, (String, u32, u64))> = std::sync::OnceLock::new();

    fn stat_of(pid: u32) -> Option<(String, u32, u64)> {
        if let Some((known, stat)) = PARENT.get()
            && *known == pid
        {
            return Some(stat.clone());
        }
        parse_proc_stat(&pid.to_string())
    }

    pub(super) fn current_parent_process() -> Option<ProcessIdentity> {
        let (_, ppid, _) = parse_proc_stat("self")?;
        if ppid <= 1 {
            return None;
        }
        let stat = stat_of(ppid)?;
        let start_time = stat.2;
        let _ = PARENT.set((ppid, stat));
        Some(ProcessIdentity {
            pid: ppid,
            start_time,
        })
    }

    pub(super) fn hook_shell_grandparent(parent: ProcessIdentity) -> Option<ProcessIdentity> {
        let (comm, gppid, start_time) = stat_of(parent.pid)?;
        if start_time != parent.start_time || gppid <= 1 || !is_transient_shell_name(&comm) {
            return None;
        }
        let (_, _, gp_start) = parse_proc_stat(&gppid.to_string())?;
        Some(ProcessIdentity {
            pid: gppid,
            start_time: gp_start,
        })
    }
}

/// One `ps -o ppid=,lstart=,comm=` row: the process identity, its parent PID and its command name.
#[cfg(any(all(unix, not(target_os = "linux")), test))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct PsProcInfo {
    identity: ProcessIdentity,
    ppid: u32,
    comm: String,
}

#[cfg(any(all(unix, not(target_os = "linux")), test))]
fn parse_ps_output(pid: u32, stdout: &str) -> Option<PsProcInfo> {
    if pid <= 1 {
        return None;
    }
    // `split_whitespace` already drops leading/trailing whitespace (clippy::trim_split_whitespace).
    let parts: Vec<&str> = stdout.split_whitespace().collect();
    // `ppid` + 5 `lstart` fields (e.g. `Wed Nov 25 18:00:00 2026`) + `comm`.
    if parts.len() < 7 {
        return None;
    }
    let ppid: u32 = parts[0].parse().ok()?;
    let lstart = parts[1..6].join(" ");
    let comm = parts[6..].join(" ");
    let digest: [u8; 32] = Sha256::digest(lstart.as_bytes());
    let start_time = u64::from_le_bytes(digest[..8].try_into().ok()?) | 1;
    Some(PsProcInfo {
        identity: ProcessIdentity { pid, start_time },
        ppid,
        comm,
    })
}

/// Per-process cache of the `ps` lookups a hook needs: the parent row and, when the parent is a
/// transient shell, the grandparent identity. Each `ps` spawn happens at most once per process.
#[cfg(any(all(unix, not(target_os = "linux")), test))]
struct PsParentCache {
    parent: std::sync::OnceLock<Option<PsProcInfo>>,
    grandparent: std::sync::OnceLock<Option<ProcessIdentity>>,
}

#[cfg(any(all(unix, not(target_os = "linux")), test))]
impl PsParentCache {
    const fn new() -> Self {
        Self {
            parent: std::sync::OnceLock::new(),
            grandparent: std::sync::OnceLock::new(),
        }
    }

    fn current_parent_process(
        &self,
        current_ppid: u32,
        mut inspect: impl FnMut(u32) -> Option<PsProcInfo>,
    ) -> Option<ProcessIdentity> {
        self.parent
            .get_or_init(|| inspect(current_ppid))
            .as_ref()
            .map(|info| info.identity)
    }

    fn hook_shell_grandparent(
        &self,
        current_ppid: u32,
        parent: ProcessIdentity,
        mut inspect: impl FnMut(u32) -> Option<PsProcInfo>,
    ) -> Option<ProcessIdentity> {
        if parent.pid == current_ppid {
            let info = self.parent.get_or_init(|| inspect(current_ppid)).as_ref()?;
            if info.identity != parent || !is_transient_shell_name(&info.comm) {
                return None;
            }
            return *self
                .grandparent
                .get_or_init(|| inspect(info.ppid).map(|gp| gp.identity));
        }
        let info = inspect(parent.pid)?;
        if info.identity != parent || !is_transient_shell_name(&info.comm) {
            return None;
        }
        inspect(info.ppid).map(|gp| gp.identity)
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
mod proc_os {
    use super::{ProcessIdentity, PsParentCache, PsProcInfo};
    use std::process::Command;

    static CACHE: PsParentCache = PsParentCache::new();

    fn inspect_ps(pid: u32) -> Option<PsProcInfo> {
        if pid <= 1 {
            return None;
        }
        let out = Command::new("ps")
            .args(["-o", "ppid=,lstart=,comm=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        super::parse_ps_output(pid, &String::from_utf8_lossy(&out.stdout))
    }

    pub(super) fn current_parent_process() -> Option<ProcessIdentity> {
        CACHE.current_parent_process(std::os::unix::process::parent_id(), inspect_ps)
    }

    pub(super) fn hook_shell_grandparent(parent: ProcessIdentity) -> Option<ProcessIdentity> {
        CACHE.hook_shell_grandparent(std::os::unix::process::parent_id(), parent, inspect_ps)
    }
}

#[cfg(not(any(windows, unix)))]
mod proc_os {
    use super::ProcessIdentity;
    pub(super) fn current_parent_process() -> Option<ProcessIdentity> {
        None
    }
    pub(super) fn hook_shell_grandparent(_parent: ProcessIdentity) -> Option<ProcessIdentity> {
        None
    }
}

#[must_use]
pub(crate) fn current_parent_process() -> Option<ProcessIdentity> {
    proc_os::current_parent_process()
}

#[must_use]
pub(crate) fn hook_shell_grandparent(parent: ProcessIdentity) -> Option<ProcessIdentity> {
    proc_os::hook_shell_grandparent(parent)
}

/// Shells between an agent and a process it starts: Claude Code on Windows runs a hook through three.
const MAX_SHELLS: usize = 6;
/// Records kept of which session each agent process is in: their number, and their age since the last change.
const MAX_AGENT_SESSIONS: usize = 256;
const AGENT_SESSION_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const AGENT_SESSIONS_DIR: &str = "agent-sessions";

/// The agent behind this process: its nearest ancestor that is not a shell. A hook and the MCP server of one agent find
/// the same one, and two agents never do. The start time keeps a reused process ID apart.
#[must_use]
pub(crate) fn agent_process() -> Option<ProcessIdentity> {
    let mut process = current_parent_process()?;
    for _ in 0..MAX_SHELLS {
        let Some(above) = hook_shell_grandparent(process) else {
            return Some(process);
        };
        // A parent is older than its child; otherwise its ID was reused. macOS start times are only fingerprints.
        if cfg!(any(windows, target_os = "linux")) && above.start_time > process.start_time {
            return None;
        }
        process = above;
    }
    None
}

/// The session an agent process is in, as its hooks last reported it.
#[derive(Deserialize, Serialize)]
struct AgentSession {
    #[serde(flatten)]
    process: ProcessIdentity,
    session: String,
    /// The process has run another session without saying that it replaced this one, so it may hold several at once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    shared: bool,
}

/// What the record of an agent process says about its session.
#[cfg(any(test, feature = "library"))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Recorded {
    Session(String),
    /// Unreadable, not this process's, or a process with several sessions: no session ID can be trusted for it.
    Unsure,
}

fn agent_session_path(state: &Path, process: ProcessIdentity) -> PathBuf {
    state
        .join(AGENT_SESSIONS_DIR)
        .join(format!("agent-{}-{}.json", process.pid, process.start_time))
}

/// The record of `process`: `None` when there is none.
fn read_agent_session(path: &Path, process: ProcessIdentity) -> Option<Result<AgentSession, ()>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(Err(())),
        Ok(_) => {}
    }
    let record = footnote_core::no_links(path)
        .and_then(|()| footnote_core::bounded_read(path))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<AgentSession>(&bytes).ok())
        .filter(|record| record.process == process);
    Some(record.ok_or(()))
}

/// Which session `process` is in, read when something is saved so that `/clear` and a resume are seen.
#[cfg(any(test, feature = "library"))]
#[must_use]
pub(crate) fn recorded_session(state: &Path, process: ProcessIdentity) -> Option<Recorded> {
    let path = agent_session_path(state, process);
    let _lock = lock_file_shared_if_exists(&state.join(AGENT_SESSIONS_DIR).join(".lock"));
    Some(match read_agent_session(&path, process)? {
        Ok(record) if !record.shared => Recorded::Session(record.session),
        _ => Recorded::Unsure,
    })
}

/// Record that `process` is in `session`. `replaces` says the host announced that this session took the place of the
/// previous one, which only a host running one conversation per process can mean. Writes only when the record changes.
pub(crate) fn note_agent_session(
    state: &Path,
    process: ProcessIdentity,
    session: &str,
    replaces: bool,
) -> Result<()> {
    let path = agent_session_path(state, process);
    let settled = |record: &AgentSession| record.shared || record.session == session;
    if matches!(read_agent_session(&path, process), Some(Ok(record)) if settled(&record)) {
        return Ok(());
    }
    write_agent_session(state, process, session, replaces)
}

fn write_agent_session(
    state: &Path,
    process: ProcessIdentity,
    session: &str,
    replaces: bool,
) -> Result<()> {
    let path = agent_session_path(state, process);
    let settled = |record: &AgentSession| record.shared || record.session == session;
    let dir = state.join(AGENT_SESSIONS_DIR);
    footnote_core::state::ensure_private_dir(&dir)?;
    let _lock = lock_file_exclusive(&dir.join(".lock"))?;
    let previous = read_agent_session(&path, process);
    let new = previous.is_none();
    let shared = match previous {
        Some(Ok(record)) if settled(&record) => return Ok(()),
        Some(Ok(_)) => !replaces,
        // A damaged record may have been a shared one.
        Some(Err(())) => !replaces,
        None => false,
    };
    let record = AgentSession {
        process,
        session: session.to_string(),
        shared,
    };
    let result = (|| -> Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer(&mut temp, &record)?;
        persist_temp(temp, &path)?;
        Ok(())
    })();
    if result.is_err() {
        // What is left may name a session that is over: no record is safer than that one.
        let _ = fs::remove_file(&path);
    }
    result?;
    if new {
        prune_agent_sessions(&dir, &path);
    }
    Ok(())
}

/// Remove records past their age, then the oldest ones past their number.
fn prune_agent_sessions(dir: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut records: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path != keep && path.extension().is_some_and(|x| x == "json"))
        .filter_map(|path| Some((fs::symlink_metadata(&path).ok()?.modified().ok()?, path)))
        .collect();
    records.sort();
    let over = (records.len() + 1).saturating_sub(MAX_AGENT_SESSIONS);
    for (index, (modified, path)) in records.into_iter().enumerate() {
        let old = now
            .duration_since(modified)
            .is_ok_and(|age| age > AGENT_SESSION_TTL);
        if index < over || old {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The private state stem is `proc-` plus the first 16 bytes of this key, so its framing is pinned here
    /// (length-prefixed little-endian fields, hashed in order).
    #[test]
    fn binding_key_hashes_length_prefixed_fields() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("memory.db");
        fs::write(&db, "").unwrap();
        let cwd = root.path().canonicalize().unwrap();
        let binding = Binding {
            kind: BindingKind::SessionFile {
                session: "sess".into(),
            },
            project: "proj".into(),
            cwd: cwd.clone(),
            conversation_id: None,
        };
        let mut framed = Vec::new();
        for field in [
            &b"file"[..],
            b"sess",
            b"proj",
            cwd.as_os_str().as_encoded_bytes(),
            db.canonicalize().unwrap().as_os_str().as_encoded_bytes(),
        ] {
            framed.extend_from_slice(&(field.len() as u64).to_le_bytes());
            framed.extend_from_slice(field);
        }
        let expected: [u8; 32] = Sha256::digest(&framed);
        assert_eq!(binding.key(&db), Some(expected));
    }

    #[test]
    fn only_complete_project_memories_match_the_bound_session_and_db() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("memory.db");
        let other = root.path().join("other.db");
        fs::write(&db, "").unwrap();
        fs::write(&other, "").unwrap();
        let binding = |session: &str| {
            Binding {
                kind: BindingKind::SessionFile {
                    session: session.into(),
                },
                project: "project".into(),
                cwd: root.path().canonicalize().unwrap(),
                conversation_id: None,
            }
            .validate()
            .unwrap()
        };
        let a = binding("019a9d4e-918b-7000-a027-38fe53eec000");
        let b = binding("019a9d4e-918b-7000-a027-38fe53eec001");
        assert!(valid_session(a.session().unwrap()));
        assert!(!valid_session("../other"));
        let mut delivery = Delivery::new(&a, &db).unwrap();
        assert!(delivery.matches(&a, &db));
        assert!(!delivery.matches(&b, &db));
        assert!(!delivery.matches(&a, &other));
        assert!(!a.accepts(a.session().unwrap(), "different", root.path()));
        delivery.note(
            &json!({"id": 1, "text": "complete", "scope": "project"}),
            "complete",
        );
        delivery.note(
            &json!({"id": 2, "text": "long text", "scope": "project"}),
            "long",
        );
        delivery.note(
            &json!({"id": 3, "text": "global rule", "scope": "global"}),
            "global rule",
        );
        delivery.note(
            &json!({"id": 4, "text": "private secret", "scope": "personal"}),
            "private secret",
        );
        let hit = |id, text, path| json!({"id": id, "text": text, "path": path});
        let mut match_hit = hit(1, "complete", "memory:a");
        assert!(delivery.mark(&mut match_hit));
        assert_eq!(match_hit, json!({"id": 1, "already_shown": true}));
        for mut unseen in [
            hit(1, "updated", "memory:b"),
            hit(1, "complete", "document.txt"),
            hit(2, "long text", "memory:b"),
            hit(3, "global rule", "memory:c"),
            hit(4, "private secret", "memory:d"),
        ] {
            let before = unseen.clone();
            assert!(!delivery.mark(&mut unseen));
            assert_eq!(unseen, before);
        }
    }

    #[test]
    fn process_binding_isolates_concurrent_pids_start_times_projects_and_cwds() {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("memory-hook");
        let cwd_a = root.path().join("repo-a");
        let cwd_b = root.path().join("repo-b");
        fs::create_dir_all(&cwd_a).unwrap();
        fs::create_dir_all(&cwd_b).unwrap();
        let db = root.path().join("memory.db");
        fs::write(&db, "").unwrap();

        // Real OS parent process must be discoverable and deterministic across calls.
        let p1 = current_parent_process().expect("parent process identity");
        let p2 = current_parent_process().expect("second read matches");
        assert_eq!(p1, p2);
        assert!(p1.pid > 0 && p1.start_time > 0);

        let proc_a = ProcessIdentity {
            pid: 4200,
            start_time: 10_000_001,
        };
        let proc_b = ProcessIdentity {
            pid: 4201,
            start_time: 10_000_001,
        };
        let proc_reused = ProcessIdentity {
            pid: 4200,
            start_time: 10_000_999,
        };

        let bind_a = Binding::from_process(proc_a, "alpha", &cwd_a).unwrap();
        let bind_b = Binding::from_process(proc_b, "alpha", &cwd_a).unwrap();
        let bind_reused = Binding::from_process(proc_reused, "alpha", &cwd_a).unwrap();
        let bind_other_proj = Binding::from_process(proc_a, "beta", &cwd_a).unwrap();
        let bind_other_cwd = Binding::from_process(proc_a, "alpha", &cwd_b).unwrap();

        // Personal/global/user projects are strictly rejected.
        assert!(Binding::from_process(proc_a, "personal", &cwd_a).is_none());
        assert!(Binding::from_process(proc_a, " PERSONAL ", &cwd_a).is_none());
        assert!(Binding::from_process(proc_a, "global", &cwd_a).is_none());
        assert!(Binding::from_process(proc_a, "user", &cwd_a).is_none());

        let mut d_a = Delivery::new_for_session(&bind_a, &db, "sess-1").unwrap();
        assert!(d_a.note_verified(7, "alpha", "Alpha invariant."));
        assert!(!d_a.note_verified(8, "personal", "Personal secret."));
        assert!(!d_a.note_verified(9, "beta", "Other project."));
        save_process_delivery(&state_dir, &bind_a, &db, &d_a).unwrap();

        // Same binding reads back cleanly; every distinct session/PID/start/project/cwd gets None.
        let loaded = load_process_delivery(&state_dir, &bind_a, &db).unwrap();
        assert!(loaded.belongs_to_hook_session("sess-1"));
        assert!(!loaded.belongs_to_hook_session("sess-2"));
        let mut hit = json!({"id": 7, "text": "Alpha invariant.", "path": "memory:7"});
        assert!(loaded.mark(&mut hit));
        assert_eq!(hit, json!({"id": 7, "already_shown": true}));

        for other in [&bind_b, &bind_reused, &bind_other_proj, &bind_other_cwd] {
            assert!(
                load_process_delivery(&state_dir, other, &db).is_none(),
                "binding {other:?} must not read bind_a's shown-log"
            );
        }

        // Shared doc-hint deduplication tracks normalized site keys and isolates across bindings.
        let mut doc_delivery = Delivery::new_for_session(&bind_a, &db, "sess-1").unwrap();
        assert!(doc_delivery.note_doc("Serde"));
        assert!(!doc_delivery.note_doc("serde"));
        assert!(!doc_delivery.note_doc(""));
        assert!(!doc_delivery.note_doc("bad\nsite"));
        assert!(doc_delivery.has_shown_doc("SERDE"));
        let mut merged = Delivery::new_for_session(&bind_a, &db, "sess-1").unwrap();
        merged.merge_from(&doc_delivery);
        assert!(merged.has_shown_doc("serde"));
        save_process_delivery(&state_dir, &bind_a, &db, &merged).unwrap();
        let reloaded = load_process_delivery(&state_dir, &bind_a, &db).unwrap();
        assert!(reloaded.has_shown_doc("serde"));
        assert_eq!(reloaded.shown_docs().collect::<Vec<_>>(), vec!["serde"]);
    }

    /// #1134: the shown-log of an encrypted store keeps ids only; a SHA-256 of a short memory can be guessed.
    #[cfg(all(feature = "encryption", windows))]
    #[test]
    fn an_encrypted_store_leaves_no_memory_digest_in_the_shown_log() {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("memory-hook");
        let cwd = root.path().join("repo-a");
        fs::create_dir_all(&cwd).unwrap();
        let store = EncryptedStore::create(&root.path().join("personal")).unwrap();
        let db = store.db.as_path();
        let bind = Binding::from_process(
            ProcessIdentity {
                pid: 4310,
                start_time: 10_000_003,
            },
            "alpha",
            &cwd,
        )
        .unwrap();
        let texts = ["The PIN is 4711.", "Hook rendered fact."];
        let digests = texts.map(|t| serde_json::to_string(&Sha256::digest(t)).unwrap());
        let on_disk = || -> String {
            fs::read_dir(&state_dir)
                .unwrap()
                .map(|e| fs::read_to_string(e.unwrap().path()).unwrap_or_default())
                .collect()
        };

        let mut d = Delivery::new_for_session(&bind, db, "sess-1").unwrap();
        assert!(d.note_verified(1, "alpha", texts[0]));
        d.note(
            &json!({"id": 2, "scope": "alpha", "text": texts[1]}),
            texts[1],
        );
        save_process_delivery(&state_dir, &bind, db, &d).unwrap();
        update_process_delivery(&state_dir, &bind, db, |d| {
            d.note_verified(3, "alpha", texts[0])
        })
        .unwrap();

        let saved = on_disk();
        for digest in &digests {
            assert!(!saved.contains(digest.as_str()), "digest on disk: {saved}");
        }
        // Ids are still remembered, so hooks do not repeat a memory; without a digest MCP sends the text again.
        let loaded = load_process_delivery(&state_dir, &bind, db).unwrap();
        assert_eq!(loaded.shown_ids().collect::<Vec<_>>(), [1, 2, 3]);
        let mut hit = json!({"id": 1, "text": texts[0], "path": "memory:1"});
        assert!(!loaded.mark(&mut hit));

        // A record an earlier release wrote, digests and all, is not carried forward.
        let (_, filename, _) = bind.process_filenames(db).unwrap();
        let legacy = json!({"key": bind.key(db).unwrap(), "project": "alpha",
            "shown": {"9": Sha256::digest(texts[0])}});
        fs::write(state_dir.join(filename), legacy.to_string()).unwrap();
        save_process_delivery(&state_dir, &bind, db, &d).unwrap();
        assert!(!on_disk().contains(digests[0].as_str()));
    }

    #[test]
    fn concurrent_process_delivery_writers_preserve_both_deliveries() {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("memory-hook");
        let cwd = root.path().join("repo-a");
        fs::create_dir_all(&cwd).unwrap();
        let db = root.path().join("memory.db");
        fs::write(&db, "").unwrap();

        let bind = Binding::from_process(
            ProcessIdentity {
                pid: 4300,
                start_time: 10_000_001,
            },
            "alpha",
            &cwd,
        )
        .unwrap();

        let mut seed = Delivery::new_for_session(&bind, &db, "sess-1").unwrap();
        assert!(seed.note_verified(1, "alpha", "Seed fact one."));
        save_process_delivery(&state_dir, &bind, &db, &seed).unwrap();

        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            let t1 = s.spawn(|| {
                let mut d1 = load_process_delivery(&state_dir, &bind, &db).unwrap();
                barrier.wait();
                assert!(d1.note_verified(2, "alpha", "Hook delivery two."));
                assert!(d1.note_doc("serde"));
                save_process_delivery(&state_dir, &bind, &db, &d1).unwrap();
            });
            let t2 = s.spawn(|| {
                let mut d2 = load_process_delivery(&state_dir, &bind, &db).unwrap();
                barrier.wait();
                assert!(d2.note_verified(3, "alpha", "MCP delivery three."));
                assert!(d2.note_doc("tokio"));
                save_process_delivery(&state_dir, &bind, &db, &d2).unwrap();
            });
            t1.join().unwrap();
            t2.join().unwrap();
        });

        let final_d = load_process_delivery(&state_dir, &bind, &db).unwrap();
        for (id, text) in [
            (1, "Seed fact one."),
            (2, "Hook delivery two."),
            (3, "MCP delivery three."),
        ] {
            let mut hit = json!({"id": id, "text": text, "path": format!("memory:{id}")});
            assert!(
                final_d.mark(&mut hit),
                "expected memory {id} to be preserved after concurrent commits"
            );
            assert_eq!(hit, json!({"id": id, "already_shown": true}));
        }
        assert!(
            final_d.has_shown_doc("serde"),
            "expected doc hint 'serde' to be preserved"
        );
        assert!(
            final_d.has_shown_doc("tokio"),
            "expected doc hint 'tokio' to be preserved"
        );
    }

    #[test]
    fn session_start_reset_blocks_stale_pre_reset_writer_and_preserves_bounds_and_isolation() {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("memory-hook");
        let cwd_a = root.path().join("repo-a");
        let cwd_b = root.path().join("repo-b");
        fs::create_dir_all(&cwd_a).unwrap();
        fs::create_dir_all(&cwd_b).unwrap();
        let db = root.path().join("memory.db");
        fs::write(&db, "").unwrap();

        let proc_id = ProcessIdentity {
            pid: 4301,
            start_time: 10_000_002,
        };
        let bind_a = Binding::from_process(proc_id, "alpha", &cwd_a).unwrap();
        let bind_b = Binding::from_process(proc_id, "beta", &cwd_b).unwrap();

        let mut pre_reset = Delivery::new_for_session(&bind_a, &db, "sess-1").unwrap();
        assert!(pre_reset.note_verified(10, "alpha", "Pre-reset memory ten."));
        assert!(pre_reset.note_doc("pre_reset_doc"));
        save_process_delivery(&state_dir, &bind_a, &db, &pre_reset).unwrap();

        // A concurrent pre-reset writer loads before SessionStart reset.
        let mut stale_writer = load_process_delivery(&state_dir, &bind_a, &db).unwrap();
        assert!(stale_writer.note_verified(11, "alpha", "Stale pre-reset memory eleven."));

        // SessionStart resets the shown-log and bumps reset_epoch.
        let mut fresh = Delivery::new_for_session(&bind_a, &db, "sess-1").unwrap();
        assert!(fresh.note_verified(20, "alpha", "Post-reset pack twenty."));
        reset_process_delivery(&state_dir, &bind_a, &db, &fresh).unwrap();

        // The stale pre-reset writer commits afterward; its older reset_epoch must be ignored.
        save_process_delivery(&state_dir, &bind_a, &db, &stale_writer).unwrap();
        let after_stale = load_process_delivery(&state_dir, &bind_a, &db).unwrap();
        assert_eq!(after_stale.reset_epoch(), 1);
        assert_eq!(after_stale.shown_ids().collect::<Vec<_>>(), vec![20]);
        assert!(!after_stale.has_shown_doc("pre_reset_doc"));

        // Two post-reset concurrent writers (save + update) preserve both deliveries.
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            let t1 = s.spawn(|| {
                let mut hook_d = load_process_delivery(&state_dir, &bind_a, &db).unwrap();
                barrier.wait();
                assert!(hook_d.note_verified(21, "alpha", "Post-reset hook twenty-one."));
                assert!(hook_d.note_doc("post_doc_a"));
                save_process_delivery(&state_dir, &bind_a, &db, &hook_d).unwrap();
            });
            let t2 = s.spawn(|| {
                barrier.wait();
                update_process_delivery(&state_dir, &bind_a, &db, |mcp_d| {
                    let a = mcp_d.note_verified(22, "alpha", "Post-reset mcp twenty-two.");
                    let b = mcp_d.note_doc("post_doc_b");
                    a || b
                })
                .unwrap();
            });
            t1.join().unwrap();
            t2.join().unwrap();
        });

        let post = load_process_delivery(&state_dir, &bind_a, &db).unwrap();
        assert_eq!(post.shown_ids().collect::<Vec<_>>(), vec![20, 21, 22]);
        assert!(post.has_shown_doc("post_doc_a"));
        assert!(post.has_shown_doc("post_doc_b"));

        // Bounds MAX_SHOWN_ENTRIES and MAX_SHOWN_DOCS remain strictly capped under merges.
        let mut overflow = Delivery::new_for_session(&bind_a, &db, "sess-1").unwrap();
        overflow.set_reset_epoch(post.reset_epoch());
        for i in 1000..2000i64 {
            let _ = overflow.note_verified(i, "alpha", &format!("Bounded entry {i}"));
        }
        for i in 0..300 {
            let _ = overflow.note_doc(&format!("crate_{i}"));
        }
        save_process_delivery(&state_dir, &bind_a, &db, &overflow).unwrap();
        let bounded = load_process_delivery(&state_dir, &bind_a, &db).unwrap();
        assert_eq!(bounded.shown_ids().count(), MAX_SHOWN_ENTRIES);
        assert_eq!(bounded.shown_docs().count(), MAX_SHOWN_DOCS);

        // Distinct project/cwd binding remains completely isolated.
        assert!(load_process_delivery(&state_dir, &bind_b, &db).is_none());
    }

    #[test]
    fn prune_stale_process_files_removes_stale_locks_and_preserves_active() {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("memory-hook");
        let cwd = root.path().join("repo-a");
        fs::create_dir_all(&cwd).unwrap();
        let db = root.path().join("memory.db");
        fs::write(&db, "").unwrap();
        crate::state::ensure_private_dir(&state_dir).unwrap();

        let stale_time = SystemTime::now() - Duration::from_secs(25 * 60 * 60);

        // 1. Stale json + lock pair (>24h) -> both pruned.
        let stale_json = state_dir.join("proc-00000000000000000000000000000001.json");
        let stale_lock = state_dir.join("proc-00000000000000000000000000000001.lock");
        fs::write(&stale_json, "{}").unwrap();
        fs::write(&stale_lock, "").unwrap();
        fs::File::options()
            .write(true)
            .open(&stale_json)
            .unwrap()
            .set_modified(stale_time)
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&stale_lock)
            .unwrap()
            .set_modified(stale_time)
            .unwrap();

        // 2. Orphaned stale lock (>24h, no .json) -> pruned.
        let orphan_stale_lock = state_dir.join("proc-00000000000000000000000000000002.lock");
        fs::write(&orphan_stale_lock, "").unwrap();
        fs::File::options()
            .write(true)
            .open(&orphan_stale_lock)
            .unwrap()
            .set_modified(stale_time)
            .unwrap();

        // 3. Fresh orphaned lock -> NOT pruned.
        let fresh_lock = state_dir.join("proc-00000000000000000000000000000003.lock");
        fs::write(&fresh_lock, "").unwrap();

        // 4. Stale-mtime lock currently held by an exclusive FileLock -> NOT pruned while locked.
        let held_lock_path = state_dir.join("proc-00000000000000000000000000000004.lock");
        let held_guard = lock_file_exclusive(&held_lock_path).unwrap();
        fs::File::options()
            .write(true)
            .open(&held_lock_path)
            .unwrap()
            .set_modified(stale_time)
            .unwrap();

        // Save an active binding (triggers prune_stale_process_files).
        let active = Binding::from_process(
            ProcessIdentity {
                pid: 4302,
                start_time: 10_000_003,
            },
            "alpha",
            &cwd,
        )
        .unwrap();
        let mut active_d = Delivery::new_for_session(&active, &db, "sess-active").unwrap();
        assert!(active_d.note_verified(1, "alpha", "Active memory."));
        save_process_delivery(&state_dir, &active, &db, &active_d).unwrap();

        let (active_stem, active_json, active_lock) = active.process_filenames(&db).unwrap();
        assert!(state_dir.join(&active_json).exists());
        assert!(state_dir.join(&active_lock).exists());
        assert!(!stale_json.exists(), "stale proc json should be pruned");
        assert!(!stale_lock.exists(), "stale proc lock should be pruned");
        assert!(
            !orphan_stale_lock.exists(),
            "orphaned stale lock should be pruned"
        );
        assert!(fresh_lock.exists(), "fresh lock must not be pruned");
        assert!(
            held_lock_path.exists(),
            "held lock must not be pruned even with old mtime"
        );

        // Once released, a subsequent prune cleans up the stale-mtime lock cleanly.
        drop(held_guard);
        prune_stale_process_files(&state_dir, &active_stem);
        assert!(
            !held_lock_path.exists(),
            "released stale lock should be pruned"
        );
    }

    #[cfg(windows)]
    #[test]
    fn persist_temp_outlasts_a_destination_held_open_for_200_ms() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("state.json");
        fs::write(&dest, "old").unwrap();
        // Without FILE_SHARE_DELETE, replacing the destination fails with access denied.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&dest)
            .unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            held_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            drop(held);
        });
        held_rx.recv().unwrap();
        let mut temp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        std::io::Write::write_all(&mut temp, b"new").unwrap();
        persist_temp(temp, &dest).unwrap();
        holder.join().unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "new");
    }

    fn ps_info(pid: u32, start_time: u64, ppid: u32, comm: &str) -> PsProcInfo {
        PsProcInfo {
            identity: ProcessIdentity { pid, start_time },
            ppid,
            comm: comm.into(),
        }
    }

    #[test]
    fn ps_parent_cache_spawns_once_for_non_shell_parent() {
        let cache = PsParentCache::new();
        let calls = std::cell::Cell::new(0);
        let inspect = |pid: u32| {
            calls.set(calls.get() + 1);
            (pid == 7).then(|| ps_info(7, 11, 3, "claude"))
        };
        let parent = cache.current_parent_process(7, inspect).unwrap();
        assert_eq!(
            parent,
            ProcessIdentity {
                pid: 7,
                start_time: 11
            }
        );
        for _ in 0..2 {
            assert_eq!(cache.current_parent_process(7, inspect), Some(parent));
            assert_eq!(cache.hook_shell_grandparent(7, parent, inspect), None);
        }
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn ps_parent_cache_spawns_twice_for_shell_parent_and_caches_subsequent_calls() {
        let cache = PsParentCache::new();
        let calls = std::cell::Cell::new(0);
        let inspect = |pid: u32| {
            calls.set(calls.get() + 1);
            match pid {
                7 => Some(ps_info(7, 11, 42, "zsh")),
                42 => Some(ps_info(42, 99, 1, "claude")),
                _ => None,
            }
        };
        let grandparent = ProcessIdentity {
            pid: 42,
            start_time: 99,
        };
        for _ in 0..2 {
            let parent = cache.current_parent_process(7, inspect).unwrap();
            assert_eq!(
                cache.hook_shell_grandparent(7, parent, inspect),
                Some(grandparent)
            );
        }
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn ps_parent_cache_rejects_mismatched_start_time_for_pid_reuse() {
        let calls = std::cell::RefCell::new(Vec::new());
        let inspect = |pid: u32| {
            calls.borrow_mut().push(pid);
            match pid {
                7 => Some(ps_info(7, 11, 42, "zsh")),
                42 => Some(ps_info(42, 99, 1, "claude")),
                _ => None,
            }
        };
        let stale = ProcessIdentity {
            pid: 7,
            start_time: 12,
        };
        // Cached path: the hook's own parent PID was reused by a different process.
        let cache = PsParentCache::new();
        assert_eq!(cache.hook_shell_grandparent(7, stale, inspect), None);
        assert_eq!(*calls.borrow(), vec![7]);
        // Uncached path: a recorded parent that is not this process's parent.
        calls.borrow_mut().clear();
        assert_eq!(cache.hook_shell_grandparent(8, stale, inspect), None);
        assert_eq!(*calls.borrow(), vec![7]);
    }

    #[test]
    fn parse_ps_output_parses_ppid_lstart_and_comm_with_spaces() {
        let out = "  501 Wed Nov 25 18:00:00 2026 /Applications/Visual Studio Code.app/Contents/MacOS/Electron\n";
        let info = parse_ps_output(4242, out).unwrap();
        assert_eq!(info.ppid, 501);
        assert_eq!(info.identity.pid, 4242);
        assert_eq!(
            info.comm,
            "/Applications/Visual Studio Code.app/Contents/MacOS/Electron"
        );
        let digest: [u8; 32] = Sha256::digest(b"Wed Nov 25 18:00:00 2026");
        let expected = u64::from_le_bytes(digest[..8].try_into().unwrap()) | 1;
        assert_eq!(info.identity.start_time, expected);
        assert_eq!(parse_ps_output(4242, ""), None);
        assert_eq!(parse_ps_output(4242, "501 Wed Nov 25 18:00:00"), None);
        assert_eq!(
            parse_ps_output(4242, "x Wed Nov 25 18:00:00 2026 zsh"),
            None
        );
        assert_eq!(parse_ps_output(1, out), None);
        assert_eq!(parse_ps_output(0, out), None);
    }

    #[test]
    fn binding_key_isolates_conversation_ids_and_preserves_fallback() {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("memory-hook");
        let cwd = root.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let db = root.path().join("memory.db");
        fs::write(&db, "").unwrap();

        let proc_id = ProcessIdentity {
            pid: 5100,
            start_time: 20_000_001,
        };

        // (a) Distinct conversation IDs in the same workspace produce distinct keys
        // and never overwrite each other's delivery state.
        let bind_conv_1 =
            Binding::from_process_with_conversation(proc_id, "alpha", &cwd, Some("conv-1"))
                .unwrap();
        let bind_conv_2 =
            Binding::from_process_with_conversation(proc_id, "alpha", &cwd, Some("conv-2"))
                .unwrap();
        let key_1 = bind_conv_1.key(&db).unwrap();
        let key_2 = bind_conv_2.key(&db).unwrap();
        assert_ne!(key_1, key_2);
        assert_ne!(
            bind_conv_1.process_filenames(&db),
            bind_conv_2.process_filenames(&db)
        );

        let mut d1 = Delivery::new(&bind_conv_1, &db).unwrap();
        assert!(d1.note_verified(101, "alpha", "Thread one memory."));
        save_process_delivery(&state_dir, &bind_conv_1, &db, &d1).unwrap();

        let mut d2 = Delivery::new(&bind_conv_2, &db).unwrap();
        assert!(d2.note_verified(202, "alpha", "Thread two memory."));
        save_process_delivery(&state_dir, &bind_conv_2, &db, &d2).unwrap();

        let loaded_1 = load_process_delivery(&state_dir, &bind_conv_1, &db).unwrap();
        let loaded_2 = load_process_delivery(&state_dir, &bind_conv_2, &db).unwrap();
        assert_eq!(loaded_1.shown_ids().collect::<Vec<_>>(), vec![101]);
        assert_eq!(loaded_2.shown_ids().collect::<Vec<_>>(), vec![202]);

        // (b) Same conversation ID is deterministic (including whitespace trimming & serde roundtrip).
        let bind_conv_1_again =
            Binding::from_process_with_conversation(proc_id, "alpha", &cwd, Some("  conv-1  "))
                .unwrap();
        assert_eq!(bind_conv_1_again.key(&db), Some(key_1));
        let roundtrip: Binding =
            serde_json::from_value(serde_json::to_value(&bind_conv_1).unwrap())
                .ok()
                .and_then(Binding::validate)
                .unwrap();
        assert_eq!(roundtrip.key(&db), Some(key_1));

        // (c) Empty/unset conversation ID preserves backwards-compatible fallback key.
        let bind_none = Binding::from_process(proc_id, "alpha", &cwd).unwrap();
        let bind_empty =
            Binding::from_process_with_conversation(proc_id, "alpha", &cwd, Some("")).unwrap();
        let bind_spaces =
            Binding::from_process_with_conversation(proc_id, "alpha", &cwd, Some("   ")).unwrap();
        let fallback_key = bind_none.key(&db).unwrap();
        assert_eq!(bind_empty.key(&db), Some(fallback_key));
        assert_eq!(bind_spaces.key(&db), Some(fallback_key));
        assert_ne!(fallback_key, key_1);
        assert_ne!(fallback_key, key_2);

        // Verify fallback key matches the legacy hash without any "conv" field.
        let canon_cwd = cwd.canonicalize().unwrap();
        let canon_db = db.canonicalize().unwrap();
        let mut expected = Sha256::new();
        for field in [
            b"proc".as_slice(),
            &proc_id.pid.to_le_bytes(),
            &proc_id.start_time.to_le_bytes(),
            b"alpha",
            canon_cwd.as_os_str().as_encoded_bytes(),
            canon_db.as_os_str().as_encoded_bytes(),
        ] {
            expected.update((field.len() as u64).to_le_bytes());
            expected.update(field);
        }
        assert_eq!(fallback_key, expected.finalize());

        // Control characters in conversation_id fail closed in validate().
        assert!(
            Binding::from_process_with_conversation(proc_id, "alpha", &cwd, Some("bad\nid"))
                .is_none()
        );
    }

    #[test]
    fn conversation_id_from_env_precedence_and_empty_skip() {
        let resolved = conversation_id_from_env_with(|name| match name {
            "FOOTNOTE_CONVERSATION_ID" => Some("   ".to_string()),
            "T3_THREAD_ID" => Some("t3-thread-42".to_string()),
            "CLAUDE_SESSION_ID" => Some("claude-99".to_string()),
            _ => None,
        });
        assert_eq!(resolved.as_deref(), Some("t3-thread-42"));

        let explicit = conversation_id_from_env_with(|name| match name {
            "FOOTNOTE_CONVERSATION_ID" => Some("explicit-conv".to_string()),
            "T3_THREAD_ID" => Some("t3-thread-42".to_string()),
            _ => None,
        });
        assert_eq!(explicit.as_deref(), Some("explicit-conv"));

        // T3 Code exports this name to the agent, its hooks and its MCP servers.
        let t3code = conversation_id_from_env_with(|name| match name {
            "T3CODE_THREAD_ID" => Some("t3code-thread-7".to_string()),
            "CLAUDE_CODE_SESSION_ID" => Some("changes-on-clear".to_string()),
            _ => None,
        });
        assert_eq!(t3code.as_deref(), Some("t3code-thread-7"));
        let session_only = conversation_id_from_env_with(|name| {
            (name == "CLAUDE_CODE_SESSION_ID").then(|| "changes-on-clear".to_string())
        });
        assert_eq!(session_only, None);

        let none_set = conversation_id_from_env_with(|_| None);
        assert_eq!(none_set, None);
    }

    #[test]
    fn shared_parent_two_sessions_fail_closed_on_ambiguity() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        std::fs::write(&db, b"").unwrap();
        let hook_dir = dir.path().join("memory-hook");
        let binding = Binding::from_process(
            ProcessIdentity {
                pid: 4242,
                start_time: 99,
            },
            "proj",
            dir.path(),
        )
        .unwrap();

        let mut s1 = Delivery::new_for_session(&binding, &db, "session-a").unwrap();
        assert!(s1.note_verified(1, "proj", "fact from session a"));
        save_process_delivery(&hook_dir, &binding, &db, &s1).unwrap();
        assert!(load_process_delivery(&hook_dir, &binding, &db).is_some());

        // Second distinct session under same parent process -> marks ambiguous and clears.
        let mut s2 = Delivery::new_for_session(&binding, &db, "session-b").unwrap();
        assert!(s2.note_verified(2, "proj", "fact from session b"));
        save_process_delivery(&hook_dir, &binding, &db, &s2).unwrap();

        // Reader fails closed.
        assert!(load_process_delivery(&hook_dir, &binding, &db).is_none());

        // MCP update path is a no-op once ambiguous.
        let mut updated = false;
        update_process_delivery(&hook_dir, &binding, &db, |d| {
            updated = true;
            d.note_verified(3, "proj", "mcp fact")
        })
        .unwrap();
        assert!(!updated);
        assert!(load_process_delivery(&hook_dir, &binding, &db).is_none());

        // Subsequent save and reset keep it ambiguous.
        save_process_delivery(&hook_dir, &binding, &db, &s1).unwrap();
        reset_process_delivery(&hook_dir, &binding, &db, &s1).unwrap();
        assert!(load_process_delivery(&hook_dir, &binding, &db).is_none());
    }
}

#[cfg(test)]
mod prune_race_tests {
    use super::*;

    #[test]
    fn refreshed_process_file_survives_prune_after_lock() {
        let t = tempfile::tempdir().unwrap();
        let json = t.path().join("proc-test.json");
        let lock = t.path().join("proc-test.lock");
        fs::write(&json, "fresh").unwrap();
        fs::write(&lock, "").unwrap();
        remove_stale_pair(&json, &lock, true, SystemTime::now());
        assert!(json.exists());
        assert!(lock.exists());
    }

    #[test]
    fn fresh_files_do_not_starve_stale_ones() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..40 {
            fs::write(t.path().join(format!("proc-00-{i:02}.json")), "{}").unwrap();
        }
        let old = SystemTime::now() - PROCESS_FILE_TTL - Duration::from_secs(60);
        let stale: Vec<PathBuf> = (0..5)
            .map(|i| t.path().join(format!("proc-zz-{i}.json")))
            .collect();
        for path in &stale {
            let file = fs::File::create(path).unwrap();
            file.set_modified(old).unwrap();
        }
        prune_stale_process_files(t.path(), "");
        assert!(stale.iter().all(|p| !p.exists()), "stale files survived");
        assert_eq!(fs::read_dir(t.path()).unwrap().count(), 40);
    }

    #[test]
    fn a_reused_process_id_does_not_find_an_earlier_record() {
        let dir = tempfile::tempdir().unwrap();
        let first = ProcessIdentity {
            pid: 4242,
            start_time: 10,
        };
        let later = ProcessIdentity {
            pid: 4242,
            start_time: 20,
        };
        note_agent_session(dir.path(), first, "s-first", false).unwrap();
        assert_eq!(
            recorded_session(dir.path(), first),
            Some(Recorded::Session("s-first".into()))
        );
        assert_eq!(recorded_session(dir.path(), later), None);
    }

    #[test]
    fn agent_records_are_written_on_change_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let process = ProcessIdentity {
            pid: 1,
            start_time: 1,
        };
        note_agent_session(state, process, "s-one", false).unwrap();
        let path = agent_session_path(state, process);
        let old = SystemTime::now() - AGENT_SESSION_TTL - Duration::from_secs(60);
        let age = |path: &Path| {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        age(&path);
        note_agent_session(state, process, "s-one", false).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), old);
        // The next new record drops the old one, and then the oldest past the cap.
        for pid in 0..=MAX_AGENT_SESSIONS as u32 {
            let other = ProcessIdentity {
                pid: pid + 10,
                start_time: 1,
            };
            note_agent_session(state, other, "s", false).unwrap();
        }
        assert!(!path.exists());
        let records = fs::read_dir(state.join(AGENT_SESSIONS_DIR))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .count();
        assert_eq!(records, MAX_AGENT_SESSIONS);
    }

    #[test]
    fn binding_load_and_try_lock_existing_refuse_links_oversized_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        let real_dir = dir.path().join("real");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&real_dir).unwrap();

        let valid_payload = serde_json::to_string(&json!({
            "session": "11111111-2222-3333-4444-555555555555",
            "project": "alpha",
            "cwd": cwd,
        }))
        .unwrap();
        let valid_path = real_dir.join("binding.json");
        fs::write(&valid_path, &valid_payload).unwrap();
        assert!(Binding::load_from_path(&valid_path).is_some());

        // Oversized valid JSON (> MAX_BINDING_BYTES) must be refused.
        let oversized_path = real_dir.join("oversized.json");
        let mut oversized = valid_payload.into_bytes();
        oversized.resize(MAX_BINDING_BYTES + 1, b' ');
        fs::write(&oversized_path, &oversized).unwrap();
        assert!(Binding::load_from_path(&oversized_path).is_none());

        // Linked / junctioned directory must be refused for both Binding::load and try_lock_existing.
        let link_dir = dir.path().join("linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_dir)
                .arg(&real_dir)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
        assert!(Binding::load_from_path(&link_dir.join("binding.json")).is_none());

        // try_lock_existing preserves NotFound (must not create a missing file).
        let missing_lock = real_dir.join("missing.lock");
        assert!(try_lock_existing(&missing_lock).is_none());
        assert!(!missing_lock.exists());

        // try_lock_existing locks an existing regular file and rejects a linked path to it.
        let real_lock = real_dir.join("proc-a.lock");
        fs::write(&real_lock, b"").unwrap();
        assert!(try_lock_existing(&link_dir.join("proc-a.lock")).is_none());
        let guard = try_lock_existing(&real_lock).unwrap();
        drop(guard);

        let sym_binding = dir.path().join("sym-binding.json");
        let sym_lock = dir.path().join("sym.lock");
        #[cfg(unix)]
        let file_linked = std::os::unix::fs::symlink(&valid_path, &sym_binding).is_ok()
            && std::os::unix::fs::symlink(&real_lock, &sym_lock).is_ok();
        #[cfg(windows)]
        let file_linked = std::os::windows::fs::symlink_file(&valid_path, &sym_binding).is_ok()
            && std::os::windows::fs::symlink_file(&real_lock, &sym_lock).is_ok();
        if file_linked {
            assert!(Binding::load_from_path(&sym_binding).is_none());
            assert!(try_lock_existing(&sym_lock).is_none());
        }
    }

    /// #1143: legacy `proc-*.json` records (real digests, or no `sealed` flag) are removed when an encrypted store is
    /// active; sealed records stay, and a second pass leaves the stamp alone.
    #[test]
    fn scrub_legacy_process_files_removes_digest_records_and_keeps_sealed_ones() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let digests: Vec<u8> = vec![7; 32];
        let legacy_digest =
            serde_json::json!({"key": vec![1u8; 32], "project": "alpha", "shown": {"1": digests}});
        let legacy_empty =
            serde_json::json!({"key": vec![1u8; 32], "project": "alpha", "shown": {}});
        let sealed_real = serde_json::json!({"key": vec![1u8; 32], "project": "alpha", "sealed": true, "shown": {"1": vec![7u8; 32]}});
        let sealed = serde_json::json!({"key": vec![1u8; 32], "project": "alpha", "sealed": true, "shown": {"1": vec![0u8; 32]}});
        for (name, v) in [
            ("proc-a.json", &legacy_digest),
            ("proc-b.json", &legacy_empty),
            ("proc-c.json", &sealed_real),
            ("proc-d.json", &sealed),
        ] {
            fs::write(dir.join(name), v.to_string()).unwrap();
        }
        fs::write(dir.join("proc-e.json"), "not json").unwrap();
        fs::write(dir.join("other.json"), legacy_digest.to_string()).unwrap();

        scrub_legacy_process_files(dir);
        for gone in ["proc-a.json", "proc-b.json", "proc-c.json"] {
            assert!(!dir.join(gone).exists(), "{gone} should be removed");
        }
        for kept in ["proc-d.json", "proc-e.json", "other.json"] {
            assert!(dir.join(kept).exists(), "{kept} should stay");
        }
        assert!(dir.join(SCRUB_STAMP).exists());
        // A vanished directory is not an error.
        scrub_legacy_process_files(&dir.join("missing"));
    }

    #[test]
    fn scrub_removes_unsealed_session_delivery_even_with_old_stamp() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        // Simulate an install that already has the previous stamp.
        fs::write(dir.join(".proc-scrub.stamp"), b"").unwrap();
        let legacy_session = serde_json::json!({
            "shown": [1, 2],
            "docs_shown": ["readme"],
            "turns": 3,
            "delivery": {"key": vec![1u8; 32], "project": "alpha", "shown": {"1": vec![7u8; 32]}}
        });
        let sealed_session = serde_json::json!({
            "shown": [3],
            "delivery": {"key": vec![1u8; 32], "project": "alpha", "sealed": true, "shown": {"3": vec![0u8; 32]}}
        });
        fs::write(dir.join("sess-legacy.json"), legacy_session.to_string()).unwrap();
        fs::write(dir.join("sess-sealed.json"), sealed_session.to_string()).unwrap();

        scrub_legacy_process_files(dir);

        let cleaned: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("sess-legacy.json")).unwrap()).unwrap();
        assert!(cleaned.get("delivery").is_none());
        assert_eq!(cleaned["shown"], serde_json::json!([1, 2]));
        assert_eq!(cleaned["docs_shown"], serde_json::json!(["readme"]));
        assert_eq!(cleaned["turns"], 3);

        let kept: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("sess-sealed.json")).unwrap()).unwrap();
        assert_eq!(kept, sealed_session);
        assert!(dir.join(SCRUB_STAMP).exists());
    }

    /// #1143: recall on an encrypted store removes a legacy record and never fails for it.
    #[cfg(all(feature = "encryption", windows))]
    #[test]
    fn loading_a_delivery_on_an_encrypted_store_removes_a_legacy_digest_record() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let store = EncryptedStore::create(&state).unwrap();
        let hook = state.join("memory-hook");
        fs::create_dir_all(&hook).unwrap();
        let cwd = root.path().join("cwd");
        fs::create_dir_all(&cwd).unwrap();
        let proc_a = ProcessIdentity {
            pid: 4300,
            start_time: 10_000_001,
        };
        let bind = Binding::from_process(proc_a, "alpha", &cwd).unwrap();
        let (_, filename, _) = bind.process_filenames(&store.db).unwrap();
        let legacy = serde_json::json!({
            "key": bind.key(&store.db).unwrap().to_vec(),
            "project": "alpha",
            "shown": {"1": vec![7u8; 32]}
        });
        fs::write(hook.join(&filename), legacy.to_string()).unwrap();
        fs::write(hook.join("proc-other.json"), legacy.to_string()).unwrap();

        assert!(load_process_delivery(&hook, &bind, &store.db).is_none());
        assert!(!hook.join(&filename).exists());
        assert!(!hook.join("proc-other.json").exists());
    }

    #[test]
    fn concurrent_acquire_and_prune_never_overlap_lock_holders() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let root = tempfile::tempdir().unwrap();
        let json = root.path().join("proc-race.json");
        let lock = root.path().join("proc-race.lock");
        let future = SystemTime::now() + PROCESS_FILE_TTL + Duration::from_secs(60);
        let holders = AtomicUsize::new(0);
        let overlap = AtomicBool::new(false);
        let done = AtomicBool::new(false);

        std::thread::scope(|s| {
            let pruner = s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    remove_stale_pair(&json, &lock, false, future);
                    std::thread::yield_now();
                }
            });
            let mut workers = Vec::new();
            for _ in 0..2 {
                workers.push(s.spawn(|| {
                    for _ in 0..40 {
                        let _guard = lock_file_exclusive(&lock).unwrap();
                        if holders.fetch_add(1, Ordering::SeqCst) != 0 {
                            overlap.store(true, Ordering::SeqCst);
                        }
                        std::thread::yield_now();
                        holders.fetch_sub(1, Ordering::SeqCst);
                    }
                }));
            }
            for w in workers {
                w.join().unwrap();
            }
            done.store(true, Ordering::Relaxed);
            pruner.join().unwrap();
        });

        assert!(
            !overlap.load(Ordering::SeqCst),
            "two threads held the lock simultaneously"
        );
    }

    #[test]
    fn capped_prune_skips_stamp_until_all_stale_files_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("memory-hook");
        crate::state::ensure_private_dir(&state_dir).unwrap();
        let stale_time = SystemTime::now() - PROCESS_FILE_TTL - Duration::from_secs(60);
        let count_stale = || {
            fs::read_dir(&state_dir)
                .unwrap()
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with("proc-stale-") && n.ends_with(".json"))
                })
                .count()
        };

        for i in 0..100 {
            let path = state_dir.join(format!("proc-stale-{i:03}.json"));
            let file = fs::File::create(&path).unwrap();
            file.set_modified(stale_time).unwrap();
        }
        let stamp = state_dir.join(PRUNE_STAMP);

        // First due pass is capped at MAX_PRUNE_REMOVALS (32), so the stamp must NOT be written.
        prune_process_files_if_due(&state_dir, "proc-keep");
        assert_eq!(count_stale(), 100 - MAX_PRUNE_REMOVALS);
        assert!(
            !stamp.exists(),
            "cooldown stamp must not be written when prune was capped"
        );

        // Successive due writes finish all 100 stale files without waiting 24h, then write the stamp.
        for _ in 0..4 {
            prune_process_files_if_due(&state_dir, "proc-keep");
        }
        assert_eq!(count_stale(), 0, "all 100 stale files should be removed");
        assert!(
            stamp.exists(),
            "cooldown stamp should be written once prune finishes uncapped"
        );
    }

    #[test]
    fn remove_stale_pair_without_lock_locks_before_removing_and_keeps_fresh_or_locked() {
        let t = tempfile::tempdir().unwrap();
        let stale_time = SystemTime::now() - PROCESS_FILE_TTL - Duration::from_secs(60);

        // Stale json with no lock file: removed under lock and no orphan lock remains.
        let stale_json = t.path().join("proc-nolock-stale.json");
        let stale_lock = t.path().join("proc-nolock-stale.lock");
        fs::File::create(&stale_json)
            .unwrap()
            .set_modified(stale_time)
            .unwrap();
        remove_stale_pair(&stale_json, &stale_lock, true, SystemTime::now());
        assert!(!stale_json.exists());
        assert!(!stale_lock.exists());

        // Fresh json with no lock file: untouched and no lock file created.
        let fresh_json = t.path().join("proc-nolock-fresh.json");
        let fresh_lock = t.path().join("proc-nolock-fresh.lock");
        fs::write(&fresh_json, b"fresh").unwrap();
        remove_stale_pair(&fresh_json, &fresh_lock, true, SystemTime::now());
        assert!(fresh_json.exists());
        assert!(!fresh_lock.exists());

        // Stale json while lock is held: survives.
        let held_json = t.path().join("proc-held.json");
        let held_lock = t.path().join("proc-held.lock");
        fs::File::create(&held_json)
            .unwrap()
            .set_modified(stale_time)
            .unwrap();
        let guard = lock_file_exclusive(&held_lock).unwrap();
        remove_stale_pair(&held_json, &held_lock, true, SystemTime::now());
        drop(guard);
        assert!(held_json.exists());
    }
}
