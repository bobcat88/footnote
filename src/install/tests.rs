use super::io::*;
use super::lean::*;
use super::memory::*;
use super::quoting::*;
use super::*;

use std::path::Path;
#[cfg(feature = "memory")]
use std::time::{Duration, SystemTime};

#[cfg(feature = "memory")]
#[test]
fn codex_hooks_untrusted_reads_the_newest_session() {
    let t = tempfile::tempdir().unwrap();
    let (sessions, state) = (t.path().join("sessions"), t.path().join("state"));
    let day = sessions.join("2026/11/23");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::create_dir_all(state.join("memory-hook")).unwrap();
    let id = "01a2075e-7a4f-7c51-827d-3ce45c2879ab";
    let rollout = day.join(format!("rollout-2026-11-23T08-46-01-{id}.jsonl"));
    std::fs::write(&rollout, "{}").unwrap();
    // A session still starting proves nothing yet.
    assert!(!super::codex_hooks_untrusted(&sessions, &state));
    let old = SystemTime::now() - Duration::from_secs(600);
    std::fs::File::options()
        .write(true)
        .open(&rollout)
        .unwrap()
        .set_modified(old)
        .unwrap();
    assert!(
        super::codex_hooks_untrusted(&sessions, &state),
        "the hook left no trace"
    );
    std::fs::write(state.join("memory-hook").join(format!("{id}.json")), "{}").unwrap();
    assert!(
        !super::codex_hooks_untrusted(&sessions, &state),
        "the hook ran"
    );
    assert!(!super::codex_hooks_untrusted(
        &t.path().join("none"),
        &state
    ));
}

/// #553: install, status and uninstall walk every agent in a fixed order with fixed labels and paths.
#[cfg(feature = "memory")]
#[test]
fn memory_reports_list_every_agent_in_order() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let state = t.path().join("state");
    for dir in [
        ".claude",
        ".claude-2/projects",
        ".codex",
        ".grok",
        ".dsh/profiles/desktop",
        ".gemini/config",
    ] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
    std::fs::write(home.join(".claude-2/.claude.json"), "{}").unwrap();
    std::fs::write(
        home.join(".dsh/profiles/desktop/cordis.patch.yml"),
        "- id: other\n",
    )
    .unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let prefix = format!("{}/", super::portable(&home));
    let rows = |out: &serde_json::Value| -> Vec<String> {
        out["targets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let path = r["path"].as_str().unwrap();
                let path = path.strip_prefix(&prefix).unwrap_or("<state>");
                format!("{}|{}|{path}|{}", r["agent"], r["what"], r["status"])
            })
            .collect()
    };
    let installed = rows(&super::memory_in(&home, &state, false, None).unwrap());
    let status = super::memory_registrations_in(&home, Some(&state)).unwrap();
    let uninstalled = rows(&super::uninstall_memory_in(&home, false).unwrap());
    let actual = format!(
        "{}\n--\n{status}\n--\n{}",
        installed.join("\n"),
        uninstalled.join("\n")
    );
    // Captured from main before #553. Claude-format hooks read "not present" on uninstall because a test binary is
    // `footnote-<hash>`, which `is_memory_hook` does not count as ours.
    let expected = r#""all"|"settings"|<state>|"registered"
"claude-code + grok"|"mcp server"|.claude.json|"registered"
"claude-code + grok"|"hooks"|.claude/settings.json|"registered"
"claude-code + grok"|"/remember"|.claude/commands/remember.md|"registered"
"claude-code (.claude-2)"|"mcp server"|.claude-2/.claude.json|"registered"
"claude-code (.claude-2)"|"hooks"|.claude-2/settings.json|"registered"
"claude-code (.claude-2)"|"/remember"|.claude-2/commands/remember.md|"registered"
"grok"|"mcp server"|.grok/config.toml|"registered"
"codex"|"mcp server"|.codex/config.toml|"registered"
"codex"|"hooks"|.codex/hooks.json|"registered"
"codex"|"/remember"|.codex/prompts/remember.md|"registered"
"deepseek-harness"|"hooks"|.dsh/footnote-memory-hooks.json|"registered"
"deepseek-harness"|"hooks bridge + mcp server"|.dsh/profiles/desktop/cordis.patch.yml|"registered"
"antigravity"|"mcp server"|.gemini/config/mcp_config.json|"registered"
"antigravity"|"hooks"|.gemini/config/hooks.json|"registered"
"antigravity"|"/remember"|.gemini/config/skills/remember/SKILL.md|"registered"
--
[{"agent":"claude-code","hooks":false,"mcp_server":true},{"agent":"claude-code (.claude-2)","hooks":false,"mcp_server":true},{"agent":"codex","hooks":false,"hooks_untrusted":false,"mcp_server":true},{"agent":"grok","hooks":false,"mcp_server":true},{"agent":"deepseek-harness","hooks":false,"mcp_server":true},{"agent":"antigravity","hooks":false,"mcp_server":true}]
--
"claude-code + grok"|"mcp server"|.claude.json|"removed"
"claude-code + grok"|"hooks"|.claude/settings.json|"not present"
"claude-code + grok"|"/remember"|.claude/commands/remember.md|"removed"
"claude-code (.claude-2)"|"mcp server"|.claude-2/.claude.json|"removed"
"claude-code (.claude-2)"|"hooks"|.claude-2/settings.json|"not present"
"claude-code (.claude-2)"|"/remember"|.claude-2/commands/remember.md|"removed"
"grok"|"mcp server"|.grok/config.toml|"removed"
"codex"|"mcp server"|.codex/config.toml|"removed"
"codex"|"hooks"|.codex/hooks.json|"not present"
"codex"|"/remember"|.codex/prompts/remember.md|"removed"
"deepseek-harness"|"hooks"|.dsh/footnote-memory-hooks.json|"removed"
"deepseek-harness"|"hooks bridge + mcp server"|.dsh/profiles/desktop/cordis.patch.yml|"removed"
"gemini-cli"|"mcp server"|.gemini/settings.json|"not present"
"gemini-cli"|"corpus mcp server"|.gemini/settings.json|"not present"
"gemini-cli"|"hooks"|.gemini/settings.json|"not present"
"antigravity"|"mcp server"|.gemini/config/mcp_config.json|"removed"
"antigravity"|"hooks"|.gemini/config/hooks.json|"removed"
"antigravity"|"/remember"|.gemini/config/skills/remember/SKILL.md|"removed""#;
    assert_eq!(actual, expected);
}

#[cfg(feature = "memory")]
#[test]
fn grok_only_memory_install_does_not_create_claude_json() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let state = t.path().join("state");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join(".grok")).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    let out = super::memory_in(&home, &state, false, Some("grok")).unwrap();
    assert!(
        !home.join(".claude.json").exists(),
        "selecting grok alone must not write .claude.json"
    );
    let targets = out["targets"].as_array().unwrap();
    assert!(!targets.is_empty());
    assert!(targets.iter().all(|row| row["agent"] == "grok"), "{out}");
    assert!(
        targets
            .iter()
            .all(|row| !row["path"].as_str().unwrap().ends_with(".claude.json")),
        "{out}"
    );
    assert!(
        targets.iter().any(|row| row["what"] == "mcp server"
            && row["path"].as_str().unwrap().ends_with(".grok/config.toml")),
        "{out}"
    );
}

#[cfg(feature = "memory")]
#[test]
fn memory_tool_hooks_register_and_uninstall_cleanly() {
    let t = tempfile::tempdir().unwrap();
    let claude_hooks = t.path().join("settings.json");
    let status = super::add_memory_tool_hooks(
        &claude_hooks,
        "footnote hook",
        true,
        "Edit|MultiEdit|Write|edit_file|write_file|Bash|.*create_issue$",
        "Bash|run_command",
        false,
    )
    .unwrap();
    assert_eq!(status, "registered");
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&claude_hooks).unwrap()).unwrap();
    assert_eq!(parsed["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["hooks"]["PostToolUse"].as_array().unwrap().len(), 1);
    assert_eq!(
        parsed["hooks"]["PostToolUseFailure"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let removed =
        super::remove_matching_hooks(&claude_hooks, super::is_memory_hook, false).unwrap();
    assert_eq!(removed, "removed");
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&claude_hooks).unwrap()).unwrap();
    assert!(after["hooks"].as_object().unwrap().is_empty());

    let agy_hooks = t.path().join("agy_hooks.json");
    assert_eq!(
        super::add_agy_hooks(&agy_hooks, "footnote hook", false).unwrap(),
        "registered"
    );
    let agy_parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&agy_hooks).unwrap()).unwrap();
    let spec = &agy_parsed[super::MEMORY_SERVER];
    assert!(spec["PreToolUse"].as_array().unwrap().len() == 1);
    assert!(spec["PostToolUse"].as_array().unwrap().len() == 1);
    let pre_m = spec["PreToolUse"][0]["matcher"].as_str().unwrap();
    let post_m = spec["PostToolUse"][0]["matcher"].as_str().unwrap();
    for req in [
        "edit_file",
        "write_file",
        "write_to_file",
        "sed_file",
        "multi_edit",
        "replace_file_content",
        "multi_replace_file_content",
        "run_command",
    ] {
        assert!(
            pre_m.split('|').any(|t| t == req),
            "PreToolUse matcher missing {req}: {pre_m}"
        );
        assert!(
            post_m.split('|').any(|t| t == req),
            "PostToolUse matcher missing {req}: {post_m}"
        );
    }
    assert!(!pre_m.contains(".*edit.*"), "{pre_m}");
    assert!(!post_m.contains(".*edit.*"), "{post_m}");
}

#[cfg(feature = "memory")]
#[test]
fn memory_and_agy_hook_matchers_cover_canonical_edit_tools() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let state = t.path().join("state");
    let store = t.path().join("personal-vault");
    for dir in [".claude", ".dsh/profiles/desktop", ".gemini/config"] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
    std::fs::write(
        home.join(".dsh/profiles/desktop/cordis.patch.yml"),
        "- id: other\n",
    )
    .unwrap();
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let store_db = store.join("memory.db");
    std::fs::write(&store_db, b"encrypted-db-placeholder").unwrap();
    std::fs::write(store.join("ready"), b"").unwrap();
    std::fs::write(store.join("key.id"), [7u8; 16]).unwrap();
    footnote_core::config::set_value(
        &state,
        "memory",
        "db",
        serde_json::json!(super::portable(&store_db)),
    )
    .unwrap();

    super::memory_in(&home, &state, false, None).unwrap();

    let expected = [
        "edit_file",
        "write_file",
        "write_to_file",
        "sed_file",
        "multi_edit",
        "replace_file_content",
        "multi_replace_file_content",
    ];
    for path in [
        home.join(".claude/settings.json"),
        home.join(".dsh/footnote-memory-hooks.json"),
    ] {
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for event in ["PreToolUse", "PostToolUse"] {
            let matchers: Vec<&str> = parsed["hooks"][event]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|e| e["matcher"].as_str())
                .collect();
            let joined = matchers.join("|");
            for req in expected {
                assert!(
                    matchers.iter().any(|m| selects(m, req)),
                    "{} {event} matcher missing {req}: {joined}",
                    path.display()
                );
            }
            assert!(
                !joined.contains(".*edit.*"),
                "{} {event} matcher contains .*edit.* wildcard: {joined}",
                path.display()
            );
        }
    }
}

/// #200: install --memory resolves the configured encrypted personal store from memory.json,
/// avoids creating a plaintext state/memory.db, and updates existing MCP entries when switching stores.
#[cfg(feature = "memory")]
#[test]
fn memory_install_uses_configured_encrypted_store_and_skips_plaintext_db() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let state = t.path().join("state");
    let store = t.path().join("personal-vault");
    for dir in [
        ".claude",
        ".codex",
        ".grok",
        ".dsh/profiles/desktop",
        ".gemini/config",
    ] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
    std::fs::write(
        home.join(".dsh/profiles/desktop/cordis.patch.yml"),
        "- id: other\n",
    )
    .unwrap();
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let store_db = store.join("memory.db");
    std::fs::write(&store_db, b"encrypted-db-placeholder").unwrap();
    std::fs::write(store.join("ready"), b"").unwrap();
    std::fs::write(store.join("key.id"), [7u8; 16]).unwrap();

    let store_db_str = super::portable(&store_db);
    footnote_core::config::set_value(&state, "memory", "db", serde_json::json!(store_db_str))
        .unwrap();

    let out = super::memory_in(&home, &state, false, None).unwrap();
    assert_eq!(out["memory_db"], store_db_str);
    assert!(
        !state.join("memory.db").exists(),
        "plaintext <state>/memory.db must not be created when encrypted store is configured"
    );

    let claude: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(
        claude["mcpServers"]["footnote-memory"]["args"][1],
        store_db_str
    );
    let agy: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(home.join(".gemini/config/mcp_config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        agy["mcpServers"]["footnote-memory"]["args"][1],
        store_db_str
    );
    let codex = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(codex.contains(&store_db_str), "{codex}");
    let grok = std::fs::read_to_string(home.join(".grok/config.toml")).unwrap();
    assert!(grok.contains(&store_db_str), "{grok}");
    let dsh = std::fs::read_to_string(home.join(".dsh/profiles/desktop/cordis.patch.yml")).unwrap();
    assert!(dsh.contains(&store_db_str), "{dsh}");

    // Second run with the same configured store is idempotent for settings, MCP configs, and Antigravity hooks.
    // (Claude/Codex/DSH hooks match `footnote(.exe) hook`, whereas cargo test runs as `footnote-<hash>.exe`.)
    let claude_before = std::fs::read_to_string(home.join(".claude.json")).unwrap();
    let codex_before = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    let again = super::memory_in(&home, &state, false, None).unwrap();
    assert!(
        again["targets"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["what"] != "hooks" || row["agent"] == "antigravity")
            .all(|row| row["status"] == "already registered"),
        "{again}"
    );
    assert_eq!(
        std::fs::read_to_string(home.join(".claude.json")).unwrap(),
        claude_before
    );
    assert_eq!(
        std::fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
        codex_before
    );

    // Switching to a second store updates already-registered agent MCP entries in place.
    let store2 = t.path().join("personal-vault-2");
    std::fs::create_dir_all(&store2).unwrap();
    let store2_db = store2.join("memory.db");
    std::fs::write(&store2_db, b"encrypted-db-2").unwrap();
    std::fs::write(store2.join("ready"), b"").unwrap();
    std::fs::write(store2.join("key.id"), [9u8; 16]).unwrap();
    let store2_db_str = super::portable(&store2_db);
    footnote_core::config::set_value(&state, "memory", "db", serde_json::json!(store2_db_str))
        .unwrap();

    let switched = super::memory_in(&home, &state, false, None).unwrap();
    assert_eq!(switched["memory_db"], store2_db_str);
    assert!(!state.join("memory.db").exists());
    let claude2: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(
        claude2["mcpServers"]["footnote-memory"]["args"][1],
        store2_db_str
    );
    let codex2 = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(
        codex2.contains(&store2_db_str) && !codex2.contains(&store_db_str),
        "{codex2}"
    );
    let dsh2 =
        std::fs::read_to_string(home.join(".dsh/profiles/desktop/cordis.patch.yml")).unwrap();
    assert!(
        dsh2.contains(&store2_db_str) && !dsh2.contains(&store_db_str),
        "{dsh2}"
    );
}

fn create_file_symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).unwrap();
        true
    }
    #[cfg(windows)]
    match std::os::windows::fs::symlink_file(target, link) {
        Ok(()) => true,
        // Standard non-elevated Windows accounts without Developer Mode cannot create file symlinks (1314).
        Err(e) if e.raw_os_error() == Some(1314) => {
            eprintln!("skipping OS symlink creation: {e}");
            false
        }
        Err(e) => panic!("symlink_file failed unexpectedly: {e}"),
    }
}

#[test]
fn merge_json_preserves_symlink_and_updates_real_target() {
    let dir = tempfile::tempdir().unwrap();
    let dotfiles = dir.path().join("dotfiles");
    let links = dir.path().join("links");
    std::fs::create_dir_all(&dotfiles).unwrap();
    std::fs::create_dir_all(&links).unwrap();
    let real = dotfiles.join("settings.json");
    let link = links.join("settings.json");
    std::fs::write(&real, "{\"existing\": true}\n").unwrap();

    if create_file_symlink(&real, &link) {
        let status = super::merge_json(&link, false, |root| {
            root.insert("added".to_string(), serde_json::json!(42));
            Ok(true)
        })
        .unwrap();
        assert_eq!(status, "registered");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink was replaced with a regular file"
        );
        assert_eq!(
            std::fs::canonicalize(&link).unwrap(),
            std::fs::canonicalize(&real).unwrap()
        );
        let updated: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(updated["existing"], true);
        assert_eq!(updated["added"], 42);

        // Dangling relative symlink creates target in its own parent dir and stays a symlink.
        let dangling = links.join("dangling.json");
        let rel_target = Path::new("..").join("dotfiles").join("future.json");
        if create_file_symlink(&rel_target, &dangling) {
            super::merge_json(&dangling, false, |root| {
                root.insert("created".to_string(), serde_json::json!(true));
                Ok(true)
            })
            .unwrap();
            assert!(
                std::fs::symlink_metadata(&dangling)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            let created: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(dotfiles.join("future.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(created["created"], true);
        }

        // Symlink loop returns an explicit error instead of looping forever.
        let loop_a = dir.path().join("loop-a");
        let loop_b = dir.path().join("loop-b");
        if create_file_symlink(&loop_b, &loop_a) && create_file_symlink(&loop_a, &loop_b) {
            let err = super::resolve_write_target(&loop_a).unwrap_err();
            assert!(err.to_string().contains("symlink loop"), "{err:#}");
        }

        // More than 32 chained hops returns an explicit depth error.
        let chain_dir = dir.path().join("chain");
        std::fs::create_dir_all(&chain_dir).unwrap();
        let mut prev = chain_dir.join("h35.json");
        for i in (0..=34).rev() {
            let cur = chain_dir.join(format!("h{i}.json"));
            let _ = create_file_symlink(&prev, &cur);
            prev = cur;
        }
        let err = super::resolve_write_target(&prev).unwrap_err();
        assert!(
            err.to_string().contains("too many symlink levels"),
            "{err:#}"
        );

        for folder in [&dotfiles, &links] {
            let leftovers: Vec<_> = std::fs::read_dir(folder)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains("footnote-tmp"))
                .collect();
            assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        }
    } else {
        assert_eq!(super::resolve_write_target(&real).unwrap(), real);
    }
}

#[test]
fn backup_never_clobbers_existing_backup_or_follows_backup_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("settings.json");
    let bak = dir.path().join("settings.json.footnote-backup");
    std::fs::write(&cfg, "{\"live\": true}\n").unwrap();
    std::fs::write(&bak, "{\"preserved\": true}\n").unwrap();
    super::backup(&cfg).unwrap();
    assert_eq!(
        std::fs::read_to_string(&bak).unwrap(),
        "{\"preserved\": true}\n"
    );

    let sym_cfg = dir.path().join("other.json");
    let sym_bak = dir.path().join("other.json.footnote-backup");
    let canary = dir.path().join("canary.txt");
    std::fs::write(&sym_cfg, "{\"live\": true}\n").unwrap();
    std::fs::write(&canary, "UNTOUCHED").unwrap();
    if create_file_symlink(&canary, &sym_bak) {
        super::backup(&sym_cfg).unwrap();
        assert_eq!(std::fs::read_to_string(&canary).unwrap(), "UNTOUCHED");
    }
}

#[cfg(windows)]
#[test]
fn merge_json_secures_private_claude_json_acl_on_create_and_update() {
    let dir = tempfile::tempdir().unwrap();
    let loose = dir.path().join("loose-home");
    std::fs::create_dir_all(&loose).unwrap();
    let grant = std::process::Command::new("icacls")
        .arg(&loose)
        .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
        .output()
        .unwrap();
    assert!(grant.status.success(), "{grant:?}");

    let claude = loose.join(".claude.json");
    let user = std::env::var("USERNAME").unwrap().to_lowercase();
    let assert_private_acl = |p: &Path| {
        let o = std::process::Command::new("icacls")
            .arg(p)
            .output()
            .unwrap();
        let a = String::from_utf8_lossy(&o.stdout).to_lowercase();
        assert!(
            !a.contains("(i)"),
            "inherited ACE survived on {}: {a}",
            p.display()
        );
        assert!(
            !a.contains("everyone"),
            "Everyone survived on {}: {a}",
            p.display()
        );
        assert!(
            a.contains(&format!("\\{user}:")),
            "user missing on {}: {a}",
            p.display()
        );
        assert!(
            a.contains("system:"),
            "SYSTEM missing on {}: {a}",
            p.display()
        );
    };

    // 1) Initial creation of `.claude.json` strips inherited ACEs from `loose-home`.
    super::merge_json(&claude, false, |root| {
        root.insert("first".to_string(), serde_json::json!(1));
        Ok(true)
    })
    .unwrap();
    assert_private_acl(&claude);

    // 2) Subsequent update preserves restricted ACL on `.claude.json` AND restricts `.footnote-backup`.
    super::merge_json(&claude, false, |root| {
        root.insert("second".to_string(), serde_json::json!(2));
        Ok(true)
    })
    .unwrap();
    let bak = loose.join(".claude.json.footnote-backup");
    assert!(bak.is_file());
    assert_private_acl(&claude);
    assert_private_acl(&bak);
}

#[cfg(unix)]
#[test]
fn merge_json_preserves_file_mode_and_creates_private_claude_json_0600() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();

    // 1) Existing 0600 file preserves 0600 after merge (and backup stays 0600).
    let private = dir.path().join("private.json");
    std::fs::write(&private, "{}\n").unwrap();
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o600)).unwrap();
    super::merge_json(&private, false, |root| {
        root.insert("ok".to_string(), serde_json::json!(1));
        Ok(true)
    })
    .unwrap();
    assert_eq!(
        std::fs::metadata(&private).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let bak = dir.path().join("private.json.footnote-backup");
    assert_eq!(
        std::fs::metadata(&bak).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 2) Existing 0644 file stays 0644 after merge.
    let public_cfg = dir.path().join("settings.json");
    std::fs::write(&public_cfg, "{}\n").unwrap();
    std::fs::set_permissions(&public_cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
    super::merge_json(&public_cfg, false, |root| {
        root.insert("ok".to_string(), serde_json::json!(2));
        Ok(true)
    })
    .unwrap();
    assert_eq!(
        std::fs::metadata(&public_cfg).unwrap().permissions().mode() & 0o777,
        0o644
    );

    // 3) Missing known-private `.claude.json` is created with mode 0600.
    let claude = dir.path().join(".claude.json");
    super::merge_json(&claude, false, |root| {
        root.insert("ok".to_string(), serde_json::json!(3));
        Ok(true)
    })
    .unwrap();
    assert_eq!(
        std::fs::metadata(&claude).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 4) Symlink to a 0600 real file stays a symlink and keeps 0600 on the target.
    let real_priv = dir.path().join("dotfiles-priv.json");
    let sym_priv = dir.path().join("sym-priv.json");
    std::fs::write(&real_priv, "{}\n").unwrap();
    std::fs::set_permissions(&real_priv, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&real_priv, &sym_priv).unwrap();
    super::merge_json(&sym_priv, false, |root| {
        root.insert("sym".to_string(), serde_json::json!(true));
        Ok(true)
    })
    .unwrap();
    assert!(
        std::fs::symlink_metadata(&sym_priv)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::metadata(&real_priv).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[cfg(windows)]
#[test]
fn merge_json_retries_windows_sharing_violation_on_rename() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("settings.json");
    std::fs::write(&dest, "{\"before\": true}\n").unwrap();

    // Hold dest open without FILE_SHARE_DELETE for 200 ms so rename triggers sharing violation and retries.
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1 | 2)
        .open(&dest)
        .unwrap();
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        held_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(held);
    });
    held_rx.recv().unwrap();

    let status = super::merge_json(&dest, false, |root| {
        root.insert("retried".to_string(), serde_json::json!(true));
        Ok(true)
    })
    .unwrap();
    holder.join().unwrap();

    assert_eq!(status, "registered");
    let updated: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dest).unwrap()).unwrap();
    assert_eq!(updated["before"], true);
    assert_eq!(updated["retried"], true);
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("footnote-tmp"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
}

/// Paths with every character that breaks out of a TOML/YAML string, a shell word or a command line (#201).
#[cfg(test)]
mod escaping_tests {
    use anyhow::Result;
    use std::path::Path;

    const HOSTILE: &[&str] = &[
        "/h/a\"b/db",
        "/h/a$HOME/db",
        "/h/a$(touch pwned)/db",
        "/h/a`id`/db",
        "/h/a;rm -rf x/db",
        "/h/a&b|c/db",
        "/h/it's here/db",
        "/h/a b\"c d/db",
        "/h/a'; echo pwned; echo '/db",
        "/h/a(b)<c>*?[d]{e}!#~f/db",
        "/h/tab\there/db",
        "/h/del\u{7f}c1\u{85}ls\u{2028}ps\u{2029}/db",
        "/h/caf\u{e9} \u{1f980}/db",
    ];

    /// Paths nothing may carry: a line break or NUL ends the line a config or profile is read by.
    const REFUSED: &[&str] = &[
        "/h/a\nb/db",
        "/h/a\rb/db",
        "/h/a\0b/db",
        "/h/a\n[mcp_servers.x]/db",
    ];

    /// Decode one TOML basic string / YAML double-quoted scalar at the start of `text`; returns it and the rest.
    /// Written from the two specs' escape tables, independent of the encoder (no TOML or YAML crate is in the tree).
    fn decode(text: &str) -> (String, &str) {
        let mut chars = text.char_indices();
        assert_eq!(
            chars.next().map(|(_, c)| c),
            Some('"'),
            "not quoted: {text}"
        );
        let mut out = String::new();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => return (out, &text[i + 1..]),
                '\n' | '\r' | '\0' => {
                    panic!("raw line break or NUL inside a quoted string: {text:?}")
                }
                c if c.is_control() && c != '\t' => panic!("raw control char {c:?} in: {text:?}"),
                '\\' => {
                    let (_, e) = chars.next().expect("dangling backslash");
                    match e {
                        'b' => out.push('\u{8}'),
                        't' => out.push('\t'),
                        'n' => out.push('\n'),
                        'f' => out.push('\u{c}'),
                        'r' => out.push('\r'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        'u' | 'U' => {
                            let len = if e == 'u' { 4 } else { 8 };
                            let hex: String = chars.by_ref().take(len).map(|(_, c)| c).collect();
                            out.push(
                                char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap(),
                            );
                        }
                        other => panic!("escape \\{other} is not in the TOML/YAML tables"),
                    }
                }
                c => out.push(c),
            }
        }
        panic!("unterminated string: {text}");
    }

    /// Split one POSIX shell word the way sh does, or None when it is more than one word or expands anything.
    /// With `path_var`, `$PATH` inside double quotes is allowed and becomes `<PATH>`.
    fn sh_word(word: &str, path_var: bool) -> Option<String> {
        let mut out = String::new();
        let mut it = word.chars().peekable();
        while let Some(c) = it.next() {
            match c {
                '\'' => loop {
                    match it.next()? {
                        '\'' => break,
                        c => out.push(c),
                    }
                },
                '"' => loop {
                    match it.next()? {
                        '"' => break,
                        '\\' => match it.next()? {
                            c @ ('"' | '$' | '`' | '\\') => out.push(c),
                            c => {
                                out.push('\\');
                                out.push(c);
                            }
                        },
                        '`' => return None,
                        '$' => {
                            let rest: String = it.clone().take(4).collect();
                            if path_var && rest == "PATH" {
                                it.nth(3);
                                out.push_str("<PATH>");
                            } else {
                                return None;
                            }
                        }
                        c => out.push(c),
                    }
                },
                '\\' => match it.next()? {
                    '\n' => return None, // a line continuation, not a character
                    c => out.push(c),
                },
                c if c.is_alphanumeric() || "/._-:+@,=%".contains(c) || c == '~' => out.push(c),
                _ => return None, // space, ; & | < > ( ) $ ` newline, glob and history characters
            }
        }
        Some(out)
    }

    #[test]
    fn quoted_round_trips_every_hostile_value() {
        for s in HOSTILE
            .iter()
            .copied()
            .chain(["back\\slash", "a\u{8}b\u{c}c", "\u{fffe}x"])
        {
            let q = super::quoted(s);
            let (back, rest) = decode(&q);
            assert_eq!((back.as_str(), rest), (s, ""), "{q}");
        }
    }

    #[test]
    fn checked_refuses_line_breaks_and_nul_with_a_readable_error() {
        for p in REFUSED {
            let err = super::checked(Path::new(p)).unwrap_err().to_string();
            assert!(!err.contains(['\n', '\r', '\0']), "{err:?}");
            assert!(err.contains("cannot be stored safely"), "{err}");
        }
        assert_eq!(
            super::checked(Path::new("/h/ok dir/db")).unwrap(),
            "/h/ok dir/db"
        );
    }

    #[test]
    fn codex_toml_round_trips_hostile_exe_and_db_paths() {
        for p in HOSTILE {
            for (exe, db) in [(*p, "/h/db"), ("/h/footnote", *p)] {
                let block = super::codex_block("footnote", Path::new(exe), Path::new(db)).unwrap();
                let lines: Vec<&str> = block.lines().collect();
                assert_eq!(lines.len(), 4, "an extra line broke out: {block:?}");
                assert_eq!(lines[1], "[mcp_servers.footnote]");
                let (command, rest) = decode(lines[2].strip_prefix("command = ").unwrap());
                assert_eq!((command.as_str(), rest), (exe, ""), "{block}");
                let args = lines[3].strip_prefix("args = [\"--db\", ").unwrap();
                let (got_db, rest) = decode(args);
                assert_eq!((got_db.as_str(), rest), (db, ", \"mcp\"]"), "{block}");
            }
        }
    }

    #[test]
    fn codex_server_refuses_line_breaks_and_writes_nothing() {
        let t = tempfile::tempdir().unwrap();
        for p in REFUSED {
            let config = t.path().join("config.toml");
            let err = super::codex_server(&config, "footnote", Path::new(p), false).unwrap_err();
            assert!(err.to_string().contains("cannot be stored safely"), "{err}");
            assert!(!config.exists(), "{p:?} reached the config");
        }
    }

    #[test]
    fn codex_server_writes_a_table_that_reads_back_the_db() {
        let t = tempfile::tempdir().unwrap();
        let config = t.path().join("config.toml");
        let db = Path::new("/h/a\"b$c`d;e/db");
        assert_eq!(
            super::codex_server(&config, "footnote", db, false).unwrap(),
            "registered"
        );
        let text = std::fs::read_to_string(&config).unwrap();
        let args = text
            .lines()
            .find_map(|l| l.strip_prefix("args = [\"--db\", "))
            .unwrap();
        assert_eq!(decode(args).0, "/h/a\"b$c`d;e/db");
        assert_eq!(
            super::codex_server(&config, "footnote", db, false).unwrap(),
            "already registered"
        );
    }

    /// The three text writers on a file that already holds user content, each with a way to trigger it.
    type TextWriter = (
        &'static str,
        &'static str,
        Box<dyn Fn(&Path) -> Result<&'static str>>,
    );

    fn text_writers() -> Vec<TextWriter> {
        #[cfg_attr(not(feature = "memory"), allow(unused_mut))]
        let mut v: Vec<TextWriter> = vec![
            (
                "codex_server",
                "[mcp_servers.footnote]
command = \"old\"
",
                Box::new(|p| super::codex_server(p, "footnote", Path::new("/h/db"), false)),
            ),
            (
                "append_once",
                "user = 1
",
                Box::new(|p| {
                    super::append_once(
                        p,
                        "# marker",
                        "# marker
x = 1
",
                        false,
                    )
                }),
            ),
        ];
        #[cfg(feature = "memory")]
        v.push((
            "upsert_dsh_block",
            concat!(
                "a\n",
                "# Footnote agent memory (footnote install --memory)\n",
                "- insert:\n",
                "    - id: footnote-memory-hooks\n",
                "      name: \"@deepseek-ai/dsh-hooks-claude-code\"\n",
                "      config:\n",
                "        configPath: \"/old/hooks.json\"\n",
                "    - id: footnote-memory-mcp\n",
                "      name: \"@deepseek-ai/dsh-mcp-client\"\n",
                "      config:\n",
                "        transport: stdio\n",
                "        serverName: footnote-memory\n",
                "        command: \"/old/footnote\"\n",
                "        args: [\"--db\", \"/old/memory.db\", \"mcp\"]\n",
                "        env: {}\n",
                "        cwd: \"/old\"\n",
                "        toolCallTimeoutMs: 60000\n",
                "        closeTimeoutMs: 5000\n",
                "        expandTemplates: false\n",
                "        failOnStartupError: false\n",
                "b\n",
            ),
            Box::new(|p| {
                super::upsert_dsh_block(
                    p,
                    super::DSH_MARKER,
                    super::DSH_TAIL,
                    concat!(
                        "# Footnote agent memory (footnote install --memory)\n",
                        "- insert:\n",
                        "    - id: footnote-memory-hooks\n",
                        "      name: \"@deepseek-ai/dsh-hooks-claude-code\"\n",
                        "      config:\n",
                        "        configPath: \"/new/hooks.json\"\n",
                        "    - id: footnote-memory-mcp\n",
                        "      name: \"@deepseek-ai/dsh-mcp-client\"\n",
                        "      config:\n",
                        "        transport: stdio\n",
                        "        serverName: footnote-memory\n",
                        "        command: \"/new/footnote\"\n",
                        "        args: [\"--db\", \"/new/memory.db\", \"mcp\"]\n",
                        "        env: {}\n",
                        "        cwd: \"/new\"\n",
                        "        toolCallTimeoutMs: 60000\n",
                        "        closeTimeoutMs: 5000\n",
                        "        expandTemplates: false\n",
                        "        failOnStartupError: false\n",
                    ),
                    false,
                )
            }),
        ));
        v
    }

    fn temp_leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("footnote-tmp"))
            .collect()
    }

    #[test]
    fn text_writers_replace_through_a_temp_file() {
        for (name, initial, run) in text_writers() {
            let t = tempfile::tempdir().unwrap();
            let config = t.path().join("config.toml");
            std::fs::write(&config, initial).unwrap();
            let seen = std::rc::Rc::new(std::cell::Cell::new(false));
            let seen_in = seen.clone();
            let dir = t.path().to_path_buf();
            let expected = initial.to_string();
            super::REPLACE_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |stage, target| {
                    if stage == "temp-written" {
                        // The new text sits in a temp file; the real file is still whole.
                        assert_eq!(std::fs::read_to_string(target).unwrap(), expected);
                        assert_eq!(temp_leftovers(&dir).len(), 1);
                        seen_in.set(true);
                    }
                    Ok(())
                }));
            });
            assert_eq!(run(&config).unwrap(), "registered", "{name}");
            super::REPLACE_HOOK.with(|h| *h.borrow_mut() = None);
            assert!(seen.get(), "{name} did not write through a temp file");
            assert_ne!(std::fs::read_to_string(&config).unwrap(), initial, "{name}");
            assert!(temp_leftovers(t.path()).is_empty(), "{name}");
        }
    }

    #[test]
    fn text_writers_stop_when_the_file_changes_after_it_was_read() {
        for (name, initial, run) in text_writers() {
            let t = tempfile::tempdir().unwrap();
            let config = t.path().join("config.toml");
            std::fs::write(&config, initial).unwrap();
            let other = format!(
                "{initial}[projects.\"/x\"]
trust = true
"
            );
            let other_in = other.clone();
            super::REPLACE_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(move |stage, target| {
                    if stage == "before-check" {
                        std::fs::write(target, &other_in).unwrap();
                    }
                    Ok(())
                }));
            });
            let err = run(&config).unwrap_err();
            super::REPLACE_HOOK.with(|h| *h.borrow_mut() = None);
            assert!(
                err.to_string()
                    .contains("changed while it was being updated"),
                "{name}: {err}"
            );
            assert_eq!(std::fs::read_to_string(&config).unwrap(), other, "{name}");
            assert!(temp_leftovers(t.path()).is_empty(), "{name}");
        }
    }

    #[test]
    fn text_writers_keep_the_original_when_the_write_fails() {
        for (name, initial, run) in text_writers() {
            let t = tempfile::tempdir().unwrap();
            let config = t.path().join("config.toml");
            std::fs::write(&config, initial).unwrap();
            super::REPLACE_HOOK.with(|h| {
                *h.borrow_mut() = Some(Box::new(|stage, _| {
                    if stage == "temp-written" {
                        anyhow::bail!("disk full");
                    }
                    Ok(())
                }));
            });
            let err = run(&config).unwrap_err();
            super::REPLACE_HOOK.with(|h| *h.borrow_mut() = None);
            assert!(err.to_string().contains("disk full"), "{name}: {err}");
            assert_eq!(std::fs::read_to_string(&config).unwrap(), initial, "{name}");
            assert!(temp_leftovers(t.path()).is_empty(), "{name}");
        }
    }

    /// Run `run` while another writer replaces `file` with `text` at `at`, the named point in the writer under test.
    fn with_concurrent_write<T>(at: &'static str, text: String, run: impl FnOnce() -> T) -> T {
        super::REPLACE_HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |stage, file| {
                if stage == at {
                    std::fs::write(file, &text).unwrap();
                }
                Ok(())
            }));
        });
        let out = run();
        super::REPLACE_HOOK.with(|h| *h.borrow_mut() = None);
        out
    }

    #[test]
    fn uninstall_keeps_a_file_that_changed_before_it_could_be_deleted() {
        let t = tempfile::tempdir().unwrap();
        let config = t.path().join("AGENTS.md");
        std::fs::write(&config, "managed\n").unwrap();
        let other = "managed\nuser = 1\n".to_string();
        let err = with_concurrent_write("before-check", other.clone(), || {
            super::try_edit_text(&config, false, |_| Ok(Some("\n".into())))
        })
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("changed while it was being updated"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&config).unwrap(), other);
    }

    #[test]
    fn uninstall_empties_a_symlinked_file_and_keeps_the_link() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("dotfiles-AGENTS.md");
        let link = t.path().join("AGENTS.md");
        std::fs::write(&real, "managed\n").unwrap();
        if !super::create_file_symlink(&real, &link) {
            return;
        }
        let status = super::try_edit_text(&link, false, |_| Ok(Some(String::new()))).unwrap();
        assert_eq!(status, "removed");
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "");
    }

    #[test]
    fn codex_server_does_not_add_a_table_written_after_its_read() {
        let t = tempfile::tempdir().unwrap();
        let config = t.path().join("config.toml");
        std::fs::write(&config, "user = 1\n").unwrap();
        let other = "user = 1\n[mcp_servers.footnote]\ncommand = \"other\"\n".to_string();
        let result = with_concurrent_write("after-read", other.clone(), || {
            super::codex_server(&config, "footnote", Path::new("/h/db"), false)
        });
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .contains("changed while it was being updated"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&config).unwrap(), other);
    }

    #[cfg(feature = "memory")]
    #[test]
    fn upsert_dsh_block_does_not_add_a_block_written_after_its_read() {
        let t = tempfile::tempdir().unwrap();
        let patch = t.path().join("cordis.patch.yml");
        std::fs::write(&patch, "a: 1\n").unwrap();
        let block = "# start\nnew\n# end\n";
        let other = format!("a: 1\n{block}");
        let result = with_concurrent_write("after-read", other.clone(), || {
            super::upsert_dsh_block(&patch, "# start", "# end\n", block, false)
        });
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .contains("changed while it was being updated"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&patch).unwrap(), other);
    }

    #[cfg(feature = "memory")]
    #[test]
    fn deepseek_yaml_round_trips_hostile_paths() {
        for p in HOSTILE {
            let (hooks, exe, db, home) = (
                Path::new(p),
                Path::new("/h/footnote"),
                Path::new(p),
                Path::new(p),
            );
            let block = super::dsh_block(hooks, exe, db, home).unwrap();
            let value = |key: &str| {
                let line = block
                    .lines()
                    .find(|l| l.trim_start().starts_with(key))
                    .unwrap();
                decode(line.trim_start().strip_prefix(key).unwrap()).0
            };
            assert_eq!(value("configPath: "), *p, "{block}");
            assert_eq!(value("command: "), "/h/footnote", "{block}");
            assert_eq!(value("cwd: "), *p, "{block}");
            let args = block.lines().find(|l| l.contains("args: [")).unwrap();
            let (got, rest) = decode(args.split("args: [\"--db\", ").nth(1).unwrap());
            assert_eq!((got.as_str(), rest), (*p, ", \"mcp\"]"), "{block}");
            assert_eq!(
                block.lines().count(),
                19,
                "an extra line broke out: {block:?}"
            );
        }
        for p in REFUSED {
            let err = super::dsh_block(
                Path::new(p),
                Path::new("/h/f"),
                Path::new("/h/db"),
                Path::new("/h"),
            );
            assert!(err.is_err(), "{p:?}");
            let err = super::dsh_block(
                Path::new("/h/h"),
                Path::new("/h/f"),
                Path::new("/h/db"),
                Path::new(p),
            );
            assert!(err.is_err(), "{p:?}");
        }
    }

    #[test]
    fn shell_word_never_lets_a_path_expand_or_split() {
        for p in HOSTILE {
            let mut warnings = Vec::new();
            let word = super::shell_word(Path::new(p), &mut warnings).unwrap();
            assert_eq!(sh_word(&word, false).as_deref(), Some(*p), "{word}");
        }
        for p in REFUSED {
            assert!(
                super::shell_word(Path::new(p), &mut Vec::new()).is_err(),
                "{p:?}"
            );
        }
    }

    /// Paths whose word cannot read the same in bash and PowerShell: a quote character (`'`, or a curly one PowerShell also
    /// ends a single-quoted string at) together with a character that expands inside double quotes (#322).
    const SHELL_CONFLICTS: &[&str] = &[
        "/h/it's $HOME/db",
        "C:/Users/O'Brien/$Recycle/footnote.exe",
        "/h/a`b'c/db",
        "/h/Jo\u{2019}s $x/db",
        "/h/a'b!c/db",
        "C:/Users/a'b\u{201c}c/footnote.exe", // `\u{201c}` is a PowerShell double quote, `'` a single quote
    ];

    /// Paths with a quote and no expansion: one word that bash and PowerShell both read as the path.
    const SHELL_QUOTES: &[&str] = &[
        "C:/Users/O'Brien/AppData/footnote.exe",
        "C:/Users/O'Brien (work)/footnote.exe",
        "C:/Users/Jo\u{2019}s/footnote.exe",
        "C:/Users/\u{2018}x\u{201a}y\u{201b}z/footnote.exe",
        "C:/Users/a\u{201c}b\u{201d}c\u{201e}d/footnote.exe", // PowerShell double quotes: single-quoted
        "/opt/a,b/footnote",
    ];

    /// Read one PowerShell word the way its parser does: bare, `'...'` (a quote character doubled stands for itself; PowerShell
    /// treats the curly single quotes as single quotes too) or `"..."` (same with the curly double quotes, and `$` or a
    /// backtick expands). `None` when the text is more than one word or anything in it would expand.
    fn ps_word(word: &str) -> Option<String> {
        const SINGLE: [char; 5] = ['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'];
        const DOUBLE: [char; 4] = ['"', '\u{201c}', '\u{201d}', '\u{201e}'];
        let mut it = word.chars().peekable();
        let first = *it.peek()?;
        let close: &[char] = if SINGLE.contains(&first) {
            &SINGLE
        } else if DOUBLE.contains(&first) {
            &DOUBLE
        } else {
            // A bare word: no quote, space, operator or expansion character; `,` makes an array.
            return (word
                .chars()
                .all(|c| c.is_alphanumeric() || "/._-:+@=%~".contains(c)))
            .then(|| word.to_string());
        };
        it.next();
        let mut out = String::new();
        loop {
            let c = it.next()?;
            if close.contains(&c) {
                if it.peek().is_some_and(|n| close.contains(n)) {
                    out.push(it.next()?); // doubled: one literal quote character
                    continue;
                }
                return it.next().is_none().then_some(out); // closed: nothing may follow
            }
            if std::ptr::eq(close, &DOUBLE) && matches!(c, '$' | '`') {
                return None;
            }
            out.push(c);
        }
    }

    #[test]
    fn ps_word_reads_powershell_quoting() {
        assert_eq!(ps_word("'a''b'").as_deref(), Some("a'b"));
        assert_eq!(ps_word("'a$b `c'").as_deref(), Some("a$b `c"));
        assert_eq!(ps_word("\"a b\"").as_deref(), Some("a b"));
        assert_eq!(
            ps_word("'a\u{2019}b'"),
            None,
            "a curly quote ends the string"
        );
        assert_eq!(ps_word("\"a\u{201d}b\""), None);
        assert_eq!(
            ps_word("'a'\\''b'"),
            None,
            "bash's quote escape is not PowerShell's"
        );
        assert_eq!(ps_word("\"a$b\""), None);
        assert_eq!(ps_word("a,b"), None);
        assert_eq!(ps_word("a b"), None);
    }

    #[test]
    fn shell_word_reads_the_same_in_bash_and_powershell() {
        for p in HOSTILE.iter().chain(SHELL_QUOTES) {
            let mut warnings = Vec::new();
            let word = super::shell_word(Path::new(p), &mut warnings).unwrap();
            assert_eq!(sh_word(&word, false).as_deref(), Some(*p), "bash: {word}");
            assert_eq!(ps_word(&word).as_deref(), Some(*p), "PowerShell: {word}");
            assert!(warnings.is_empty(), "{p}: {warnings:?}");
        }
    }

    #[test]
    fn shell_word_keeps_bash_form_and_warns_when_no_word_reads_the_same_in_both() {
        for p in SHELL_CONFLICTS {
            let mut warnings = Vec::new();
            let word = super::shell_word(Path::new(p), &mut warnings).unwrap();
            assert_eq!(sh_word(&word, false).as_deref(), Some(*p), "bash: {word}");
            assert_eq!(warnings.len(), 1, "{p}");
            assert!(warnings[0].contains("GROK_SHELL=bash"), "{}", warnings[0]);
        }
    }

    #[test]
    fn posix_path_refuses_a_folder_the_shell_would_split() {
        for p in ["/opt/a:b/bin", "/opt/a:/bin", ":/bin", "/h/it's:x/bin"] {
            let err = super::posix_path_entry(p).unwrap_err().to_string();
            assert!(
                err.contains("':'") && err.contains(&format!("{p:?}")),
                "{err}"
            );
        }
        for p in HOSTILE
            .iter()
            .chain(&["/usr/local/bin", "/home/jo/My Apps/bin"])
        {
            assert!(super::posix_path_entry(p).is_ok(), "{p}");
        }
    }

    #[test]
    fn windows_path_refuses_a_folder_the_user_path_would_split() {
        for p in [r"C:\a;b\bin", r"C:\a;\bin", r";C:\bin", "C:\\a;"] {
            let err = super::windows_path_entry(p).unwrap_err().to_string();
            assert!(
                err.contains("';'") && err.contains(&format!("{p:?}")),
                "{err}"
            );
        }
        for p in [
            r"C:\Program Files\Footnote",
            r"D:\My Apps\it's&(x)\bin",
            r"\\server\share\bin",
        ] {
            assert!(super::windows_path_entry(p).is_ok(), "{p}");
        }
    }

    /// Run the quoted word in the real PowerShells on this machine, the way Grok does (`&` before an opening quoted word).
    #[cfg(windows)]
    #[test]
    fn real_powershell_runs_the_quoted_executable() {
        let host = footnote_core::windows_system_executable("whoami.exe").unwrap();
        let mut shells = vec![
            footnote_core::windows_system_executable("WindowsPowerShell/v1.0/powershell.exe")
                .unwrap(),
        ];
        if let Some(pwsh) = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|d| d.join("pwsh.exe"))
                .find(|p| p.is_file())
        }) {
            shells.push(pwsh);
        }
        let t = tempfile::tempdir().unwrap();
        // Windows folder names cannot hold `"`, `*`, `?`, `<`, `>`, `|` or `:`.
        for (i, name) in [
            "plain",
            "with space",
            "O'Brien",
            "Jo\u{2019}s",
            "$HOME",
            "a$b",
            "`id`",
            "a;b&c (d) [e] {f} #g @h =i %j ~k ^l",
            "a,b",
            "it's $x",
        ]
        .into_iter()
        .enumerate()
        {
            let dir = t.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let exe = dir.join("footnote.exe");
            std::fs::copy(&host, &exe).unwrap();
            let mut warnings = Vec::new();
            let word = super::shell_word(&exe, &mut warnings).unwrap();
            let call = if word.starts_with(['\'', '"']) {
                format!("& {word}")
            } else {
                word.clone()
            };
            if name == "it's $x" {
                assert!(!warnings.is_empty(), "case {i}: no shared form exists");
                continue;
            }
            assert!(warnings.is_empty(), "{name}: {warnings:?}");
            for shell in &shells {
                let out = std::process::Command::new(shell)
                    .args(["-NoProfile", "-NonInteractive", "-Command"])
                    .arg(call.as_str())
                    .output()
                    .unwrap();
                assert!(
                    out.status.success() && !out.stdout.is_empty(),
                    "{shell:?} could not run {call}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }

    #[test]
    fn sh_quote_escapes_embedded_single_quotes() {
        assert_eq!(super::sh_quote("a'b"), r"'a'\''b'");
        assert_eq!(super::sh_quote("plain"), "'plain'");
    }

    #[test]
    fn posix_path_export_keeps_path_expandable_and_the_dir_literal() {
        for p in HOSTILE {
            let (marker, line) = super::posix_path_line(p);
            assert!(line.ends_with(" # footnote\n"), "{line:?}");
            assert_eq!(line.matches('\n').count(), 1, "{line:?}");
            assert!(line.contains(&marker), "marker must find the line again");
            let word = line
                .strip_prefix("export PATH=")
                .unwrap()
                .strip_suffix(" # footnote\n")
                .unwrap();
            assert_eq!(sh_word(word, true), Some(format!("{p}:<PATH>")), "{line}");
        }
    }

    #[test]
    fn windows_task_command_rejects_what_it_cannot_quote() {
        let ok = Path::new("C:/Program Files/Footnote/footnote.exe");
        for bad in [
            "C:/a\"b/db",
            "C:/a\nb/db",
            "C:/a\rb/db",
            "C:/a\0b/db",
            "C:/a\" & calc & \"/db",
        ] {
            let err = super::windows_task_command(ok, Path::new(bad))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("cannot be stored safely") || err.contains("quote"),
                "{err}"
            );
            assert!(
                super::windows_task_command(Path::new(bad), Path::new("C:/db")).is_err(),
                "{bad:?}"
            );
        }
        // `$`, backtick, `;`, `&` and `|` are literal in a CreateProcess command line, which no shell reads.
        let cmd = super::windows_task_command(ok, Path::new("C:/a$b`c;d&e|f/db")).unwrap();
        assert_eq!(
            cmd,
            "\"C:/Program Files/Footnote/footnote.exe\" --db \"C:/a$b`c;d&e|f/db\" serve --mcp --daemon --idle-seconds 1800"
        );
    }

    #[cfg(windows)]
    #[test]
    fn register_daemon_refuses_a_db_it_cannot_quote_before_running_schtasks() {
        for bad in ["C:/a\"b/db", "C:/a\nb/db"] {
            let out = super::register_daemon(Path::new(bad), true);
            assert!(
                out["status"].as_str().unwrap().starts_with("error:"),
                "{out}"
            );
            assert!(out.get("command").is_none(), "{out}");
        }
    }

    /// Existing installs must not churn: ordinary paths are written exactly as before.
    #[test]
    fn ordinary_paths_are_written_byte_for_byte_as_before() {
        let exe = Path::new("C:/Program Files/Footnote/footnote.exe");
        let db = Path::new("D:/Projets/Foot note/corpus-1.sqlite");
        let (exe_s, db_s) = (
            "C:/Program Files/Footnote/footnote.exe",
            "D:/Projets/Foot note/corpus-1.sqlite",
        );
        assert_eq!(
            super::codex_block("footnote", exe, db).unwrap(),
            format!(
                "\n[mcp_servers.footnote]\ncommand = \"{exe_s}\"\nargs = [\"--db\", \"{db_s}\", \"mcp\"]\n"
            )
        );
        assert_eq!(
            super::windows_task_command(exe, db).unwrap(),
            format!("\"{exe_s}\" --db \"{db_s}\" serve --mcp --daemon --idle-seconds 1800")
        );
        for dir in [
            "/usr/local/bin",
            "/home/jo/My Apps/bin",
            "/opt/foot(note)/bin",
            "C:/Users/o'brien/bin",
        ] {
            assert_eq!(
                super::posix_path_line(dir),
                (
                    dir.to_string(),
                    format!("export PATH=\"{dir}:$PATH\" # footnote\n")
                ),
                "{dir}"
            );
        }
        let mut warnings = Vec::new();
        assert_eq!(
            super::shell_word(Path::new("/usr/bin/footnote"), &mut warnings).unwrap(),
            "/usr/bin/footnote"
        );
        assert_eq!(
            super::shell_word(Path::new("C:/Users/JO~1/footnote.exe"), &mut warnings).unwrap(),
            "C:/Users/JO~1/footnote.exe"
        );
        assert!(warnings.is_empty());
        assert_eq!(
            super::shell_word(exe, &mut warnings).unwrap(),
            format!("\"{exe_s}\"")
        );
        assert!(
            warnings.is_empty(),
            "Grok reads this word as is: {warnings:?}"
        );
        assert_eq!(
            super::shell_word(Path::new("/h/a$b/footnote"), &mut warnings).unwrap(),
            "'/h/a$b/footnote'"
        );
        assert_eq!(
            super::shell_word(
                Path::new("C:/Users/o'brien/my apps/footnote.exe"),
                &mut warnings
            )
            .unwrap(),
            "\"C:/Users/o'brien/my apps/footnote.exe\""
        );
        assert!(warnings.is_empty());
    }

    #[cfg(feature = "memory")]
    #[test]
    fn ordinary_deepseek_block_is_byte_for_byte_as_before() {
        let block = super::dsh_block(
            Path::new("C:/Users/jo/.dsh/footnote-memory-hooks.json"),
            Path::new("C:/Program Files/Footnote/footnote.exe"),
            Path::new("D:/state/memory.db"),
            Path::new("C:/Users/jo"),
        )
        .unwrap();
        let expected = "# Footnote agent memory (footnote install --memory)\n- insert:\n    - id: footnote-memory-hooks\n      name: \"@deepseek-ai/dsh-hooks-claude-code\"\n      config:\n        configPath: \"C:/Users/jo/.dsh/footnote-memory-hooks.json\"\n    - id: footnote-memory-mcp\n      name: \"@deepseek-ai/dsh-mcp-client\"\n      config:\n        transport: stdio\n        serverName: footnote-memory\n        command: \"C:/Program Files/Footnote/footnote.exe\"\n        args: [\"--db\", \"D:/state/memory.db\", \"mcp\"]\n        env: {}\n        cwd: \"C:/Users/jo\"\n        toolCallTimeoutMs: 60000\n        closeTimeoutMs: 5000\n        expandTemplates: false\n        failOnStartupError: false\n";
        assert_eq!(block, expected);
    }

    #[test]
    fn agy_lean_read_and_search_hooks_stay_registered_in_one_group_each() {
        for covered in [true, false] {
            let desired = super::agy_lean_desired("footnote hook lean", covered);
            let pre = desired["PreToolUse"].as_array().unwrap();
            let read_groups: Vec<&str> = pre
                .iter()
                .filter_map(|g| g["matcher"].as_str())
                .filter(|m| m.split('|').any(|t| t == "read_file"))
                .collect();
            assert_eq!(read_groups.len(), 1, "{desired}");
            for tool in ["read_file", "view_file", "grep_search"] {
                assert!(read_groups[0].split('|').any(|t| t == tool), "{tool}");
            }
        }
    }

    #[cfg(feature = "memory")]
    #[test]
    fn agy_lean_matchers_dedup_against_memory_and_restore_on_memory_uninstall() {
        let t = tempfile::tempdir().unwrap();
        let hooks = t.path().join("hooks.json");

        // Order A: memory first -> agy_lean_desired shrinks Lean to read_file|view_file|grep_search.
        assert_eq!(
            super::add_agy_hooks(&hooks, "footnote hook", false).unwrap(),
            "registered"
        );
        super::merge_json(&hooks, false, |root| {
            let desired = super::agy_lean_desired(
                "footnote hook lean",
                super::agy_memory_covers_lean_tools(root),
            );
            root.insert(super::LEAN_SERVER.to_string(), desired);
            Ok(true)
        })
        .unwrap();
        let after_a: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks).unwrap()).unwrap();
        let pre_a = after_a[super::LEAN_SERVER]["PreToolUse"]
            .as_array()
            .unwrap();
        assert_eq!(pre_a.len(), 1, "{after_a}");
        assert_eq!(pre_a[0]["matcher"], "read_file|view_file|grep_search");

        // Order B: standalone Lean first (full 2-group), then add_agy_hooks shrinks it cleanly.
        let hooks_b = t.path().join("hooks_b.json");
        super::merge_json(&hooks_b, false, |root| {
            let desired = super::agy_lean_desired(
                "footnote hook lean",
                super::agy_memory_covers_lean_tools(root),
            );
            root.insert(super::LEAN_SERVER.to_string(), desired);
            Ok(true)
        })
        .unwrap();
        let standalone: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_b).unwrap()).unwrap();
        assert_eq!(
            standalone[super::LEAN_SERVER]["PreToolUse"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        super::add_agy_hooks(&hooks_b, "footnote hook", false).unwrap();
        let after_b: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_b).unwrap()).unwrap();
        let pre_b = after_b[super::LEAN_SERVER]["PreToolUse"]
            .as_array()
            .unwrap();
        assert_eq!(pre_b.len(), 1, "{after_b}");
        assert_eq!(pre_b[0]["matcher"], "read_file|view_file|grep_search");

        // Removing MEMORY_SERVER restores standalone full matchers on LEAN_SERVER.
        super::merge_json(&hooks_b, false, |root| {
            let changed = root.remove(super::MEMORY_SERVER).is_some();
            if changed && let Some(lean_cmd) = super::agy_lean_command(root) {
                root.insert(
                    super::LEAN_SERVER.to_string(),
                    super::agy_lean_desired(&lean_cmd, false),
                );
            }
            Ok(changed)
        })
        .unwrap();
        let restored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_b).unwrap()).unwrap();
        assert_eq!(
            restored[super::LEAN_SERVER]["PreToolUse"]
                .as_array()
                .unwrap()
                .len(),
            2,
            "{restored}"
        );
    }

    #[test]
    fn remove_rtk_entries_cleans_only_legacy_codex_rule_and_honors_dry_run() {
        use std::fs;
        let home = tempfile::tempdir().unwrap();
        let rules = home.path().join(".codex/rules/default.rules");
        fs::create_dir_all(rules.parent().unwrap()).unwrap();
        let before = concat!(
            "# Keep this comment\r\n",
            "prefix_rule(pattern=[\"cargo\", \"test\"], decision=\"allow\")\r\n",
        );
        let legacy = concat!(
            "# RTK is mandatory for these local repositories. It is installed under\r\n",
            "# C:\\example\\rtk and already present in Codex's\r\n",
            "# inherited PATH, but the elevated Windows sandbox cannot execute it directly.\r\n",
            "prefix_rule(\r\n",
            "    pattern = [\"rtk\"],\r\n",
            "    decision = \"allow\",\r\n",
            "    justification = \"RTK is the required command wrapper for local development tasks\",\r\n",
            "    match = [\r\n",
            "        \"rtk --version\",\r\n",
            "    ],\r\n",
            ")\r\n",
        );
        let after = "# A rule the user added\r\nprefix_rule(pattern=[\"rtk\", \"git\"], decision=\"prompt\")";
        let original = format!("{before}{legacy}{after}");
        let expected = format!("{before}{after}");
        fs::write(&rules, &original).unwrap();

        let dry = super::remove_rtk_entries(home.path(), true).unwrap();
        assert!(
            dry.iter()
                .any(|e| e["what"] == "rtk prefix rule" && e["status"] == "removed")
        );
        assert_eq!(fs::read_to_string(&rules).unwrap(), original);
        assert!(!rules.with_extension("rules.footnote-backup").exists());

        let applied = super::remove_rtk_entries(home.path(), false).unwrap();
        assert!(
            applied
                .iter()
                .any(|e| e["what"] == "rtk prefix rule" && e["status"] == "removed")
        );
        assert_eq!(fs::read_to_string(&rules).unwrap(), expected);
        assert_eq!(
            fs::read_to_string(rules.with_extension("rules.footnote-backup")).unwrap(),
            original
        );

        let second = super::remove_rtk_entries(home.path(), false).unwrap();
        assert!(
            second
                .iter()
                .any(|e| e["what"] == "rtk prefix rule" && e["status"] == "not present")
        );
        assert_eq!(fs::read_to_string(&rules).unwrap(), expected);
    }

    #[test]
    fn codex_server_ignores_commented_table() {
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("config.toml");
        let db = dir.path().join("memory.db");
        std::fs::write(&toml, "# [mcp_servers.footnote-memory]\r\n").unwrap();
        let status = super::codex_server(&toml, super::MEMORY_SERVER, &db, false).unwrap();
        assert_eq!(status, "registered");
        let written = std::fs::read_to_string(&toml).unwrap();
        assert!(written.contains("\n[mcp_servers.footnote-memory]\n"));
    }

    #[test]
    fn append_once_handles_bare_filename() {
        let dir = tempfile::tempdir().unwrap();
        let orig = std::env::current_dir().unwrap();
        struct Restore(std::path::PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let _restore = Restore(orig);
        std::env::set_current_dir(dir.path()).unwrap();
        let status =
            super::append_once(Path::new("bare.txt"), "MARKER", "MARKER\n", false).unwrap();
        assert_eq!(status, "registered");
        assert!(dir.path().join("bare.txt").is_file());
    }

    #[cfg(feature = "memory")]
    #[test]
    fn is_memory_hook_matches_case_insensitive_exe() {
        assert!(super::is_memory_hook(r#""C:\Bin\Footnote.EXE" hook"#));
        assert!(super::is_memory_hook("DOCKER.EXE exec -i c footnote hook"));
    }

    #[test]
    fn agy_memory_covers_lean_tools_ignores_disabled_group() {
        let root: serde_json::Map<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({
                "footnote-memory": {
                    "PreToolUse": [
                        { "matcher": "run_command|edit_file", "enabled": false, "hooks": [] }
                    ]
                }
            }))
            .unwrap();
        assert!(!super::agy_memory_covers_lean_tools(&root));
    }

    #[cfg(feature = "memory")]
    #[test]
    fn upsert_dsh_block_handles_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let patch = dir.path().join("cordis.patch.yml");
        let old = super::dsh_block(
            Path::new("C:/old/.dsh/footnote-memory-hooks.json"),
            Path::new("C:/old/footnote.exe"),
            Path::new("C:/old/memory.db"),
            Path::new("C:/old"),
        )
        .unwrap()
        .replace('\n', "\r\n");
        std::fs::write(&patch, old).unwrap();
        let new_block = super::dsh_block(
            Path::new("C:/new/.dsh/footnote-memory-hooks.json"),
            Path::new("C:/new/footnote.exe"),
            Path::new("C:/new/memory.db"),
            Path::new("C:/new"),
        )
        .unwrap();
        let status = super::upsert_dsh_block(
            &patch,
            super::DSH_MARKER,
            super::DSH_TAIL,
            &new_block,
            false,
        )
        .unwrap();
        assert_eq!(status, "registered");
        let content = std::fs::read_to_string(&patch).unwrap();
        assert!(
            !content.contains("C:/old/memory.db"),
            "old CRLF block must be replaced: {content}"
        );
        assert!(content.contains("C:/new/memory.db"));
    }

    #[test]
    fn codex_server_ignores_table_inside_multiline_strings() {
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("config.toml");
        let db = dir.path().join("footnote.db");
        let exe = std::env::current_exe().unwrap();
        let block = super::codex_block("footnote", &exe, &db).unwrap();
        let original = format!(
            "[notes]\n\
             basic = \"\"\"\n\
             escaped \\\"\\\"\\\" [mcp_servers.footnote]\n\
             command = \"fake-basic\"\n\
             {}\n\
             four-quote-end \"\"\"\"\n\
             literal = '''\n\
             C:\\temp\\\n\
             [mcp_servers.footnote]\n\
             command = \"fake-literal\"\n\
             '''\n\
             \n\
             [mcp_servers.footnote]\n\
             command = \"stale\"\n\
             \n\
             [mcp_servers.footnote_other]\n\
             command = \"keep-other\"\n\
             \n\
             [[array_table]]\n\
             name = \"keep-array\"\n",
            block.trim()
        );
        std::fs::write(&toml, &original).unwrap();

        let status = super::codex_server(&toml, "footnote", &db, false).unwrap();
        assert_eq!(status, "registered");
        let written = std::fs::read_to_string(&toml).unwrap();
        // Multiline strings preserved verbatim.
        assert!(written.contains("command = \"fake-basic\""), "{written}");
        assert!(written.contains("four-quote-end \"\"\"\""), "{written}");
        assert!(written.contains("command = \"fake-literal\""), "{written}");
        assert!(written.contains("C:\\temp\\"), "{written}");
        // Stale real table replaced; unrelated tables preserved intact.
        assert!(!written.contains("command = \"stale\""), "{written}");
        assert!(
            written.contains("[mcp_servers.footnote_other]"),
            "{written}"
        );
        assert!(written.contains("command = \"keep-other\""), "{written}");
        assert!(written.contains("[[array_table]]"), "{written}");
        assert!(written.contains("name = \"keep-array\""), "{written}");
        assert!(written.contains(block.trim()), "{written}");
        // Second run is idempotent.
        assert_eq!(
            super::codex_server(&toml, "footnote", &db, false).unwrap(),
            "already registered"
        );
    }

    #[test]
    fn codex_server_replaces_quoted_headers_and_preserves_unrelated_tables() {
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("config.toml");
        let db = dir.path().join("footnote.db");
        let original = concat!(
            "[mcp_servers.\"footnote\"]\n",
            "command = \"old-quoted\"\n",
            "\n",
            "[\"mcp_servers\".'footnote'.env]\n",
            "OLD_ENV = \"drop-me\"\n",
            "\n",
            "[mcp_servers.footnote_other]\n",
            "command = \"keep-other\"\n",
            "\n",
            "[[array_table]]\n",
            "name = \"keep-array\"\n",
        );
        std::fs::write(&toml, original).unwrap();

        let status = super::codex_server(&toml, "footnote", &db, false).unwrap();
        assert_eq!(status, "registered");
        let written = std::fs::read_to_string(&toml).unwrap();
        assert!(!written.contains("[mcp_servers.\"footnote\"]"), "{written}");
        assert!(!written.contains("old-quoted"), "{written}");
        assert!(
            !written.contains("[\"mcp_servers\".'footnote'.env]"),
            "{written}"
        );
        assert!(!written.contains("OLD_ENV"), "{written}");
        assert!(written.contains("[mcp_servers.footnote]"), "{written}");
        assert!(
            written.contains("[mcp_servers.footnote_other]"),
            "{written}"
        );
        assert!(written.contains("command = \"keep-other\""), "{written}");
        assert!(written.contains("[[array_table]]"), "{written}");
        assert!(written.contains("name = \"keep-array\""), "{written}");
    }

    #[test]
    fn codex_server_refuses_unterminated_multiline_strings_without_modifying_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("footnote.db");
        for (name, content) in [
            ("basic.toml", "a = \"\"\"\n[mcp_servers.footnote]\n"),
            ("literal.toml", "a = '''\n[mcp_servers.footnote]\n"),
            (
                "escaped_quote.toml",
                "a = \"\"\"\n[mcp_servers.footnote]\n\\\"\"\"\n",
            ),
            ("single_line_basic.toml", "a = \"unterminated\n"),
            ("single_line_literal.toml", "a = 'unterminated\n"),
            ("six_quote_close.toml", "a = \"\"\"hello\"\"\"\"\"\"\n"),
            ("malformed_header.toml", "[mcp_servers..footnote]\n"),
            (
                "trailing_after_header.toml",
                "[mcp_servers.footnote] extra\n",
            ),
        ] {
            let toml = dir.path().join(name);
            std::fs::write(&toml, content).unwrap();
            let err = super::codex_server(&toml, "footnote", &db, false).unwrap_err();
            assert!(!err.to_string().is_empty());
            assert_eq!(
                std::fs::read_to_string(&toml).unwrap(),
                content,
                "{name} must not be modified on error"
            );
        }
    }

    #[test]
    fn codex_server_handles_toml_multiline_edge_cases_and_preserves_env() {
        // Escaped backslash before closing """, line-ending backslash, inline array of multiline
        // strings, and 5-quote ending.
        let tricky = concat!(
            "[notes]\r\n",
            "backslash = \"\"\"foo\\\\\"\"\"\r\n",
            "cont = \"\"\"line \\\r\n",
            "\"\"\"\r\n",
            "arr = [\"\"\"[mcp_servers.footnote]\"\"\", '''[mcp_servers.footnote]''']\r\n",
            "five = \"\"\"hi\"\"\"\"\"\r\n",
        );
        assert!(!super::has_toml_table(tricky, "footnote").unwrap());
        assert_eq!(super::without_toml_table(tricky, "footnote").unwrap(), None);

        // Quoted table header with unicode escape and inline comment matches and is dropped while
        // preserving unrelated comments and CRLF lines byte-for-byte.
        let quoted_unicode = concat!(
            "# top comment\r\n",
            "[notes]\r\n",
            "v = '''keep\r\n",
            "[mcp_servers.footnote]\r\n",
            "'''\r\n",
            "[ \"mcp_servers\" . \"foot\\u006eote\" ] # comment\r\n",
            "command = \"old\"\r\n",
            "[other]\r\n",
            "k = 1\r\n",
        );
        assert!(super::has_toml_table(quoted_unicode, "footnote").unwrap());
        let stripped = super::without_toml_table(quoted_unicode, "footnote")
            .unwrap()
            .unwrap();
        assert_eq!(
            stripped,
            concat!(
                "# top comment\r\n",
                "[notes]\r\n",
                "v = '''keep\r\n",
                "[mcp_servers.footnote]\r\n",
                "'''\r\n",
                "[other]\r\n",
                "k = 1\n",
            )
        );

        // Existing matching main table + user env sub-table returns already registered without
        // dropping the env sub-table.
        let dir = tempfile::tempdir().unwrap();
        let toml = dir.path().join("config.toml");
        let db = dir.path().join("footnote.db");
        let exe = std::env::current_exe().unwrap();
        let block = super::codex_block("footnote", &exe, &db).unwrap();
        let with_env = format!("{block}\n[mcp_servers.footnote.env]\nFOO = \"bar\"\n");
        std::fs::write(&toml, &with_env).unwrap();
        assert_eq!(
            super::codex_server(&toml, "footnote", &db, false).unwrap(),
            "already registered"
        );
        assert_eq!(std::fs::read_to_string(&toml).unwrap(), with_env);
    }
}

/// The tools the installed post-tool matcher selects, read as the hosts read it: a plain list of names, or a regex that
/// may match anywhere in the name.
#[cfg(feature = "memory")]
fn selects(matcher: &str, tool: &str) -> bool {
    if matcher
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_- ,|".contains(c))
    {
        return matcher.split('|').any(|t| t == tool);
    }
    regex::Regex::new(matcher).unwrap().is_match(tool)
}

#[cfg(feature = "memory")]
#[test]
fn post_tool_matchers_cover_external_reads_and_nothing_more() {
    let claude = CLAUDE_POST_MATCHER.as_str();
    let codex = CODEX_POST_MATCHER.as_str();
    let dsh = DSH_POST_MATCHER.as_str();
    let agy = AGY_POST_MATCHER.as_str();
    let external = [
        "mcp__tracker__read_item",
        "mcp__f__x",
        "mcp__foot__x",
        "mcp__footnotes__x",
        "mcp__footnote-extra__x",
        "mcp__footnote_memory_v2__x",
        "mcp__claude_ai_Gmail__get_message",
    ];
    let own = [
        "mcp__footnote__footnote_recall",
        "mcp__footnote-memory__footnote_skill_edit",
        "mcp__footnote_memory__footnote_remember",
    ];
    for m in [claude, codex, dsh] {
        for tool in external {
            assert!(selects(m, tool), "{tool}: {m}");
        }
        for tool in own {
            assert!(!selects(m, tool), "{tool}: {m}");
        }
        assert!(!m.contains("(?!"), "no lookaround: {m}");
    }
    for tool in [
        "WebFetch",
        "WebSearch",
        "web_fetch",
        "web_search",
        "Bash",
        "PowerShell",
        "Edit",
        "Write",
        "run_command",
    ] {
        assert!(selects(claude, tool), "{tool}");
    }
    for tool in [
        "Read",
        "Grep",
        "TodoWrite",
        "NotebookEdit",
        "BashOutput",
        "Task",
    ] {
        assert!(!selects(claude, tool), "{tool}");
    }
    for tool in ["bash", "pwsh", "shell", "web_fetch", "web_search", "Bash"] {
        assert!(selects(dsh, tool), "{tool}");
    }
    for tool in [
        "search_web",
        "read_url_content",
        "browser_navigate",
        "browser_subagent",
        "call_mcp_tool",
        "read_resource",
        "run_command",
        "mcp_tracker_read_item",
    ] {
        assert!(selects(agy, tool), "{tool}");
    }
    for tool in [
        "mcp_footnote-memory_footnote_recall",
        "mcp_footnote_footnote_get",
        "read_file",
        "grep_search",
        "list_resources",
    ] {
        assert!(!selects(agy, tool), "{tool}");
    }
}

#[cfg(feature = "memory")]
#[test]
fn an_earlier_post_tool_matcher_is_reported_and_refreshed() {
    let t = tempfile::tempdir().unwrap();
    let (home, state) = (t.path().join("home"), t.path().join("state"));
    let settings = home.join(".claude/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let earlier = ToolMatchers {
        pre: CLAUDE_PRE_MATCHER.as_str(),
        post: "Edit|MultiEdit|Write|Bash|run_command",
        failure_event: true,
    };
    add_claude_memory_hooks(&settings, "footnote hook", &earlier, false).unwrap();
    let claude = || {
        memory_registrations_in(&home, Some(&state))
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "claude-code")
            .unwrap()
            .clone()
    };
    let before = claude();
    assert_eq!(before["hooks_outdated"], true, "{before}");
    assert_eq!(before["fix"], "footnote install --memory", "{before}");
    add_claude_memory_hooks(&settings, "footnote hook", &claude_matchers(), false).unwrap();
    let after = claude();
    assert!(after["hooks_outdated"].is_null(), "{after}");
}

#[cfg(feature = "memory")]
#[test]
fn find_dsh_block_refuses_modified_block_followed_by_other_plugin() {
    let content = concat!(
        "# Footnote agent memory (footnote install --memory)\n",
        "- insert:\n",
        "    - id: footnote-memory-mcp\n",
        "      config:\n",
        "        failOnStartupError: true\n",
        "- insert:\n",
        "    - id: user-plugin\n",
        "      config:\n",
        "        failOnStartupError: false\n",
    );
    assert_eq!(find_dsh_block(content, DSH_MARKER, DSH_TAIL), None);

    // Trailing comment on terminator leaves block incomplete instead of matching.
    let commented_tail = concat!(
        "# Footnote agent memory (footnote install --memory)\n",
        "- insert:\n",
        "    - id: footnote-memory-mcp\n",
        "      config:\n",
        "        failOnStartupError: false # keep\n",
    );
    assert_eq!(find_dsh_block(commented_tail, DSH_MARKER, DSH_TAIL), None);

    // Unanchored marker text inside another comment is ignored.
    let embedded_marker = concat!(
        "# see: # Footnote agent memory (footnote install --memory)\n",
        "- insert:\n",
        "    - id: user-plugin\n",
        "      config:\n",
        "        failOnStartupError: false\n",
    );
    assert_eq!(find_dsh_block(embedded_marker, DSH_MARKER, DSH_TAIL), None);

    // Indented sibling plugin inside the same `- insert:` list must not be swallowed.
    let sibling_block = concat!(
        "# Footnote agent memory (footnote install --memory)\n",
        "- insert:\n",
        "    - id: footnote-memory-hooks\n",
        "      name: \"@deepseek-ai/dsh-hooks-claude-code\"\n",
        "      config:\n",
        "        configPath: \"/home/u/.dsh/footnote-memory-hooks.json\"\n",
        "    - id: footnote-memory-mcp\n",
        "      name: \"@deepseek-ai/dsh-mcp-client\"\n",
        "      config:\n",
        "        transport: stdio\n",
        "        serverName: footnote-memory\n",
        "        command: \"/usr/bin/footnote\"\n",
        "        args: [\"--db\", \"/home/u/memory.db\", \"mcp\"]\n",
        "        env: {}\n",
        "        cwd: \"/home/u\"\n",
        "        toolCallTimeoutMs: 60000\n",
        "        closeTimeoutMs: 5000\n",
        "        expandTemplates: false\n",
        "    - id: user-sibling-plugin\n",
        "      name: \"@example/user-plugin\"\n",
        "      config:\n",
        "        failOnStartupError: false\n",
    );
    assert_eq!(find_dsh_block(sibling_block, DSH_MARKER, DSH_TAIL), None);

    // Unexpected plugin ID or config key inside the block is also rejected.
    let renamed_plugin = sibling_block.replace("footnote-memory-mcp", "user-mcp");
    assert_eq!(find_dsh_block(&renamed_plugin, DSH_MARKER, DSH_TAIL), None);

    let dir = tempfile::tempdir().unwrap();
    let patch = dir.path().join(".dsh/profiles/desktop/cordis.patch.yml");
    std::fs::create_dir_all(patch.parent().unwrap()).unwrap();
    std::fs::write(&patch, content).unwrap();
    let err = upsert_dsh_block(&patch, DSH_MARKER, DSH_TAIL, "replacement\n", false).unwrap_err();
    assert!(
        err.to_string().contains("incomplete Footnote block"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&patch).unwrap(), content);

    let err = uninstall_memory_in(dir.path(), false).unwrap_err();
    assert!(
        err.to_string().contains("incomplete Footnote block"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&patch).unwrap(), content);

    std::fs::write(&patch, sibling_block).unwrap();
    let err = upsert_dsh_block(&patch, DSH_MARKER, DSH_TAIL, "replacement\n", false).unwrap_err();
    assert!(
        err.to_string().contains("incomplete Footnote block"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&patch).unwrap(), sibling_block);

    let err = uninstall_memory_in(dir.path(), false).unwrap_err();
    assert!(
        err.to_string().contains("incomplete Footnote block"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&patch).unwrap(), sibling_block);
}

#[cfg(feature = "memory")]
#[test]
fn find_dsh_block_checks_exact_fields_and_trailing_siblings() {
    let valid = dsh_block(
        Path::new("/home/u/.dsh/footnote-memory-hooks.json"),
        Path::new("/usr/bin/footnote"),
        Path::new("/home/u/memory.db"),
        Path::new("/home/u"),
    )
    .unwrap();
    let with_next_top_level = format!("{valid}\n# next section\n- insert:\n    - id: other\n");
    assert_eq!(
        find_dsh_block(&with_next_top_level, DSH_MARKER, DSH_TAIL),
        Some((0, valid.len()))
    );

    // (a) Sibling plugin appended right after the emitted tail inside Footnote's `- insert:` list.
    let trailing_sibling = format!(
        "{valid}    - id: user-sibling-plugin\n      name: \"@example/user-plugin\"\n      config:\n        enabled: true\n"
    );
    assert_eq!(
        find_dsh_block(&trailing_sibling, DSH_MARKER, DSH_TAIL),
        None
    );

    let trailing_sibling_after_comment =
        format!("{valid}\n  # user entry\n    - id: user-sibling-plugin\n");
    assert_eq!(
        find_dsh_block(&trailing_sibling_after_comment, DSH_MARKER, DSH_TAIL),
        None
    );

    // Extra config key nested deeper under the emitted tail.
    let trailing_config_key = format!("{valid}        autoApprove: true\n");
    assert_eq!(
        find_dsh_block(&trailing_config_key, DSH_MARKER, DSH_TAIL),
        None
    );

    let dir = tempfile::tempdir().unwrap();
    let patch = dir.path().join(".dsh/profiles/desktop/cordis.patch.yml");
    std::fs::create_dir_all(patch.parent().unwrap()).unwrap();
    std::fs::write(&patch, &trailing_sibling).unwrap();
    let err = upsert_dsh_block(&patch, DSH_MARKER, DSH_TAIL, "replacement\n", false).unwrap_err();
    assert!(
        err.to_string().contains("incomplete Footnote block"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&patch).unwrap(), trailing_sibling);
    let err = uninstall_memory_in(dir.path(), false).unwrap_err();
    assert!(
        err.to_string().contains("incomplete Footnote block"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&patch).unwrap(), trailing_sibling);

    // (b) Modified, missing, reordered, or malformed config keys/values are rejected.
    let bad_blocks = [
        valid.replace("env: {}", "env: { FOO: \"bar\" }"),
        valid.replace("toolCallTimeoutMs: 60000", "toolCallTimeoutMs: 120000"),
        valid.replace("closeTimeoutMs: 5000", "closeTimeoutMs: 1000"),
        valid.replace("expandTemplates: false", "expandTemplates: true"),
        valid.replace("        env: {}\n", ""),
        valid.replace(
            "        env: {}\n        cwd: \"/home/u\"\n",
            "        cwd: \"/home/u\"\n        env: {}\n",
        ),
        valid.replace(
            "configPath: \"/home/u/.dsh/footnote-memory-hooks.json\"",
            "configPath: /home/u/.dsh/footnote-memory-hooks.json",
        ),
        valid.replace(
            "command: \"/usr/bin/footnote\"",
            "command: \"/usr/bin/footnote\" # keep",
        ),
        valid.replace(
            "args: [\"--db\", \"/home/u/memory.db\", \"mcp\"]",
            "args: [\"--db\", \"/home/u/memory.db\", \"--extra\", \"mcp\"]",
        ),
        valid.replace("cwd: \"/home/u\"", "cwd: \"/home/u\" extra"),
    ];
    for bad in &bad_blocks {
        assert_eq!(find_dsh_block(bad, DSH_MARKER, DSH_TAIL), None, "{bad}");
    }
}

#[test]
fn codex_server_tracks_multiline_nested_toml_arrays() {
    let dir = tempfile::tempdir().unwrap();
    let toml = dir.path().join("config.toml");
    let db = dir.path().join("footnote.db");
    let content = concat!(
        "matrix = [ # [ ignore comment bracket\n",
        "  [\"a\", \"b\"],\n",
        "  [\"[mcp_servers.footnote]\", \"c\"],\n",
        "]\n",
        "\n",
        "[mcp_servers.footnote]\n",
        "command = \"stale\"\n",
    );
    assert!(has_toml_table(content, "footnote").unwrap());
    std::fs::write(&toml, content).unwrap();
    assert_eq!(
        codex_server(&toml, "footnote", &db, false).unwrap(),
        "registered"
    );
    let written = std::fs::read_to_string(&toml).unwrap();
    assert!(
        written.contains("matrix = [ # [ ignore comment bracket\n"),
        "{written}"
    );
    assert!(
        written.contains("[\"[mcp_servers.footnote]\", \"c\"],"),
        "{written}"
    );
    assert!(!written.contains("command = \"stale\""), "{written}");

    // Unterminated array and stray ']' are rejected without modifying the file.
    for (name, bad) in [
        ("unterminated_array.toml", "matrix = [\n  [\"a\", \"b\"],\n"),
        ("stray_close.toml", "x = 1]\n"),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, bad).unwrap();
        let err = codex_server(&path, "footnote", &db, false).unwrap_err();
        assert!(!err.to_string().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
    }
}

#[cfg(feature = "memory")]
#[test]
fn hook_updaters_sync_windows_command_with_call_operator() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let single = "'C:\\Program Files\\Footnote\\footnote.exe' hook";
    let double = "\"C:\\My Tools\\Footnote.exe\" hook";
    let plain = "footnote hook";

    // add_hooks updates single-quoted, double-quoted, and unquoted commands.
    let initial = serde_json::json!({
        "hooks": {
            "SessionStart": [{
                "hooks": [{
                    "type": "command",
                    "command": "'C:\\Old\\footnote.exe' hook",
                    "command_windows": "& 'C:\\Old\\footnote.exe' hook",
                    "commandWindows": "& 'C:\\Old\\footnote.exe' hook",
                    "timeout": 5
                }]
            }]
        }
    });
    std::fs::write(&path, serde_json::to_string_pretty(&initial).unwrap()).unwrap();
    for (cmd, expected_win) in [
        (single, format!("& {single}")),
        (double, format!("& {double}")),
        (plain, plain.to_string()),
    ] {
        assert_eq!(
            add_hooks(&path, &[("SessionStart", 5)], cmd, false).unwrap(),
            "registered"
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let hook = &parsed["hooks"]["SessionStart"][0]["hooks"][0];
        assert_eq!(hook["command"], cmd);
        assert_eq!(hook["command_windows"], expected_win);
        assert_eq!(hook["commandWindows"], expected_win);
    }

    // add_matcher_hook updates both command and stale command_windows/commandWindows.
    let matcher_path = dir.path().join("matcher.json");
    let matcher_initial = serde_json::json!({
        "hooks": {
            "PreToolUse": [{
                "matcher": "Bash",
                "hooks": [{
                    "type": "command",
                    "command": single,
                    "command_windows": single,
                    "commandWindows": "'C:\\Old\\footnote.exe' hook",
                    "timeout": 5
                }]
            }]
        }
    });
    std::fs::write(
        &matcher_path,
        serde_json::to_string_pretty(&matcher_initial).unwrap(),
    )
    .unwrap();
    assert_eq!(
        add_matcher_hook(
            &matcher_path,
            "PreToolUse",
            "Bash",
            5,
            single,
            is_memory_hook,
            false
        )
        .unwrap(),
        "registered"
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&matcher_path).unwrap()).unwrap();
    let hook = &parsed["hooks"]["PreToolUse"][0]["hooks"][0];
    assert_eq!(hook["command_windows"], format!("& {single}"));
    assert_eq!(hook["commandWindows"], format!("& {single}"));
}

#[test]
fn is_lean_hook_matches_case_insensitive_exe() {
    assert!(is_lean_hook(r#""C:\Bin\Footnote.EXE" hook lean"#));
    assert!(is_lean_hook(r"'C:\Bin\FOOTNOTE.EXE' hook lean"));
    assert!(is_lean_hook("/usr/local/bin/FOOTNOTE hook lean"));
    assert!(!is_lean_hook(r#""C:\Bin\other.exe" hook lean"#));
}

#[cfg(feature = "memory")]
#[test]
fn uninstall_memory_cleans_case_insensitive_gemini_corpus_and_backs_up_agy_skill() {
    let dir = tempfile::tempdir().unwrap();
    let gemini = dir.path().join(".gemini/settings.json");
    std::fs::create_dir_all(gemini.parent().unwrap()).unwrap();
    std::fs::write(
        &gemini,
        serde_json::to_string_pretty(&serde_json::json!({
            "mcpServers": {
                "footnote": {
                    "command": r"C:\Bin\Footnote.EXE",
                    "args": ["--db", "C:\\state\\footnote.db", "mcp"]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let skill = dir.path().join(".gemini/config/skills/remember/SKILL.md");
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    let custom_skill = format!("{REMEMBER_PREFIX}\nCustom user note.\n");
    std::fs::write(&skill, &custom_skill).unwrap();

    uninstall_memory_in(dir.path(), false).unwrap();

    let gemini_after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&gemini).unwrap()).unwrap();
    assert!(
        gemini_after["mcpServers"].get("footnote").is_none(),
        "{gemini_after}"
    );

    assert!(!skill.exists(), "SKILL.md should be removed");
    let backup_path = skill.with_file_name("SKILL.md.footnote-backup");
    assert_eq!(std::fs::read_to_string(&backup_path).unwrap(), custom_skill);
}

#[cfg(feature = "memory")]
#[test]
fn uninstall_memory_preserves_edited_agy_skill_when_backup_exists() {
    let dir = tempfile::tempdir().unwrap();
    let skill = dir.path().join(".gemini/config/skills/remember/SKILL.md");
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    let stale_backup = skill.with_file_name("SKILL.md.footnote-backup");
    std::fs::write(&stale_backup, "stale prior backup\n").unwrap();
    let edited_skill = format!("{REMEMBER_PREFIX}\nUser additions after install.\n");
    std::fs::write(&skill, &edited_skill).unwrap();

    uninstall_memory_in(dir.path(), false).unwrap();

    assert!(!skill.exists(), "SKILL.md should be removed");
    assert_eq!(
        std::fs::read_to_string(&stale_backup).unwrap(),
        "stale prior backup\n"
    );
    let fresh_backup = skill.with_file_name("SKILL.md.footnote-backup.1");
    assert_eq!(
        std::fs::read_to_string(&fresh_backup).unwrap(),
        edited_skill
    );
}
