//! Stamp the runtime with the engine version it belongs to (the workspace's `[workspace.package] version`), so a runtime from
//! another release is refused even if its install receipt were edited (#458).
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_MANIFEST_DIR");
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let root = manifest_dir.join("../../Cargo.toml");
    println!("cargo:rerun-if-changed={}", root.display());
    let text = std::fs::read_to_string(&root).unwrap_or_default();
    let version = workspace_version(&text).unwrap_or_else(|| {
        println!(
            "cargo:warning=no [workspace.package] version in {}",
            root.display()
        );
        "0.0.0".to_string()
    });
    println!("cargo:rustc-env=FOOTNOTE_ENGINE_VERSION={version}");
    // A Linux engine loads the runtime by full path; its own libraries sit beside it.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-rpath,$ORIGIN");
    }
}

/// `version = "x.y.z"` inside `[workspace.package]`.
fn workspace_version(toml: &str) -> Option<String> {
    let mut in_section = false;
    for line in toml.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line == "[workspace.package]";
            continue;
        }
        if in_section && let Some(rest) = line.strip_prefix("version") {
            let value = rest
                .trim_start()
                .strip_prefix('=')?
                .trim()
                .trim_matches('"');
            return Some(value.to_string());
        }
    }
    None
}
