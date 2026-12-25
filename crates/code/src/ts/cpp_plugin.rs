//! Dynamic loader for the optional C++ tree-sitter grammar plugin (`lang-cpp`, #386).
//!
//! Keeps `tree-sitter-cpp` out of the default `footnote` binary by loading `footnote-lang-cpp`
//! from a shared library at runtime, validating its ABI version against `tree-sitter`, and
//! keeping the loaded library handle alive for the lifetime of the process.

use ignore::WalkBuilder;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use tree_sitter::Language;
use tree_sitter_language::LanguageFn;

/// Plugin id in `footnote plugins`, policy rules, and `<state>/plugins/lang-cpp/`.
pub const LANG_CPP_PLUGIN_ID: &str = "lang-cpp";
/// Plugin ABI version expected by this engine.
pub const LANG_CPP_ABI_VERSION: u32 = 1;

/// Platform-specific release asset name for `footnote-lang-cpp`.
#[cfg(all(windows, target_arch = "aarch64"))]
pub const LANG_CPP_ASSET: &str = match lang_cpp_asset_for("windows", "aarch64") {
    Some(s) => s,
    None => unreachable!(),
};
#[cfg(all(windows, not(target_arch = "aarch64")))]
pub const LANG_CPP_ASSET: &str = match lang_cpp_asset_for("windows", "x86_64") {
    Some(s) => s,
    None => unreachable!(),
};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const LANG_CPP_ASSET: &str = match lang_cpp_asset_for("macos", "aarch64") {
    Some(s) => s,
    None => unreachable!(),
};
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
pub const LANG_CPP_ASSET: &str = match lang_cpp_asset_for("macos", "x86_64") {
    Some(s) => s,
    None => unreachable!(),
};
#[cfg(all(unix, not(target_os = "macos"), target_arch = "aarch64"))]
pub const LANG_CPP_ASSET: &str = match lang_cpp_asset_for("linux", "aarch64") {
    Some(s) => s,
    None => unreachable!(),
};
#[cfg(all(unix, not(target_os = "macos"), not(target_arch = "aarch64")))]
pub const LANG_CPP_ASSET: &str = match lang_cpp_asset_for("linux", "x86_64") {
    Some(s) => s,
    None => unreachable!(),
};

/// Returns the release asset file name for `footnote-lang-cpp` on `(target_os, target_arch)`.
///
/// Accepts Rust `target_arch` (`"x86_64"`, `"aarch64"`) and `"arm64"`.
#[must_use]
pub const fn lang_cpp_asset_for(target_os: &str, target_arch: &str) -> Option<&'static str> {
    match (target_os.as_bytes(), target_arch.as_bytes()) {
        (b"windows", b"x86_64") => Some("footnote-lang-cpp-x86_64-pc-windows-msvc.dll"),
        (b"windows", b"aarch64" | b"arm64") => {
            Some("footnote-lang-cpp-aarch64-pc-windows-msvc.dll")
        }
        (b"macos", b"aarch64" | b"arm64") => Some("footnote-lang-cpp-aarch64-apple-darwin.dylib"),
        (b"macos", b"x86_64") => Some("footnote-lang-cpp-x86_64-apple-darwin.dylib"),
        (b"linux", b"x86_64") => Some("footnote-lang-cpp-x86_64-unknown-linux-gnu.so"),
        (b"linux", b"aarch64" | b"arm64") => Some("footnote-lang-cpp-aarch64-unknown-linux-gnu.so"),
        _ => None,
    }
}

/// C++ source and header file extensions detected when `lang-cpp` is not installed.
pub const CPP_EXTENSIONS: &[&str] = &[
    "cpp", "cc", "cxx", "hpp", "hh", "hxx", "c++", "h++", "ipp", "inl", "tpp",
];

/// Returns `true` when `ext` (without leading dot) is a recognized C++ extension.
#[must_use]
pub fn is_cpp_extension(ext: &str) -> bool {
    CPP_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

/// Install path for the `lang-cpp` plugin (honoring `FOOTNOTE_PLUGINS_DIR` / `FOOTNOTE_RUNTIME_DIR`).
#[must_use]
pub fn plugin_path_in(state: &Path) -> PathBuf {
    footnote_core::state::plugins_dir(state)
        .join(LANG_CPP_PLUGIN_ID)
        .join(LANG_CPP_ASSET)
}

/// Verify `<state>/plugins/lang-cpp/<asset>` against company policy, `no_links`, regular-file
/// metadata, its `installed.json` receipt (`id`, `abi_version`, `version`, `platform`), and SHA-256 (#685).
pub(crate) fn verify_cpp_plugin_at(
    state: &Path,
    lib_path: &Path,
    policy_file: Option<PathBuf>,
) -> Result<(), String> {
    footnote_core::plugin_verify::verify_single_file_plugin_at(
        state,
        LANG_CPP_PLUGIN_ID,
        LANG_CPP_ABI_VERSION,
        env!("CARGO_PKG_VERSION"),
        lib_path,
        policy_file,
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// Open `path` for reading with `FILE_SHARE_READ` on Windows so writers/deleters cannot swap the
/// file between verification and `LoadLibraryExW`.
fn open_read_shared(path: &Path) -> Result<std::fs::File, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ (1): allow concurrent readers while denying write/delete sharing.
        opts.share_mode(1);
    }
    opts.open(path)
        .map_err(|e| format!("failed to open C++ grammar plugin {}: {e}", path.display()))
}

/// Only load from Footnote's state directory, never from the repository being indexed.
/// A test run can point at the standalone crate's build without installing it.
pub(crate) fn language() -> Option<Language> {
    static LOADED: OnceLock<Language> = OnceLock::new();
    static INIT_LOCK: Mutex<()> = Mutex::new(());
    // Enforce company policy both before first load and on every subsequent call (#685).
    footnote_core::plugin_verify::check_plugin_policy(LANG_CPP_PLUGIN_ID).ok()?;

    let _init_guard = INIT_LOCK.lock().ok()?;

    #[cfg(test)]
    if let Some(override_raw) = std::env::var_os("FOOTNOTE_LANG_CPP_PATH").filter(|v| !v.is_empty())
    {
        let path = PathBuf::from(override_raw);
        footnote_core::no_links(&path).ok()?;
        if !std::fs::symlink_metadata(&path).ok()?.is_file() {
            return None;
        }
        if let Some(lang) = LOADED.get() {
            return Some(lang.clone());
        }
        let lang = load_cpp_language_from(&path).ok()?;
        return Some(LOADED.get_or_init(|| lang).clone());
    }

    let state = footnote_core::state::state_dir().ok()?;
    let path = plugin_path_in(&state);
    if let Some(lang) = LOADED.get() {
        let valid_file = footnote_core::no_links(&path).is_ok()
            && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
        return valid_file.then(|| lang.clone());
    }
    footnote_core::no_links(&path).ok()?;
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let _read_guard = open_read_shared(&path).ok()?;
    verify_cpp_plugin_at(&state, &path, footnote_core::config::policy_path()).ok()?;
    let lang = load_cpp_language_from(&path).ok()?;
    Some(LOADED.get_or_init(|| lang).clone())
}

/// Open a dynamic library with restricted Windows DLL search flags (`LOAD_LIBRARY_SEARCH_*`)
/// instead of `Library::new(flags=0)` (#685).
fn open_library_restricted(path: &Path) -> Result<libloading::Library, String> {
    let absolute = std::path::absolute(path).map_err(|e| {
        format!(
            "failed to resolve C++ grammar plugin {}: {e}",
            path.display()
        )
    })?;
    footnote_core::plugin_verify::restrict_dll_search()
        .map_err(|e| format!("failed to restrict DLL search order: {e}"))?;

    #[cfg(windows)]
    {
        // SAFETY: `absolute` was checked with `no_links` and `symlink_metadata().is_file()`,
        // and `WINDOWS_DLL_LOAD_FLAGS` restricts dependent DLL lookup to the DLL's folder,
        // application directory, and System32.
        let win_lib = unsafe {
            libloading::os::windows::Library::load_with_flags(
                &absolute,
                footnote_core::plugin_verify::WINDOWS_DLL_LOAD_FLAGS,
            )
        }
        .map_err(|e| format!("failed to load C++ grammar plugin {}: {e}", path.display()))?;
        Ok(win_lib.into())
    }
    #[cfg(not(windows))]
    {
        // SAFETY: `absolute` was checked with `no_links` and `symlink_metadata().is_file()`.
        unsafe { libloading::Library::new(&absolute) }
            .map_err(|e| format!("failed to load C++ grammar plugin {}: {e}", path.display()))
    }
}

/// Loads the `tree-sitter-cpp` grammar from a shared library at `path`.
///
/// Enforces `no_links`, regular-file metadata, and restricted Windows DLL search flags,
/// validates that `footnote_lang_cpp_abi()` is within
/// `tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION..=tree_sitter::LANGUAGE_VERSION`, and
/// keeps the `libloading::Library` handle alive in a `OnceLock` so the returned
/// `tree_sitter::Language` function pointers remain valid for `'static`.
pub fn load_cpp_language_from(path: &Path) -> Result<Language, String> {
    footnote_core::no_links(path).map_err(|e| {
        format!(
            "C++ grammar plugin {} failed symlink check: {e:#}",
            path.display()
        )
    })?;
    let meta = std::fs::symlink_metadata(path)
        .map_err(|_| format!("C++ grammar plugin not found at {}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "C++ grammar plugin not found at {} (not a regular file)",
            path.display()
        ));
    }

    let canonical = std::fs::canonicalize(path).map_err(|e| {
        format!(
            "failed to canonicalize C++ grammar plugin {}: {e}",
            path.display()
        )
    })?;

    static LOADED_LIBS: OnceLock<Mutex<HashMap<PathBuf, (libloading::Library, Language)>>> =
        OnceLock::new();
    let registry = LOADED_LIBS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry
        .lock()
        .map_err(|_| "C++ grammar plugin registry lock poisoned".to_string())?;
    if let Some((_, cached)) = guard.get(&canonical) {
        return Ok(cached.clone());
    }

    let _read_guard = open_read_shared(path)?;
    let lib = open_library_restricted(path)?;

    // SAFETY: `footnote_lang_cpp_abi` is an `extern "C" fn() -> u32` exported by `footnote-lang-cpp`.
    let abi_sym: libloading::Symbol<'_, unsafe extern "C" fn() -> u32> =
        unsafe { lib.get(b"footnote_lang_cpp_abi\0") }.map_err(|e| {
            format!(
                "missing symbol footnote_lang_cpp_abi in {}: {e}",
                path.display()
            )
        })?;
    // SAFETY: `abi_sym` was resolved with signature `extern "C" fn() -> u32`.
    let abi = unsafe { abi_sym() } as usize;
    let supported = tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION..=tree_sitter::LANGUAGE_VERSION;
    if !supported.contains(&abi) {
        return Err(format!(
            "incompatible C++ grammar ABI version {abi} in {} (supported: {}..={})",
            path.display(),
            tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION,
            tree_sitter::LANGUAGE_VERSION
        ));
    }

    // Validate plugin ABI metadata when exported by the shared library.
    // SAFETY: `footnote_lang_cpp_plugin_abi` is an `extern "C" fn() -> u32` when exported.
    if let Ok(plugin_abi_sym) =
        unsafe { lib.get::<unsafe extern "C" fn() -> u32>(b"footnote_lang_cpp_plugin_abi\0") }
    {
        // SAFETY: `footnote_lang_cpp_plugin_abi` was resolved with signature `extern "C" fn() -> u32`.
        let plugin_abi = unsafe { plugin_abi_sym() };
        if plugin_abi != LANG_CPP_ABI_VERSION {
            return Err(format!(
                "incompatible C++ plugin ABI version {plugin_abi} in {} (expected {LANG_CPP_ABI_VERSION})",
                path.display()
            ));
        }
    }

    // SAFETY: `footnote_tree_sitter_cpp` is an `extern "C" fn() -> *const ()` exported by `footnote-lang-cpp`.
    let lang_sym: libloading::Symbol<'_, unsafe extern "C" fn() -> *const ()> =
        unsafe { lib.get(b"footnote_tree_sitter_cpp\0") }.map_err(|e| {
            format!(
                "missing symbol footnote_tree_sitter_cpp in {}: {e}",
                path.display()
            )
        })?;
    // SAFETY: `lang_sym` was resolved with signature `extern "C" fn() -> *const ()`.
    let ptr = unsafe { lang_sym() };
    if ptr.is_null() {
        return Err(format!(
            "footnote_tree_sitter_cpp returned null in {}",
            path.display()
        ));
    }
    let raw_fn = *lang_sym;

    // SAFETY: `raw_fn` is a valid `extern "C" fn() -> *const ()` from the loaded library,
    // which is kept alive for `'static` in `LOADED_LIBS`, and `ptr` was verified non-null.
    let lang_fn = unsafe { LanguageFn::from_raw(raw_fn) };
    let lang = Language::new(lang_fn);
    if !supported.contains(&lang.abi_version()) || !lang.is_parseable() {
        return Err(format!(
            "C++ grammar in {} failed tree-sitter Language validation (abi={}, parseable={})",
            path.display(),
            lang.abi_version(),
            lang.is_parseable()
        ));
    }

    guard.insert(canonical, (lib, lang.clone()));
    Ok(lang)
}

/// Counts C++ source and header files under `root` (respecting `.gitignore`).
///
/// Used to detect skipped C++ files when the `lang-cpp` plugin is not installed.
#[must_use]
pub fn detect_cpp_sources(root: &Path) -> usize {
    if !root.exists() {
        return 0;
    }
    let mut count = 0usize;
    for entry in WalkBuilder::new(root)
        .hidden(true)
        .follow_links(false)
        .git_ignore(true)
        .git_global(false)
        .require_git(false)
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if footnote_core::is_link(e.path()) {
                return false;
            }
            if e.file_type().is_some_and(|ft| ft.is_dir()) {
                let name = e.file_name().to_string_lossy();
                return !(name.starts_with('.') || crate::ts::SKIP.contains(&name.as_ref()));
            }
            true
        })
        .build()
        .flatten()
    {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Some(ext) = entry.path().extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if is_cpp_extension(ext) {
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn refuses_missing_plugin_file() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.dll");
        let err = load_cpp_language_from(&missing).unwrap_err();
        assert!(err.contains("not found"), "unexpected error: {err}");
    }

    #[test]
    fn refuses_invalid_non_library_file() {
        let dir = tempdir().unwrap();
        let fake = dir.path().join("not-a-lib.dll");
        fs::write(&fake, b"this is not a shared library").unwrap();
        let err = load_cpp_language_from(&fake).unwrap_err();
        assert!(
            err.contains("failed to load C++ grammar plugin"),
            "unexpected error: {err}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn refuses_library_with_missing_symbols() {
        let kernel32 = Path::new(r"C:\Windows\System32\kernel32.dll");
        if !kernel32.is_file() {
            return;
        }
        let err = load_cpp_language_from(kernel32).unwrap_err();
        assert!(
            err.contains("missing symbol footnote_lang_cpp_abi"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn detects_cpp_sources_and_skips_other_extensions() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("main.cpp"), "int main() { return 0; }\n").unwrap();
        fs::write(dir.path().join("util.cc"), "void f() {}\n").unwrap();
        fs::write(dir.path().join("extra.cxx"), "void g() {}\n").unwrap();
        fs::write(dir.path().join("hdr.hpp"), "struct S {};\n").unwrap();
        fs::write(dir.path().join("hdr2.hh"), "struct T {};\n").unwrap();
        fs::write(dir.path().join("hdr3.hxx"), "struct U {};\n").unwrap();
        fs::write(dir.path().join("plain.c"), "int c_fn(void) { return 1; }\n").unwrap();
        fs::write(dir.path().join("lib.rs"), "fn main() {}\n").unwrap();

        assert_eq!(detect_cpp_sources(dir.path()), 6);
    }

    #[test]
    fn verify_cpp_plugin_checks_policy_receipt_sha256_and_links() {
        let dir = tempdir().unwrap();
        let state = dir.path().join("state");
        let plugin_dir = state.join("plugins").join(LANG_CPP_PLUGIN_ID);
        fs::create_dir_all(&plugin_dir).unwrap();
        let lib_path = plugin_path_in(&state);
        let payload = b"fake-cpp-grammar-dll";
        fs::write(&lib_path, payload).unwrap();
        let sha = footnote_core::hash(payload);
        let missing_policy = Some(dir.path().join("no-policy.json"));

        // Missing receipt fails.
        assert!(verify_cpp_plugin_at(&state, &lib_path, missing_policy.clone()).is_err());

        // Valid receipt passes.
        let write_receipt = |id: &str, version: &str, abi: u32, platform: &str, hash: &str| {
            let receipt = serde_json::json!({
                "id": id,
                "version": version,
                "abi_version": abi,
                "platform": platform,
                "sha256": hash,
            });
            fs::write(
                plugin_dir.join("installed.json"),
                serde_json::to_vec(&receipt).unwrap(),
            )
            .unwrap();
        };
        let platform = footnote_core::plugin_verify::current_platform();
        let engine = env!("CARGO_PKG_VERSION");
        write_receipt(
            LANG_CPP_PLUGIN_ID,
            engine,
            LANG_CPP_ABI_VERSION,
            platform,
            &sha,
        );
        assert!(verify_cpp_plugin_at(&state, &lib_path, missing_policy.clone()).is_ok());

        // Wrong SHA-256 fails.
        write_receipt(
            LANG_CPP_PLUGIN_ID,
            engine,
            LANG_CPP_ABI_VERSION,
            platform,
            &"0".repeat(64),
        );
        assert!(verify_cpp_plugin_at(&state, &lib_path, missing_policy.clone()).is_err());

        // Wrong version / ABI / platform fails.
        write_receipt(
            LANG_CPP_PLUGIN_ID,
            "0.0.0",
            LANG_CPP_ABI_VERSION,
            platform,
            &sha,
        );
        assert!(verify_cpp_plugin_at(&state, &lib_path, missing_policy.clone()).is_err());
        write_receipt(
            LANG_CPP_PLUGIN_ID,
            engine,
            LANG_CPP_ABI_VERSION + 1,
            platform,
            &sha,
        );
        assert!(verify_cpp_plugin_at(&state, &lib_path, missing_policy.clone()).is_err());
        write_receipt(
            LANG_CPP_PLUGIN_ID,
            engine,
            LANG_CPP_ABI_VERSION,
            "other-arch",
            &sha,
        );
        assert!(verify_cpp_plugin_at(&state, &lib_path, missing_policy.clone()).is_err());

        // Policy forbid fails even when receipt and hash are valid.
        write_receipt(
            LANG_CPP_PLUGIN_ID,
            engine,
            LANG_CPP_ABI_VERSION,
            platform,
            &sha,
        );
        let policy = dir.path().join("policy.json");
        fs::write(
            &policy,
            r#"{"plugins": {"lang-cpp": {"action": "forbid", "reason": "no cpp"}}}"#,
        )
        .unwrap();
        let err = verify_cpp_plugin_at(&state, &lib_path, Some(policy)).unwrap_err();
        assert!(err.contains("no cpp"), "{err}");

        // Symlinked library fails no_links in both verifier and loader.
        let sym = dir.path().join("sym-cpp.dll");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&lib_path, &sym).is_ok();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&lib_path, &sym).is_ok();
        if linked {
            assert!(verify_cpp_plugin_at(&state, &sym, missing_policy).is_err());
            assert!(load_cpp_language_from(&sym).is_err());
        }
    }

    #[test]
    fn lang_cpp_asset_resolves_for_x86_64_and_aarch64_across_platforms() {
        let cases = [
            (
                "windows",
                "x86_64",
                "footnote-lang-cpp-x86_64-pc-windows-msvc.dll",
            ),
            (
                "windows",
                "aarch64",
                "footnote-lang-cpp-aarch64-pc-windows-msvc.dll",
            ),
            (
                "windows",
                "arm64",
                "footnote-lang-cpp-aarch64-pc-windows-msvc.dll",
            ),
            (
                "macos",
                "aarch64",
                "footnote-lang-cpp-aarch64-apple-darwin.dylib",
            ),
            (
                "macos",
                "arm64",
                "footnote-lang-cpp-aarch64-apple-darwin.dylib",
            ),
            (
                "macos",
                "x86_64",
                "footnote-lang-cpp-x86_64-apple-darwin.dylib",
            ),
            (
                "linux",
                "x86_64",
                "footnote-lang-cpp-x86_64-unknown-linux-gnu.so",
            ),
            (
                "linux",
                "aarch64",
                "footnote-lang-cpp-aarch64-unknown-linux-gnu.so",
            ),
            (
                "linux",
                "arm64",
                "footnote-lang-cpp-aarch64-unknown-linux-gnu.so",
            ),
        ];
        for (os, arch, expected) in cases {
            assert_eq!(lang_cpp_asset_for(os, arch), Some(expected), "{os}/{arch}");
        }
        assert_eq!(lang_cpp_asset_for("windows", "riscv64"), None);
        assert_eq!(
            lang_cpp_asset_for(std::env::consts::OS, std::env::consts::ARCH),
            Some(LANG_CPP_ASSET)
        );
    }

    #[cfg(windows)]
    #[test]
    fn open_read_shared_allows_readers_and_blocks_writers_on_windows() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("plugin.dll");
        fs::write(&file, b"payload").unwrap();
        let _guard = open_read_shared(&file).unwrap();
        assert!(std::fs::File::open(&file).is_ok());
        assert!(std::fs::OpenOptions::new().write(true).open(&file).is_err());
    }

    #[test]
    fn detect_cpp_sources_prunes_skip_and_dot_dirs() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::write(root.join("src/main.cpp"), "int main() {}\n").unwrap();
        fs::write(root.join("node_modules/pkg/ignored.cpp"), "int x;\n").unwrap();
        fs::write(root.join(".hidden/secret.hpp"), "struct S {};\n").unwrap();
        assert_eq!(detect_cpp_sources(root), 1);
    }

    #[test]
    fn cpp_plugin_honors_plugins_override_and_refuses_links_and_tampering() {
        const CHILD: &str = "FOOTNOTE_CPP_OVERRIDE_CHILD";
        if let Ok(mode) = std::env::var(CHILD) {
            let tmp = tempdir().unwrap();
            let empty_state = tmp.path().join("empty-state");
            fs::create_dir_all(&empty_state).unwrap();
            let missing_policy = Some(tmp.path().join("no-policy.json"));
            let lib_path = plugin_path_in(&empty_state);
            match mode.as_str() {
                "valid" => {
                    assert!(
                        verify_cpp_plugin_at(&empty_state, &lib_path, missing_policy).is_ok(),
                        "verified lang-cpp in FOOTNOTE_PLUGINS_DIR must pass"
                    );
                }
                "refused" => {
                    assert!(
                        verify_cpp_plugin_at(&empty_state, &lib_path, missing_policy).is_err(),
                        "linked or tampered lang-cpp override must fail"
                    );
                }
                other => panic!("unexpected child mode: {other}"),
            }
            return;
        }

        let tmp = tempdir().unwrap();
        let plugins = tmp.path().join("shared-plugins");
        let cpp_dir = plugins.join(LANG_CPP_PLUGIN_ID);
        fs::create_dir_all(&cpp_dir).unwrap();
        let lib = cpp_dir.join(LANG_CPP_ASSET);
        let payload = b"fake-cpp-plugin";
        fs::write(&lib, payload).unwrap();
        let receipt = serde_json::json!({
            "id": LANG_CPP_PLUGIN_ID,
            "version": env!("CARGO_PKG_VERSION"),
            "abi_version": LANG_CPP_ABI_VERSION,
            "platform": footnote_core::plugin_verify::current_platform(),
            "sha256": footnote_core::hash(payload),
        });
        fs::write(cpp_dir.join("installed.json"), receipt.to_string()).unwrap();

        let run_child = |mode: &str, dir: &Path| {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ts::cpp_plugin::tests::cpp_plugin_honors_plugins_override_and_refuses_links_and_tampering",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env("FOOTNOTE_PLUGINS_DIR", dir)
                .env_remove("FOOTNOTE_RUNTIME_DIR")
                .env_remove("FOOTNOTE_MODELS_DIR")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "mode={mode} failed\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_child("valid", &plugins);

        let link_plugins = tmp.path().join("link-plugins");
        #[cfg(windows)]
        {
            let ok = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_plugins)
                .arg(&plugins)
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&plugins, &link_plugins).unwrap();
        }
        run_child("refused", &link_plugins);

        fs::write(&lib, b"tampered-cpp-plugin").unwrap();
        run_child("refused", &plugins);
    }
}
