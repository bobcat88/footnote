//! `footnote usage`: tokens per day, agent and model, read from the agents' own session files on this computer (Claude Code
//! and Codex). Only counts are kept: no prompt or answer text is copied. Files are read incrementally: the new bytes since the
//! last run, with a guard that starts a file over when it was rewritten.
use serde_json::Value;

mod activity;
mod delta;
mod gain;
mod ledger;
mod missed;
mod parsers;
mod pricing;
mod report;
mod shell;
#[cfg(test)]
mod tests;
mod transcript;

pub use pricing::sync_prices;
pub use report::{gain, session, usage};

pub(crate) use delta::FileState;
pub(crate) use gain::lean_ledger;
pub(crate) use parsers::Parse;
#[cfg(test)]
pub(crate) use parsers::claude_line;
pub(crate) use report::par_map;
pub(crate) use report::{sessions, sources};
pub(crate) use shell::{
    REWRITE_SHELL_TOOLS, canonical_shell_tool, is_agy_event, is_rewrite_shell_tool,
    looks_like_agy_raw,
};
#[cfg(feature = "memory")]
pub(crate) use shell::{is_shell_tool, looks_like_agy_pre_tool_use};
#[cfg(test)]
pub(crate) use transcript::read_capped_line;
#[cfg(feature = "memory")]
pub(crate) use transcript::{MAX_LINE_BYTES, stream_transcript_tail_lines};
pub(crate) use transcript::{MAX_ZSTD_SESSION_BYTES, stream_transcript_lines, unwrap_agy_arg_str};

/// Append one Lean telemetry row to `<state>/usage/lean.jsonl`, unless `usage.lean_log` is off. Every writer goes through
/// here, so the log rotates to `lean.jsonl.old` past [`footnote_core::state::LOG_CAP`] whichever tool wrote last. Best effort.
pub(crate) fn append_lean_log(row: &Value) {
    let Ok(state) = crate::state::state_dir() else {
        return;
    };
    let on = footnote_core::config::product_settings(&state, "usage")
        .map_or(true, |v| v["lean_log"].as_bool().unwrap_or(true));
    if on {
        let _ = footnote_core::state::append_line_capped(
            &state.join("usage").join("lean.jsonl"),
            &row.to_string(),
            footnote_core::state::LOG_CAP,
        );
    }
}
