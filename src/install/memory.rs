//! Agent memory MCP server and hook installer, uninstaller, and registration status.
#[cfg(feature = "memory")]
use anyhow::{Context, Result, bail};
#[cfg(feature = "memory")]
use footnote_core::portable;
use serde_json::{Value, json};
#[cfg(feature = "memory")]
use std::path::{Path, PathBuf};

#[cfg(feature = "memory")]
use super::io::{
    add_hooks, add_server, append_block, append_once, backup, backup_fresh, changed_while_updating,
    codex_server, edit_text, file_stamp, merge_json, replace_atomically, try_edit_text,
};
#[cfg(feature = "memory")]
use super::lean::{
    LEAN_SERVER, add_agy_hooks, add_memory_tool_hooks, agy_lean_command, agy_lean_desired,
};
#[cfg(feature = "memory")]
use super::quoting::{checked, quoted, shell_word, without_toml_table};
#[cfg(feature = "memory")]
use super::{SERVER, antigravity_config_dirs, claude_profiles, home};

pub(super) fn agy_mcp_entry(entry: &Value) -> Value {
    let mut out = entry.clone();
    if let Some(obj) = out.as_object_mut() {
        let mut tools = serde_json::Map::new();
        tools.insert("footnote_recall".to_string(), json!({"eager": true}));
        #[cfg(feature = "code")]
        tools.insert("footnote_code".to_string(), json!({"eager": true}));
        obj.insert("tools".to_string(), Value::Object(tools));
    }
    out
}

pub(super) const MEMORY_SERVER: &str = "footnote-memory";
#[cfg(feature = "memory")]
pub(super) fn is_memory_hook(command: &str) -> bool {
    if command.contains("memory_hook.py") {
        return true; // migrate the installed Python hook in place
    }
    fn exe_name(exe: &str) -> Option<&str> {
        exe.trim()
            .trim_matches(['\'', '"'])
            .rsplit(['/', '\\'])
            .next()
    }
    fn is_exe(exe: &str, stem: &str) -> bool {
        exe_name(exe).is_some_and(|n| {
            n.eq_ignore_ascii_case(stem) || n.eq_ignore_ascii_case(&format!("{stem}.exe"))
        })
    }
    command.trim().strip_suffix(" hook").is_some_and(|exe| {
        // The Docker daemon's hook (scripts/docker-agents.*): `<docker> exec -i <container> footnote hook`. Counted as
        // ours so install replaces it instead of adding a second memory hook, and uninstall removes it.
        if let Some((docker, rest)) = exe.split_once(" exec -i ") {
            let mut it = rest.split_whitespace();
            if it.next().is_some() && it.next() == Some("footnote") && it.next().is_none() {
                return is_exe(docker, "docker");
            }
        }
        is_exe(exe, "footnote")
    })
}

#[cfg(feature = "memory")]
fn has_dsh_marker(text: &str, marker: &str) -> bool {
    let m = marker.trim_end_matches(['\r', '\n']);
    text.split('\n')
        .any(|raw| raw.strip_suffix('\r').unwrap_or(raw) == m)
}

#[cfg(feature = "memory")]
pub(super) fn find_dsh_block(text: &str, marker: &str, tail: &str) -> Option<(usize, usize)> {
    fn strip_eol(raw: &str) -> &str {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        line.strip_suffix('\r').unwrap_or(line)
    }
    fn parse_quoted_prefix(s: &str) -> Option<&str> {
        let mut chars = s.char_indices();
        if chars.next()?.1 != '"' {
            return None;
        }
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => return Some(&s[i + 1..]),
                '\\' => match chars.next()?.1 {
                    '"' | '\\' | 'n' | 'r' | 't' => {}
                    'u' => {
                        for _ in 0..4 {
                            if !chars.next()?.1.is_ascii_hexdigit() {
                                return None;
                            }
                        }
                    }
                    _ => return None,
                },
                c if c.is_control()
                    || matches!(c, '\u{2028}' | '\u{2029}' | '\u{fffe}' | '\u{ffff}') =>
                {
                    return None;
                }
                _ => {}
            }
        }
        None
    }
    fn is_quoted_scalar(s: &str) -> bool {
        parse_quoted_prefix(s) == Some("")
    }

    let m = marker.trim_end_matches(['\r', '\n']);
    let t = tail.trim_end_matches(['\r', '\n']);
    let hooks_id = format!("    - id: {MEMORY_SERVER}-hooks");
    let mcp_id = format!("    - id: {MEMORY_SERVER}-mcp");
    let mcp_server = format!("        serverName: {MEMORY_SERVER}");
    let tail_line = format!("        {t}");
    let mut lines = text.split_inclusive('\n');
    let mut offset = 0usize;
    let start = loop {
        let raw = lines.next()?;
        let line_start = offset;
        offset += raw.len();
        if strip_eol(raw) == m {
            break line_start;
        }
    };
    let mut next_line = || {
        let raw = lines.next()?;
        offset += raw.len();
        Some(strip_eol(raw))
    };
    if next_line()? != "- insert:"
        || next_line()? != hooks_id
        || next_line()? != "      name: \"@deepseek-ai/dsh-hooks-claude-code\""
        || next_line()? != "      config:"
        || !next_line()?
            .strip_prefix("        configPath: ")
            .is_some_and(is_quoted_scalar)
        || next_line()? != mcp_id
        || next_line()? != "      name: \"@deepseek-ai/dsh-mcp-client\""
        || next_line()? != "      config:"
        || next_line()? != "        transport: stdio"
        || next_line()? != mcp_server
        || !next_line()?
            .strip_prefix("        command: ")
            .is_some_and(is_quoted_scalar)
        || next_line()?
            .strip_prefix("        args: [\"--db\", ")
            .and_then(parse_quoted_prefix)
            != Some(", \"mcp\"]")
        || next_line()? != "        env: {}"
        || !next_line()?
            .strip_prefix("        cwd: ")
            .is_some_and(is_quoted_scalar)
        || next_line()? != "        toolCallTimeoutMs: 60000"
        || next_line()? != "        closeTimeoutMs: 5000"
        || next_line()? != "        expandTemplates: false"
        || next_line()? != tail_line
    {
        return None;
    }
    let end = offset;
    for next_raw in lines {
        let next = strip_eol(next_raw);
        let trimmed = next.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if next.len() > trimmed.len() {
            return None;
        }
        break;
    }
    Some((start, end))
}

#[cfg(feature = "memory")]
pub(super) fn upsert_dsh_block(
    path: &Path,
    marker: &str,
    tail: &str,
    block: &str,
    dry_run: bool,
) -> Result<&'static str> {
    if !path.exists() {
        return append_once(path, marker.trim_end_matches(['\r', '\n']), block, dry_run);
    }
    let stamp = file_stamp(path);
    let existing =
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    #[cfg(test)]
    super::io::replace_hook("after-read", path)?;
    if let Some((start, end)) = find_dsh_block(&existing, marker, tail) {
        if existing[start..end].replace("\r\n", "\n") == block.replace("\r\n", "\n") {
            return Ok("already registered");
        }
        if !dry_run {
            backup(path)?;
            let updated = format!("{}{block}{}", &existing[..start], &existing[end..]);
            replace_atomically(path, &stamp, updated)?;
        }
        return Ok("registered");
    }
    if has_dsh_marker(&existing, marker) {
        bail!(
            "{} has an incomplete Footnote block (missing `{}`); remove or repair it and re-run install",
            path.display(),
            tail.trim()
        );
    }
    append_block(path, &stamp, existing, block, dry_run)
}

#[cfg(feature = "memory")]
pub(super) fn resolved_memory_db(state: &Path) -> Result<PathBuf> {
    let db = crate::status::memory_db(state)?;
    if db.as_os_str().is_empty() {
        Ok(state.join("memory.db"))
    } else {
        Ok(db)
    }
}

/// The DeepSeek Harness profile patch (`cordis.patch.yml`): the hooks bridge and the memory MCP client.
#[cfg(feature = "memory")]
pub(super) fn dsh_block(hooks: &Path, exe: &Path, db: &Path, home: &Path) -> Result<String> {
    Ok(format!(
        "# Footnote agent memory (footnote install --memory)\n- insert:\n    - id: {MEMORY_SERVER}-hooks\n      name: \"@deepseek-ai/dsh-hooks-claude-code\"\n      config:\n        configPath: {}\n    - id: {MEMORY_SERVER}-mcp\n      name: \"@deepseek-ai/dsh-mcp-client\"\n      config:\n        transport: stdio\n        serverName: {MEMORY_SERVER}\n        command: {}\n        args: [\"--db\", {}, \"mcp\"]\n        env: {{}}\n        cwd: {}\n        toolCallTimeoutMs: 60000\n        closeTimeoutMs: 5000\n        expandTemplates: false\n        failOnStartupError: false\n",
        quoted(&checked(hooks)?),
        quoted(&checked(exe)?),
        quoted(&checked(db)?),
        quoted(&checked(home)?)
    ))
}

/// Claude-format tool hooks for Claude Code and DeepSeek Harness's bridge: edits, shell and issue creation before the
/// call; edits, shell and Antigravity's `run_command` after it.
#[cfg(feature = "memory")]
pub(super) static CLAUDE_PRE_MATCHER: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| {
        crate::run::join_tool_matcher(&[
            crate::run::CLAUDE_EDIT_TOOLS,
            crate::run::AGY_EDIT_TOOLS,
            &["Bash", ".*create_issue$"],
        ])
    });
/// Web tools whose result comes from outside this machine, as Claude Code, Grok and DeepSeek Harness name them.
#[cfg(feature = "memory")]
const WEB_TOOLS: &[&str] = &["WebFetch", "WebSearch", "web_fetch", "web_search"];

/// Footnote's own MCP servers, as a tool name continues after `mcp__`. Their tools never run the post-tool hook.
#[cfg(feature = "memory")]
const OWN_MCP: &[&str] = &["footnote__", "footnote-memory__", "footnote_memory__"];

/// A regex for any text that does not start with one of `words`, written without lookaround, which Codex's matcher
/// does not have.
#[cfg(feature = "memory")]
fn not_starting(words: &[&str]) -> String {
    let mut rest = std::collections::BTreeMap::<char, Vec<&str>>::new();
    for word in words {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            rest.entry(first).or_default().push(chars.as_str());
        }
    }
    let class: String = rest
        .keys()
        .map(|&c| {
            if c == '-' {
                "\\-".into()
            } else {
                c.to_string()
            }
        })
        .collect();
    let mut alternatives = vec![format!("[^{class}]")];
    for (first, after) in &rest {
        if !after.iter().any(|a| a.is_empty()) {
            alternatives.push(format!("{first}{}", not_starting(after)));
        }
    }
    format!("(?:{})", alternatives.join("|"))
}

/// Every MCP tool but Footnote's own, as Claude Code and Codex name them.
#[cfg(feature = "memory")]
fn external_mcp() -> String {
    format!("^mcp__{}", not_starting(OWN_MCP))
}

/// Edits and shell, plus the web and external MCP tools whose reads the hook records when they finish (#988). The
/// names are anchored: once a matcher holds a regex, a bare `Write` would also match `TodoWrite`.
#[cfg(feature = "memory")]
fn claude_post_matcher(shells: &[&str]) -> String {
    let names = crate::run::join_tool_matcher(&[
        crate::run::CLAUDE_EDIT_TOOLS,
        crate::run::AGY_EDIT_TOOLS,
        shells,
        WEB_TOOLS,
    ]);
    format!("^({names})$|{}", external_mcp())
}

#[cfg(feature = "memory")]
pub(super) static CLAUDE_POST_MATCHER: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| claude_post_matcher(&["Bash", "run_command", "PowerShell"]));
/// DeepSeek Harness's bridge passes its own tool names, whose shells are lower case.
#[cfg(feature = "memory")]
pub(super) static DSH_POST_MATCHER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    claude_post_matcher(&["Bash", "run_command", "PowerShell", "bash", "pwsh", "shell"])
});
/// Codex's tool hooks before the call.
#[cfg(feature = "memory")]
pub(super) static CODEX_MATCHER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    crate::run::join_tool_matcher(&[crate::run::CLAUDE_EDIT_TOOLS, &["Bash"]])
});
/// After the call, external MCP tools too. Codex runs its hosted web search without any hook.
#[cfg(feature = "memory")]
pub(super) static CODEX_POST_MATCHER: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| format!("{}|{}", CODEX_MATCHER.as_str(), external_mcp()));
/// Antigravity names an eagerly loaded MCP tool `mcp_<server>_<tool>` and reaches the others through `call_mcp_tool`.
#[cfg(feature = "memory")]
pub(super) static AGY_POST_MATCHER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let names = crate::run::join_tool_matcher(&[
        crate::run::AGY_EDIT_TOOLS,
        &[
            "run_command",
            "search_web",
            "read_url_content",
            "browser_navigate",
            "browser_subagent",
            "call_mcp_tool",
            "read_resource",
        ],
    ]);
    let own = [
        "footnote_footnote_",
        "footnote-memory_footnote_",
        "footnote_memory_footnote_",
    ];
    format!("{names}|^mcp_{}.*", not_starting(&own))
});

/// The same three events everywhere: pack at start, recall per prompt, and at Stop the request that makes the agent save
/// its memories.
#[cfg(feature = "memory")]
pub(super) const MEMORY_EVENTS: [(&str, u64); 3] =
    [("SessionStart", 15), ("UserPromptSubmit", 10), ("Stop", 5)];
/// The end-of-session event (Claude Code, and `codex exec` since 0.180.0). No model turn follows it, so it is
/// registered only for the opt-in observer (`memory.observer`, #1276); uninstall removes it with the others.
#[cfg(feature = "memory")]
const OBSERVER_EVENTS: [(&str, u64); 1] = [("SessionEnd", 5)];

/// Register [`OBSERVER_EVENTS`] when the observer is on in the settings of `state`; otherwise leave the file alone.
#[cfg(feature = "memory")]
fn add_observer_hook(
    state: &Path,
    path: &Path,
    command: &str,
    status: &'static str,
    dry_run: bool,
) -> Result<&'static str> {
    if !footnote_core::config::policy_bool_switch(state, "memory.observer", false) {
        return Ok(status);
    }
    let observer = add_hooks(path, &OBSERVER_EVENTS, command, dry_run)?;
    Ok(either_registered(status, observer))
}

/// The /remember text is the save request itself: the agent writes its memories with the footnote_remember tool.
/// Uninstall finds it by [`REMEMBER_PREFIX`], its first words.
#[cfg(feature = "memory")]
pub(super) const REMEMBER: &str = "Footnote memory: save what is worth remembering from this conversation with the footnote_remember tool (MCP server footnote-memory). Each memory is one self-contained sentence with absolute dates. kind: preference (how the user likes to work), fact (a decision, convention or date), fix (a problem, its cause and the fix) or session (what was achieved, what is left). scope: this project's repository name in lower case by default (anything about this project, including project preferences; its name on its git remote, else its folder name); \"user\" only when it would still hold in an unrelated project; \"personal\" only for private-life data (owner-only, waits for review). observed_at: today's date. Skip what is already remembered or readable in the code. Then confirm in one short line.\n";
#[cfg(feature = "memory")]
pub(super) const REMEMBER_PREFIX: &str = "Footnote memory: save what is worth remembering";

/// First and last line of the block `install --memory` puts in DeepSeek Harness's profile patch.
#[cfg(feature = "memory")]
pub(super) const DSH_MARKER: &str = "# Footnote agent memory (footnote install --memory)\n";
#[cfg(feature = "memory")]
pub(super) const DSH_TAIL: &str = "failOnStartupError: false\n";

/// The tool hooks a Claude-format hooks file gets, and whether the agent has a `PostToolUseFailure` event.
#[cfg(feature = "memory")]
pub(super) struct ToolMatchers {
    pub(super) pre: &'static str,
    pub(super) post: &'static str,
    pub(super) failure_event: bool,
}

#[cfg(feature = "memory")]
pub(super) fn claude_matchers() -> ToolMatchers {
    ToolMatchers {
        pre: CLAUDE_PRE_MATCHER.as_str(),
        post: CLAUDE_POST_MATCHER.as_str(),
        failure_event: true,
    }
}

/// How an agent lists its MCP servers.
#[cfg(feature = "memory")]
pub(super) enum McpFile {
    /// `mcpServers` in a JSON file.
    Json,
    /// `mcpServers` in Antigravity's `mcp_config.json`, with its eager tools.
    AntigravityJson,
    /// `[mcp_servers.<name>]` in a TOML file (Codex, Grok).
    Toml,
    /// The block in DeepSeek Harness's profile patch, which also points its hooks bridge at the hooks file.
    DeepSeekPatch,
}

/// How an agent runs the memory hook.
#[cfg(feature = "memory")]
pub(super) enum HookFile {
    /// Claude-format `hooks` in a settings file other tools share.
    Claude(ToolMatchers),
    /// Claude-format `hooks` in a file Footnote owns alone (DeepSeek Harness's bridge); uninstall deletes it.
    Bridge(ToolMatchers),
    /// Antigravity's `hooks.json`.
    Antigravity,
    /// Another agent's hooks file, which this agent also reads (Grok reads Claude Code's); that agent writes it.
    Shared,
}

/// Where an agent finds the /remember text.
#[cfg(feature = "memory")]
pub(super) enum RememberFile {
    /// A Markdown command or prompt file.
    Command,
    /// Antigravity's `skills/remember/SKILL.md`.
    AntigravitySkill,
}

/// Local transcript layout used for read-only 7-day hook coverage audits (#1253).
#[cfg(feature = "memory")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SessionLayout {
    /// `<projects>/<project-slug>/<uuid>.jsonl[.zstd]` (depth 2, skips `subagents/`).
    ClaudeProjects,
    /// `<sessions>/<year>/<month>/<day>/rollout-...-<uuid>.jsonl[.zstd]` (newest day dirs first).
    CodexSessions,
}

/// One agent's Memory layout. Install, uninstall and `footnote status` all read [`memory_agents`], so an agent's files
/// are described in one place.
#[cfg(feature = "memory")]
pub(super) struct MemoryAgent {
    name: String,
    /// The agent is on this machine; `footnote status` lists only these.
    detected: bool,
    /// `install --memory` writes this agent's files (DeepSeek Harness waits for its profile patch).
    installable: bool,
    mcp: (McpFile, PathBuf),
    hooks: (HookFile, PathBuf),
    remember: Option<(RememberFile, PathBuf)>,
    /// Codex sessions, read to tell when Codex skipped an untrusted hook (#573).
    trust_sessions: Option<PathBuf>,
    /// Local session transcript root and layout for read-only 7-day hook coverage checks (#1253).
    coverage_sessions: Option<(SessionLayout, PathBuf)>,
}

/// Every agent Memory knows, in install order. Profiles and Antigravity folders are expanded from what is on disk.
#[cfg(feature = "memory")]
pub(super) fn memory_agents(home: &Path) -> Vec<MemoryAgent> {
    let claude_like = |name: String, dir: &Path, mcp: PathBuf, detected: bool| MemoryAgent {
        name,
        detected,
        installable: detected,
        mcp: (McpFile::Json, mcp),
        hooks: (
            HookFile::Claude(claude_matchers()),
            dir.join("settings.json"),
        ),
        remember: Some((
            RememberFile::Command,
            dir.join("commands").join("remember.md"),
        )),
        trust_sessions: None,
        coverage_sessions: Some((SessionLayout::ClaudeProjects, dir.join("projects"))),
    };
    let claude = home.join(".claude");
    let mut agents = vec![claude_like(
        "claude-code".into(),
        &claude,
        home.join(".claude.json"),
        claude.exists(),
    )];
    for (name, dir) in claude_profiles(home) {
        agents.push(claude_like(name, &dir, dir.join(".claude.json"), true));
    }
    // Grok lists only its own config.toml servers; same TOML keys as Codex. Its hooks come from ~/.claude/settings.json.
    let grok = home.join(".grok");
    agents.push(MemoryAgent {
        name: "grok".into(),
        detected: grok.exists(),
        installable: grok.exists(),
        mcp: (McpFile::Toml, grok.join("config.toml")),
        hooks: (HookFile::Shared, claude.join("settings.json")),
        remember: None,
        trust_sessions: None,
        coverage_sessions: None,
    });
    let codex = home.join(".codex");
    agents.push(MemoryAgent {
        name: "codex".into(),
        detected: codex.exists(),
        installable: codex.exists(),
        mcp: (McpFile::Toml, codex.join("config.toml")),
        hooks: (
            HookFile::Claude(ToolMatchers {
                pre: CODEX_MATCHER.as_str(),
                post: CODEX_POST_MATCHER.as_str(),
                failure_event: false,
            }),
            codex.join("hooks.json"),
        ),
        remember: Some((
            RememberFile::Command,
            codex.join("prompts").join("remember.md"),
        )),
        trust_sessions: Some(codex.join("sessions")),
        coverage_sessions: Some((SessionLayout::CodexSessions, codex.join("sessions"))),
    });
    // DeepSeek Harness: its Claude Code hooks bridge runs a dedicated hooks file (not all of Claude's hooks), and an
    // mcp-client entry serves the memory database. The bridge package itself (@deepseek-ai/dsh-hooks-claude-code,
    // pinned to the app's version) is installed with DeepSeek's plugin manager.
    let patch = home.join(".dsh/profiles/desktop/cordis.patch.yml");
    agents.push(MemoryAgent {
        name: "deepseek-harness".into(),
        detected: home.join(".dsh").exists(),
        installable: patch.exists(),
        mcp: (McpFile::DeepSeekPatch, patch),
        hooks: (
            HookFile::Bridge(ToolMatchers {
                post: DSH_POST_MATCHER.as_str(),
                ..claude_matchers()
            }),
            home.join(".dsh").join("footnote-memory-hooks.json"),
        ),
        remember: None,
        trust_sessions: None,
        coverage_sessions: None,
    });
    let mut agy_dirs: Vec<(String, PathBuf, bool)> = antigravity_config_dirs(home)
        .into_iter()
        .map(|(name, cfg)| (name, cfg, true))
        .collect();
    if agy_dirs.is_empty() {
        // Not detected, but listed so uninstall still cleans the standard folder.
        agy_dirs.push(("antigravity".into(), home.join(".gemini/config"), false));
    }
    for (name, cfg, detected) in agy_dirs {
        agents.push(MemoryAgent {
            name,
            detected,
            installable: detected,
            mcp: (McpFile::AntigravityJson, cfg.join("mcp_config.json")),
            hooks: (HookFile::Antigravity, cfg.join("hooks.json")),
            remember: Some((
                RememberFile::AntigravitySkill,
                cfg.join("skills/remember/SKILL.md"),
            )),
            trust_sessions: None,
            coverage_sessions: None,
        });
    }
    agents
}

/// The agent that reads `agent`'s hooks file as its own (Grok for Claude Code). Both are installed through `agent`.
#[cfg(feature = "memory")]
pub(super) fn hooks_sharer<'a>(
    agents: &'a [MemoryAgent],
    agent: &MemoryAgent,
) -> Option<&'a MemoryAgent> {
    if matches!(agent.hooks.0, HookFile::Shared) {
        return None;
    }
    agents
        .iter()
        .find(|other| matches!(other.hooks.0, HookFile::Shared) && other.hooks.1 == agent.hooks.1)
}

/// Two writes to one file report as one row: "registered" when either changed it.
#[cfg(feature = "memory")]
pub(super) fn either_registered(first: &'static str, second: &'static str) -> &'static str {
    if first == "registered" || second == "registered" {
        "registered"
    } else {
        first
    }
}

/// The memory hook on the three events plus the tool hooks, in one Claude-format hooks file.
#[cfg(feature = "memory")]
pub(super) fn add_claude_memory_hooks(
    path: &Path,
    command: &str,
    matchers: &ToolMatchers,
    dry_run: bool,
) -> Result<&'static str> {
    let events = add_hooks(path, &MEMORY_EVENTS, command, dry_run)?;
    let tools = add_memory_tool_hooks(
        path,
        command,
        matchers.failure_event,
        matchers.pre,
        matchers.post,
        dry_run,
    )?;
    Ok(either_registered(events, tools))
}

/// What `install --memory` writes into every agent's files.
#[cfg(feature = "memory")]
pub(super) struct MemoryInstall<'a> {
    home: &'a Path,
    exe: &'a Path,
    db: &'a Path,
    entry: &'a Value,
    command: &'a str,
    dry_run: bool,
}

#[cfg(feature = "memory")]
pub(super) type ReportRow<'r> =
    dyn FnMut(&str, &str, &Path, Result<&'static str>) -> Result<()> + 'r;

/// Register Memory in one agent's files: MCP server, hooks, then /remember. `with_mcp` is false when only the agent
/// sharing these hooks was selected.
#[cfg(feature = "memory")]
pub(super) fn install_memory_agent(
    ctx: &MemoryInstall,
    agent: &MemoryAgent,
    label: &str,
    with_mcp: bool,
    add: &mut ReportRow,
) -> Result<()> {
    let dry_run = ctx.dry_run;
    let (mcp_file, mcp) = (&agent.mcp.0, agent.mcp.1.as_path());
    if with_mcp {
        let mcp_status = match mcp_file {
            McpFile::Json => Some(add_server(mcp, MEMORY_SERVER, ctx.entry, dry_run)),
            McpFile::AntigravityJson => Some(add_server(
                mcp,
                MEMORY_SERVER,
                &agy_mcp_entry(ctx.entry),
                dry_run,
            )),
            McpFile::Toml => Some(codex_server(mcp, MEMORY_SERVER, ctx.db, dry_run)),
            McpFile::DeepSeekPatch => None, // after the hooks file it points at
        };
        if let Some(status) = mcp_status {
            add(label, "mcp server", mcp, status)?;
        }
    }
    let (hook_file, hooks) = (&agent.hooks.0, agent.hooks.1.as_path());
    match hook_file {
        HookFile::Claude(m) => add(
            label,
            "hooks",
            hooks,
            add_claude_memory_hooks(hooks, ctx.command, m, dry_run).and_then(|status| {
                let state = crate::state::state_dir()?;
                add_observer_hook(&state, hooks, ctx.command, status, dry_run)
            }),
        )?,
        // The DeepSeek bridge drops SessionEnd.
        HookFile::Bridge(m) => add(
            label,
            "hooks",
            hooks,
            add_claude_memory_hooks(hooks, ctx.command, m, dry_run),
        )?,
        HookFile::Antigravity => add(
            label,
            "hooks",
            hooks,
            add_agy_hooks(hooks, ctx.command, dry_run),
        )?,
        HookFile::Shared => {}
    }
    if with_mcp && matches!(mcp_file, McpFile::DeepSeekPatch) {
        let block = dsh_block(hooks, ctx.exe, ctx.db, ctx.home)?;
        add(
            label,
            "hooks bridge + mcp server",
            mcp,
            upsert_dsh_block(mcp, DSH_MARKER, DSH_TAIL, &block, dry_run),
        )?;
    }
    if let Some((file, path)) = &agent.remember {
        let text = match file {
            RememberFile::Command => REMEMBER.to_string(),
            RememberFile::AntigravitySkill => format!(
                "---\nname: remember\ndescription: >-\n  Save important preferences, project decisions, fixes and session summaries\n  from this conversation into Footnote Memory using footnote_remember.\n---\n\n{REMEMBER}"
            ),
        };
        add(
            label,
            "/remember",
            path,
            append_once(path, "Footnote", &text, dry_run),
        )?;
    }
    Ok(())
}

/// `install --memory`: one agent memory database for every detected agent, its MCP server, the memory hook and a
/// /remember command. Claude Code's files also serve Grok, which reads ~/.claude.json and ~/.claude/settings.json.
#[cfg(feature = "memory")]
pub fn memory(dry_run: bool, selected: Option<&str>) -> Result<Value> {
    let home = home()?;
    let state = crate::state::state_dir()?;
    memory_in(&home, &state, dry_run, selected)
}

#[cfg(feature = "memory")]
pub(super) fn memory_in(
    home: &Path,
    state: &Path,
    dry_run: bool,
    selected: Option<&str>,
) -> Result<Value> {
    if let Some(name) = selected {
        let agents = memory_registrations_in(home, Some(state))?;
        let matches = agents
            .as_array()
            .into_iter()
            .flatten()
            .filter(|agent| agent["agent"] == name)
            .count();
        anyhow::ensure!(matches == 1, "unknown or ambiguous Memory agent: {name}");
    }
    let wants = |name: &str| selected.is_none_or(|target| target == name);
    let db = resolved_memory_db(state)?;
    let exe = std::env::current_exe().context("locate this executable")?;
    for path in [&exe, &db] {
        checked(path)?; // before any agent file is touched
    }
    checked(home)?;
    let mut warnings = Vec::new();
    let command = format!("{} hook", shell_word(&exe, &mut warnings)?);
    let entry = json!({"command": portable(&exe), "args": ["--db", portable(&db), "mcp"]});
    let mut report: Vec<Value> = Vec::new();
    let mut add =
        |agent: &str, what: &str, path: &Path, status: Result<&'static str>| -> Result<()> {
            report.push(
                json!({"agent": agent, "what": what, "path": portable(path), "status": status?}),
            );
            Ok(())
        };

    if !dry_run {
        crate::state::ensure_private_dir(state)?;
        if !db.exists() && crate::app::personal_dir(&db).is_none() {
            drop(crate::app::open(&db, true)?); // empty memory database, so read tools work before the first memory
        }
    }
    let settings = state.join("memory.json");
    footnote_core::no_links(&settings)?;
    let defaults = json!({"footnote": portable(&exe), "db": portable(&db)});
    let status = merge_json(&settings, dry_run, |root| {
        let mut changed = false;
        for (k, v) in defaults.as_object().into_iter().flatten() {
            if root.get(k).is_none_or(Value::is_null) {
                root.insert(k.clone(), v.clone());
                changed = true;
            }
        }
        Ok(changed)
    })?;
    if selected.is_none() {
        add("all", "settings", &settings, Ok(status))?;
    }

    let ctx = MemoryInstall {
        home,
        exe: &exe,
        db: &db,
        entry: &entry,
        command: &command,
        dry_run,
    };
    let agents = memory_agents(home);
    let mut errors: Vec<Value> = Vec::new();
    for agent in &agents {
        let name = agent.name.as_str();
        let (run, default_label, with_mcp) = match hooks_sharer(&agents, agent) {
            Some(other) => (
                (agent.detected && wants(name)) || (other.detected && wants(&other.name)),
                match (agent.detected, other.detected) {
                    (true, true) => format!("{name} + {}", other.name),
                    (true, false) => name.to_string(),
                    _ => format!("{} (through Claude Code files)", other.name),
                },
                selected != Some(other.name.as_str()),
            ),
            None => (
                wants(name) && (agent.installable || selected == Some(name)),
                name.to_string(),
                true,
            ),
        };
        if run {
            let label = selected.unwrap_or(&default_label);
            if let Err(e) = install_memory_agent(&ctx, agent, label, with_mcp, &mut add) {
                errors.push(json!({"agent": label, "error": format!("{e:#}")}));
            }
        }
    }
    let mut out = json!({
        "dry_run": dry_run,
        "memory_db": portable(&db),
        "hook": command,
        "targets": report,
        "warnings": warnings,
        "note": if selected.is_some() { "restart the selected agent to load the hooks" } else {
            "restart each agent to load the hooks; Grok asks once to trust a folder before it runs hooks. The agent writes memories through MCP; hooks and embeddings run in Rust without Python."
        },
    });
    if !errors.is_empty() {
        out["errors"] = json!(errors);
    }
    Ok(out)
}

#[cfg(feature = "memory")]
pub(super) fn remove_memory_server(path: &Path, dry_run: bool) -> Result<&'static str> {
    if !path.exists() {
        return Ok("not present");
    }
    merge_json(path, dry_run, |root| {
        Ok(root
            .get_mut("mcpServers")
            .and_then(Value::as_object_mut)
            .is_some_and(|s| s.remove(MEMORY_SERVER).is_some()))
    })
}

#[cfg(feature = "memory")]
pub(super) fn remove_memory_hooks(path: &Path, dry_run: bool) -> Result<&'static str> {
    if !path.exists() {
        return Ok("not present");
    }
    merge_json(path, dry_run, |root| {
        let mut changed = false;
        if let Some(events) = root.get_mut("hooks").and_then(Value::as_object_mut) {
            for list in events.values_mut().filter_map(Value::as_array_mut) {
                for group in list.iter_mut() {
                    if let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                        let before = hooks.len();
                        hooks.retain(|h| !h["command"].as_str().is_some_and(is_memory_hook));
                        changed |= hooks.len() != before;
                    }
                }
                list.retain(|g| g["hooks"].as_array().is_none_or(|h| !h.is_empty()));
            }
            events.retain(|_, list| list.as_array().is_none_or(|l| !l.is_empty()));
        }
        Ok(changed)
    })
}

/// Remove what `install_memory_agent` wrote to one agent's files, in the same order.
#[cfg(feature = "memory")]
pub(super) fn uninstall_memory_agent(
    agent: &MemoryAgent,
    label: &str,
    dry_run: bool,
    add: &mut ReportRow,
) -> Result<()> {
    let (mcp_file, mcp) = (&agent.mcp.0, agent.mcp.1.as_path());
    match mcp_file {
        McpFile::Json | McpFile::AntigravityJson => {
            add(label, "mcp server", mcp, remove_memory_server(mcp, dry_run))?
        }
        McpFile::Toml => {
            let status = try_edit_text(mcp, dry_run, |t| without_toml_table(t, MEMORY_SERVER));
            add(label, "mcp server", mcp, status)?;
        }
        McpFile::DeepSeekPatch => {}
    }
    let (hook_file, hooks) = (&agent.hooks.0, agent.hooks.1.as_path());
    match hook_file {
        HookFile::Claude(_) => add(label, "hooks", hooks, remove_memory_hooks(hooks, dry_run))?,
        // The bridge's hooks file is ours alone.
        HookFile::Bridge(_) => {
            let status = edit_text(hooks, dry_run, |_| Some(String::new()));
            add(label, "hooks", hooks, status)?;
        }
        HookFile::Antigravity => {
            let status = if !hooks.exists() {
                Ok("not present")
            } else {
                merge_json(hooks, dry_run, |root| {
                    let mut changed = root.remove(MEMORY_SERVER).is_some();
                    if changed && let Some(lean_cmd) = agy_lean_command(root) {
                        let full = agy_lean_desired(&lean_cmd, false);
                        if root.get(LEAN_SERVER) != Some(&full) {
                            root.insert(LEAN_SERVER.to_string(), full);
                            changed = true;
                        }
                    }
                    Ok(changed)
                })
            };
            add(label, "hooks", hooks, status)?;
        }
        HookFile::Shared => {}
    }
    if matches!(mcp_file, McpFile::DeepSeekPatch) {
        // The patch holds the one block install appended.
        let status = try_edit_text(mcp, dry_run, |text| {
            if let Some((start, end)) = find_dsh_block(text, DSH_MARKER, DSH_TAIL) {
                return Ok(Some(format!("{}{}", &text[..start], &text[end..])));
            }
            if has_dsh_marker(text, DSH_MARKER) {
                bail!(
                    "{} has an incomplete Footnote block (missing `{}`); remove or repair it and re-run uninstall",
                    mcp.display(),
                    DSH_TAIL.trim()
                );
            }
            Ok(None)
        });
        add(label, "hooks bridge + mcp server", mcp, status)?;
    }
    if let Some((file, path)) = &agent.remember {
        let status = match file {
            // The /remember command is one paragraph appended by install, starting with REMEMBER_PREFIX.
            RememberFile::Command => edit_text(path, dry_run, |text| {
                let kept: String = text
                    .split_inclusive('\n')
                    .filter(|l| !l.starts_with(REMEMBER_PREFIX))
                    .collect();
                (kept.len() != text.len()).then_some(kept)
            }),
            RememberFile::AntigravitySkill => {
                let stamp = file_stamp(path);
                match std::fs::read_to_string(path) {
                    Ok(text) if text.contains(REMEMBER_PREFIX) => {
                        if !dry_run {
                            backup_fresh(path, &stamp)?;
                            if file_stamp(path) != stamp {
                                return Err(changed_while_updating(path));
                            }
                            std::fs::remove_file(path)
                                .with_context(|| format!("remove {}", path.display()))?;
                        }
                        Ok(if dry_run { "would remove" } else { "removed" })
                    }
                    Ok(_) => Ok("not found"),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok("not present"),
                    Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
                }
            }
        };
        add(label, "/remember", path, status)?;
    }
    Ok(())
}

/// `footnote uninstall --memory`: remove what `install --memory` added to every agent. Memories and settings stay.
#[cfg(feature = "memory")]
pub fn uninstall_memory(dry_run: bool) -> Result<Value> {
    uninstall_memory_in(&home()?, dry_run)
}

#[cfg(feature = "memory")]
pub(super) fn uninstall_memory_in(home: &Path, dry_run: bool) -> Result<Value> {
    let mut report: Vec<Value> = Vec::new();
    let mut add =
        |agent: &str, what: &str, path: &Path, status: Result<&'static str>| -> Result<()> {
            let status = match status? {
                "registered" => "removed",
                "already registered" => "not present",
                s => s,
            };
            report.push(
                json!({"agent": agent, "what": what, "path": portable(path), "status": status}),
            );
            Ok(())
        };

    let agents = memory_agents(home);
    // Antigravity's rows come after the retired Gemini CLI's, as they always have.
    let (antigravity, others): (Vec<&MemoryAgent>, Vec<&MemoryAgent>) = agents
        .iter()
        .partition(|agent| matches!(agent.hooks.0, HookFile::Antigravity));
    for agent in others {
        let label = match hooks_sharer(&agents, agent) {
            Some(other) if agent.detected || other.detected => {
                format!("{} + {}", agent.name, other.name)
            }
            Some(_) => continue,
            None => agent.name.clone(),
        };
        uninstall_memory_agent(agent, &label, dry_run, &mut add)?;
    }
    // Uninstall compatibility for one release after retiring Gemini CLI (#563).
    let gemini = home.join(".gemini/settings.json");
    add(
        "gemini-cli",
        "mcp server",
        &gemini,
        remove_memory_server(&gemini, dry_run),
    )?;
    let corpus_status = if gemini.exists() {
        merge_json(&gemini, dry_run, |root| {
            let Some(servers) = root.get_mut("mcpServers").and_then(Value::as_object_mut) else {
                return Ok(false);
            };
            let ours = servers.get(SERVER).is_some_and(|entry| {
                let executable = entry["command"]
                    .as_str()
                    .and_then(|command| command.rsplit(['/', '\\']).next());
                executable.is_some_and(|n| {
                    n.eq_ignore_ascii_case("footnote") || n.eq_ignore_ascii_case("footnote.exe")
                }) && entry["args"].as_array().is_some_and(|args| {
                    args.len() == 3 && args[0] == "--db" && args[1].is_string() && args[2] == "mcp"
                })
            });
            Ok(ours && servers.remove(SERVER).is_some())
        })?
    } else {
        "not present"
    };
    add(
        "gemini-cli",
        "corpus mcp server",
        &gemini,
        Ok(corpus_status),
    )?;
    add(
        "gemini-cli",
        "hooks",
        &gemini,
        remove_memory_hooks(&gemini, dry_run),
    )?;
    for agent in antigravity {
        uninstall_memory_agent(agent, &agent.name, dry_run, &mut add)?;
    }
    Ok(json!({
        "dry_run": dry_run,
        "targets": report,
        "kept": "your memories (memory.db) and settings (memory.json) in the Footnote state folder",
        "note": "restart each agent to unload the hooks; `footnote install --memory` puts everything back",
    }))
}

#[cfg(feature = "memory")]
pub(super) fn mtime_nanos(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

#[cfg(feature = "memory")]
pub(super) fn cached_config_check(path: &Path, kind: u8, check: impl FnOnce(&str) -> bool) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    type ConfigCheckCache = HashMap<(PathBuf, u8), (u64, u128, bool)>;
    static CACHE: OnceLock<Mutex<ConfigCheckCache>> = OnceLock::new();

    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let len = meta.len();
    let mtime_ns = mtime_nanos(&meta);
    let key = (path.to_path_buf(), kind);
    if mtime_ns != 0
        && let Ok(guard) = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock()
        && let Some(&(c_len, c_mtime, cached)) = guard.get(&key)
        && c_len == len
        && c_mtime == mtime_ns
    {
        return cached;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let result = check(&text);
    if mtime_ns != 0
        && let Ok(mut guard) = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock()
    {
        if guard.len() > 256 {
            guard.clear();
        }
        guard.insert(key, (len, mtime_ns, result));
    }
    result
}

/// #573: Codex runs a hook only once the user has trusted it, and skips an untrusted one without a word. Footnote's hook
/// leaves `<state>/memory-hook/<session>.json` in every session it runs in, and a Codex session file is named
/// `rollout-<time>-<session>.jsonl`, so the newest Codex session of the last two weeks without that file means the hooks
/// did not run. A session younger than a minute is skipped: its hook may still be starting.
#[cfg(all(test, feature = "memory"))]
pub(super) fn codex_hooks_untrusted(sessions: &Path, state: &Path) -> bool {
    codex_hooks_untrusted_with_budget(sessions, state, &mut ScanBudget::default())
}

#[cfg(feature = "memory")]
fn codex_hooks_untrusted_with_budget(
    sessions: &Path,
    state: &Path,
    budget: &mut ScanBudget,
) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    type CodexDayCache = HashMap<PathBuf, (u128, Option<PathBuf>)>;
    static DAY_CACHE: OnceLock<Mutex<CodexDayCache>> = OnceLock::new();

    if !is_real_dir(sessions) {
        return false;
    }
    let Some(hook_dir) = validated_hook_dir(state) else {
        return false;
    };

    let mut newest = |dir: &Path| -> Option<PathBuf> {
        if !is_real_dir(dir) {
            return None;
        }
        let mut best: Option<(std::ffi::OsString, PathBuf)> = None;
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            if !budget.take_entry() {
                break;
            }
            let name = entry.file_name();
            if best.as_ref().is_none_or(|(b, _)| name > *b) {
                let path = entry.path();
                if is_real_dir(&path) {
                    best = Some((name, path));
                }
            }
        }
        best.map(|(_, p)| p)
    };
    // sessions/<year>/<month>/<day>/rollout-...jsonl; each level's names sort by date.
    let Some(day) = newest(sessions)
        .and_then(|y| newest(&y))
        .and_then(|m| newest(&m))
    else {
        return false;
    };
    let day_mtime_ns = std::fs::symlink_metadata(&day)
        .ok()
        .filter(|m| !footnote_core::is_link_meta(m) && m.file_type().is_dir())
        .map(|m| mtime_nanos(&m))
        .unwrap_or(0);
    let cached_path = if day_mtime_ns != 0
        && let Ok(guard) = DAY_CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock()
        && let Some((c_mtime, path)) = guard.get(&day)
        && *c_mtime == day_mtime_ns
    {
        Some(path.clone())
    } else {
        None
    };
    let newest_path = match cached_path {
        Some(p) => p,
        None => {
            if !budget.take_dir() {
                return false;
            }
            let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
            let mut complete = true;
            for entry in std::fs::read_dir(&day).into_iter().flatten().flatten() {
                if !budget.take_entry() {
                    complete = false;
                    break;
                }
                let path = entry.path();
                if path.extension().is_none_or(|x| x != "jsonl") {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if footnote_core::is_link_meta(&meta) || !meta.file_type().is_file() {
                    continue;
                }
                let Ok(modified) = meta.modified() else {
                    continue;
                };
                if best.as_ref().is_none_or(|(b, _)| modified > *b) {
                    best = Some((modified, path));
                }
            }
            if !complete {
                return false;
            }
            let p = best.map(|(_, p)| p);
            if day_mtime_ns != 0
                && let Ok(mut guard) = DAY_CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock()
            {
                if guard.len() > 64 {
                    guard.clear();
                }
                guard.insert(day, (day_mtime_ns, p.clone()));
            }
            p
        }
    };
    let Some(path) = newest_path else {
        return false;
    };
    let Ok(Ok(meta)) = footnote_core::no_links_leaf_meta(&path) else {
        return false;
    };
    if footnote_core::is_link_meta(&meta) || !meta.file_type().is_file() {
        return false;
    }
    let Some(age) = meta.modified().ok().and_then(|t| t.elapsed().ok()) else {
        return false;
    };
    if age < std::time::Duration::from_secs(60) || age > std::time::Duration::from_secs(14 * 86_400)
    {
        return false;
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some(session) = stem.get(stem.len().saturating_sub(36)..) else {
        return false;
    };
    matches!(hook_state(&hook_dir, session), HookState::Missing)
}

/// Whether the memory hook in `text` still has another post-tool matcher than this version installs, so it would
/// record an external read late (#988). `events` is where the file keeps its hook events.
#[cfg(feature = "memory")]
fn post_matcher_outdated(text: &str, events: &str, want: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok_and(|v| {
        !v[events]["PostToolUse"].as_array().is_some_and(|groups| {
            groups.iter().any(|g| {
                g["matcher"] == want
                    && g["hooks"].as_array().is_some_and(|h| {
                        h.iter()
                            .any(|h| h["command"].as_str().is_some_and(is_memory_hook))
                    })
            })
        })
    })
}

/// Read-only 7-day transcript-vs-hook-state coverage bounds (#1253).
#[cfg(feature = "memory")]
const HOOK_COVERAGE_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(30 * 60);
#[cfg(feature = "memory")]
const HOOK_COVERAGE_WINDOW_DAYS: u64 = 7;
#[cfg(feature = "memory")]
const HOOK_COVERAGE_MAX_AGE: std::time::Duration =
    std::time::Duration::from_secs(HOOK_COVERAGE_WINDOW_DAYS * 86_400);
/// Hard bounds so `footnote status --memory` stays fast even with hundreds of session files.
#[cfg(feature = "memory")]
const HOOK_COVERAGE_MAX_DIRS: usize = 64;
#[cfg(feature = "memory")]
const HOOK_COVERAGE_MAX_ENTRIES: usize = 1024;
#[cfg(feature = "memory")]
const HOOK_COVERAGE_MAX_SESSIONS: usize = 256;

#[cfg(feature = "memory")]
#[derive(Clone, Copy, Debug)]
struct ScanBudget {
    dirs_remaining: usize,
    entries_remaining: usize,
    sessions_remaining: usize,
}

#[cfg(feature = "memory")]
impl Default for ScanBudget {
    fn default() -> Self {
        Self {
            dirs_remaining: HOOK_COVERAGE_MAX_DIRS,
            entries_remaining: HOOK_COVERAGE_MAX_ENTRIES,
            sessions_remaining: HOOK_COVERAGE_MAX_SESSIONS,
        }
    }
}

#[cfg(feature = "memory")]
impl ScanBudget {
    fn take_entry(&mut self) -> bool {
        if self.entries_remaining == 0 {
            return false;
        }
        self.entries_remaining -= 1;
        true
    }

    fn take_dir(&mut self) -> bool {
        if self.dirs_remaining == 0 {
            return false;
        }
        self.dirs_remaining -= 1;
        true
    }

    fn take_session(&mut self) -> bool {
        if self.sessions_remaining == 0 {
            return false;
        }
        self.sessions_remaining -= 1;
        true
    }
}

#[cfg(feature = "memory")]
enum HookState {
    Recorded,
    Missing,
    Inaccessible,
}

#[cfg(feature = "memory")]
fn is_real_dir(path: &Path) -> bool {
    matches!(
        footnote_core::no_links_leaf_meta(path),
        Ok(Ok(ref m)) if !footnote_core::is_link_meta(m) && m.file_type().is_dir()
    )
}

#[cfg(feature = "memory")]
fn validated_hook_dir(state: &Path) -> Option<PathBuf> {
    let hook_dir = state.join("memory-hook");
    match footnote_core::no_links_leaf_meta(&hook_dir) {
        Ok(Ok(ref m)) if !footnote_core::is_link_meta(m) && m.file_type().is_dir() => {
            Some(hook_dir)
        }
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Some(hook_dir),
        _ => None,
    }
}

#[cfg(feature = "memory")]
fn hook_state(hook_dir: &Path, session_id: &str) -> HookState {
    let path = hook_dir.join(format!("{session_id}.json"));
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if !footnote_core::is_link_meta(&meta) && meta.file_type().is_file() => {
            HookState::Recorded
        }
        // Symlinks, junctions, directories, or special files at the state path are not valid recordings.
        Ok(_) => HookState::Missing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => HookState::Missing,
        Err(_) => HookState::Inaccessible,
    }
}

#[cfg(feature = "memory")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct HookCoverage {
    pub(super) recorded: usize,
    pub(super) missed: usize,
    pub(super) truncated: bool,
}

#[cfg(feature = "memory")]
impl HookCoverage {
    fn total(self) -> usize {
        self.recorded + self.missed
    }

    fn silent_drop(self) -> bool {
        !self.truncated && self.total() > 0 && self.recorded == 0
    }

    fn to_json(self) -> Value {
        let mut out = json!({
            "window_days": HOOK_COVERAGE_WINDOW_DAYS,
            "recorded": self.recorded,
            "missed": self.missed,
            "total": self.total(),
            "silent_drop": self.silent_drop(),
        });
        if self.truncated {
            out["truncated"] = json!(true);
        }
        out
    }
}

#[cfg(feature = "memory")]
fn session_id_from_transcript_name(layout: SessionLayout, name: &str) -> Option<&str> {
    let stem = name
        .strip_suffix(".jsonl.zstd")
        .or_else(|| name.strip_suffix(".jsonl"))?;
    let id = match layout {
        SessionLayout::ClaudeProjects => stem,
        SessionLayout::CodexSessions => {
            if stem.len() == 36 {
                stem
            } else {
                let tail = stem.get(stem.len().saturating_sub(36)..)?;
                if stem.as_bytes().get(stem.len().saturating_sub(37)).copied() != Some(b'-') {
                    return None;
                }
                tail
            }
        }
    };
    crate::session_context::valid_session(id).then_some(id)
}

#[cfg(feature = "memory")]
fn sorted_subdirs_desc(dir: &Path, budget: &mut ScanBudget, truncated: &mut bool) -> Vec<PathBuf> {
    if !is_real_dir(dir) {
        return Vec::new();
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        *truncated = true;
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in rd.flatten() {
        if !budget.take_entry() {
            *truncated = true;
            break;
        }
        let path = entry.path();
        if std::fs::symlink_metadata(&path)
            .is_ok_and(|m| !footnote_core::is_link_meta(&m) && m.file_type().is_dir())
        {
            dirs.push(path);
        }
    }
    dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    dirs
}

#[cfg(feature = "memory")]
fn collect_codex_day_dirs(
    sessions: &Path,
    budget: &mut ScanBudget,
    truncated: &mut bool,
) -> Vec<PathBuf> {
    let mut days = Vec::new();
    for year in sorted_subdirs_desc(sessions, budget, truncated) {
        for month in sorted_subdirs_desc(&year, budget, truncated) {
            for day in sorted_subdirs_desc(&month, budget, truncated) {
                if !budget.take_dir() {
                    *truncated = true;
                    return days;
                }
                days.push(day);
            }
            if budget.entries_remaining == 0 {
                *truncated = true;
                return days;
            }
        }
        if budget.entries_remaining == 0 {
            *truncated = true;
            return days;
        }
    }
    days
}

/// Read-only 7-day transcript-vs-hook-state coverage audit (#1253). Uses bounded directory traversal plus
/// filename and mtime checks only — never opens or parses transcript bodies.
#[cfg(feature = "memory")]
fn hook_coverage_with_budget(
    layout: SessionLayout,
    sessions: &Path,
    state: &Path,
    budget: &mut ScanBudget,
) -> Option<HookCoverage> {
    hook_coverage_at_with_budget(
        layout,
        sessions,
        state,
        std::time::SystemTime::now(),
        budget,
    )
}

#[cfg(feature = "memory")]
#[cfg_attr(not(test), allow(dead_code))]
fn hook_coverage_at(
    layout: SessionLayout,
    sessions: &Path,
    state: &Path,
    now: std::time::SystemTime,
) -> Option<HookCoverage> {
    hook_coverage_at_with_budget(layout, sessions, state, now, &mut ScanBudget::default())
}

#[cfg(feature = "memory")]
fn hook_coverage_at_with_budget(
    layout: SessionLayout,
    sessions: &Path,
    state: &Path,
    now: std::time::SystemTime,
    budget: &mut ScanBudget,
) -> Option<HookCoverage> {
    if !is_real_dir(sessions) {
        return None;
    }
    let hook_dir = validated_hook_dir(state)?;
    let mut cov = HookCoverage::default();
    let leaf_dirs = match layout {
        SessionLayout::ClaudeProjects => {
            let mut dirs = sorted_subdirs_desc(sessions, budget, &mut cov.truncated);
            if dirs.len() > budget.dirs_remaining {
                dirs.truncate(budget.dirs_remaining);
                cov.truncated = true;
            }
            budget.dirs_remaining -= dirs.len();
            dirs
        }
        SessionLayout::CodexSessions => {
            collect_codex_day_dirs(sessions, budget, &mut cov.truncated)
        }
    };
    let mut seen_ids = std::collections::HashSet::new();
    'dirs: for dir in leaf_dirs {
        if !is_real_dir(&dir) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            cov.truncated = true;
            continue;
        };
        for entry in rd.flatten() {
            if !budget.take_entry() {
                cov.truncated = true;
                break 'dirs;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if footnote_core::is_link_meta(&meta) || !meta.file_type().is_file() {
                continue;
            }
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let Some(session_id) = session_id_from_transcript_name(layout, name) else {
                continue;
            };
            let Some(age) = meta
                .modified()
                .ok()
                .and_then(|t| now.duration_since(t).ok())
            else {
                continue;
            };
            if age < HOOK_COVERAGE_MIN_AGE || age > HOOK_COVERAGE_MAX_AGE {
                continue;
            }
            if !seen_ids.insert(session_id.to_string()) {
                continue;
            }
            if !budget.take_session() {
                cov.truncated = true;
                break 'dirs;
            }
            match hook_state(&hook_dir, session_id) {
                HookState::Recorded => cov.recorded += 1,
                HookState::Missing => cov.missed += 1,
                HookState::Inaccessible => cov.truncated = true,
            }
        }
    }
    Some(cov)
}

/// Where Footnote Memory is registered, read-only (`footnote status`).
#[cfg(feature = "memory")]
pub fn memory_registrations() -> Result<Value> {
    let home = home()?;
    let state = crate::state::state_dir().ok();
    memory_registrations_in(&home, state.as_deref())
}

#[cfg(feature = "memory")]
pub(super) fn memory_registrations_in(home: &Path, state: Option<&Path>) -> Result<Value> {
    let has_server = |p: &Path| {
        cached_config_check(p, 0, |text| {
            text.contains(MEMORY_SERVER)
                && serde_json::from_str::<Value>(text)
                    .ok()
                    .is_some_and(|v| v["mcpServers"].get(MEMORY_SERVER).is_some())
        })
    };
    let has_hooks = |p: &Path| {
        cached_config_check(p, 1, |text| {
            (text.contains(" hook") || text.contains("memory_hook.py"))
                && serde_json::from_str::<Value>(text).ok().is_some_and(|v| {
                    v["hooks"].as_object().is_some_and(|events| {
                        events
                            .values()
                            .filter_map(Value::as_array)
                            .flatten()
                            .any(|g| {
                                g["hooks"].as_array().is_some_and(|h| {
                                    h.iter()
                                        .any(|h| h["command"].as_str().is_some_and(is_memory_hook))
                                })
                            })
                    })
                })
        })
    };
    let has_agy_hooks = |p: &Path| {
        cached_config_check(p, 2, |text| {
            text.contains(MEMORY_SERVER)
                && serde_json::from_str::<Value>(text).ok().is_some_and(|v| {
                    v.get(MEMORY_SERVER).is_some_and(|spec| {
                        spec.get("enabled").and_then(Value::as_bool) != Some(false)
                            && ["SessionStart", "PreInvocation", "Stop"].iter().any(|ev| {
                                spec[ev].as_array().is_some_and(|list| {
                                    list.iter()
                                        .any(|h| h["command"].as_str().is_some_and(is_memory_hook))
                                })
                            })
                    })
                })
        })
    };
    let agents = memory_agents(home);
    let mut rows: Vec<&MemoryAgent> = agents.iter().filter(|agent| agent.detected).collect();
    // `footnote status` has always listed Codex before Grok, the reverse of install's order.
    let position = |rows: &[&MemoryAgent], name: &str| rows.iter().position(|a| a.name == name);
    if let (Some(grok), Some(codex)) = (position(&rows, "grok"), position(&rows, "codex")) {
        rows.swap(grok, codex);
    }
    // With Memory off the hook writes nothing, so missing state files prove nothing.
    let memory_enabled =
        state.is_some_and(|s| footnote_core::config::policy_bool_switch(s, "memory.enabled", true));
    let mut out = Vec::new();
    let mut scan_budget = ScanBudget::default();
    for agent in rows {
        let (mcp_file, mcp) = (&agent.mcp.0, agent.mcp.1.as_path());
        let mcp_server = match mcp_file {
            McpFile::Json | McpFile::AntigravityJson => has_server(mcp),
            McpFile::Toml => cached_config_check(mcp, 3, |t| {
                t.contains(&format!("[mcp_servers.{MEMORY_SERVER}]"))
            }),
            McpFile::DeepSeekPatch => {
                cached_config_check(mcp, 4, |t| t.contains(&format!("id: {MEMORY_SERVER}-mcp")))
            }
        };
        let (hook_file, hooks_path) = (&agent.hooks.0, agent.hooks.1.as_path());
        let hooks = match hook_file {
            HookFile::Antigravity => has_agy_hooks(hooks_path),
            _ => has_hooks(hooks_path),
        };
        let mut row = json!({"agent": agent.name, "mcp_server": mcp_server, "hooks": hooks});
        let (events, want) = match hook_file {
            HookFile::Claude(m) | HookFile::Bridge(m) => ("hooks", m.post),
            HookFile::Shared => ("hooks", CLAUDE_POST_MATCHER.as_str()),
            HookFile::Antigravity => (MEMORY_SERVER, AGY_POST_MATCHER.as_str()),
        };
        if hooks
            && cached_config_check(hooks_path, 5, |text| {
                post_matcher_outdated(text, events, want)
            })
        {
            row["hooks_outdated"] = json!(true);
            row["fix"] = json!("footnote install --memory");
        }
        if let Some(sessions) = &agent.trust_sessions {
            let untrusted = hooks
                && memory_enabled
                && state.is_some_and(|s| {
                    codex_hooks_untrusted_with_budget(sessions, s, &mut scan_budget)
                });
            row["hooks_untrusted"] = json!(untrusted);
        }
        if hooks
            && memory_enabled
            && let Some(s) = state
            && let Some((layout, sessions)) = &agent.coverage_sessions
            && let Some(coverage) =
                hook_coverage_with_budget(*layout, sessions, s, &mut scan_budget)
        {
            row["hook_coverage"] = coverage.to_json();
        }
        out.push(row);
    }
    Ok(json!(out))
}

#[cfg(all(test, feature = "memory"))]
#[allow(clippy::unwrap_used)]
mod coverage_tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn touch_with_age(path: &Path, now: SystemTime, age: Duration) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}").unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(now - age)
            .unwrap();
    }

    fn uuid(n: u16) -> String {
        format!("01a2075e-7a4f-7c51-827d-3ce45c28{n:04x}")
    }

    #[test]
    fn claude_coverage_audits_healthy_and_silent_drop_and_excludes_edges() {
        let t = tempfile::tempdir().unwrap();
        let projects = t.path().join(".claude/projects");
        let state = t.path().join("state");
        let hook_dir = state.join("memory-hook");
        std::fs::create_dir_all(&hook_dir).unwrap();
        let now = SystemTime::now();

        let id_ok = uuid(1);
        let id_miss = uuid(2);
        let id_young = uuid(3);
        let id_old = uuid(4);
        let id_subagent = uuid(5);
        // Eligible: 2 hours ago
        touch_with_age(
            &projects.join(format!("repo-a/{id_ok}.jsonl")),
            now,
            Duration::from_secs(2 * 3600),
        );
        touch_with_age(
            &projects.join(format!("repo-b/{id_miss}.jsonl")),
            now,
            Duration::from_secs(3 * 3600),
        );
        // In-progress (< 30 min): excluded
        touch_with_age(
            &projects.join(format!("repo-a/{id_young}.jsonl")),
            now,
            Duration::from_secs(10 * 60),
        );
        // Old (> 7 days): excluded
        touch_with_age(
            &projects.join(format!("repo-a/{id_old}.jsonl")),
            now,
            Duration::from_secs(8 * 86_400),
        );
        // Subagent transcript (depth > 2): excluded
        touch_with_age(
            &projects.join(format!("repo-a/{id_ok}/subagents/{id_subagent}.jsonl")),
            now,
            Duration::from_secs(2 * 3600),
        );
        // Non-UUID file: excluded
        touch_with_age(
            &projects.join("repo-a/notes.jsonl"),
            now,
            Duration::from_secs(2 * 3600),
        );

        // Silent drop: neither eligible session has hook state.
        let drop_cov = hook_coverage_at(SessionLayout::ClaudeProjects, &projects, &state, now)
            .expect("coverage");
        assert_eq!(drop_cov.recorded, 0);
        assert_eq!(drop_cov.missed, 2);
        assert_eq!(drop_cov.total(), 2);
        assert!(drop_cov.silent_drop());
        assert!(!drop_cov.truncated);

        // Partial coverage: one recorded, one missed -> not a silent (zero-run) drop.
        std::fs::write(hook_dir.join(format!("{id_ok}.json")), "{}").unwrap();
        let partial = hook_coverage_at(SessionLayout::ClaudeProjects, &projects, &state, now)
            .expect("coverage");
        assert_eq!(partial.recorded, 1);
        assert_eq!(partial.missed, 1);
        assert!(!partial.silent_drop());

        // Healthy coverage: all eligible recorded.
        std::fs::write(hook_dir.join(format!("{id_miss}.json")), "{}").unwrap();
        let healthy = hook_coverage_at(SessionLayout::ClaudeProjects, &projects, &state, now)
            .expect("coverage");
        assert_eq!(healthy.recorded, 2);
        assert_eq!(healthy.missed, 0);
        assert!(!healthy.silent_drop());
        assert_eq!(healthy.to_json()["window_days"], 7);
    }

    #[test]
    fn codex_coverage_checks_rollout_files_and_skips_in_progress_and_old() {
        let t = tempfile::tempdir().unwrap();
        let sessions = t.path().join(".codex/sessions");
        let state = t.path().join("state");
        let hook_dir = state.join("memory-hook");
        std::fs::create_dir_all(&hook_dir).unwrap();
        let now = SystemTime::now();

        let id_miss = uuid(10);
        let id_young = uuid(11);
        let id_old = uuid(12);
        touch_with_age(
            &sessions.join(format!(
                "2026/12/27/rollout-2026-12-27T10-00-00-{id_miss}.jsonl"
            )),
            now,
            Duration::from_secs(4 * 3600),
        );
        touch_with_age(
            &sessions.join(format!(
                "2026/12/28/rollout-2026-12-28T10-00-00-{id_young}.jsonl"
            )),
            now,
            Duration::from_secs(5 * 60),
        );
        touch_with_age(
            &sessions.join(format!(
                "2026/12/15/rollout-2026-12-15T10-00-00-{id_old}.jsonl"
            )),
            now,
            Duration::from_secs(9 * 86_400),
        );

        let drop_cov = hook_coverage_at(SessionLayout::CodexSessions, &sessions, &state, now)
            .expect("coverage");
        assert_eq!(drop_cov.recorded, 0);
        assert_eq!(drop_cov.missed, 1);
        assert!(drop_cov.silent_drop());

        std::fs::write(hook_dir.join(format!("{id_miss}.json")), "{}").unwrap();
        let healthy = hook_coverage_at(SessionLayout::CodexSessions, &sessions, &state, now)
            .expect("coverage");
        assert_eq!(healthy.recorded, 1);
        assert_eq!(healthy.missed, 0);
        assert!(!healthy.silent_drop());
    }

    #[test]
    fn coverage_is_bounded_on_many_session_files() {
        let t = tempfile::tempdir().unwrap();
        let projects = t.path().join(".claude/projects");
        let state = t.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let now = SystemTime::now();
        let repo = projects.join("many");
        std::fs::create_dir_all(&repo).unwrap();
        for i in 0..(HOOK_COVERAGE_MAX_SESSIONS + 20) {
            let p = repo.join(format!("{}.jsonl", uuid(i as u16)));
            touch_with_age(&p, now, Duration::from_secs(3600));
        }
        let cov = hook_coverage_at(SessionLayout::ClaudeProjects, &projects, &state, now)
            .expect("coverage");
        assert_eq!(cov.total(), HOOK_COVERAGE_MAX_SESSIONS);
        assert!(cov.truncated);
        assert_eq!(cov.to_json()["truncated"], true);
    }

    #[test]
    fn memory_registrations_skips_coverage_and_untrusted_when_memory_disabled() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let state = t.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let now = SystemTime::now();

        // Install synthetic hook entries recognized by `is_memory_hook`.
        let claude_settings = home.join(".claude/settings.json");
        std::fs::create_dir_all(claude_settings.parent().unwrap()).unwrap();
        std::fs::write(
            &claude_settings,
            json!({
                "hooks": {
                    "SessionStart": [{ "hooks": [{ "command": "footnote hook" }] }]
                }
            })
            .to_string(),
        )
        .unwrap();
        let codex_hooks = home.join(".codex/hooks.json");
        std::fs::create_dir_all(codex_hooks.parent().unwrap()).unwrap();
        std::fs::write(
            &codex_hooks,
            json!({
                "hooks": {
                    "SessionStart": [{ "hooks": [{ "command": "footnote hook" }] }]
                }
            })
            .to_string(),
        )
        .unwrap();

        touch_with_age(
            &home.join(format!(".claude/projects/demo/{}.jsonl", uuid(21))),
            now,
            Duration::from_secs(2 * 3600),
        );
        touch_with_age(
            &home.join(format!(
                ".codex/sessions/2026/12/28/rollout-2026-12-28T09-00-00-{}.jsonl",
                uuid(22)
            )),
            now,
            Duration::from_secs(2 * 3600),
        );

        // With Memory disabled, neither silent drop nor hooks_untrusted fires.
        std::fs::write(state.join("memory.json"), r#"{"enabled":false}"#).unwrap();
        let off = memory_registrations_in(&home, Some(&state)).unwrap();
        for row in off.as_array().unwrap() {
            assert!(row.get("hook_coverage").is_none(), "{row}");
            if row["agent"] == "codex" {
                assert_eq!(row["hooks_untrusted"], false, "{row}");
            }
        }

        // With Memory enabled, both Claude Code and Codex report silent drop and Codex preserves hooks_untrusted.
        std::fs::write(state.join("memory.json"), r#"{"enabled":true}"#).unwrap();
        let on = memory_registrations_in(&home, Some(&state)).unwrap();
        let rows = on.as_array().unwrap();
        let claude = rows.iter().find(|r| r["agent"] == "claude-code").unwrap();
        assert_eq!(claude["hook_coverage"]["silent_drop"], true, "{claude}");
        assert_eq!(claude["hook_coverage"]["missed"], 1, "{claude}");
        assert_eq!(claude["hook_coverage"]["recorded"], 0, "{claude}");
        let codex = rows.iter().find(|r| r["agent"] == "codex").unwrap();
        assert_eq!(codex["hooks_untrusted"], true, "{codex}");
        assert_eq!(codex["hook_coverage"]["silent_drop"], true, "{codex}");
        assert_eq!(codex["hook_coverage"]["missed"], 1, "{codex}");
    }

    #[cfg(unix)]
    fn link_dir(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn link_dir(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_dir(target, link)
    }

    #[cfg(unix)]
    fn link_file(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn link_file(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(target, link)
    }

    #[test]
    fn coverage_edges_future_exact_boundaries_and_duplicates() {
        let t = tempfile::tempdir().unwrap();
        let projects = t.path().join(".claude/projects");
        let state = t.path().join("state");
        std::fs::create_dir_all(state.join("memory-hook")).unwrap();
        let now = SystemTime::now();

        let id_future = uuid(100);
        let id_exact_min = uuid(101);
        let id_just_under_min = uuid(102);
        let id_exact_max = uuid(103);
        let id_just_over_max = uuid(104);
        let id_dup = uuid(105);

        let future_path = projects.join(format!("repo-a/{id_future}.jsonl"));
        std::fs::create_dir_all(future_path.parent().unwrap()).unwrap();
        std::fs::write(&future_path, "{}").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&future_path)
            .unwrap()
            .set_modified(now + Duration::from_secs(600))
            .unwrap();

        touch_with_age(
            &projects.join(format!("repo-a/{id_exact_min}.jsonl")),
            now,
            HOOK_COVERAGE_MIN_AGE,
        );
        touch_with_age(
            &projects.join(format!("repo-a/{id_just_under_min}.jsonl")),
            now,
            HOOK_COVERAGE_MIN_AGE - Duration::from_secs(1),
        );
        touch_with_age(
            &projects.join(format!("repo-a/{id_exact_max}.jsonl")),
            now,
            HOOK_COVERAGE_MAX_AGE,
        );
        touch_with_age(
            &projects.join(format!("repo-a/{id_just_over_max}.jsonl")),
            now,
            HOOK_COVERAGE_MAX_AGE + Duration::from_secs(1),
        );
        // Same session ID in two project directories counts once.
        touch_with_age(
            &projects.join(format!("repo-a/{id_dup}.jsonl")),
            now,
            Duration::from_secs(2 * 3600),
        );
        touch_with_age(
            &projects.join(format!("repo-b/{id_dup}.jsonl")),
            now,
            Duration::from_secs(2 * 3600),
        );

        let cov = hook_coverage_at(SessionLayout::ClaudeProjects, &projects, &state, now)
            .expect("coverage");
        assert_eq!(cov.recorded, 0);
        assert_eq!(cov.missed, 3);
        assert_eq!(cov.total(), 3);
        assert!(cov.silent_drop());
    }

    #[test]
    fn coverage_rejects_symlinked_root_state_file_and_directory_state() {
        let t = tempfile::tempdir().unwrap();
        let real_projects = t.path().join("real-projects");
        let state = t.path().join("state");
        let hook_dir = state.join("memory-hook");
        std::fs::create_dir_all(&hook_dir).unwrap();
        let now = SystemTime::now();

        let id_dir = uuid(201);
        let id_link = uuid(202);
        touch_with_age(
            &real_projects.join(format!("repo-a/{id_dir}.jsonl")),
            now,
            Duration::from_secs(2 * 3600),
        );
        touch_with_age(
            &real_projects.join(format!("repo-a/{id_link}.jsonl")),
            now,
            Duration::from_secs(2 * 3600),
        );
        // Directory at state path must not count as recorded.
        std::fs::create_dir_all(hook_dir.join(format!("{id_dir}.json"))).unwrap();

        // Symlinked transcript root is rejected.
        let link_projects = t.path().join("link-projects");
        if link_dir(&real_projects, &link_projects).is_ok() {
            assert!(
                hook_coverage_at(SessionLayout::ClaudeProjects, &link_projects, &state, now)
                    .is_none()
            );
        }

        // Symlinked state dir is rejected.
        let link_state = t.path().join("link-state");
        if link_dir(&state, &link_state).is_ok() {
            assert!(
                hook_coverage_at(
                    SessionLayout::ClaudeProjects,
                    &real_projects,
                    &link_state,
                    now
                )
                .is_none()
            );
        }

        // Symlinked state file is rejected (not counted as recorded).
        let decoy = t.path().join("decoy.json");
        std::fs::write(&decoy, "{}").unwrap();
        let state_link = hook_dir.join(format!("{id_link}.json"));
        let _created_file_link = link_file(&decoy, &state_link).is_ok();

        let cov = hook_coverage_at(SessionLayout::ClaudeProjects, &real_projects, &state, now)
            .expect("coverage");
        assert_eq!(cov.recorded, 0);
        assert_eq!(cov.missed, 2);
    }

    #[test]
    fn truncated_all_miss_does_not_report_silent_drop() {
        let t = tempfile::tempdir().unwrap();
        let projects = t.path().join(".claude/projects");
        let state = t.path().join("state");
        std::fs::create_dir_all(state.join("memory-hook")).unwrap();
        let now = SystemTime::now();
        for i in 0..5 {
            touch_with_age(
                &projects.join(format!("repo/{}.jsonl", uuid(300 + i))),
                now,
                Duration::from_secs(2 * 3600),
            );
        }
        let mut budget = ScanBudget {
            dirs_remaining: 10,
            entries_remaining: 100,
            sessions_remaining: 2,
        };
        let cov = hook_coverage_at_with_budget(
            SessionLayout::ClaudeProjects,
            &projects,
            &state,
            now,
            &mut budget,
        )
        .expect("coverage");
        assert_eq!(cov.recorded, 0);
        assert_eq!(cov.missed, 2);
        assert!(cov.truncated);
        assert!(!cov.silent_drop());
        assert_eq!(cov.to_json()["silent_drop"], false);
        assert_eq!(cov.to_json()["truncated"], true);
    }

    #[test]
    fn shared_budget_bounds_multiple_profiles_and_codex_trust() {
        let t = tempfile::tempdir().unwrap();
        let claude = t.path().join(".claude/projects");
        let codex = t.path().join(".codex/sessions");
        let state = t.path().join("state");
        std::fs::create_dir_all(state.join("memory-hook")).unwrap();
        let now = SystemTime::now();

        for i in 0..3 {
            touch_with_age(
                &claude.join(format!("repo/{}.jsonl", uuid(400 + i))),
                now,
                Duration::from_secs(2 * 3600),
            );
        }
        for i in 0..3 {
            touch_with_age(
                &codex.join(format!(
                    "2026/12/27/rollout-2026-12-27T10-00-0{i}-{}.jsonl",
                    uuid(410 + i)
                )),
                now,
                Duration::from_secs(2 * 3600),
            );
        }

        let mut budget = ScanBudget {
            dirs_remaining: 10,
            entries_remaining: 100,
            sessions_remaining: 2,
        };
        let first = hook_coverage_at_with_budget(
            SessionLayout::ClaudeProjects,
            &claude,
            &state,
            now,
            &mut budget,
        )
        .expect("first");
        assert_eq!(first.total(), 2);
        assert!(first.truncated);
        assert!(!first.silent_drop());
        assert_eq!(budget.sessions_remaining, 0);

        let second = hook_coverage_at_with_budget(
            SessionLayout::CodexSessions,
            &codex,
            &state,
            now,
            &mut budget,
        )
        .expect("second");
        assert_eq!(second.total(), 0);
        assert!(second.truncated);
        assert!(!second.silent_drop());

        // Codex trust scan shares the remaining entry/dir budget.
        let mut tiny_budget = ScanBudget {
            dirs_remaining: 0,
            entries_remaining: 0,
            sessions_remaining: 0,
        };
        assert!(!codex_hooks_untrusted_with_budget(
            &codex,
            &state,
            &mut tiny_budget
        ));
    }
}

#[cfg(all(test, feature = "memory"))]
#[allow(clippy::unwrap_used)]
mod observer_hook_tests {
    use super::*;

    #[test]
    fn session_end_is_registered_only_with_the_observer_on_and_removed_by_uninstall() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let path = tmp.path().join("settings.json");
        let status = add_observer_hook(&state, &path, "footnote hook", "unchanged", false).unwrap();
        assert_eq!(status, "unchanged");
        assert!(!path.exists(), "off by default: the file is not touched");

        std::fs::write(state.join("memory.json"), r#"{"observer":true}"#).unwrap();
        let status = add_observer_hook(&state, &path, "footnote hook", "unchanged", false).unwrap();
        assert_eq!(status, "registered");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("SessionEnd"), "{text}");

        remove_memory_hooks(&path, false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("SessionEnd"), "{text}");
    }
}
