//! The company policy file: where it is, how it is read and checked, and what it forces.
use super::catalogue::{spec, validate_option_value};
use super::{FileStamp, MAX_CONFIG_CACHE, file_stamp};
use crate::cache::BoundedCache;
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

#[cfg(windows)]
pub(super) fn resolve_windows_program_data() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_ProgramData, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    };
    use windows_sys::core::PWSTR;

    let mut raw: PWSTR = std::ptr::null_mut();
    // SAFETY: `FOLDERID_ProgramData` is a valid static GUID and `raw` is a valid out-pointer;
    // any non-null buffer returned by `SHGetKnownFolderPath` is freed with `CoTaskMemFree`.
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_ProgramData,
            KF_FLAG_DEFAULT as u32,
            std::ptr::null_mut(),
            &raw mut raw,
        )
    };
    let path = if hr >= 0 && !raw.is_null() {
        // SAFETY: `SHGetKnownFolderPath` succeeded and promises a NUL-terminated UTF-16
        // string freed below via `CoTaskMemFree`.
        let slice = unsafe { crate::pwstr_as_u16_slice(raw) };
        let os = OsString::from_wide(slice);
        (!os.is_empty()).then(|| PathBuf::from(os))
    } else {
        None
    };
    if !raw.is_null() {
        // SAFETY: `raw` was allocated by Shell/COM per the `SHGetKnownFolderPath` contract.
        unsafe { CoTaskMemFree(raw.cast()) };
    }
    path
}

#[cfg(windows)]
pub(super) fn windows_program_data() -> Option<PathBuf> {
    static PROGRAM_DATA: OnceLock<Option<PathBuf>> = OnceLock::new();
    PROGRAM_DATA
        .get_or_init(resolve_windows_program_data)
        .clone()
}

pub(super) fn default_policy_path() -> Option<PathBuf> {
    static DEFAULT_POLICY: OnceLock<Option<PathBuf>> = OnceLock::new();
    DEFAULT_POLICY
        .get_or_init(|| {
            #[cfg(windows)]
            {
                windows_program_data().map(|d| d.join("footnote/policy.json"))
            }
            #[cfg(not(windows))]
            {
                Some(PathBuf::from("/etc/footnote/policy.json"))
            }
        })
        .clone()
}

#[must_use]
pub fn policy_path() -> Option<PathBuf> {
    // Tests point elsewhere; an installed (release) build never lets the user move the company policy away.
    #[cfg(debug_assertions)]
    if let Some(p) = std::env::var_os("FOOTNOTE_POLICY_FILE") {
        return Some(PathBuf::from(p));
    }
    default_policy_path()
}

struct PolicyDoc {
    options: Arc<Map<String, Value>>,
    plugins: Arc<HashMap<String, PluginPolicyRule>>,
}

static POLICY_DOC_CACHE: BoundedCache<PathBuf, (FileStamp, Arc<PolicyDoc>)> =
    BoundedCache::new(MAX_CONFIG_CACHE);

/// Options forced by the company: key -> {value, reason}. No file: nothing forced. An unreadable or unresolvable policy
/// path is an error, so a broken policy never silently unlocks everything.
pub fn policy() -> Result<Map<String, Value>> {
    policy_arc().map(|m| (*m).clone())
}

/// `policy` without the map clone, for read-only callers.
pub fn policy_arc() -> Result<Arc<Map<String, Value>>> {
    policy_at_arc(policy_path())
}

/// `policy_arc` against the policy file at `path`, for callers that carry their own policy file.
pub fn policy_arc_at(path: Option<PathBuf>) -> Result<Arc<Map<String, Value>>> {
    policy_at_arc(path)
}

#[cfg(test)]
pub(super) fn policy_at(path: Option<PathBuf>) -> Result<Map<String, Value>> {
    policy_at_arc(path).map(|m| (*m).clone())
}

/// What a company policy says about one engine plugin (#388).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginPolicyAction {
    /// The plugin may not be installed, verified or loaded.
    Forbid,
    /// The plugin may be installed with the user's consent (the default without a rule).
    Allow,
    /// The organisation has consented: the plugin installs without asking the user.
    PreApprove,
}

impl PluginPolicyAction {
    /// The name used in `policy.json` and in JSON output.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Forbid => "forbid",
            Self::Allow => "allow",
            Self::PreApprove => "pre_approve",
        }
    }
}

/// A `plugins` rule from the company policy: the action and the reason shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPolicyRule {
    pub action: PluginPolicyAction,
    pub reason: Option<String>,
}

/// The policy rule for plugin `id`: an exact rule wins over the `"*"` rule; no rule (or no policy file) is `None`. An
/// unreadable or malformed policy is an error, as in `policy`.
pub fn plugin_policy(id: &str) -> Result<Option<PluginPolicyRule>> {
    plugin_policy_at(policy_path(), id)
}

/// One shared empty policy document for a missing policy file, so `MERGED_CACHE` sees the same `Arc` on every call.
static EMPTY_POLICY_DOC: std::sync::LazyLock<Arc<PolicyDoc>> = std::sync::LazyLock::new(|| {
    Arc::new(PolicyDoc {
        options: Arc::new(Map::new()),
        plugins: Arc::new(HashMap::new()),
    })
});

fn read_policy_doc(path: Option<PathBuf>) -> Result<Arc<PolicyDoc>> {
    let path = path.context("cannot determine system company policy path")?;
    let stamp = file_stamp(&path)?;
    if !stamp.exists {
        POLICY_DOC_CACHE.remove(&path);
        crate::no_links(&path)?;
        return Ok(Arc::clone(&EMPTY_POLICY_DOC));
    }
    // A stamp hit returns what an earlier call read after a full `no_links` walk, so the walk runs on a miss only. The
    // leaf was just checked by `file_stamp`; a parent swapped for a link would have to leave the same size, mtime and
    // creation time, which means the same file content.
    if stamp.is_cacheable()
        && let Some(doc) =
            POLICY_DOC_CACHE.get(&path, |(s, doc)| (*s == stamp).then(|| Arc::clone(doc)))
    {
        return Ok(doc);
    }
    let parsed = (|| -> Result<PolicyDoc> {
        crate::no_links(&path)?;
        let v: Value = serde_json::from_slice(&crate::bounded_read_checked(&path)?)
            .with_context(|| format!("company policy {}", path.display()))?;
        let Some(root) = v.as_object() else {
            bail!("company policy {}: expected a JSON object", path.display());
        };
        let plugins = Arc::new(plugin_rules(root, &path)?);
        let options = Arc::new(policy_options(root, &path)?);
        Ok(PolicyDoc { options, plugins })
    })();
    // A failed read must not leave an older success behind: a later stamp match would serve it over the error.
    let doc = match parsed {
        Ok(d) => Arc::new(d),
        Err(e) => {
            POLICY_DOC_CACHE.remove(&path);
            return Err(e);
        }
    };
    if stamp.is_cacheable() {
        POLICY_DOC_CACHE.insert(path, (stamp, Arc::clone(&doc)));
    }
    Ok(doc)
}

/// `plugin_policy` against the policy file at `path`.
pub fn plugin_policy_at(path: Option<PathBuf>, id: &str) -> Result<Option<PluginPolicyRule>> {
    let doc = read_policy_doc(path)?;
    Ok(doc
        .plugins
        .get(id)
        .or_else(|| doc.plugins.get("*"))
        .cloned())
}

/// The `plugins` section of a policy, checked: every entry is `{"action": "forbid"|"allow"|"pre_approve", "reason"?: string}`.
fn plugin_rules(
    root: &Map<String, Value>,
    path: &Path,
) -> Result<HashMap<String, PluginPolicyRule>> {
    let Some(section) = root.get("plugins") else {
        return Ok(HashMap::new());
    };
    let Some(section) = section.as_object() else {
        bail!(
            "company policy {}: expected a \"plugins\" JSON object",
            path.display()
        );
    };
    let mut rules = HashMap::new();
    for (id, entry) in section {
        let action = match entry.get("action").and_then(Value::as_str) {
            Some("forbid") => PluginPolicyAction::Forbid,
            Some("allow") => PluginPolicyAction::Allow,
            Some("pre_approve") => PluginPolicyAction::PreApprove,
            _ => bail!(
                "company policy {}: plugin \"{id}\" must be an object with \"action\" set to \"forbid\", \"allow\" or \"pre_approve\"",
                path.display()
            ),
        };
        let reason = match entry.get("reason") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => bail!(
                "company policy {}: plugin \"{id}\" has a \"reason\" that is not a string",
                path.display()
            ),
        };
        rules.insert(id.clone(), PluginPolicyRule { action, reason });
    }
    Ok(rules)
}

/// The forced `options` of a policy root, checked. A plugins-only (or empty) policy forces none.
fn policy_options(root: &Map<String, Value>, path: &Path) -> Result<Map<String, Value>> {
    if root.is_empty() || (root.len() == 1 && root.contains_key("plugins")) {
        return Ok(Map::new());
    }
    let Some(opts) = root.get("options").and_then(Value::as_object) else {
        bail!(
            "company policy {}: expected an \"options\" JSON object",
            path.display()
        );
    };
    // Every entry must be {"value": <non-null>, ...}. A bare value or a missing value would read as unset
    // downstream and silently unlock the option.
    for (key, entry) in opts {
        let Some(value) = entry.get("value").filter(|v| !v.is_null()) else {
            bail!(
                "company policy {}: option \"{key}\" must be an object with a non-null \"value\"",
                path.display()
            );
        };
        if let Some(o) = spec(key) {
            validate_option_value(o, value)
                .with_context(|| format!("company policy {}: option \"{key}\"", path.display()))?;
        }
    }
    Ok(opts.clone())
}

pub(super) fn policy_at_arc(path: Option<PathBuf>) -> Result<Arc<Map<String, Value>>> {
    read_policy_doc(path).map(|doc| Arc::clone(&doc.options))
}

/// Write the values the policy forces for `product` into its settings object.
pub(crate) fn overlay_policy(
    settings: &mut Map<String, Value>,
    policy: &Map<String, Value>,
    product: &str,
) {
    for (key, forced) in policy {
        if let Some(name) = key.strip_prefix(product).and_then(|k| k.strip_prefix('.')) {
            settings.insert(name.to_string(), forced["value"].clone());
        }
    }
}

/// A switch from its sources, strongest first: a policy lock on `key`, then the environment, then the user's settings.
/// A policy that cannot be read counts as off, so a broken policy never unlocks anything.
pub(crate) fn policy_env_user_switch(
    policy: Result<impl std::borrow::Borrow<Map<String, Value>>>,
    key: &str,
    env: Option<bool>,
    user: impl FnOnce() -> bool,
) -> bool {
    let Ok(policy) = policy else {
        return false;
    };
    if let Some(locked) = policy.borrow().get(key) {
        return locked["value"].as_bool().unwrap_or(false);
    }
    env.unwrap_or_else(user)
}

/// The one refusal for a key the company policy sets.
pub(super) fn refuse_if_forced(key: &str) -> Result<()> {
    if let Some(f) = policy_arc()?.get(key) {
        bail!(
            "`{key}` is set by your company policy: {}",
            f["reason"].as_str().unwrap_or("no reason given")
        );
    }
    Ok(())
}
