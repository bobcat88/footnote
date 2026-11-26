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
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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
/// Age after which orphaned `proc-*.json` files are pruned (best-effort, bounded).
const PROCESS_FILE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_PRUNE_SCAN: usize = 16;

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
}

/// Validated session-context binding shared between hooks and MCP.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Binding {
    #[serde(flatten)]
    kind: BindingKind,
    project: String,
    cwd: PathBuf,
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
        if !path.is_absolute() || footnote_core::no_links(&path).is_err() {
            return None;
        }
        let mut bytes = Vec::new();
        let file = fs::File::open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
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
        }
        .validate()
    }

    /// Construct a validated parent-process binding for `(proc, project, cwd)`.
    #[must_use]
    pub(crate) fn from_process(proc: ProcessIdentity, project: &str, cwd: &Path) -> Option<Self> {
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
        }
        .validate()
    }

    /// Resolve the binding for an MCP client process (`serve --mcp` or `mcp` proxy).
    /// Honors `FOOTNOTE_CONTEXT_SESSION_FILE` exclusively when set; otherwise binds
    /// to the immediate parent agent process `(ppid, start_time, project, cwd)`.
    #[must_use]
    pub(crate) fn load_for_mcp(project: Option<&str>, cwd: &Path) -> Option<Self> {
        if Self::has_explicit_env() {
            return Self::load();
        }
        let project = project?;
        let parent = current_parent_process()?;
        Self::from_process(parent, project, cwd)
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
        if let Some(b) = Self::from_process(parent, project, cwd) {
            out.push(b);
        }
        if let Some(grandparent) = hook_shell_grandparent(parent)
            && grandparent != parent
            && let Some(b) = Self::from_process(grandparent, project, cwd)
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
    fn key(&self, db: &Path) -> Option<[u8; 32]> {
        let db = db.canonicalize().ok()?;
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
        Some(hash.finalize().into())
    }

    /// Deterministic private state filename for process-bound shown-logs.
    #[must_use]
    pub(crate) fn process_filename(&self, db: &Path) -> Option<String> {
        if !self.is_process() {
            return None;
        }
        let key = self.key(db)?;
        let mut hex = String::with_capacity(32);
        for b in &key[..16] {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        Some(format!("proc-{hex}.json"))
    }
}

fn valid_session(session: &str) -> bool {
    session.len() == 36
        && session.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

/// Complete, project-scoped memories already delivered in this bound session.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Delivery {
    key: [u8; 32],
    project: String,
    /// Hook session ID that owns this delivery record (empty if initialized by MCP first).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    session: String,
    shown: BTreeMap<i64, [u8; 32]>,
    /// Cached Library doc site keys already hinted in this session.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    shown_docs: std::collections::BTreeSet<String>,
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
            shown: BTreeMap::new(),
            shown_docs: std::collections::BTreeSet::new(),
        })
    }

    #[must_use]
    pub(crate) fn matches(&self, binding: &Binding, db: &Path) -> bool {
        binding.for_project(&self.project) && binding.key(db) == Some(self.key)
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
            self.shown.insert(id, Sha256::digest(delivered).into());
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
        let digest: [u8; 32] = Sha256::digest(text).into();
        if self.shown.get(&id) == Some(&digest) {
            return false;
        }
        self.shown.insert(id, digest);
        true
    }

    /// Merge shown entries from another matching `Delivery` (preserving bounded capacity).
    pub(crate) fn merge_from(&mut self, other: &Self) {
        if self.project != other.project {
            return;
        }
        for (&id, &digest) in &other.shown {
            if self.shown.contains_key(&id) || self.shown.len() < MAX_SHOWN_ENTRIES {
                self.shown.insert(id, digest);
            }
        }
        for site in &other.shown_docs {
            if self.shown_docs.len() >= MAX_SHOWN_DOCS {
                break;
            }
            self.shown_docs.insert(site.clone());
        }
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
                .is_some_and(|hash| *hash == <[u8; 32]>::from(Sha256::digest(text)))
        {
            *hit = json!({"id": id, "already_shown": true});
            return true;
        }
        false
    }
}

/// Read a process-bound delivery record from `<state>/memory-hook/proc-<hash>.json`.
#[must_use]
pub(crate) fn load_process_delivery(dir: &Path, binding: &Binding, db: &Path) -> Option<Delivery> {
    let filename = binding.process_filename(db)?;
    let path = dir.join(filename);
    if footnote_core::no_links(&path).is_err() {
        return None;
    }
    let bytes = footnote_core::bounded_read(&path).ok()?;
    let delivery: Delivery = serde_json::from_slice(&bytes).ok()?;
    delivery.matches(binding, db).then_some(delivery)
}

/// Atomically persist a process-bound delivery record in private `<state>/memory-hook/`.
pub(crate) fn save_process_delivery(
    dir: &Path,
    binding: &Binding,
    db: &Path,
    delivery: &Delivery,
) -> Result<()> {
    let Some(filename) = binding.process_filename(db) else {
        return Ok(());
    };
    if !delivery.matches(binding, db) {
        return Ok(());
    }
    crate::state::ensure_private_dir(dir)?;
    let path = dir.join(&filename);
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temp, delivery)?;
    temp.persist(&path)?;
    prune_stale_process_files(dir, &filename);
    Ok(())
}

fn prune_stale_process_files(dir: &Path, keep_name: &str) {
    let now = SystemTime::now();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut checked = 0usize;
    for entry in entries.flatten() {
        if checked >= MAX_PRUNE_SCAN {
            break;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("proc-") || !name_str.ends_with(".json") || name_str == keep_name {
            continue;
        }
        checked += 1;
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.is_file()
            && let Ok(modified) = meta.modified()
            && now
                .duration_since(modified)
                .is_ok_and(|age| age > PROCESS_FILE_TTL)
        {
            let _ = fs::remove_file(path);
        }
    }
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

    pub(super) fn current_parent_process() -> Option<ProcessIdentity> {
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that requires no closing.
        let ppid = parent_pid_of_handle(unsafe { GetCurrentProcess() })?;
        inspect_pid(ppid).map(|(id, _, _)| id)
    }

    pub(super) fn hook_shell_grandparent(parent: ProcessIdentity) -> Option<ProcessIdentity> {
        let (verified, gppid, exe) = inspect_pid(parent.pid)?;
        if verified.start_time != parent.start_time {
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

    pub(super) fn current_parent_process() -> Option<ProcessIdentity> {
        let (_, ppid, _) = parse_proc_stat("self")?;
        if ppid <= 1 {
            return None;
        }
        let (_, _, start_time) = parse_proc_stat(&ppid.to_string())?;
        Some(ProcessIdentity {
            pid: ppid,
            start_time,
        })
    }

    pub(super) fn hook_shell_grandparent(parent: ProcessIdentity) -> Option<ProcessIdentity> {
        let (comm, gppid, start_time) = parse_proc_stat(&parent.pid.to_string())?;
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

#[cfg(all(unix, not(target_os = "linux")))]
mod proc_os {
    use super::{ProcessIdentity, is_transient_shell_name};
    use sha2::{Digest, Sha256};
    use std::process::Command;

    fn inspect_ps(pid: u32) -> Option<(ProcessIdentity, u32, String)> {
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
        let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let parts: Vec<&str> = line.split_whitespace().collect();
        // `ppid` + 5 `lstart` fields (e.g. `Wed Nov 25 18:00:00 2026`) + `comm`.
        if parts.len() < 7 {
            return None;
        }
        let ppid: u32 = parts[0].parse().ok()?;
        let lstart = parts[1..6].join(" ");
        let comm = parts[6..].join(" ");
        let digest: [u8; 32] = Sha256::digest(lstart.as_bytes()).into();
        let start_time = u64::from_le_bytes(digest[..8].try_into().ok()?) | 1;
        Some((ProcessIdentity { pid, start_time }, ppid, comm))
    }

    pub(super) fn current_parent_process() -> Option<ProcessIdentity> {
        let ppid = std::os::unix::process::parent_id();
        inspect_ps(ppid).map(|(id, _, _)| id)
    }

    pub(super) fn hook_shell_grandparent(parent: ProcessIdentity) -> Option<ProcessIdentity> {
        let (verified, gppid, comm) = inspect_ps(parent.pid)?;
        if verified.start_time != parent.start_time || !is_transient_shell_name(&comm) {
            return None;
        }
        inspect_ps(gppid).map(|(id, _, _)| id)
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
