//! Product options: the catalogue (what each option gains and costs), the user's settings and the company policy.
//!
//! Settings live per product in the state folder (`memory.json` for Footnote Memory). A machine-wide policy file forces options
//! and wins over the user's settings: `%ProgramData%\footnote\policy.json` on Windows, `/etc/footnote/policy.json` elsewhere.
//! Policy shape: `{"options": {"memory.resident": {"value": false, "reason": "no resident processes on managed laptops"}}}`.
use crate::cache::BoundedCache;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod catalogue;
mod policy;
#[cfg(test)]
mod tests;

use catalogue::required_spec;
pub use catalogue::{
    DEFAULT_COMPACT_FALLBACK_DAYS, DEFAULT_HANDOFF_TTL_HOURS, DEFAULT_SESSION_TTL_DAYS, MemoryTtl,
    OptionSpec, catalogue, validate_dir_option,
};
pub use policy::{
    PluginPolicyAction, PluginPolicyRule, plugin_policy, plugin_policy_at, policy, policy_arc,
    policy_arc_at, policy_path,
};
pub(crate) use policy::{overlay_policy, policy_env_user_switch};
use policy::{policy_at_arc, refuse_if_forced};

/// The configured lifetimes (company policy over user settings over defaults); unreadable or out-of-range values fall back
/// to the defaults, so a damaged settings file never makes recall retire everything.
#[must_use]
pub fn memory_ttl(state: &Path) -> MemoryTtl {
    let settings = product_settings_arc(state, "memory").unwrap_or_else(|_| Arc::new(Value::Null));
    let pick = |name: &str, lo: u64, hi: u64, default: u64| {
        settings[name]
            .as_u64()
            .filter(|n| (lo..=hi).contains(n))
            .unwrap_or(default)
    };
    MemoryTtl {
        handoff_hours: pick("handoff_ttl_hours", 1, 8_760, DEFAULT_HANDOFF_TTL_HOURS),
        session_days: pick("session_ttl_days", 1, 365, DEFAULT_SESSION_TTL_DAYS),
    }
}

/// Maximum age in days for compact-mode project fallback notes (`memory.compact_fallback_days`).
/// `0` disables the fallback; unreadable or out-of-range values fall back to the default.
#[must_use]
pub fn compact_fallback_days(state: &Path) -> u64 {
    let settings = product_settings_arc(state, "memory").unwrap_or_else(|_| Arc::new(Value::Null));
    settings["compact_fallback_days"]
        .as_u64()
        .filter(|n| *n <= 90)
        .unwrap_or(DEFAULT_COMPACT_FALLBACK_DAYS)
}

fn settings_file(state: &Path, product: &str) -> PathBuf {
    state.join(format!("{product}.json"))
}

const MAX_CONFIG_CACHE: usize = 64;

/// A file modified this recently is not cached: a second write could share its timestamp (as in `crate::stamped`).
const RACY: std::time::Duration = std::time::Duration::from_millis(50);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub exists: bool,
    pub is_file: bool,
    len: u64,
    pub modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_ns: i128,
    #[cfg(windows)]
    creation_time: u64,
    /// Younger than [`RACY`], or dated in the future, when stamped. Decided then and not in `is_cacheable`, which also
    /// runs after the read: a slow read would age the stamp past a write it missed. Cached stamps always hold `false`.
    racy: bool,
}

impl FileStamp {
    /// Whether a value read after this stamp may be cached: the file is missing, or its mtime is known and not racy.
    #[must_use]
    pub fn is_cacheable(&self) -> bool {
        !self.exists || (self.modified.is_some() && !self.racy)
    }

    #[must_use]
    pub fn from_metadata(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        let modified = meta.modified().ok();
        let racy = modified.is_some_and(|m| {
            std::time::SystemTime::now()
                .duration_since(m)
                .map_or(true, |age| age < RACY)
        });
        Self {
            exists: true,
            is_file: meta.is_file(),
            len: meta.len(),
            modified,
            #[cfg(unix)]
            ino: meta.ino(),
            #[cfg(unix)]
            ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
            #[cfg(windows)]
            creation_time: meta.creation_time(),
            racy,
        }
    }

    #[must_use]
    pub fn missing() -> Self {
        Self {
            exists: false,
            is_file: false,
            len: 0,
            modified: None,
            #[cfg(unix)]
            ino: 0,
            #[cfg(unix)]
            ctime_ns: 0,
            #[cfg(windows)]
            creation_time: 0,
            racy: false,
        }
    }

    #[must_use]
    pub fn stat(path: &Path) -> Option<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Some(Self::from_metadata(&meta)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Self::missing()),
            Err(_) => None,
        }
    }
}

pub(crate) fn file_stamp(path: &Path) -> Result<FileStamp> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if crate::is_link_meta(&meta) {
                bail!("symlinks/reparse points are not allowed");
            }
            Ok(FileStamp::from_metadata(&meta))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FileStamp::missing()),
        Err(e) => Err(e.into()),
    }
}

static USER_CACHE: BoundedCache<PathBuf, (FileStamp, Arc<Map<String, Value>>)> =
    BoundedCache::new(MAX_CONFIG_CACHE);

fn policy_bool_switch_at(path: Option<PathBuf>, state: &Path, key: &str, default: bool) -> bool {
    let policy = match policy_at_arc(path) {
        Ok(p) => p,
        Err(_) => return false,
    };
    if let Some(locked) = policy.get(key) {
        return locked["value"].as_bool().unwrap_or(false);
    }
    let Some((product, name)) = key.split_once('.') else {
        return false;
    };
    let user = match read_user_arc(state, product) {
        Ok(u) => u,
        Err(_) => return false,
    };
    match user.get(name) {
        Some(v) => v.as_bool().unwrap_or(false),
        None => default,
    }
}

/// Resolve a boolean option from company policy and user settings, failing closed to `false` on any policy or
/// user-settings error.
///
/// Order of precedence:
/// 1. Company policy (`policy_arc()`): an unreadable or malformed policy returns `false`; if `key` is locked, its
///    boolean value is returned (`false` if non-boolean), regardless of whether the user settings file can be read.
/// 2. User settings (`<state>/<product>.json`): an unreadable, malformed, or symlinked user file returns `false`; if
///    the key is present, its boolean value is returned (`false` if non-boolean); otherwise `default` is returned.
#[must_use]
pub fn policy_bool_switch(state: &Path, key: &str, default: bool) -> bool {
    policy_bool_switch_at(policy_path(), state, key, default)
}

/// Merged settings for one product, keyed by the settings path and valid while both source `Arc`s are the cached ones.
type MergedEntry = (Arc<Map<String, Value>>, Arc<Map<String, Value>>, Arc<Value>);
static MERGED_CACHE: BoundedCache<PathBuf, MergedEntry> = BoundedCache::new(MAX_CONFIG_CACHE);

fn product_settings_arc_at(
    path: Option<PathBuf>,
    state: &Path,
    product: &str,
) -> Result<Arc<Value>> {
    let policy = policy_at_arc(path)?;
    let user = read_user_arc(state, product)?;
    let key = settings_file(state, product);
    if let Some(merged) = MERGED_CACHE.get(&key, |(u, p, merged)| {
        (Arc::ptr_eq(u, &user) && Arc::ptr_eq(p, &policy)).then(|| Arc::clone(merged))
    }) {
        return Ok(merged);
    }
    let mut obj = (*user).clone();
    overlay_policy(&mut obj, &policy, product);
    let merged = Arc::new(Value::Object(obj));
    MERGED_CACHE.insert(key, (user, policy, Arc::clone(&merged)));
    Ok(merged)
}

/// A product's settings as its code sees them: the user's file, then the policy on top. Hot callers use this form: a
/// cache hit costs two stats and no map clone. Policy errors are checked before reading the user file.
pub fn product_settings_arc(state: &Path, product: &str) -> Result<Arc<Value>> {
    product_settings_arc_at(policy_path(), state, product)
}

/// `product_settings_arc` as an owned value, for callers that edit it.
pub fn product_settings(state: &Path, product: &str) -> Result<Value> {
    product_settings_arc(state, product).map(|v| (*v).clone())
}

/// One option as `footnote options` and `footnote config get` report it.
#[derive(Serialize)]
struct OptionReport<'a> {
    key: &'static str,
    value: Value,
    source: &'static str,
    locked: bool,
    reason: Value,
    default: &'a Value,
    range: Option<(u64, u64)>,
    gain: &'static str,
    cost: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    choices: Option<&'static [&'static str]>,
}

/// The policy's value, else the user's, else the default. `user` is the settings map of the option's own product.
fn report<'a>(
    o: &'a OptionSpec,
    policy: &Map<String, Value>,
    user: &Map<String, Value>,
) -> OptionReport<'a> {
    let name = o.key.split_once('.').map_or(o.key, |(_, name)| name);
    let (value, source, reason) = match policy.get(o.key) {
        Some(f) => (f["value"].clone(), "policy", f["reason"].clone()),
        None => match user.get(name) {
            Some(v) => (v.clone(), "user", Value::Null),
            None => (o.default.clone(), "default", Value::Null),
        },
    };
    OptionReport {
        key: o.key,
        value,
        source,
        locked: source == "policy",
        reason,
        default: &o.default,
        range: o.range,
        gain: o.gain,
        cost: o.cost,
        choices: o.choices,
    }
}

/// `report` as its readers get it.
#[cfg(test)]
fn effective(o: &OptionSpec, policy: &Map<String, Value>, user: &Map<String, Value>) -> Value {
    serde_json::to_value(report(o, policy, user)).unwrap()
}

/// `footnote options`: every option with its value, where the value comes from, gain and cost.
pub fn options(state: &Path) -> Result<Value> {
    let policy = policy_arc()?;
    let mut out = Vec::with_capacity(catalogue().len());
    // One read per product, not per option: the catalogue spans a few products.
    let mut users: std::collections::HashMap<&str, Arc<Map<String, Value>>> = Default::default();
    for o in catalogue() {
        let (product, _) = o.key.split_once('.').unwrap_or(("", o.key));
        if !users.contains_key(product) {
            users.insert(product, read_user_arc(state, product)?);
        }
        out.push(report(o, &policy, &users[product]));
    }
    #[derive(Serialize)]
    struct Options<'a> {
        options: Vec<OptionReport<'a>>,
        policy_file: Option<PathBuf>,
    }
    Ok(serde_json::to_value(Options {
        options: out,
        policy_file: policy_path(),
    })?)
}

/// One shared empty map for a missing user settings file, so `MERGED_CACHE` sees the same `Arc` on every call.
static EMPTY_USER: std::sync::LazyLock<Arc<Map<String, Value>>> =
    std::sync::LazyLock::new(|| Arc::new(Map::new()));

fn read_user_arc(state: &Path, product: &str) -> Result<Arc<Map<String, Value>>> {
    let path = settings_file(state, product);
    let stamp =
        file_stamp(&path).with_context(|| format!("inspect settings file {}", path.display()))?;
    if !stamp.exists {
        USER_CACHE.remove(&path);
        crate::no_links(&path)
            .with_context(|| format!("check settings file {}", path.display()))?;
        return Ok(Arc::clone(&EMPTY_USER));
    }
    // Same rule as `policy_at_arc`: the `no_links` walk runs on a cache miss only.
    if stamp.is_cacheable()
        && let Some(map) = USER_CACHE.get(&path, |(s, map)| (*s == stamp).then(|| Arc::clone(map)))
    {
        return Ok(map);
    }
    let parsed = (|| -> Result<Map<String, Value>> {
        crate::no_links(&path)
            .with_context(|| format!("check settings file {}", path.display()))?;
        let bytes = crate::state::retry_windows_sharing(
            std::time::Duration::from_millis(50),
            || crate::bounded_read_checked(&path),
            |e: &anyhow::Error| {
                e.downcast_ref::<std::io::Error>()
                    .is_some_and(crate::state::is_windows_sharing_or_lock_error)
            },
        )
        .with_context(|| format!("read settings file {}", path.display()))?;
        let v: Value = serde_json::from_slice(&bytes)?;
        v.as_object()
            .cloned()
            .with_context(|| format!("{} must hold a JSON object", path.display()))
    })();
    let map = match parsed {
        Ok(m) => Arc::new(m),
        Err(e) => {
            USER_CACHE.remove(&path);
            return Err(e);
        }
    };
    if stamp.is_cacheable() {
        USER_CACHE.insert(path, (stamp, Arc::clone(&map)));
    }
    Ok(map)
}

/// `footnote config set`: checks the key, the type, the range and the policy; keeps every other setting of the file.
pub fn set(state: &Path, key: &str, raw: &str) -> Result<Value> {
    let o = required_spec(key)?;
    refuse_if_forced(key)?;
    let value: Value = if let Some(choices) = o.choices {
        if choices.contains(&raw) {
            raw.into()
        } else {
            bail!("`{key}` takes one of: {}", choices.join(", "));
        }
    } else if let Some((lo, hi)) = o.range {
        match raw.parse::<u64>() {
            Ok(n) if (lo..=hi).contains(&n) => n.into(),
            _ => bail!("`{key}` takes a whole number from {lo} to {hi}"),
        }
    } else if o.default.is_string() {
        validate_dir_option(key, raw)?.into()
    } else {
        match raw {
            "true" | "on" => true.into(),
            "false" | "off" => false.into(),
            _ => bail!("`{key}` takes true or false"),
        }
    };
    let (product, name) = key.split_once('.').unwrap_or(("", key));
    write_value(state, product, name, value.clone())?;
    #[derive(Serialize)]
    struct Saved<'a> {
        key: &'a str,
        value: Value,
    }
    Ok(serde_json::to_value(Saved { key, value })?)
}

/// Write one setting of a product's file (also used for values outside the catalogue, such as the model list), unless the
/// company policy sets it; every other setting in the file is kept.
pub fn set_value(state: &Path, product: &str, name: &str, value: Value) -> Result<()> {
    refuse_if_forced(&format!("{product}.{name}"))?;
    write_value(state, product, name, value)
}

/// The write itself; the caller has checked the company policy.
fn write_value(state: &Path, product: &str, name: &str, value: Value) -> Result<()> {
    let dest = settings_file(state, product);
    crate::no_links(&dest)?;
    crate::state::ensure_private_dir(state)?;
    // Hold an exclusive lock from the read to the rename, so two writers of different keys cannot lose each other's
    // update. Readers never take it: they only see whole files because the write below renames over the old one.
    let lock_path = state.join(format!(".{product}.json.lock"));
    let lock = crate::state::open_lock_file(&lock_path)
        .with_context(|| format!("open lock {}", lock_path.display()))?;
    lock.lock()
        .with_context(|| format!("lock {}", lock_path.display()))?;
    let lock = crate::state::FileUnlockGuard(lock);
    let mut user = (*read_user_arc(state, product)
        .with_context(|| format!("read existing {product} settings"))?)
    .clone();
    user.insert(name.to_string(), value);
    // Write beside, then rename over: a crash never leaves a half-written settings file for the hook to read.
    let payload = serde_json::to_string_pretty(&user)?;
    let tmp = crate::state::write_unique_temp(
        state,
        &format!(".{product}.json"),
        payload.as_bytes(),
        false,
    )?;
    if let Err(e) = crate::state::rename_retrying(&tmp, &dest, std::time::Duration::from_millis(50))
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {}", dest.display()));
    }
    USER_CACHE.remove(&dest);
    drop(lock);
    Ok(())
}

/// `footnote config get`: one option's effective value, or every option.
pub fn get(state: &Path, key: Option<&str>) -> Result<Value> {
    let Some(key) = key else {
        return options(state);
    };
    let o = required_spec(key)?;
    let policy = policy_arc()?;
    let (product, _) = o.key.split_once('.').unwrap_or(("", o.key));
    let user = read_user_arc(state, product)?;
    Ok(serde_json::to_value(report(o, &policy, &user))?)
}
