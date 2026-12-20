//! Re-exports of the split [`super::ledger`] and [`super::missed`] modules for existing callers and tests.
pub(super) use super::ledger::hook_decisions;
pub(crate) use super::ledger::lean_ledger;
#[cfg(test)]
pub(super) use super::ledger::lean_ledger_from_lines;
pub(super) use super::missed::missed_commands;
#[cfg(test)]
pub(super) use super::missed::{
    MISSED_INDEX_MAX_BYTES, MissedCall, MissedEvent, MissedFileState, missed_line_typed,
    missed_line_value, missed_with_sources, read_missed_index, scan_missed_line,
};
#[cfg(test)]
use serde_json::json;

#[cfg(test)]
mod w4b_gain_tests {
    use super::*;

    #[test]
    fn gain_missed_tracks_non_tool_line_timestamps_and_skips_undated_calls() {
        let mut st = MissedFileState::default();
        // A non-tool user line carrying the session timestamp.
        let user_line = json!({
            "type": "user",
            "timestamp": "2026-12-18T00:30:00+02:00",
            "message": {"content": "run tests"}
        })
        .to_string();
        scan_missed_line("claude-code", user_line.as_bytes(), &mut st, |_, _, _| {
            false
        });

        // Tool call line without its own timestamp.
        let call_line = json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "call-1",
                    "name": "Bash",
                    "input": {"command": "git status"}
                }]
            }
        })
        .to_string();
        scan_missed_line("claude-code", call_line.as_bytes(), &mut st, |_, _, _| {
            false
        });

        let res_line = json!({
            "type": "user",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call-1",
                    "content": "clean"
                }]
            }
        })
        .to_string();
        scan_missed_line("claude-code", res_line.as_bytes(), &mut st, |_, _, _| false);

        assert_eq!(st.calls.len(), 1);
        assert_eq!(
            st.calls[0].day, "2026-12-17",
            "non-tool line RFC 3339 timestamp should be tracked and converted to UTC date"
        );
    }
}
