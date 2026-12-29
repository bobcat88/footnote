//! The isolated Windows ROCm bundle, pinned when this engine is built.
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

const MANIFEST: &str = "manifest.json";
const PIN: Option<&str> = option_env!("FOOTNOTE_ROCM_MANIFEST_SHA256");
pub(super) const MODULE: &str = "ggml-hip.dll";
/// Load transitive imports and the driver's dynamic dependency by absolute path before registering ggml.
pub(super) const DEPENDENCIES: &[&str] = &[
    "rocm_kpack.dll",
    "amd_comgr.dll",
    "amdhip64_7.dll",
    "origami.dll",
    "libtensilelite-host.dll",
    "libhipblaslt.dll",
    "rocblas.dll",
    "rocsolver.dll",
    "hipblas.dll",
];

#[derive(serde::Deserialize)]
struct Manifest {
    files: BTreeMap<String, String>,
}

fn bundle_dir(state: &Path) -> PathBuf {
    footnote_core::state::gpu_dir(state).join("rocm")
}

/// Cheap eligibility check. The module cannot be loaded until `verify` has checked the whole bundle.
pub(super) fn available(state: &Path) -> bool {
    PIN.is_some()
        && footnote_core::plugin_verify::check_plugin_policy("gpu-rocm").is_ok()
        && bundle_dir(state).join(MANIFEST).is_file()
}

pub(super) struct Bundle {
    pub(super) dir: PathBuf,
    // Keep write and delete sharing disabled while DLLs or GPU code objects may still be read.
    _files: Vec<File>,
}

pub(super) fn verify(state: &Path) -> Result<Bundle> {
    let pin = PIN.context("this engine has no ROCm manifest pin")?;
    verify_bundle(&bundle_dir(state), pin)
}

fn open_pinned(path: &Path) -> Result<File> {
    footnote_core::no_links(path)?;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let meta = file.metadata()?;
    ensure!(
        !footnote_core::is_link_meta(&meta) && meta.is_file(),
        "{} is not a regular file",
        path.display()
    );
    Ok(file)
}

fn verify_bundle(dir: &Path, pin: &str) -> Result<Bundle> {
    let dir = std::path::absolute(dir)?;
    let manifest = open_pinned(&dir.join(MANIFEST))?;
    let mut bytes = Vec::new();
    let max_manifest = 128 * 1024_u64;
    (&manifest).take(max_manifest + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= max_manifest,
        "ROCm manifest exceeds 128 KiB"
    );
    ensure!(
        footnote_core::hash(&bytes).eq_ignore_ascii_case(pin.trim()),
        "ROCm manifest SHA-256 differs from this engine's pin"
    );
    let manifest_data: Manifest =
        serde_json::from_slice(&bytes).context("invalid ROCm manifest")?;
    let mut files = vec![manifest];
    let expected_dlls = DEPENDENCIES.iter().copied().chain([MODULE]);
    for name in expected_dlls.clone() {
        ensure!(
            manifest_data.files.contains_key(name),
            "ROCm manifest is missing {name}"
        );
    }

    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "rocblas" {
            let rocblas = entry.path();
            footnote_core::no_links(&rocblas)?;
            let mut children = std::fs::read_dir(&rocblas)?;
            let library = children
                .next()
                .transpose()?
                .context("missing rocblas/library")?;
            ensure!(
                library.file_name() == "library" && children.next().is_none(),
                "expected only rocblas/library in the ROCm bundle"
            );
            footnote_core::no_links(&library.path())?;
            for asset in std::fs::read_dir(library.path())? {
                let asset = asset?;
                let name = asset.file_name();
                let name = name.to_str().context("ROCm kernel name is not UTF-8")?;
                ensure!(
                    name.ends_with(".dat") || name.ends_with(".hsaco") || name.ends_with(".co"),
                    "unexpected ROCm kernel file {name}"
                );
                entries.push((format!("rocblas/library/{name}"), asset.path()));
            }
        } else if name != MANIFEST {
            let name = name.to_str().context("ROCm DLL name is not UTF-8")?;
            ensure!(
                expected_dlls.clone().any(|expected| expected == name),
                "unexpected file in the ROCm DLL directory: {name}"
            );
            entries.push((name.to_owned(), entry.path()));
        }
    }
    ensure!(
        entries.len() == manifest_data.files.len(),
        "ROCm bundle file list differs from its manifest"
    );
    for (name, path) in entries {
        let expected = manifest_data
            .files
            .get(&name)
            .with_context(|| format!("{name} is missing from the ROCm manifest"))?;
        let file = open_pinned(&path)?;
        ensure!(
            footnote_core::hash_reader(&file)?.eq_ignore_ascii_case(expected),
            "ROCm bundle SHA-256 mismatch: {name}"
        );
        files.push(file);
    }
    Ok(Bundle { dir, _files: files })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_bundle(dir: &Path) -> String {
        let lib = dir.join("rocblas").join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let mut files = BTreeMap::new();
        for name in DEPENDENCIES.iter().copied().chain([MODULE]) {
            let data = format!("synthetic-{name}");
            std::fs::write(dir.join(name), &data).unwrap();
            files.insert(name.to_owned(), footnote_core::hash(data.as_bytes()));
        }
        for name in ["sample.dat", "sample.hsaco", "sample.co"] {
            let data = format!("kernel-{name}");
            std::fs::write(lib.join(name), &data).unwrap();
            files.insert(
                format!("rocblas/library/{name}"),
                footnote_core::hash(data.as_bytes()),
            );
        }
        let manifest = serde_json::to_vec(&serde_json::json!({ "files": files })).unwrap();
        std::fs::write(dir.join(MANIFEST), &manifest).unwrap();
        footnote_core::hash(&manifest)
    }

    #[test]
    fn verify_bundle_accepts_valid_pinned_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let pin = write_bundle(tmp.path());
        let bundle = verify_bundle(tmp.path(), &pin).unwrap();
        assert_eq!(bundle.dir, std::path::absolute(tmp.path()).unwrap());
        assert_eq!(bundle._files.len(), 1 + DEPENDENCIES.len() + 1 + 3);
    }

    #[test]
    fn verify_bundle_rejects_bad_pin_missing_dll_tamper_and_extras() {
        let tmp = tempfile::tempdir().unwrap();
        let pin = write_bundle(tmp.path());

        let bad_pin = verify_bundle(tmp.path(), &"0".repeat(64)).err().unwrap();
        assert!(
            bad_pin
                .to_string()
                .contains("differs from this engine's pin"),
            "{bad_pin}"
        );

        std::fs::write(tmp.path().join("extra.dll"), b"unexpected").unwrap();
        let extra = verify_bundle(tmp.path(), &pin).err().unwrap();
        assert!(extra.to_string().contains("unexpected file"), "{extra}");
        std::fs::remove_file(tmp.path().join("extra.dll")).unwrap();

        std::fs::write(
            tmp.path().join("rocblas").join("library").join("extra.bin"),
            b"bad",
        )
        .unwrap();
        let extra_k = verify_bundle(tmp.path(), &pin).err().unwrap();
        assert!(
            extra_k.to_string().contains("unexpected ROCm kernel file"),
            "{extra_k}"
        );
        std::fs::remove_file(tmp.path().join("rocblas").join("library").join("extra.bin")).unwrap();

        std::fs::write(tmp.path().join(MODULE), b"tampered").unwrap();
        let tamper = verify_bundle(tmp.path(), &pin).err().unwrap();
        assert!(tamper.to_string().contains("SHA-256 mismatch"), "{tamper}");

        let missing_tmp = tempfile::tempdir().unwrap();
        let missing_pin = write_bundle(missing_tmp.path());
        std::fs::remove_file(missing_tmp.path().join("hipblas.dll")).unwrap();
        let missing = verify_bundle(missing_tmp.path(), &missing_pin)
            .err()
            .unwrap();
        assert!(
            missing.to_string().contains("differs from its manifest"),
            "{missing}"
        );
    }
}
