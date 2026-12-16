//! Dynamic loader for the optional C++ tree-sitter grammar plugin (`lang-cpp`, #386).
//!
//! Keeps `tree-sitter-cpp` out of the default `footnote` binary by loading `footnote-lang-cpp`
//! from a shared library at runtime, validating its ABI version against `tree-sitter`, and
//! keeping the loaded library handle alive for the lifetime of the process.

use ignore::WalkBuilder;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use tree_sitter::Language;
use tree_sitter_language::LanguageFn;

/// Plugin id in `footnote plugins`, policy rules, and `<state>/plugins/lang-cpp/`.
pub const LANG_CPP_PLUGIN_ID: &str = "lang-cpp";
/// Plugin ABI version expected by this engine.
pub const LANG_CPP_ABI_VERSION: u32 = 1;

/// Platform-specific release asset name for `footnote-lang-cpp`.
#[cfg(windows)]
pub const LANG_CPP_ASSET: &str = "footnote-lang-cpp-x86_64-pc-windows-msvc.dll";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const LANG_CPP_ASSET: &str = "footnote-lang-cpp-aarch64-apple-darwin.dylib";
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
pub const LANG_CPP_ASSET: &str = "footnote-lang-cpp-x86_64-apple-darwin.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
pub const LANG_CPP_ASSET: &str = "footnote-lang-cpp-x86_64-unknown-linux-gnu.so";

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

/// Default install path for the `lang-cpp` plugin inside `state`.
#[must_use]
pub fn plugin_path_in(state: &Path) -> PathBuf {
    state
        .join("plugins")
        .join(LANG_CPP_PLUGIN_ID)
        .join(LANG_CPP_ASSET)
}

/// Only load from Footnote's state directory, never from the repository being indexed.
/// A test run can point at the standalone crate's build without installing it.
pub(crate) fn language() -> Option<Language> {
    static LOADED: OnceLock<Language> = OnceLock::new();
    let path = plugin_path_in(&footnote_core::state::state_dir().ok()?);
    #[cfg(test)]
    let path = std::env::var_os("FOOTNOTE_LANG_CPP_PATH").map_or(path, PathBuf::from);
    if let Some(lang) = LOADED.get() {
        return path.is_file().then(|| lang.clone());
    }
    let lang = load_cpp_language_from(&path).ok()?;
    Some(LOADED.get_or_init(|| lang).clone())
}

/// Loads the `tree-sitter-cpp` grammar from a shared library at `path`.
///
/// Validates that `footnote_lang_cpp_abi()` is within
/// `tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION..=tree_sitter::LANGUAGE_VERSION` and
/// keeps the `libloading::Library` handle alive in a `OnceLock` so the returned
/// `tree_sitter::Language` function pointers remain valid for `'static`.
pub fn load_cpp_language_from(path: &Path) -> Result<Language, String> {
    if !path.is_file() {
        return Err(format!(
            "C++ grammar plugin not found at {}",
            path.display()
        ));
    }

    // SAFETY: `path` points to a regular file; `libloading::Library::new` loads the shared
    // library and we validate its exported C ABI symbols before using them.
    let lib = unsafe { libloading::Library::new(path) }
        .map_err(|e| format!("failed to load C++ grammar plugin {}: {e}", path.display()))?;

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

    static LOADED_LIBS: OnceLock<Mutex<Vec<libloading::Library>>> = OnceLock::new();
    let registry = LOADED_LIBS.get_or_init(|| Mutex::new(Vec::new()));
    registry
        .lock()
        .map_err(|_| "C++ grammar plugin registry lock poisoned".to_string())?
        .push(lib);

    // SAFETY: `raw_fn` is a valid `extern "C" fn() -> *const ()` from the loaded library,
    // which is kept alive for `'static` in `LOADED_LIBS`, and `ptr` was verified non-null.
    let lang_fn = unsafe { LanguageFn::from_raw(raw_fn) };
    Ok(Language::new(lang_fn))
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
        .git_ignore(true)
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
}
