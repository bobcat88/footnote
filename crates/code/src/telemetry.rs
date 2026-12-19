//! Pre-edit read/search telemetry & paired comparison benchmark evaluation (#46).

use crate::read::{GraphReadStats, estimate_tokens};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

// ---------------------------------------------------------------------------
// Pre-edit read/search telemetry & paired comparison benchmark evaluation (#46)
// ---------------------------------------------------------------------------

/// Event kinds tracked prior to the first edit of a task.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreEditEventKind {
    GraphRead,
    FileRead,
    Search,
    Edit,
}

/// Summary of read/search bytes, estimated tokens, and turns before the first edit in one task arm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskMetrics {
    pub task_id: String,
    pub arm: String,
    pub read_bytes_before_edit: usize,
    pub search_bytes_before_edit: usize,
    pub turns_before_first_edit: usize,
    pub graph_reads_before_edit: usize,
    pub fallback_reads_before_edit: usize,
    pub outline_first_count: usize,
    pub first_edit_recorded: bool,
    pub task_success: bool,
}

impl TaskMetrics {
    #[must_use]
    pub const fn total_bytes_before_edit(&self) -> usize {
        self.read_bytes_before_edit + self.search_bytes_before_edit
    }

    #[must_use]
    pub const fn read_tokens_before_edit(&self) -> usize {
        estimate_tokens(self.read_bytes_before_edit)
    }

    #[must_use]
    pub const fn search_tokens_before_edit(&self) -> usize {
        estimate_tokens(self.search_bytes_before_edit)
    }

    #[must_use]
    pub const fn total_tokens_before_edit(&self) -> usize {
        estimate_tokens(self.total_bytes_before_edit())
    }

    /// Privacy-safe JSONL record (counts and bytes only; never source text or file paths).
    #[must_use]
    pub fn to_telemetry_json(&self) -> Value {
        json!({
            "t": footnote_core::audit::now_ms(),
            "tool": "lean_c1_task",
            "task_id": self.task_id,
            "arm": self.arm,
            "read_bytes_before_edit": self.read_bytes_before_edit,
            "search_bytes_before_edit": self.search_bytes_before_edit,
            "total_bytes_before_edit": self.total_bytes_before_edit(),
            "read_tokens_before_edit": self.read_tokens_before_edit(),
            "search_tokens_before_edit": self.search_tokens_before_edit(),
            "total_tokens_before_edit": self.total_tokens_before_edit(),
            "turns_before_first_edit": self.turns_before_first_edit,
            "graph_reads_before_edit": self.graph_reads_before_edit,
            "fallback_reads_before_edit": self.fallback_reads_before_edit,
            "outline_first_count": self.outline_first_count,
            "task_success": self.task_success,
        })
    }

    /// Append one privacy-safe JSONL telemetry row to `log_path`.
    pub fn append_telemetry_jsonl(&self, log_path: &Path) -> Result<()> {
        if let Some(parent) = log_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        footnote_core::state::append_line(log_path, &self.to_telemetry_json().to_string())?;
        Ok(())
    }
}

/// Stateful per-task tracker that freezes read/search/turn counts at the first edit.
#[derive(Debug, Clone)]
pub struct PreEditTracker {
    metrics: TaskMetrics,
}

impl PreEditTracker {
    #[must_use]
    pub fn new(task_id: impl Into<String>, arm: impl Into<String>) -> Self {
        Self {
            metrics: TaskMetrics {
                task_id: task_id.into(),
                arm: arm.into(),
                read_bytes_before_edit: 0,
                search_bytes_before_edit: 0,
                turns_before_first_edit: 0,
                graph_reads_before_edit: 0,
                fallback_reads_before_edit: 0,
                outline_first_count: 0,
                first_edit_recorded: false,
                task_success: false,
            },
        }
    }

    /// Record one graph-first read turn (`footnote_code`). Ignored for pre-edit totals once edited.
    pub fn record_graph_read(&mut self, stats: &GraphReadStats) {
        if self.metrics.first_edit_recorded {
            return;
        }
        self.metrics.turns_before_first_edit += 1;
        self.metrics.read_bytes_before_edit += stats.returned_bytes;
        self.metrics.graph_reads_before_edit += 1;
        if stats.outline_first {
            self.metrics.outline_first_count += 1;
        }
        if stats.fallback {
            self.metrics.fallback_reads_before_edit += 1;
        }
    }

    /// Record one normal file `Read` turn. Ignored for pre-edit totals once edited.
    pub fn record_file_read(&mut self, bytes: usize) {
        if self.metrics.first_edit_recorded {
            return;
        }
        self.metrics.turns_before_first_edit += 1;
        self.metrics.read_bytes_before_edit += bytes;
    }

    /// Record one `Grep`/`Glob` search turn. Ignored for pre-edit totals once edited.
    pub fn record_search(&mut self, bytes: usize) {
        if self.metrics.first_edit_recorded {
            return;
        }
        self.metrics.turns_before_first_edit += 1;
        self.metrics.search_bytes_before_edit += bytes;
    }

    /// Mark the first edit boundary; subsequent reads/searches do not inflate pre-edit totals.
    pub fn record_first_edit(&mut self) {
        self.metrics.first_edit_recorded = true;
    }

    /// Finalize the task with its verified correctness outcome.
    #[must_use]
    pub fn finish(mut self, task_success: bool) -> TaskMetrics {
        self.metrics.task_success = task_success;
        self.metrics
    }
}

/// Per-task paired delta between bare (Read/Grep/Glob) and graph-first arms.
#[derive(Debug, Clone, PartialEq)]
pub struct PairedTaskDelta {
    pub task_id: String,
    pub bare_bytes: usize,
    pub graph_bytes: usize,
    pub bare_tokens: usize,
    pub graph_tokens: usize,
    pub bare_turns: usize,
    pub graph_turns: usize,
    pub bare_success: bool,
    pub graph_success: bool,
}

/// Aggregate paired comparison report verifying the three Issue #46 acceptance gates.
#[derive(Debug, Clone, PartialEq)]
pub struct PairedComparisonReport {
    pub tasks: Vec<PairedTaskDelta>,
    pub bare_total_bytes: usize,
    pub graph_total_bytes: usize,
    pub bare_total_tokens: usize,
    pub graph_total_tokens: usize,
    pub bare_total_turns: usize,
    pub graph_total_turns: usize,
    pub bare_successes: usize,
    pub graph_successes: usize,
    pub bytes_reduction_pct: f64,
    pub tokens_reduction_pct: f64,
    pub turns_reduction_pct: f64,
    pub lower_tokens: bool,
    pub lower_turns: bool,
    pub success_unchanged: bool,
    pub all_gates_passed: bool,
}

/// Pair bare and graph-first task metrics by `task_id` and evaluate Issue #46 gates.
pub fn compare_paired(
    bare: &[TaskMetrics],
    graph: &[TaskMetrics],
) -> Result<PairedComparisonReport> {
    ensure!(
        !bare.is_empty() && bare.len() == graph.len(),
        "paired comparison requires equal non-empty bare and graph task slices"
    );
    let by_id: BTreeMap<&str, &TaskMetrics> =
        graph.iter().map(|m| (m.task_id.as_str(), m)).collect();
    let mut tasks = Vec::with_capacity(bare.len());

    let mut bare_total_bytes = 0usize;
    let mut graph_total_bytes = 0usize;
    let mut bare_total_tokens = 0usize;
    let mut graph_total_tokens = 0usize;
    let mut bare_total_turns = 0usize;
    let mut graph_total_turns = 0usize;
    let mut bare_successes = 0usize;
    let mut graph_successes = 0usize;

    for b in bare {
        let Some(&g) = by_id.get(b.task_id.as_str()) else {
            bail!("missing graph arm measurement for task `{}`", b.task_id);
        };
        let b_bytes = b.total_bytes_before_edit();
        let g_bytes = g.total_bytes_before_edit();
        let b_toks = b.total_tokens_before_edit();
        let g_toks = g.total_tokens_before_edit();
        bare_total_bytes += b_bytes;
        graph_total_bytes += g_bytes;
        bare_total_tokens += b_toks;
        graph_total_tokens += g_toks;
        bare_total_turns += b.turns_before_first_edit;
        graph_total_turns += g.turns_before_first_edit;
        bare_successes += usize::from(b.task_success);
        graph_successes += usize::from(g.task_success);

        tasks.push(PairedTaskDelta {
            task_id: b.task_id.clone(),
            bare_bytes: b_bytes,
            graph_bytes: g_bytes,
            bare_tokens: b_toks,
            graph_tokens: g_toks,
            bare_turns: b.turns_before_first_edit,
            graph_turns: g.turns_before_first_edit,
            bare_success: b.task_success,
            graph_success: g.task_success,
        });
    }

    let pct_drop = |before: usize, after: usize| -> f64 {
        if before == 0 {
            0.0
        } else {
            ((before as f64 - after as f64) / before as f64) * 100.0
        }
    };

    let bytes_reduction_pct = pct_drop(bare_total_bytes, graph_total_bytes);
    let tokens_reduction_pct = pct_drop(bare_total_tokens, graph_total_tokens);
    let turns_reduction_pct = pct_drop(bare_total_turns, graph_total_turns);
    let lower_tokens = graph_total_tokens < bare_total_tokens;
    let lower_turns = graph_total_turns < bare_total_turns;
    let success_unchanged = graph_successes == bare_successes
        && tasks.iter().all(|t| t.bare_success == t.graph_success);

    Ok(PairedComparisonReport {
        tasks,
        bare_total_bytes,
        graph_total_bytes,
        bare_total_tokens,
        graph_total_tokens,
        bare_total_turns,
        graph_total_turns,
        bare_successes,
        graph_successes,
        bytes_reduction_pct,
        tokens_reduction_pct,
        turns_reduction_pct,
        lower_tokens,
        lower_turns,
        success_unchanged,
        all_gates_passed: lower_tokens && lower_turns && success_unchanged,
    })
}
