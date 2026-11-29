//! Helpers shared by integration tests (`mod common;`).

use std::{path::Path, process::Command};

/// Make `dir` a git repository. A non-git folder under the system temp root is ephemeral scratch and resolves to the
/// `global` scope (#176), so a test that needs a named project there gives it a real repo; its folder name is the scope.
// Some feature sets compile out every test that calls it.
#[allow(dead_code)]
pub fn init_git_repo(dir: &Path) {
    let out = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}
