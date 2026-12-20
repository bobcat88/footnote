//! Canonical shell-tool classification and Antigravity event/raw-JSON detection.
//!
//! Lives under `src/usage/` so it is compiled unconditionally (including `--no-default-features`),
//! and is shared across `src/hook/*`, `src/run/hook.rs`, `src/skill_outcomes.rs`, and `src/usage/*`.

use serde_json::Value;

/// Canonical shell-execution tool names (lowercase) recognized across hooks and telemetry.
pub(crate) const SHELL_TOOLS: &[&str] = &[
    "bash",
    "powershell",
    "pwsh",
    "cmd",
    "run_terminal",
    "exec",
    "exec_command",
    "shell",
    "shell_command",
    "run_command",
    "run_shell_command",
    "command",
    "terminal",
];

/// Subset of [`SHELL_TOOLS`] rewritten by the `footnote run` PreToolUse hook.
pub(crate) const REWRITE_SHELL_TOOLS: &[&str] = &[
    "bash",
    "powershell",
    "shell",
    "run_command",
    "run_shell_command",
    "command",
    "terminal",
];

/// Top-level JSON keys that identify an Antigravity hook event payload.
pub(crate) const AGY_EVENT_KEYS: &[&str] = &[
    "conversationId",
    "toolCall",
    "workspacePaths",
    "continuationActive",
    "lastUserInput",
    "terminationReason",
];

/// Returns the canonical lowercase shell-tool name for `tool` when it is in [`SHELL_TOOLS`].
pub(crate) fn canonical_shell_tool(tool: &str) -> Option<&'static str> {
    SHELL_TOOLS
        .iter()
        .copied()
        .find(|known| tool.eq_ignore_ascii_case(known))
}

/// Returns `true` when `tool` is any recognized shell-execution tool (ASCII case-insensitive).
#[cfg(any(test, feature = "memory"))]
pub(crate) fn is_shell_tool(tool: &str) -> bool {
    canonical_shell_tool(tool).is_some()
}

/// Returns `true` when `tool` is a shell-execution tool rewritten by `footnote run`.
pub(crate) fn is_rewrite_shell_tool(tool: &str) -> bool {
    REWRITE_SHELL_TOOLS
        .iter()
        .any(|known| tool.eq_ignore_ascii_case(known))
}

/// Returns `true` when `tool` is a shell-execution tool emitted by `agent` in session transcripts.
pub(crate) fn is_agent_shell_tool(agent: &str, tool: &str) -> bool {
    let Some(name) = canonical_shell_tool(tool) else {
        return false;
    };
    match agent {
        "claude-code" => matches!(
            name,
            "bash" | "powershell" | "shell" | "run_command" | "terminal"
        ),
        "codex" => matches!(
            name,
            "exec" | "exec_command" | "shell" | "shell_command" | "bash" | "run_command"
        ),
        "antigravity" => matches!(name, "run_command" | "run_shell_command" | "bash" | "shell"),
        _ => false,
    }
}

/// Returns `true` when a parsed JSON hook event carries any Antigravity-specific top-level key.
pub(crate) fn is_agy_event(event: &Value) -> bool {
    AGY_EVENT_KEYS.iter().any(|key| event.get(*key).is_some())
}

/// Returns `true` when raw JSON text contains any Antigravity-specific event key.
pub(crate) fn raw_has_agy_key(raw: &str) -> bool {
    raw.contains("\"conversationId\"")
        || raw.contains("\"toolCall\"")
        || raw.contains("\"workspacePaths\"")
        || raw.contains("\"continuationActive\"")
        || raw.contains("\"lastUserInput\"")
        || raw.contains("\"terminationReason\"")
}

/// Returns `true` when `raw` looks like an Antigravity `PreToolUse` payload (even if malformed JSON).
#[cfg(any(test, feature = "memory"))]
pub(crate) fn looks_like_agy_pre_tool_use(raw: &str) -> bool {
    if let Ok(event) = serde_json::from_str::<Value>(raw)
        && event.is_object()
    {
        let event_name = event["hook_event_name"]
            .as_str()
            .or_else(|| event["hookEventName"].as_str())
            .unwrap_or("");
        return is_agy_event(&event) && event_name == "PreToolUse";
    }
    raw_has_agy_key(raw)
        && (raw.contains("\"PreToolUse\"")
            || (raw.contains("\"toolCall\"") && !raw.contains("\"toolResponse\"")))
}

/// Returns `true` when `raw` looks like any Antigravity hook event (used by the lean hook fast-path).
pub(crate) fn looks_like_agy_raw(raw: &str) -> bool {
    if let Ok(event) = serde_json::from_str::<Value>(raw)
        && event.is_object()
    {
        return is_agy_event(&event) || event.get("hookEventName").is_some();
    }
    raw_has_agy_key(raw) || raw.contains("\"hookEventName\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_and_agent_shell_tool_classification() {
        assert!(is_shell_tool("Bash"));
        assert!(is_shell_tool("POWERSHELL"));
        assert!(is_shell_tool("run_command"));
        assert!(is_shell_tool("run_shell_command"));
        assert!(is_shell_tool("exec_command"));
        assert!(!is_shell_tool("read_file"));
        assert!(!is_shell_tool(""));

        assert_eq!(canonical_shell_tool("Run_Command"), Some("run_command"));
        assert_eq!(canonical_shell_tool("edit_file"), None);

        assert!(is_rewrite_shell_tool("Bash"));
        assert!(is_rewrite_shell_tool("run_command"));
        assert!(!is_rewrite_shell_tool("exec_command"));

        assert!(is_agent_shell_tool("claude-code", "Bash"));
        assert!(!is_agent_shell_tool("claude-code", "exec_command"));
        assert!(is_agent_shell_tool("codex", "exec_command"));
        assert!(!is_agent_shell_tool("codex", "run_shell_command"));
        assert!(is_agent_shell_tool("antigravity", "run_shell_command"));
        assert!(!is_agent_shell_tool("antigravity", "terminal"));
        assert!(!is_agent_shell_tool("unknown", "bash"));
    }

    #[test]
    fn antigravity_event_and_raw_detection() {
        let agy_pre = json!({
            "conversationId": "c-1",
            "hookEventName": "PreToolUse",
            "toolCall": { "name": "run_command" }
        });
        assert!(is_agy_event(&agy_pre));
        assert!(looks_like_agy_pre_tool_use(&agy_pre.to_string()));
        assert!(looks_like_agy_raw(&agy_pre.to_string()));

        let claude_pre = json!({
            "session_id": "s-1",
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash"
        });
        assert!(!is_agy_event(&claude_pre));
        assert!(!looks_like_agy_pre_tool_use(&claude_pre.to_string()));
        assert!(!looks_like_agy_raw(&claude_pre.to_string()));

        let truncated_agy = r#"{"conversationId":"c-1","toolCall":{"name":"run_command""#;
        assert!(raw_has_agy_key(truncated_agy));
        assert!(looks_like_agy_pre_tool_use(truncated_agy));
        assert!(looks_like_agy_raw(truncated_agy));

        let agy_response = r#"{"toolCall":{"name":"run_command"},"toolResponse":{}}"#;
        assert!(!looks_like_agy_pre_tool_use(agy_response));
        assert!(looks_like_agy_raw(agy_response));

        let hook_event_only = json!({"hookEventName": "Stop"});
        assert!(!is_agy_event(&hook_event_only));
        assert!(looks_like_agy_raw(&hook_event_only.to_string()));
    }
}
