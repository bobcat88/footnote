//! Read-only and lock-checked verification of installed plugins.

use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

use super::receipt::{Receipt, check_pinned, read_receipt, write_receipt};
use super::spec::PluginSpec;
use super::{change_lock, ensure_allowed, policy_rule};

/// Check `receipt` against this engine and the files on disk against `receipt`; each refusal names what differs.
pub(super) fn check_install(state: &Path, spec: &PluginSpec, receipt: &Receipt) -> Result<PathBuf> {
    let id = spec.id;
    ensure!(
        receipt.id == id,
        "the install receipt of {id} names another plugin ({})",
        receipt.id
    );
    ensure!(
        receipt.abi_version == spec.abi_version,
        "plugin {id} ABI version mismatch: installed ABI {} but this engine needs ABI {}; run `footnote plugins upgrade --yes`",
        receipt.abi_version,
        spec.abi_version
    );
    ensure!(
        receipt.version == spec.version,
        "plugin {id} engine version mismatch: installed for {} but this engine is {}; run `footnote plugins upgrade --yes`",
        receipt.version,
        spec.version
    );
    ensure!(
        receipt.platform == spec.platform,
        "plugin {id} platform mismatch: installed for {} but this engine is {}",
        receipt.platform,
        spec.platform
    );
    let check_file = |path: &Path, sha256: &str| -> Result<String> {
        footnote_core::no_links(path)?;
        ensure!(
            std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()),
            "plugin {id} is missing its file {}",
            path.display()
        );
        let got = crate::models::sha256_file(path)?;
        ensure!(
            got == sha256,
            "plugin {id} SHA-256 mismatch: {} hashes to {got} but was installed as {sha256}; reinstall it",
            path.display()
        );
        Ok(got)
    };
    let bin = spec.binary_path(state);
    let got = check_file(&bin, &receipt.sha256)?;
    check_pinned(spec, &got)?;
    let mut recorded: Vec<&str> = receipt.files.iter().map(|f| f.name.as_str()).collect();
    recorded.sort_unstable();
    let mut wanted: Vec<&str> = spec.companions.to_vec();
    wanted.sort_unstable();
    ensure!(
        recorded == wanted,
        "plugin {id} was installed with the files {recorded:?}; this engine needs {wanted:?} on this machine; reinstall it"
    );
    for f in &receipt.files {
        check_file(&spec.file_path(state, &f.name), &f.sha256)?;
    }
    Ok(bin)
}

// Verify an installed plugin (policy, receipt, ABI, version, platform, SHA-256) without writing anything.
pub(crate) fn verify_readonly(
    state: &Path,
    spec: &PluginSpec,
    policy_file: Option<PathBuf>,
) -> Result<Receipt> {
    spec.validate()?;
    ensure_allowed(spec, policy_rule(spec, policy_file)?.as_ref())?;
    let receipt = read_receipt(state, spec.id)?.with_context(|| {
        format!(
            "plugin {0} is not installed (no install receipt); `footnote plugins install {0} --yes` installs it",
            spec.id
        )
    })?;
    check_install(state, spec, &receipt)?;
    Ok(receipt)
}

/// `verify_readonly`, then record the time of the check under the change lock. The receipt is read again under the lock
/// and must still be the one verified; recording the time is best effort, so a read-only state folder or a change in
/// progress does not fail a valid verification.
pub(crate) fn verify_spec(
    state: &Path,
    spec: &PluginSpec,
    policy_file: Option<PathBuf>,
) -> Result<Receipt> {
    let mut receipt = verify_readonly(state, spec, policy_file)?;
    let Ok(_lock) = change_lock(state, spec) else {
        return Ok(receipt);
    };
    let now = read_receipt(state, spec.id).ok().flatten();
    ensure!(
        now.as_ref()
            .is_some_and(|r| r.sha256 == receipt.sha256 && r.version == receipt.version),
        "plugin {} changed while it was being verified; run `footnote plugins verify {}` again",
        spec.id,
        spec.id
    );
    receipt.verified_at = footnote_core::now_secs();
    let _ = write_receipt(state, &receipt);
    Ok(receipt)
}
