//! Regression tests for member renames over call sites the indexer could not link (#1119).

use crate::refactor::tests::write_file;
use crate::refactor::{RefactorKind, plan_refactor};
use rusqlite::Connection;

/// Index `files`, add one unresolved call of `save` at `(call_file, line)`, then plan the member rename.
fn plan_member_rename(
    files: &[(&str, &str)],
    target: &str,
    call_file: &str,
    line: i64,
) -> crate::refactor::RefactorPlan {
    let t = tempfile::tempdir().unwrap();
    for (p, text) in files {
        write_file(t.path(), p, text);
    }
    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();
    {
        let c = Connection::open(&db).unwrap();
        let file_id: i64 = c
            .query_row("SELECT id FROM files WHERE path = ?1", [call_file], |r| {
                r.get(0)
            })
            .unwrap();
        c.execute(
            "INSERT OR IGNORE INTO candidate_lists(text) VALUES ('')",
            [],
        )
        .unwrap();
        let list: i64 = c
            .query_row("SELECT id FROM candidate_lists WHERE text = ''", [], |r| {
                r.get(0)
            })
            .unwrap();
        c.execute(
            "INSERT INTO unresolved_calls VALUES (?1, ?2, NULL, 'save', ?3)",
            rusqlite::params![file_id, line, list],
        )
        .unwrap();
    }
    plan_refactor(
        Some(&db),
        t.path(),
        RefactorKind::Rename,
        target,
        "persist_all",
    )
    .unwrap()
}

fn assert_flags_call(plan: &crate::refactor::RefactorPlan, path: &str, line: usize) {
    assert!(!plan.safe, "plan must not be safe: {:?}", plan.conflicts);
    assert!(
        plan.conflicts
            .iter()
            .any(|c| c.kind == "unlinked_member_call"
                && c.path.as_deref() == Some(path)
                && c.line == Some(line)),
        "missing unlinked_member_call at {path}:{line}: {:?}",
        plan.conflicts
    );
}

#[test]
fn python_member_rename_flags_untyped_receiver_call() {
    let plan = plan_member_rename(
        &[
            (
                "a.py",
                "class Repo:\n    def save(self):\n        return 1\n",
            ),
            ("b.py", "def persist(repo):\n    repo.save()\n"),
        ],
        "save",
        "b.py",
        2,
    );
    assert_flags_call(&plan, "b.py", 2);
}

#[test]
fn typescript_member_rename_flags_untyped_receiver_call() {
    let plan = plan_member_rename(
        &[
            (
                "a.ts",
                "export class Repo {\n  save(): number { return 1; }\n}\n",
            ),
            (
                "b.ts",
                "export function persist(repo) {\n  repo.save();\n}\n",
            ),
        ],
        "save",
        "b.ts",
        2,
    );
    assert_flags_call(&plan, "b.ts", 2);
}

#[test]
fn rust_member_rename_flags_chained_call() {
    let plan = plan_member_rename(
        &[
            (
                "src/a.rs",
                "pub struct Repo;\nimpl Repo {\n    pub fn save(&self) -> u8 { 1 }\n}\n",
            ),
            (
                "src/b.rs",
                "pub fn persist() {\n    crate::make().save();\n}\n",
            ),
        ],
        "save",
        "src/b.rs",
        2,
    );
    assert_flags_call(&plan, "src/b.rs", 2);
}
