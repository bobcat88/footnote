//! Applying a refactor plan atomically, with rollback of every touched file on failure.

use super::*;

// ---------------------------------------------------------------------------
// Atomic Executor & Rollback
// ---------------------------------------------------------------------------

struct PreparedEdit {
    rel_path: String,
    abs_path: PathBuf,
    orig_bytes: Vec<u8>,
    new_bytes: Vec<u8>,
}

struct PreparedCreate {
    rel_path: String,
    abs_path: PathBuf,
    bytes: Vec<u8>,
}

struct PreparedDelete {
    rel_path: String,
    abs_path: PathBuf,
    orig_bytes: Vec<u8>,
}

type ApplyStepHook<'a> = &'a mut dyn FnMut(&str) -> Result<()>;

/// Apply a [`RefactorPlan`] after rechecking conflicts, containment, symlinks, and SHA-256 preconditions.
///
/// On a filesystem error, restore original file bytes and remove entries created by the apply,
/// reporting any rollback failures. When `db` points to an existing code graph DB, it is re-indexed
/// after the filesystem update completes cleanly.
pub fn apply_plan(root: &Path, db: Option<&Path>, plan: &RefactorPlan) -> Result<ApplyReport> {
    apply_plan_inner(root, db, plan, None)
}

struct PreparedPlan {
    root_str: String,
    canon_root: PathBuf,
    edits: Vec<PreparedEdit>,
    creates: Vec<PreparedCreate>,
    deletes: Vec<PreparedDelete>,
}

fn apply_plan_inner(
    root: &Path,
    db: Option<&Path>,
    plan: &RefactorPlan,
    fail_hook: Option<ApplyStepHook<'_>>,
) -> Result<ApplyReport> {
    // Stage 1: Verify preconditions and build in-memory buffers (zero disk writes).
    let prepared = prepare_plan_operations(root, plan)?;

    // Stage 2: Execute writes atomically with deterministic rollback on failure.
    execute_prepared_plan(root, &prepared, fail_hook)?;

    // Stage 3: Best-effort cleanup of directories left empty by deletions.
    for pd in &prepared.deletes {
        prune_empty_parents(root, &prepared.canon_root, pd.abs_path.parent());
    }

    // Stage 4: Re-index existing code graph DB and emit report.
    let reindexed = reindex_after_apply(root, db);

    let edited: Vec<String> = prepared.edits.into_iter().map(|p| p.rel_path).collect();
    let created: Vec<String> = prepared.creates.into_iter().map(|p| p.rel_path).collect();
    let deleted: Vec<String> = prepared.deletes.into_iter().map(|p| p.rel_path).collect();
    let applied_files = edited.len() + created.len() + deleted.len();

    Ok(ApplyReport {
        ok: true,
        kind: plan.kind,
        root: prepared.root_str,
        applied_files,
        edited,
        created,
        deleted,
        reindexed,
    })
}

fn prepare_plan_operations(root: &Path, plan: &RefactorPlan) -> Result<PreparedPlan> {
    ensure!(
        plan.version == REFACTOR_PLAN_VERSION,
        "unsupported refactor plan version {} (expected {REFACTOR_PLAN_VERSION})",
        plan.version
    );
    ensure!(
        plan.safe && plan.conflicts.is_empty(),
        "refusing to apply unsafe refactor plan ({} conflict(s))",
        plan.conflicts.len()
    );

    let (root_str, canon_root) = check_root(root)?;
    let mut seen = HashSet::new();
    let mut edits: Vec<PreparedEdit> = Vec::new();
    let mut creates: Vec<PreparedCreate> = Vec::new();
    let mut deletes: Vec<PreparedDelete> = Vec::new();

    for fp in &plan.files {
        let norm = normalize_rel_path(&fp.path)
            .map_err(|r| anyhow::anyhow!("invalid plan path {:?}: {}", fp.path, r.message()))?;
        ensure!(
            seen.insert(norm.to_lowercase()),
            "duplicate file entry `{norm}` in refactor plan"
        );
        let abs = root.join(&norm);

        match fp.action {
            FileAction::Create => creates.push(prepare_create(root, &canon_root, norm, abs, fp)?),
            FileAction::Edit => edits.push(prepare_edit(root, &canon_root, norm, abs, fp)?),
            FileAction::Delete => deletes.push(prepare_delete(root, &canon_root, norm, abs, fp)?),
        }
    }

    Ok(PreparedPlan {
        root_str,
        canon_root,
        edits,
        creates,
        deletes,
    })
}

fn prepare_create(
    root: &Path,
    canon_root: &Path,
    norm: String,
    abs: PathBuf,
    fp: &FilePlan,
) -> Result<PreparedCreate> {
    if let Err(c) = validate_repo_path(root, canon_root, &norm, false) {
        bail!("precondition failed for create `{norm}`: {}", c.detail);
    }
    let content = fp
        .content
        .as_ref()
        .with_context(|| format!("create plan for `{norm}` missing `content`"))?;
    ensure!(
        fp.edits.is_empty(),
        "create plan for `{norm}` cannot carry `edits`"
    );
    ensure!(
        content.len() as u64 <= MAX_SOURCE_FILE_BYTES,
        "create plan for `{norm}` exceeds the {MAX_SOURCE_FILE_BYTES}-byte source file limit"
    );
    Ok(PreparedCreate {
        rel_path: norm,
        abs_path: abs,
        bytes: content.as_bytes().to_vec(),
    })
}

fn read_verified_live_file(
    root: &Path,
    canon_root: &Path,
    norm: &str,
    expected_sha256: &str,
    action_label: &str,
    mismatch_prefix: &str,
) -> Result<LiveFile> {
    if let Err(c) = validate_repo_path(root, canon_root, norm, true) {
        bail!(
            "precondition failed for {action_label} `{norm}`: {}",
            c.detail
        );
    }
    let live = read_live_file(root, norm)
        .map_err(|c| anyhow::anyhow!("failed to read `{norm}`: {}", c.detail))?;
    ensure!(
        live.guarded.sha256 == expected_sha256,
        "{mismatch_prefix} `{norm}`: expected {expected_sha256}, live file is {} (re-run planner)",
        live.guarded.sha256
    );
    Ok(live)
}

fn prepare_edit(
    root: &Path,
    canon_root: &Path,
    norm: String,
    abs: PathBuf,
    fp: &FilePlan,
) -> Result<PreparedEdit> {
    let live = read_verified_live_file(
        root,
        canon_root,
        &norm,
        &fp.sha256,
        "edit",
        "SHA-256 mismatch for",
    )?;
    validate_non_overlapping_edits(&norm, &fp.edits)?;
    let mut new_buf = Vec::with_capacity(live.bytes().len() + 128);
    let mut cursor = 0usize;
    let text = &live.guarded.text;
    for edit in &fp.edits {
        ensure!(
            edit.end_byte <= text.len(),
            "edit byte range {}..{} out of bounds for `{norm}` (len {})",
            edit.start_byte,
            edit.end_byte,
            text.len()
        );
        ensure!(
            text.is_char_boundary(edit.start_byte) && text.is_char_boundary(edit.end_byte),
            "edit byte range {}..{} does not fall on UTF-8 boundaries in `{norm}`",
            edit.start_byte,
            edit.end_byte
        );
        let actual = &text[edit.start_byte..edit.end_byte];
        ensure!(
            actual == edit.old_text,
            "stale edit span in `{norm}` at {}..{}: expected {:?}, found {:?}",
            edit.start_byte,
            edit.end_byte,
            edit.old_text,
            actual
        );
        let next_len = (new_buf.len() as u64)
            .saturating_add((edit.start_byte - cursor) as u64)
            .saturating_add(edit.new_text.len() as u64);
        ensure!(
            next_len <= MAX_SOURCE_FILE_BYTES,
            "edit plan for `{norm}` exceeds the {MAX_SOURCE_FILE_BYTES}-byte source file limit"
        );
        new_buf.extend_from_slice(&live.bytes()[cursor..edit.start_byte]);
        new_buf.extend_from_slice(edit.new_text.as_bytes());
        cursor = edit.end_byte;
    }
    let final_len = (new_buf.len() as u64).saturating_add((live.bytes().len() - cursor) as u64);
    ensure!(
        final_len <= MAX_SOURCE_FILE_BYTES,
        "edit plan for `{norm}` exceeds the {MAX_SOURCE_FILE_BYTES}-byte source file limit"
    );
    new_buf.extend_from_slice(&live.bytes()[cursor..]);
    std::str::from_utf8(&new_buf)
        .with_context(|| format!("resulting bytes for `{norm}` are not valid UTF-8"))?;

    Ok(PreparedEdit {
        rel_path: norm,
        abs_path: abs,
        orig_bytes: live.bytes().to_vec(),
        new_bytes: new_buf,
    })
}

fn prepare_delete(
    root: &Path,
    canon_root: &Path,
    norm: String,
    abs: PathBuf,
    fp: &FilePlan,
) -> Result<PreparedDelete> {
    let live = read_verified_live_file(
        root,
        canon_root,
        &norm,
        &fp.sha256,
        "delete",
        "SHA-256 mismatch for delete",
    )?;
    Ok(PreparedDelete {
        rel_path: norm,
        abs_path: abs,
        orig_bytes: live.bytes().to_vec(),
    })
}

fn execute_prepared_plan(
    root: &Path,
    prepared: &PreparedPlan,
    mut fail_hook: Option<ApplyStepHook<'_>>,
) -> Result<()> {
    let mut rollback = RollbackLog::default();
    let exec_res = (|| -> Result<()> {
        for pe in &prepared.edits {
            apply_prepared_edit(
                root,
                &prepared.canon_root,
                pe,
                &mut fail_hook,
                &mut rollback,
            )?;
        }
        for pc in &prepared.creates {
            apply_prepared_create(
                root,
                &prepared.canon_root,
                pc,
                &mut fail_hook,
                &mut rollback,
            )?;
        }
        for pd in &prepared.deletes {
            apply_prepared_delete(
                root,
                &prepared.canon_root,
                pd,
                &mut fail_hook,
                &mut rollback,
            )?;
        }
        Ok(())
    })();

    if let Err(err) = exec_res {
        let rb_errs = rollback.execute(root, &prepared.canon_root);
        if rb_errs.is_empty() {
            return Err(err);
        }
        bail!("{err:#} (rollback warnings: {})", rb_errs.join("; "));
    }
    Ok(())
}

fn apply_prepared_edit<'a>(
    root: &Path,
    canon_root: &Path,
    pe: &'a PreparedEdit,
    fail_hook: &mut Option<ApplyStepHook<'_>>,
    rollback: &mut RollbackLog<'a>,
) -> Result<()> {
    if let Some(hook) = fail_hook.as_mut() {
        hook(&format!("edit:{}", pe.rel_path))?;
    }
    validate_apply_path(root, canon_root, &pe.abs_path, true)?;
    let parent = pe.abs_path.parent().context("edited path has no parent")?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".footnote-refactor-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .with_context(|| format!("failed to create temp file for `{}`", pe.rel_path))?;
    if let Ok(meta) = fs::symlink_metadata(&pe.abs_path) {
        let _ = tmp.as_file().set_permissions(meta.permissions());
    }
    tmp.write_all(&pe.new_bytes)
        .and_then(|()| tmp.flush())
        .and_then(|()| tmp.as_file().sync_all())
        .with_context(|| format!("failed to write edited file `{}`", pe.rel_path))?;
    if let Some(hook) = fail_hook.as_mut() {
        hook(&format!("write:{}", pe.rel_path))?;
    }
    validate_apply_path(root, canon_root, &pe.abs_path, true)?;
    persist_temp_file(tmp, &pe.abs_path)
        .with_context(|| format!("failed to replace edited file `{}`", pe.rel_path))?;
    rollback.edited_files.push(pe);
    Ok(())
}

fn apply_prepared_create<'a>(
    root: &Path,
    canon_root: &Path,
    pc: &'a PreparedCreate,
    fail_hook: &mut Option<ApplyStepHook<'_>>,
    rollback: &mut RollbackLog<'a>,
) -> Result<()> {
    if let Some(hook) = fail_hook.as_mut() {
        hook(&format!("create:{}", pc.rel_path))?;
    }
    validate_apply_path(root, canon_root, &pc.abs_path, false)?;
    let parent = pc.abs_path.parent().context("create path has no parent")?;
    create_dirs_tracked(root, canon_root, parent, &mut rollback.created_dirs)?;
    validate_apply_path(root, canon_root, &pc.abs_path, false)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pc.abs_path)
        .with_context(|| format!("failed to create `{}`", pc.rel_path))?;
    rollback.created_files.push(&pc.abs_path);
    file.write_all(&pc.bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
        .with_context(|| format!("failed writing created file `{}`", pc.rel_path))?;
    Ok(())
}

fn apply_prepared_delete<'a>(
    root: &Path,
    canon_root: &Path,
    pd: &'a PreparedDelete,
    fail_hook: &mut Option<ApplyStepHook<'_>>,
    rollback: &mut RollbackLog<'a>,
) -> Result<()> {
    if let Some(hook) = fail_hook.as_mut() {
        hook(&format!("delete:{}", pd.rel_path))?;
    }
    validate_apply_path(root, canon_root, &pd.abs_path, true)?;
    fs::remove_file(&pd.abs_path).with_context(|| format!("failed to delete `{}`", pd.rel_path))?;
    rollback.deleted_files.push(pd);
    Ok(())
}

fn reindex_after_apply(root: &Path, db: Option<&Path>) -> bool {
    let Some(db_path) = db.filter(|p| p.is_file()) else {
        return false;
    };
    match crate::sync::sync(root, db_path) {
        Ok(_) => true,
        Err(err) => {
            eprintln!(
                "footnote: warning: refactor applied, but re-indexing `{}` failed: {err:#}",
                db_path.display()
            );
            false
        }
    }
}

fn persist_temp_file(tmp: tempfile::NamedTempFile, target: &Path) -> Result<()> {
    let mut temp_path = Some(tmp.into_temp_path());
    footnote_core::state::retry_windows_sharing(
        std::time::Duration::from_millis(50),
        || {
            let Some(tp) = temp_path.take() else {
                return Err(std::io::Error::other("missing temp path"));
            };
            match tp.persist(target) {
                Ok(()) => Ok(()),
                Err(e) => {
                    temp_path = Some(e.path);
                    Err(e.error)
                }
            }
        },
        footnote_core::state::is_windows_sharing_or_lock_error,
    )
    .with_context(|| format!("persist {}", target.display()))
}

#[derive(Default)]
struct RollbackLog<'a> {
    edited_files: Vec<&'a PreparedEdit>,
    created_files: Vec<&'a Path>,
    deleted_files: Vec<&'a PreparedDelete>,
    created_dirs: Vec<PathBuf>,
}

impl RollbackLog<'_> {
    fn execute(self, root: &Path, canon_root: &Path) -> Vec<String> {
        let mut errs = Vec::new();
        for file in self.deleted_files.into_iter().rev() {
            if let Err(e) = restore_file(root, canon_root, &file.abs_path, &file.orig_bytes, true) {
                errs.push(format!("restore {}: {e}", file.rel_path));
            }
        }
        for path in self.created_files.into_iter().rev() {
            if let Err(e) = validate_apply_path(root, canon_root, path, true)
                .and_then(|()| fs::remove_file(path).map_err(Into::into))
            {
                errs.push(format!("remove {}: {e}", path.display()));
            }
        }
        for file in self.edited_files.into_iter().rev() {
            if let Err(e) = restore_file(root, canon_root, &file.abs_path, &file.orig_bytes, false)
            {
                errs.push(format!("restore {}: {e}", file.rel_path));
            }
        }
        for dir in self.created_dirs.into_iter().rev() {
            if let Err(e) = validate_apply_path(root, canon_root, &dir, true)
                .and_then(|()| fs::remove_dir(&dir).map_err(Into::into))
            {
                errs.push(format!("rmdir {}: {e}", dir.display()));
            }
        }
        errs
    }
}

fn validate_apply_path(
    root: &Path,
    canon_root: &Path,
    path: &Path,
    must_exist: bool,
) -> Result<()> {
    let (_, current_root) = check_root(root)?;
    ensure!(
        current_root == canon_root,
        "repository root changed during apply"
    );
    let rel = path
        .strip_prefix(root)?
        .to_str()
        .context("invalid apply path")?;
    validate_repo_path(root, canon_root, rel, must_exist)
        .map_err(|conflict| anyhow::anyhow!("path `{rel}`: {}", conflict.detail))?;
    Ok(())
}

fn restore_file(
    root: &Path,
    canon_root: &Path,
    path: &Path,
    bytes: &[u8],
    deleted: bool,
) -> Result<()> {
    validate_apply_path(root, canon_root, path, !deleted)?;
    let parent = path.parent().context("restore path has no parent")?;
    footnote_core::no_links(parent)
        .map_err(|e| anyhow::anyhow!("refusing to restore under `{}`: {e}", parent.display()))?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".footnote-rollback-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .with_context(|| {
            format!(
                "failed to create rollback temp file for `{}`",
                path.display()
            )
        })?;
    if !deleted && let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(
            !meta.file_type().is_symlink() && !footnote_core::is_link(path),
            "refusing to restore over symlink `{}`",
            path.display()
        );
        let _ = tmp.as_file().set_permissions(meta.permissions());
    }
    tmp.write_all(bytes)
        .and_then(|()| tmp.flush())
        .and_then(|()| tmp.as_file().sync_all())
        .with_context(|| {
            format!(
                "failed to write rollback temp file for `{}`",
                path.display()
            )
        })?;
    validate_apply_path(root, canon_root, path, !deleted)?;
    if deleted {
        tmp.persist_noclobber(path)
            .map_err(|e| e.error)
            .with_context(|| format!("failed to restore deleted file `{}`", path.display()))?;
    } else {
        persist_temp_file(tmp, path)
            .with_context(|| format!("failed to restore edited file `{}`", path.display()))?;
    }
    Ok(())
}

fn create_dirs_tracked(
    root: &Path,
    canon_root: &Path,
    dir: &Path,
    tracked: &mut Vec<PathBuf>,
) -> Result<()> {
    let mut to_make = Vec::new();
    let mut cur = dir;
    while cur != root {
        match fs::symlink_metadata(cur) {
            Ok(meta) => ensure!(
                meta.is_dir() && !meta.file_type().is_symlink() && !footnote_core::is_link(cur),
                "expected a directory without symlinks or reparse points at `{}`",
                cur.display(),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => to_make.push(cur),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to inspect `{}`", cur.display()));
            }
        }
        cur = cur
            .parent()
            .context("directory is outside the repository")?;
    }
    for d in to_make.into_iter().rev() {
        validate_apply_path(root, canon_root, d, false)?;
        fs::create_dir(d)
            .with_context(|| format!("failed to create directory `{}`", d.display()))?;
        tracked.push(d.to_path_buf());
    }
    Ok(())
}

fn prune_empty_parents(root: &Path, canon_root: &Path, mut cur: Option<&Path>) {
    while let Some(dir) = cur {
        if dir == root || dir.file_name().is_some_and(|n| n == "src") {
            break;
        }
        if validate_apply_path(root, canon_root, dir, true).is_err() || fs::remove_dir(dir).is_err()
        {
            break;
        }
        cur = dir.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refactor::tests::{fixture_file, fixture_plan, write_file};
    #[cfg(windows)]
    use std::process::Command;

    #[test]
    fn apply_restores_deleted_file_after_later_delete_fails() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let first = "src/first.rs";
        let second = "src/second.rs";
        let plan = fixture_plan(
            root,
            vec![
                fixture_file(root, "new/nested/file.rs", FileAction::Create),
                fixture_file(root, first, FileAction::Delete),
                fixture_file(root, second, FileAction::Delete),
            ],
        );
        let original = fs::read(root.join(first)).unwrap();
        let mut fail_second = |step: &str| {
            if step == "delete:src/second.rs" {
                assert!(!root.join(first).exists());
                assert!(root.join("new/nested/file.rs").is_file());
                bail!("injected delete failure");
            }
            Ok(())
        };

        let error = apply_plan_inner(root, None, &plan, Some(&mut fail_second)).unwrap_err();
        assert_eq!(error.to_string(), "injected delete failure");
        assert!(!root.join("new").exists());
        assert_eq!(fs::read(root.join(first)).unwrap(), original);
        assert_eq!(fs::read(root.join(second)).unwrap(), original);
    }

    #[test]
    fn apply_restores_edited_file_after_truncation_fails() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = "src/file.rs";
        let plan = fixture_plan(root, vec![fixture_file(root, path, FileAction::Edit)]);
        let original = fs::read(root.join(path)).unwrap();
        let mut fail_write = |step: &str| {
            if step == "write:src/file.rs" {
                assert_eq!(fs::read(root.join(path)).unwrap(), original);
                bail!("injected edit write failure");
            }
            Ok(())
        };

        let error = apply_plan_inner(root, None, &plan, Some(&mut fail_write)).unwrap_err();
        assert_eq!(error.to_string(), "injected edit write failure");
        assert_eq!(fs::read(root.join(path)).unwrap(), original);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn apply_rechecks_linked_parent_for_each_action() {
        for action in [FileAction::Edit, FileAction::Create, FileAction::Delete] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("repo");
            let path = "src/sub/file.rs";
            fs::create_dir_all(root.join("src/sub")).unwrap();
            let plan = fixture_plan(&root, vec![fixture_file(&root, path, action)]);
            let outside = temp.path().join("fixture");
            fs::create_dir_all(outside.join("sub")).unwrap();
            let outside_file = outside.join("sub/file.rs");
            if action != FileAction::Create {
                fs::write(&outside_file, b"untouched").unwrap();
            }
            let before_action = match action {
                FileAction::Edit => "edit:src/sub/file.rs",
                FileAction::Create => "create:src/sub/file.rs",
                FileAction::Delete => "delete:src/sub/file.rs",
            };
            let mut link_parent = |step: &str| {
                if step != before_action {
                    return Ok(());
                }
                let link = root.join("src");
                fs::rename(&link, temp.path().join("parked")).unwrap();
                #[cfg(unix)]
                std::os::unix::fs::symlink(&outside, &link).unwrap();
                #[cfg(windows)]
                {
                    let output = Command::new(footnote_core::windows_system_executable("cmd.exe")?)
                        .args(["/C", "mklink", "/J"])
                        .arg(&link)
                        .arg(&outside)
                        .output()?;
                    assert!(output.status.success(), "{output:?}");
                }
                Ok(())
            };

            let error = apply_plan_inner(&root, None, &plan, Some(&mut link_parent)).unwrap_err();
            assert!(
                error.to_string().contains("symlinks and reparse points"),
                "{error}"
            );
            if action == FileAction::Create {
                assert!(!outside_file.exists());
            } else {
                assert_eq!(fs::read(outside_file).unwrap(), b"untouched");
            }
        }
    }

    #[test]
    fn apply_rejects_case_variant_paths_before_writes() {
        let t = tempfile::tempdir().unwrap();
        let plan = RefactorPlan {
            version: REFACTOR_PLAN_VERSION,
            kind: RefactorKind::Move,
            root: t.path().display().to_string(),
            target: "old.rs".into(),
            to: "src/Foo.rs".into(),
            safe: true,
            conflicts: vec![],
            files: ["src/Foo.rs", "src/foo.rs"]
                .into_iter()
                .map(|path| FilePlan {
                    path: path.into(),
                    sha256: String::new(),
                    action: FileAction::Create,
                    edits: vec![],
                    content: Some("fn fixture() {}\n".into()),
                })
                .collect(),
            summary: "case-variant fixture".into(),
        };
        let mut writes = 0;
        let mut record_step = |_: &str| {
            writes += 1;
            Ok(())
        };
        let error = apply_plan_inner(t.path(), None, &plan, Some(&mut record_step)).unwrap_err();
        assert!(
            error.to_string().contains("duplicate file entry"),
            "{error}"
        );
        assert_eq!(writes, 0);
        assert!(!t.path().join("src").exists());
    }

    #[test]
    fn apply_rolls_back_all_touched_files_on_mid_apply_failure() {
        let t = tempfile::tempdir().unwrap();
        let orig_util = "pub fn helper() -> u32 { 7 }\n";
        let orig_lib = "pub mod util;\npub fn call() -> u32 { crate::util::helper() }\n";
        write_file(t.path(), "src/util.rs", orig_util);
        write_file(t.path(), "src/lib.rs", orig_lib);
        write_file(
            t.path(),
            "Cargo.toml",
            "[package]\nname = \"rb\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );

        let db = t.path().join("code.db");
        crate::index(t.path(), &db).unwrap();

        let plan =
            plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "helper", "calc").unwrap();
        assert!(plan.safe);
        assert!(plan.files.len() >= 2);

        // Inject failure on the second file edit after the first file has already been overwritten.
        let mut steps = 0usize;
        let mut hook = |step: &str| -> Result<()> {
            if step.starts_with("edit:") {
                steps += 1;
                if steps == 2 {
                    bail!("simulated mid-apply failure at {step}");
                }
            }
            Ok(())
        };
        let err = apply_plan_inner(t.path(), Some(&db), &plan, Some(&mut hook)).unwrap_err();
        assert!(err.to_string().contains("simulated mid-apply failure"));

        // Verify ALL files were restored byte-for-byte.
        assert_eq!(
            fs::read_to_string(t.path().join("src/util.rs")).unwrap(),
            orig_util
        );
        assert_eq!(
            fs::read_to_string(t.path().join("src/lib.rs")).unwrap(),
            orig_lib
        );
    }

    #[test]
    fn apply_plan_write_failure_leaves_original_file_intact() {
        let t = tempfile::tempdir().unwrap();
        let original = "pub fn alpha() -> u32 { 1 }\n";
        write_file(t.path(), "src/lib.rs", original);
        let plan = plan_refactor(None, t.path(), RefactorKind::Rename, "alpha", "omega").unwrap();
        assert!(plan.safe);

        let mut hook = |step: &str| -> Result<()> {
            if step.starts_with("write:") {
                anyhow::bail!("injected write failure");
            }
            Ok(())
        };
        let err = apply_plan_inner(t.path(), None, &plan, Some(&mut hook)).unwrap_err();
        assert!(
            err.to_string().contains("injected write failure"),
            "{err:#}"
        );

        let on_disk = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
        assert_eq!(on_disk, original);
    }

    #[test]
    fn restore_file_replaces_atomically_and_refuses_clobber_on_deleted_restore() {
        let t = tempfile::tempdir().unwrap();
        let (_, canon_root) = check_root(t.path()).unwrap();
        let edited = t.path().join("src/edited.rs");
        write_file(t.path(), "src/edited.rs", "modified\n");

        // Atomic replacement of an existing edited file leaves no stray temp files.
        restore_file(t.path(), &canon_root, &edited, b"original\n", false).unwrap();
        assert_eq!(fs::read_to_string(&edited).unwrap(), "original\n");
        let leftovers: Vec<_> = fs::read_dir(t.path().join("src"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".footnote-rollback-")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "leftover rollback temps: {leftovers:?}"
        );

        // Restoring a deleted file succeeds when absent and refuses to clobber if already present.
        let deleted = t.path().join("src/deleted.rs");
        restore_file(t.path(), &canon_root, &deleted, b"restored\n", true).unwrap();
        assert_eq!(fs::read_to_string(&deleted).unwrap(), "restored\n");
        assert!(restore_file(t.path(), &canon_root, &deleted, b"overwrite\n", true).is_err());
        assert_eq!(fs::read_to_string(&deleted).unwrap(), "restored\n");
    }

    #[test]
    fn apply_refuses_oversized_edit_output() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = "src/file.rs";
        let mut file = fixture_file(root, path, FileAction::Edit);
        let original = fs::read(root.join(path)).unwrap();

        // Case 1: single replacement pushes output past MAX_SOURCE_FILE_BYTES during edit loop.
        file.edits[0].new_text = "a".repeat(MAX_SOURCE_FILE_BYTES as usize + 1);
        let plan = fixture_plan(root, vec![file.clone()]);
        let err = apply_plan(root, None, &plan).unwrap_err().to_string();
        assert!(err.contains("exceeds"), "{err}");
        assert_eq!(fs::read(root.join(path)).unwrap(), original);

        // Case 2: edit alone fits, but trailing untouched bytes push final output over the limit.
        let untouched_len = original.len() - (file.edits[0].end_byte - file.edits[0].start_byte);
        file.edits[0].new_text = "b".repeat(MAX_SOURCE_FILE_BYTES as usize - untouched_len + 1);
        let plan2 = fixture_plan(root, vec![file]);
        let err2 = apply_plan(root, None, &plan2).unwrap_err().to_string();
        assert!(err2.contains("exceeds"), "{err2}");
        assert_eq!(fs::read(root.join(path)).unwrap(), original);
    }
}
