//! Config, dotenv, and file-extension classification for I/O map extraction.

use super::source::is_valid_env_name;
use super::{Collector, Direction, IoCategory};

pub(super) fn has_file_extension(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.contains('.') && !name.starts_with('.')
}

pub(super) fn file_ext(path: &str) -> &str {
    path.rsplit_once('.').map_or("", |(_, ext)| ext)
}

pub(super) fn is_live_dotenv_file(path: &str) -> bool {
    let lower = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    lower == ".env"
        || (lower.starts_with(".env.")
            && !matches!(
                lower.as_str(),
                ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
            ))
}

pub(super) fn is_env_template_file(path: &str) -> bool {
    let lower = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    matches!(
        lower.as_str(),
        ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
    )
}

pub(super) fn is_config_file(path: &str) -> bool {
    if is_live_dotenv_file(path) {
        return false;
    }
    if is_env_template_file(path) {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "cargo.toml"
            | "package.json"
            | "tsconfig.json"
            | "pyproject.toml"
            | "setup.cfg"
            | "wrangler.toml"
            | "wrangler.jsonc"
            | "dockerfile"
            | "docker-compose.yml"
            | "docker-compose.yaml"
            | "compose.yml"
            | "compose.yaml"
            | "tauri.conf.json"
            | "vite.config.js"
            | "vite.config.ts"
            | "next.config.js"
            | "next.config.mjs"
            | "next.config.ts"
    ) {
        return true;
    }
    if lower.ends_with(".lock") || lower == "package-lock.json" {
        return false;
    }
    let ext = file_ext(&lower);
    if matches!(ext, "toml" | "yaml" | "yml" | "ini" | "cfg") {
        return true;
    }
    if ext == "json"
        && (lower.contains("config")
            || lower.contains("settings")
            || lower.contains("policy")
            || lower.contains("manifest")
            || path.starts_with("config/"))
    {
        return true;
    }
    false
}

pub(super) fn is_toml_or_json_config(path: &str) -> bool {
    matches!(
        file_ext(path).to_ascii_lowercase().as_str(),
        "toml" | "json" | "yaml" | "yml"
    )
}

pub(super) fn is_cobol_ext(ext: &str) -> bool {
    matches!(ext, "cbl" | "cob" | "cobol" | "cpy" | "copy")
}

pub(super) fn is_jcl_ext(ext: &str) -> bool {
    matches!(ext, "jcl" | "proc" | "prc")
}

pub(super) fn is_analyzable_source(path: &str) -> bool {
    let ext = file_ext(path).to_ascii_lowercase();
    is_cobol_ext(&ext)
        || is_jcl_ext(&ext)
        || matches!(
            ext.as_str(),
            "rs" | "ts"
                | "tsx"
                | "mts"
                | "cts"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "py"
                | "go"
                | "java"
                | "sql"
        )
}

pub(super) fn scan_env_template(text: &str, path: &str, collector: &mut Collector) {
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let trimmed = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        if let Some((key, _)) = trimmed.split_once('=') {
            let key = key.trim();
            if is_valid_env_name(key) {
                collector.add(
                    IoCategory::EnvVars,
                    key,
                    Direction::Input,
                    "env_template",
                    path,
                    idx + 1,
                );
            }
        }
    }
}

pub(super) fn scan_config_file_refs(text: &str, path: &str, collector: &mut Collector) {
    // Only extract `${ENV_VAR}` placeholders in config files (never secret values!).
    for (idx, line) in text.lines().enumerate() {
        let mut rest = line;
        while let Some(pos) = rest.find("${") {
            let after = &rest[pos + 2..];
            if let Some(end) = after.find('}') {
                let expr = &after[..end];
                let name = expr.split([':', '-', '?']).next().unwrap_or("").trim();
                if is_valid_env_name(name) {
                    collector.add(
                        IoCategory::EnvVars,
                        name,
                        Direction::Input,
                        "config_placeholder",
                        path,
                        idx + 1,
                    );
                }
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
    }
}
