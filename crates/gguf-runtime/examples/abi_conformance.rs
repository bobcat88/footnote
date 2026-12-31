//! Standalone C ABI conformance harness for any `libfootnote_gguf.{so,dll,dylib}` plugin (#1255).
//!
//! Dynamically loads a GGUF plugin shared library via OS loader APIs (no extra dependencies) and
//! verifies the `footnote_gguf_*` C ABI contract (and the optional symbols it exports) documented in `docs/GGUF-PLUGIN-ABI.md`.
//!
//! Usage:
//!   cargo run --manifest-path crates/gguf-runtime/Cargo.toml --locked --example abi_conformance -- \
//!     <path-to-libfootnote_gguf> [--backend-dir <dir>] [--vulkan <path>] \
//!     [--embed-model <path>] [--embed-pooling <mean|cls|last>] \
//!     [--rank-model <path>] [--gpu-index <i64>]
//!
//! Environment variables (overridden by CLI flags):
//!   FOOTNOTE_GGUF_LIB, FOOTNOTE_GGUF_BACKEND_DIR, FOOTNOTE_GGUF_VULKAN,
//!   FOOTNOTE_GGUF_EMBED_MODEL, FOOTNOTE_GGUF_EMBED_POOLING,
//!   FOOTNOTE_GGUF_RANK_MODEL, FOOTNOTE_GGUF_GPU_INDEX

use anyhow::{Context, Result, anyhow, bail, ensure};
use footnote_gguf::abi;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Debug, Default)]
struct Config {
    lib_path: Option<PathBuf>,
    backend_dir: Option<PathBuf>,
    vulkan: Option<PathBuf>,
    embed_model: Option<PathBuf>,
    embed_pooling: Option<String>,
    rank_model: Option<PathBuf>,
    gpu_index: i64,
}

impl Config {
    fn from_env_and_args() -> Result<Self> {
        let mut cfg = Self {
            lib_path: env_path("FOOTNOTE_GGUF_LIB"),
            backend_dir: env_path("FOOTNOTE_GGUF_BACKEND_DIR"),
            vulkan: env_path("FOOTNOTE_GGUF_VULKAN"),
            embed_model: env_path("FOOTNOTE_GGUF_EMBED_MODEL"),
            embed_pooling: std::env::var("FOOTNOTE_GGUF_EMBED_POOLING")
                .ok()
                .filter(|s| !s.is_empty()),
            rank_model: env_path("FOOTNOTE_GGUF_RANK_MODEL"),
            gpu_index: std::env::var("FOOTNOTE_GGUF_GPU_INDEX")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|s| s.parse::<i64>().context("invalid FOOTNOTE_GGUF_GPU_INDEX"))
                .transpose()?
                .unwrap_or(-1),
        };

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-h" | "--help" => {
                    print_usage();
                    std::process::exit(0);
                }
                "--backend-dir" => {
                    cfg.backend_dir = Some(PathBuf::from(
                        args.next().context("--backend-dir requires a value")?,
                    ));
                }
                "--vulkan" => {
                    cfg.vulkan = Some(PathBuf::from(
                        args.next().context("--vulkan requires a value")?,
                    ));
                }
                "--embed-model" => {
                    cfg.embed_model = Some(PathBuf::from(
                        args.next().context("--embed-model requires a value")?,
                    ));
                }
                "--embed-pooling" => {
                    cfg.embed_pooling =
                        Some(args.next().context("--embed-pooling requires a value")?);
                }
                "--rank-model" => {
                    cfg.rank_model = Some(PathBuf::from(
                        args.next().context("--rank-model requires a value")?,
                    ));
                }
                "--gpu-index" => {
                    let raw = args.next().context("--gpu-index requires a value")?;
                    cfg.gpu_index = raw.parse::<i64>().context("invalid --gpu-index")?;
                }
                other if other.starts_with('-') => bail!("unknown flag: {other}"),
                positional => {
                    if cfg.lib_path.is_some() {
                        bail!("unexpected extra positional argument: {positional}");
                    }
                    cfg.lib_path = Some(PathBuf::from(positional));
                }
            }
        }
        Ok(cfg)
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn print_usage() {
    println!(
        "Usage: abi_conformance <path-to-libfootnote_gguf> [options]\n\
         \n\
         Options:\n\
           --backend-dir <dir>         Directory passed to footnote_gguf_init (default: library's parent dir)\n\
           --vulkan <path>             Optional Vulkan backend module path\n\
           --embed-model <path>        Optional embedding GGUF model path\n\
           --embed-pooling <pooling>   Optional pooling override (mean, cls, last)\n\
           --rank-model <path>         Optional cross-encoder GGUF model path\n\
           --gpu-index <i64>           Device index for model loading (default: -1 for CPU)\n\
         \n\
         Env vars: FOOTNOTE_GGUF_LIB, FOOTNOTE_GGUF_BACKEND_DIR, FOOTNOTE_GGUF_VULKAN,\n\
                   FOOTNOTE_GGUF_EMBED_MODEL, FOOTNOTE_GGUF_EMBED_POOLING,\n\
                   FOOTNOTE_GGUF_RANK_MODEL, FOOTNOTE_GGUF_GPU_INDEX"
    );
}

#[cfg(unix)]
mod dynlib {
    use anyhow::{Result, bail};
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const RTLD_NOW: c_int = 0x2;
    const RTLD_LOCAL: c_int = 0x0;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *const c_char;
        fn dlclose(handle: *mut c_void) -> c_int;
    }

    pub struct Library(*mut c_void);

    impl Library {
        pub fn open(path: &Path) -> Result<Self> {
            let c = CString::new(path.as_os_str().as_bytes())?;
            // SAFETY: `c` is a valid NUL-terminated path.
            let handle = unsafe { dlopen(c.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
            if handle.is_null() {
                // SAFETY: `dlerror` returns null or a NUL-terminated diagnostic string.
                let err = unsafe { dlerror() };
                let msg = if err.is_null() {
                    "unknown dlopen error".to_string()
                } else {
                    // SAFETY: non-null NUL-terminated string from `dlerror`.
                    unsafe { CStr::from_ptr(err) }
                        .to_string_lossy()
                        .into_owned()
                };
                bail!("failed to load {}: {msg}", path.display());
            }
            Ok(Self(handle))
        }

        pub fn symbol(&self, name: &[u8]) -> Result<*const c_void> {
            // SAFETY: `self.0` is a live handle and `name` is NUL-terminated.
            let sym = unsafe { dlsym(self.0, name.as_ptr().cast()) };
            if sym.is_null() {
                bail!(
                    "missing symbol {}",
                    String::from_utf8_lossy(name.strip_suffix(b"\0").unwrap_or(name))
                );
            }
            Ok(sym.cast_const())
        }
    }

    impl Drop for Library {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` came from `dlopen` and is closed once on drop.
                unsafe {
                    dlclose(self.0);
                }
            }
        }
    }
}

#[cfg(windows)]
mod dynlib {
    use anyhow::{Result, bail};
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        GetThreadErrorMode, SEM_FAILCRITICALERRORS, SetThreadErrorMode,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };

    pub struct Library(*mut c_void);

    impl Library {
        pub fn open(path: &Path) -> Result<Self> {
            let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
            if wide.contains(&0) {
                bail!("library path contains an interior NUL");
            }
            wide.push(0);
            let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
                | LOAD_LIBRARY_SEARCH_APPLICATION_DIR
                | LOAD_LIBRARY_SEARCH_SYSTEM32;
            // SAFETY: NUL-terminated UTF-16 path and documented loader flags.
            let handle = unsafe {
                let mode = GetThreadErrorMode();
                let quiet =
                    SetThreadErrorMode(mode | SEM_FAILCRITICALERRORS, std::ptr::null_mut()) != 0;
                let h = LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), flags);
                if quiet {
                    SetThreadErrorMode(mode, std::ptr::null_mut());
                }
                h
            };
            if handle.is_null() {
                bail!(
                    "failed to load {}: {}",
                    path.display(),
                    std::io::Error::last_os_error()
                );
            }
            Ok(Self(handle))
        }

        pub fn symbol(&self, name: &[u8]) -> Result<*const c_void> {
            // SAFETY: live module handle and NUL-terminated symbol name.
            match unsafe { GetProcAddress(self.0, name.as_ptr()) } {
                Some(f) => Ok(f as *const c_void),
                None => bail!(
                    "missing symbol {}",
                    String::from_utf8_lossy(name.strip_suffix(b"\0").unwrap_or(name))
                ),
            }
        }
    }

    impl Drop for Library {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` came from `LoadLibraryExW` and is freed once on drop.
                unsafe {
                    FreeLibrary(self.0);
                }
            }
        }
    }
}

struct Plugin {
    _lib: dynlib::Library,
    abi_version: abi::AbiVersionFn,
    engine_version: abi::EngineVersionFn,
    string_free: abi::StringFreeFn,
    init: abi::InitFn,
    init_ex: Option<abi::InitExFn>,
    register_rocm: Option<abi::RegisterRocmFn>,
    devices: abi::DevicesFn,
    inspect: abi::InspectFn,
    load: abi::LoadFn,
    embed: abi::EmbedFn,
    rank: abi::RankFn,
    free: abi::FreeFn,
}

impl Plugin {
    fn open(path: &Path) -> Result<Self> {
        let lib = dynlib::Library::open(path)?;
        // SAFETY: each symbol is resolved by its exact NUL-terminated name in `abi.rs` and
        // transmuted to its matching `extern "C"` function pointer type.
        unsafe {
            Ok(Self {
                abi_version: std::mem::transmute::<*const c_void, abi::AbiVersionFn>(
                    lib.symbol(abi::SYM_ABI_VERSION)?,
                ),
                engine_version: std::mem::transmute::<*const c_void, abi::EngineVersionFn>(
                    lib.symbol(abi::SYM_ENGINE_VERSION)?,
                ),
                string_free: std::mem::transmute::<*const c_void, abi::StringFreeFn>(
                    lib.symbol(abi::SYM_STRING_FREE)?,
                ),
                init: std::mem::transmute::<*const c_void, abi::InitFn>(lib.symbol(abi::SYM_INIT)?),
                init_ex: lib
                    .symbol(abi::SYM_INIT_EX)
                    .ok()
                    .map(|s| std::mem::transmute::<*const c_void, abi::InitExFn>(s)),
                register_rocm: lib
                    .symbol(abi::SYM_REGISTER_ROCM)
                    .ok()
                    .map(|s| std::mem::transmute::<*const c_void, abi::RegisterRocmFn>(s)),
                devices: std::mem::transmute::<*const c_void, abi::DevicesFn>(
                    lib.symbol(abi::SYM_DEVICES)?,
                ),
                inspect: std::mem::transmute::<*const c_void, abi::InspectFn>(
                    lib.symbol(abi::SYM_INSPECT)?,
                ),
                load: std::mem::transmute::<*const c_void, abi::LoadFn>(lib.symbol(abi::SYM_LOAD)?),
                embed: std::mem::transmute::<*const c_void, abi::EmbedFn>(
                    lib.symbol(abi::SYM_EMBED)?,
                ),
                rank: std::mem::transmute::<*const c_void, abi::RankFn>(lib.symbol(abi::SYM_RANK)?),
                free: std::mem::transmute::<*const c_void, abi::FreeFn>(lib.symbol(abi::SYM_FREE)?),
                _lib: lib,
            })
        }
    }

    fn take_string(&self, ptr: *mut c_char) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is a runtime-allocated NUL-terminated string, freed once right below.
        let s = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: `ptr` came from this plugin and is released once.
        unsafe { (self.string_free)(ptr) };
        Some(s)
    }

    fn expect_err(&self, code: c_int, err: *mut c_char, what: &str) -> Result<String> {
        let msg = self.take_string(err);
        ensure!(code == abi::ERR, "{what}: expected ERR (1), got {code}");
        let msg = msg.ok_or_else(|| anyhow!("{what}: returned ERR without setting *err"))?;
        ensure!(
            !msg.trim().is_empty(),
            "{what}: returned ERR with an empty error message"
        );
        Ok(msg)
    }
}

struct Report {
    passed: usize,
    failed: usize,
    skipped: usize,
}

impl Report {
    fn new() -> Self {
        Self {
            passed: 0,
            failed: 0,
            skipped: 0,
        }
    }

    fn check(&mut self, name: &str, f: impl FnOnce() -> Result<String>) {
        match f() {
            Ok(detail) => {
                self.passed += 1;
                println!("[PASS] {name}: {detail}");
            }
            Err(e) => {
                self.failed += 1;
                println!("[FAIL] {name}: {e:#}");
            }
        }
    }

    fn skip(&mut self, name: &str, reason: &str) {
        self.skipped += 1;
        println!("[SKIP] {name}: {reason}");
    }
}

fn c_path(path: &Path) -> Result<CString> {
    let s = path
        .to_str()
        .with_context(|| format!("path is not valid UTF-8: {}", path.display()))?;
    CString::new(s).context("path contains interior NUL")
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<bool> {
    let cfg = Config::from_env_and_args()?;
    let lib_path = cfg.lib_path.as_deref().ok_or_else(|| {
        anyhow!("missing plugin library path (pass as positional arg or set FOOTNOTE_GGUF_LIB)")
    })?;
    let lib_path = std::fs::canonicalize(lib_path)
        .with_context(|| format!("cannot resolve library path {}", lib_path.display()))?;
    let backend_dir = match cfg.backend_dir {
        Some(dir) => std::fs::canonicalize(&dir)
            .with_context(|| format!("cannot resolve backend dir {}", dir.display()))?,
        None => lib_path
            .parent()
            .context("library path has no parent directory")?
            .to_path_buf(),
    };

    println!("Footnote GGUF Plugin C ABI Conformance Harness");
    println!("  library:     {}", lib_path.display());
    println!("  backend_dir: {}", backend_dir.display());
    println!("  expected ABI: {}", abi::ABI_VERSION);
    println!();

    let mut report = Report::new();
    let plugin = Plugin::open(&lib_path)?;

    report.check("symbols.required_10", || {
        Ok("all 10 required footnote_gguf_* symbols resolved".to_string())
    });
    if plugin.register_rocm.is_some() {
        report.check("symbols.optional_register_rocm", || {
            Ok("optional footnote_gguf_register_rocm symbol resolved".to_string())
        });
    } else {
        report.skip(
            "symbols.optional_register_rocm",
            "optional Windows ROCm symbol not exported by this build",
        );
    }

    // 1. Version & null destructor checks (valid before init)
    report.check("abi_version", || {
        // SAFETY: `abi_version` takes no pointers and never fails.
        let got = unsafe { (plugin.abi_version)() };
        ensure!(
            got == abi::ABI_VERSION,
            "expected ABI_VERSION {}, got {got}",
            abi::ABI_VERSION
        );
        Ok(format!("ABI version = {got}"))
    });

    report.check("engine_version", || {
        // SAFETY: returns a static NUL-terminated UTF-8 string (never freed).
        let raw = unsafe { (plugin.engine_version)() };
        ensure!(!raw.is_null(), "footnote_gguf_engine_version returned null");
        // SAFETY: checked non-null, contract guarantees static NUL-terminated UTF-8.
        let v = unsafe { CStr::from_ptr(raw) }
            .to_str()
            .context("engine version is not valid UTF-8")?;
        ensure!(!v.is_empty(), "engine version is empty");
        Ok(format!("engine version = {v}"))
    });

    report.check("string_free.null_noop", || {
        // SAFETY: null is a documented no-op.
        unsafe { (plugin.string_free)(std::ptr::null_mut()) };
        Ok("null pointer ignored cleanly".to_string())
    });

    report.check("free.null_noop", || {
        // SAFETY: null is a documented no-op.
        unsafe { (plugin.free)(std::ptr::null_mut()) };
        Ok("null handle ignored cleanly".to_string())
    });

    // 2. Pre-init contract checks
    report.check("pre_init.devices_fails_cleanly", || {
        let mut out = std::ptr::null_mut();
        let mut err = std::ptr::null_mut();
        // SAFETY: valid out-pointers per ABI.
        let code = unsafe { (plugin.devices)(&mut out, &mut err) };
        let _ = plugin.take_string(out);
        let msg = plugin.expect_err(code, err, "devices before init")?;
        Ok(format!("returned ERR: {msg}"))
    });

    report.check("pre_init.inspect_fails_cleanly", || {
        let path = CString::new("/nonexistent/footnote-pre-init.gguf")?;
        let mut out = std::ptr::null_mut();
        let mut err = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated path and out-pointers per ABI.
        let code = unsafe { (plugin.inspect)(path.as_ptr(), &mut out, &mut err) };
        let _ = plugin.take_string(out);
        let msg = plugin.expect_err(code, err, "inspect before init")?;
        Ok(format!("returned ERR: {msg}"))
    });

    // 3. Null-handle embed/rank checks (always valid to test, even before or without a model)
    report.check("embed_f32.null_model_rejected", || {
        let mut err = std::ptr::null_mut();
        // SAFETY: testing documented null-model error handling.
        let code = unsafe {
            (plugin.embed)(
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut err,
            )
        };
        let msg = plugin.expect_err(code, err, "embed with null model")?;
        // Also verify err == NULL does not crash.
        // SAFETY: testing null `err` out-pointer tolerance.
        let code_no_err = unsafe {
            (plugin.embed)(
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        ensure!(
            code_no_err == abi::ERR,
            "embed(null model, null err) returned {code_no_err}, expected ERR"
        );
        Ok(format!("returned ERR (with and without err ptr): {msg}"))
    });

    report.check("rank_f32.null_model_rejected", || {
        let mut err = std::ptr::null_mut();
        // SAFETY: testing documented null-model error handling.
        let code = unsafe {
            (plugin.rank)(
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut err,
            )
        };
        let msg = plugin.expect_err(code, err, "rank with null model")?;
        // SAFETY: testing null `err` out-pointer tolerance.
        let code_no_err = unsafe {
            (plugin.rank)(
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        ensure!(
            code_no_err == abi::ERR,
            "rank(null model, null err) returned {code_no_err}, expected ERR"
        );
        Ok(format!("returned ERR (with and without err ptr): {msg}"))
    });

    let backend_dir_c = c_path(&backend_dir)?;
    let vulkan_c = cfg.vulkan.as_deref().map(c_path).transpose()?;
    let vulkan_ptr = vulkan_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());

    // 4. Optional host handshake, rejections first: a refused call must not initialize anything.
    let mut handshake_init_ok = false;
    if let Some(init_ex) = plugin.init_ex {
        // A fixed nonce: the harness checks the contract, not the entropy.
        let nonce = [0x5a_u8; 32];
        let engine = env!("CARGO_PKG_VERSION");
        let valid = abi::FootnoteHostHandshake {
            version: abi::HANDSHAKE_VERSION,
            flags: 0,
            host_id: abi::HANDSHAKE_HOST_ID.as_ptr(),
            host_id_len: abi::HANDSHAKE_HOST_ID.len(),
            host_version: engine.as_ptr(),
            host_version_len: engine.len(),
            nonce: nonce.as_ptr(),
            nonce_len: nonce.len(),
        };
        let call = |handshake: &abi::FootnoteHostHandshake, err: *mut *mut c_char| {
            // SAFETY: valid NUL-terminated paths, a handshake whose slices outlive the call, and `err` null or writable.
            unsafe { init_ex(backend_dir_c.as_ptr(), vulkan_ptr, 0, handshake, err) }
        };
        for (name, bad) in [
            (
                "init_ex.wrong_version_rejected",
                abi::FootnoteHostHandshake {
                    version: abi::HANDSHAKE_VERSION + 1,
                    ..valid
                },
            ),
            (
                "init_ex.short_nonce_rejected",
                abi::FootnoteHostHandshake {
                    nonce_len: abi::HANDSHAKE_MIN_NONCE_LEN - 1,
                    ..valid
                },
            ),
        ] {
            report.check(name, || {
                let mut err = std::ptr::null_mut();
                let code = call(&bad, &mut err);
                let msg = plugin.expect_err(code, err, name)?;
                Ok(format!("returned ERR: {msg}"))
            });
        }
        report.check("init_ex.valid_handshake", || {
            let mut err = std::ptr::null_mut();
            let code = call(&valid, &mut err);
            if code != abi::OK {
                let msg = plugin
                    .take_string(err)
                    .unwrap_or_else(|| "unknown init_ex error".to_string());
                bail!("init_ex returned {code}: {msg}");
            }
            handshake_init_ok = true;
            Ok("initialized cleanly".to_string())
        });
    } else {
        report.skip("init_ex.*", "optional footnote_gguf_init_ex not exported");
    }

    // 5. Init contract checks
    report.check("init.null_backend_dir_rejected", || {
        let mut err = std::ptr::null_mut();
        // SAFETY: testing null `backend_dir` error handling.
        let code = unsafe { (plugin.init)(std::ptr::null(), std::ptr::null(), 0, &mut err) };
        let msg = plugin.expect_err(code, err, "init with null backend_dir")?;
        // SAFETY: testing null `err` out-pointer tolerance.
        let code_no_err =
            unsafe { (plugin.init)(std::ptr::null(), std::ptr::null(), 0, std::ptr::null_mut()) };
        ensure!(
            code_no_err == abi::ERR,
            "init(null, null err) returned {code_no_err}, expected ERR"
        );
        Ok(format!("returned ERR: {msg}"))
    });

    let mut init_ok = false;
    // A runtime may refuse plain `init` and be initialized through the handshake only.
    let mut handshake_only = false;
    report.check("init.valid_backend_dir", || {
        let mut err = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated paths and out-pointer per ABI.
        let code = unsafe { (plugin.init)(backend_dir_c.as_ptr(), vulkan_ptr, 0, &mut err) };
        if code != abi::OK {
            let msg = plugin
                .take_string(err)
                .unwrap_or_else(|| "unknown init error".to_string());
            ensure!(handshake_init_ok, "init returned {code}: {msg}");
            handshake_only = true;
            init_ok = true;
            return Ok(format!("refused in favor of init_ex: {msg}"));
        }
        init_ok = true;
        Ok("initialized cleanly".to_string())
    });

    if !init_ok {
        report.skip(
            "post_init.*",
            "footnote_gguf_init failed; skipping post-init device, inspect, load, embed, and rank checks",
        );
        print_summary(&report);
        return Ok(report.failed == 0);
    }

    if handshake_only {
        report.skip(
            "init.idempotent_second_call",
            "the runtime refuses plain init",
        );
    } else {
        report.check("init.idempotent_second_call", || {
            let mut err = std::ptr::null_mut();
            // SAFETY: valid NUL-terminated paths and out-pointer per ABI.
            let code = unsafe { (plugin.init)(backend_dir_c.as_ptr(), vulkan_ptr, 0, &mut err) };
            if code != abi::OK {
                let msg = plugin
                    .take_string(err)
                    .unwrap_or_else(|| "unknown error".to_string());
                bail!("second init returned {code}: {msg}");
            }
            Ok("second init call returned OK".to_string())
        });
    }

    // 6. Devices contract checks
    report.check("devices.null_out_rejected", || {
        let mut err = std::ptr::null_mut();
        // SAFETY: testing null `out` error handling.
        let code = unsafe { (plugin.devices)(std::ptr::null_mut(), &mut err) };
        let msg = plugin.expect_err(code, err, "devices with null out")?;
        Ok(format!("returned ERR: {msg}"))
    });

    report.check("devices.valid_json_schema", || {
        let mut out = std::ptr::null_mut();
        let mut err = std::ptr::null_mut();
        // SAFETY: valid out-pointers per ABI.
        let code = unsafe { (plugin.devices)(&mut out, &mut err) };
        let err_msg = plugin.take_string(err);
        let text = plugin.take_string(out);
        ensure!(
            code == abi::OK,
            "devices returned {code}: {}",
            err_msg.unwrap_or_default()
        );
        let text = text.context("devices returned OK with null *out")?;
        let val: serde_json::Value =
            serde_json::from_str(&text).context("devices output is not valid JSON")?;
        let arr = val
            .as_array()
            .context("devices output is not a JSON array")?;
        // A CPU-only self-contained runtime legitimately returns `[]`.
        for (i, item) in arr.iter().enumerate() {
            ensure!(
                item.get("index").and_then(|v| v.as_u64()).is_some(),
                "device[{i}] missing u64 'index'"
            );
            ensure!(
                item.get("name").and_then(|v| v.as_str()).is_some(),
                "device[{i}] missing string 'name'"
            );
            ensure!(
                item.get("backend").and_then(|v| v.as_str()).is_some(),
                "device[{i}] missing string 'backend'"
            );
            ensure!(
                item.get("discrete").and_then(|v| v.as_bool()).is_some(),
                "device[{i}] missing bool 'discrete'"
            );
            ensure!(
                item.get("memory_free").and_then(|v| v.as_u64()).is_some(),
                "device[{i}] missing u64 'memory_free'"
            );
        }
        Ok(format!("{} device(s) matching schema", arr.len()))
    });

    // 7. Inspect error checks
    report.check("inspect.null_and_missing_paths_rejected", || {
        let mut out = std::ptr::null_mut();
        let mut err = std::ptr::null_mut();
        // SAFETY: testing null `path`.
        let code = unsafe { (plugin.inspect)(std::ptr::null(), &mut out, &mut err) };
        let _ = plugin.take_string(out);
        let _ = plugin.expect_err(code, err, "inspect(null path)")?;

        let missing = CString::new("/nonexistent/footnote-abi-missing-model.gguf")?;
        out = std::ptr::null_mut();
        err = std::ptr::null_mut();
        // SAFETY: testing nonexistent model path.
        let code = unsafe { (plugin.inspect)(missing.as_ptr(), &mut out, &mut err) };
        ensure!(out.is_null(), "inspect(missing) wrote non-null *out on ERR");
        let missing_msg = plugin.expect_err(code, err, "inspect(missing path)")?;

        // Invalid non-GGUF file
        let tmp = tempfile::NamedTempFile::new().context("create temp invalid gguf")?;
        std::fs::write(tmp.path(), b"not a valid gguf file")?;
        let bad_c = c_path(tmp.path())?;
        out = std::ptr::null_mut();
        err = std::ptr::null_mut();
        // SAFETY: valid path to corrupt file and valid out-pointers.
        let code = unsafe { (plugin.inspect)(bad_c.as_ptr(), &mut out, &mut err) };
        let _ = plugin.take_string(out);
        let _ = plugin.expect_err(code, err, "inspect(invalid file)")?;

        Ok(format!(
            "null, missing ({missing_msg}), and corrupt files rejected"
        ))
    });

    // 8. Load error checks (no model required)
    report.check("load.invalid_arguments_rejected", || {
        let missing = CString::new("/nonexistent/footnote-abi-missing-model.gguf")?;
        let mean = CString::new("mean")?;
        let bad_pool = CString::new("bogus-pooling")?;

        let cases: [(&str, *const c_char, *const c_char, usize, usize, usize); 6] = [
            ("null path", std::ptr::null(), mean.as_ptr(), 512, 1, 1),
            (
                "null pooling",
                missing.as_ptr(),
                std::ptr::null(),
                512,
                1,
                1,
            ),
            (
                "invalid pooling",
                missing.as_ptr(),
                bad_pool.as_ptr(),
                512,
                1,
                1,
            ),
            ("threads=0", missing.as_ptr(), mean.as_ptr(), 512, 0, 1),
            ("seqs=0", missing.as_ptr(), mean.as_ptr(), 512, 1, 0),
            ("missing path", missing.as_ptr(), mean.as_ptr(), 512, 1, 1),
        ];

        for (label, path_p, pool_p, max_len, threads, seqs) in cases {
            let mut handle = std::ptr::null_mut();
            let mut dim = 0usize;
            let mut err = std::ptr::null_mut();
            // SAFETY: testing invalid argument rejection per ABI.
            let code = unsafe {
                (plugin.load)(
                    path_p,
                    pool_p,
                    max_len,
                    threads,
                    seqs,
                    -1,
                    &mut handle,
                    &mut dim,
                    &mut err,
                )
            };
            if !handle.is_null() {
                // SAFETY: defensive cleanup if a non-conformant plugin returned a handle.
                unsafe { (plugin.free)(handle) };
                bail!("load({label}) returned a non-null handle");
            }
            let _ = plugin.expect_err(code, err, &format!("load({label})"))?;
        }
        Ok("6 invalid load cases rejected cleanly".to_string())
    });

    // 8. Model-backed embedding checks (env/flag gated)
    if let Some(model_path) = cfg.embed_model.as_deref() {
        run_embed_model_checks(
            &plugin,
            model_path,
            cfg.embed_pooling.as_deref(),
            cfg.gpu_index,
            &mut report,
        );
    } else {
        report.skip(
            "embed_model.*",
            "no embedding GGUF model provided (set FOOTNOTE_GGUF_EMBED_MODEL or --embed-model)",
        );
    }

    // 9. Model-backed reranker checks (env/flag gated)
    if let Some(model_path) = cfg.rank_model.as_deref() {
        run_rank_model_checks(&plugin, model_path, cfg.gpu_index, &mut report);
    } else {
        report.skip(
            "rank_model.*",
            "no ranker GGUF model provided (set FOOTNOTE_GGUF_RANK_MODEL or --rank-model)",
        );
    }

    print_summary(&report);
    Ok(report.failed == 0)
}

fn run_embed_model_checks(
    plugin: &Plugin,
    model_path: &Path,
    pooling_override: Option<&str>,
    gpu_index: i64,
    report: &mut Report,
) {
    let Ok(path_c) = c_path(model_path) else {
        report.check("embed_model.path", || {
            bail!(
                "embed model path is not valid UTF-8: {}",
                model_path.display()
            )
        });
        return;
    };

    let mut detected_pooling: Option<String> = None;
    let mut inspected_dim: Option<usize> = None;

    report.check("embed_model.inspect", || {
        let mut out = std::ptr::null_mut();
        let mut err = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated path and out-pointers.
        let code = unsafe { (plugin.inspect)(path_c.as_ptr(), &mut out, &mut err) };
        let err_msg = plugin.take_string(err);
        let text = plugin.take_string(out);
        ensure!(
            code == abi::OK,
            "inspect returned {code}: {}",
            err_msg.unwrap_or_default()
        );
        let text = text.context("inspect returned OK with null *out")?;
        let v: serde_json::Value =
            serde_json::from_str(&text).context("inspect output is not valid JSON")?;
        ensure!(
            v.get("name").and_then(|x| x.as_str()).is_some(),
            "inspect JSON missing string 'name'"
        );
        let pooling = v
            .get("pooling")
            .and_then(|x| x.as_str())
            .context("inspect JSON missing string 'pooling'")?;
        ensure!(
            matches!(pooling, "mean" | "cls" | "last"),
            "unexpected pooling value: {pooling}"
        );
        let dim = usize::try_from(
            v.get("dimension")
                .and_then(|x| x.as_u64())
                .context("inspect JSON missing u64 'dimension'")?,
        )?;
        ensure!(dim > 0, "inspect reported dimension 0");
        let ctx = v
            .get("context")
            .and_then(|x| x.as_u64())
            .context("inspect JSON missing u64 'context'")?;
        ensure!(ctx > 0, "inspect reported context 0");
        detected_pooling = Some(pooling.to_string());
        inspected_dim = Some(dim);
        Ok(format!("pooling={pooling}, dimension={dim}, context={ctx}"))
    });

    let pooling = pooling_override
        .map(str::to_string)
        .or(detected_pooling)
        .unwrap_or_else(|| "mean".to_string());
    let Ok(pool_c) = CString::new(pooling.as_str()) else {
        report.check("embed_model.load", || bail!("pooling contains NUL"));
        return;
    };

    let mut handle: *mut c_void = std::ptr::null_mut();
    let mut dim: usize = 0;

    report.check("embed_model.load", || {
        let mut err = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated path/pooling and out-pointers.
        let code = unsafe {
            (plugin.load)(
                path_c.as_ptr(),
                pool_c.as_ptr(),
                512,
                2,
                1,
                gpu_index,
                &mut handle,
                &mut dim,
                &mut err,
            )
        };
        if code != abi::OK {
            let msg = plugin
                .take_string(err)
                .unwrap_or_else(|| "unknown load error".to_string());
            bail!("load returned {code}: {msg}");
        }
        ensure!(!handle.is_null(), "load returned OK with null handle");
        ensure!(dim > 0, "load returned dimension 0");
        if let Some(idim) = inspected_dim {
            ensure!(
                dim == idim,
                "load dimension ({dim}) != inspect dimension ({idim})"
            );
        }
        Ok(format!("loaded with pooling={pooling}, dimension={dim}"))
    });

    if handle.is_null() {
        return;
    }

    report.check("embed_model.empty_batch_ok", || {
        let mut err = std::ptr::null_mut();
        // SAFETY: `n == 0` is a documented no-op that does not dereference array pointers.
        let code = unsafe {
            (plugin.embed)(
                handle,
                std::ptr::null(),
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut err,
            )
        };
        if code != abi::OK {
            let msg = plugin
                .take_string(err)
                .unwrap_or_else(|| "unknown error".to_string());
            bail!("embed(n=0) returned {code}: {msg}");
        }
        Ok("n=0 returned OK".to_string())
    });

    report.check("embed_model.null_and_bad_utf8_rejected", || {
        let mut vecs = vec![0.0f32; dim];
        let mut cut = vec![0u8; 1];
        let mut err = std::ptr::null_mut();
        // Null texts pointer with n=1
        // SAFETY: testing null `texts` pointer rejection.
        let code = unsafe {
            (plugin.embed)(
                handle,
                std::ptr::null(),
                &1usize,
                1,
                vecs.as_mut_ptr(),
                cut.as_mut_ptr(),
                &mut err,
            )
        };
        let _ = plugin.expect_err(code, err, "embed(null texts, n=1)")?;

        // Invalid UTF-8 bytes
        let bad: [u8; 2] = [0xff, 0xfe];
        let ptrs = [bad.as_ptr()];
        let lens = [bad.len()];
        err = std::ptr::null_mut();
        // SAFETY: valid slice pointers pointing to invalid UTF-8 bytes.
        let code = unsafe {
            (plugin.embed)(
                handle,
                ptrs.as_ptr(),
                lens.as_ptr(),
                1,
                vecs.as_mut_ptr(),
                cut.as_mut_ptr(),
                &mut err,
            )
        };
        let _ = plugin.expect_err(code, err, "embed(invalid UTF-8)")?;

        Ok("null pointer and invalid UTF-8 rejected with ERR".to_string())
    });

    report.check("embed_model.unit_vectors_and_cosine", || {
        let texts = [
            "rust systems programming language",
            "rust systems programming language",
            "fresh strawberry banana smoothie recipe",
        ];
        let ptrs: Vec<*const u8> = texts.iter().map(|t| t.as_ptr()).collect();
        let lens: Vec<usize> = texts.iter().map(|t| t.len()).collect();
        let mut vecs = vec![0.0f32; texts.len() * dim];
        let mut cut = vec![0u8; texts.len()];
        let mut err = std::ptr::null_mut();
        // SAFETY: valid inputs and initialized distinct output buffers.
        let code = unsafe {
            (plugin.embed)(
                handle,
                ptrs.as_ptr(),
                lens.as_ptr(),
                texts.len(),
                vecs.as_mut_ptr(),
                cut.as_mut_ptr(),
                &mut err,
            )
        };
        if code != abi::OK {
            let msg = plugin
                .take_string(err)
                .unwrap_or_else(|| "unknown embed error".to_string());
            bail!("embed returned {code}: {msg}");
        }
        for (i, chunk) in vecs.chunks_exact(dim).enumerate() {
            ensure!(
                chunk.iter().all(|v| v.is_finite()),
                "vector[{i}] contains non-finite value"
            );
            let norm = chunk
                .iter()
                .map(|x| f64::from(*x) * f64::from(*x))
                .sum::<f64>()
                .sqrt();
            ensure!(
                (0.999..=1.001).contains(&norm),
                "vector[{i}] L2 norm {norm:.6} outside [0.999, 1.001]"
            );
            ensure!(cut[i] <= 1, "cut[{i}] = {} (expected 0 or 1)", cut[i]);
        }
        let v0 = &vecs[0..dim];
        let v1 = &vecs[dim..2 * dim];
        let cos_same: f64 = v0
            .iter()
            .zip(v1)
            .map(|(a, b)| f64::from(*a) * f64::from(*b))
            .sum();
        ensure!(
            cos_same >= 0.999,
            "identical texts cosine similarity = {cos_same:.6} (< 0.999)"
        );
        Ok(format!(
            "3 vectors of dim={dim} unit-normalized, identical-text cosine={cos_same:.6}"
        ))
    });

    report.check("embed_model.refuses_rank_f32", || {
        let q = "query";
        let d = "document";
        let ptrs = [d.as_ptr()];
        let lens = [d.len()];
        let mut scores = [0.0f32; 1];
        let mut cut = [0u8; 1];
        let mut err = std::ptr::null_mut();
        // SAFETY: valid buffers; testing mode mismatch rejection.
        let code = unsafe {
            (plugin.rank)(
                handle,
                q.as_ptr(),
                q.len(),
                ptrs.as_ptr(),
                lens.as_ptr(),
                1,
                scores.as_mut_ptr(),
                cut.as_mut_ptr(),
                &mut err,
            )
        };
        let msg = plugin.expect_err(code, err, "rank_f32 on embedding handle")?;
        Ok(format!("returned ERR: {msg}"))
    });

    report.check("embed_model.free", || {
        // SAFETY: live handle from `load`, released once.
        unsafe { (plugin.free)(handle) };
        Ok("released handle cleanly".to_string())
    });
}

fn run_rank_model_checks(plugin: &Plugin, model_path: &Path, gpu_index: i64, report: &mut Report) {
    let Ok(path_c) = c_path(model_path) else {
        report.check("rank_model.path", || {
            bail!(
                "rank model path is not valid UTF-8: {}",
                model_path.display()
            )
        });
        return;
    };
    let Ok(pool_c) = CString::new("rank") else {
        return;
    };

    let mut handle: *mut c_void = std::ptr::null_mut();
    let mut dim: usize = 0;

    report.check("rank_model.load", || {
        let mut err = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated path/pooling and out-pointers.
        let code = unsafe {
            (plugin.load)(
                path_c.as_ptr(),
                pool_c.as_ptr(),
                512,
                2,
                1,
                gpu_index,
                &mut handle,
                &mut dim,
                &mut err,
            )
        };
        if code != abi::OK {
            let msg = plugin
                .take_string(err)
                .unwrap_or_else(|| "unknown load error".to_string());
            bail!("load(rank) returned {code}: {msg}");
        }
        ensure!(!handle.is_null(), "load(rank) returned OK with null handle");
        ensure!(dim == 1, "load(rank) returned dimension {dim}, expected 1");
        Ok("loaded with pooling=rank, dimension=1".to_string())
    });

    if handle.is_null() {
        return;
    }

    report.check("rank_model.empty_batch_ok", || {
        let mut err = std::ptr::null_mut();
        // SAFETY: `n == 0` is a documented no-op.
        let code = unsafe {
            (plugin.rank)(
                handle,
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut err,
            )
        };
        if code != abi::OK {
            let msg = plugin
                .take_string(err)
                .unwrap_or_else(|| "unknown error".to_string());
            bail!("rank(n=0) returned {code}: {msg}");
        }
        Ok("n=0 returned OK".to_string())
    });

    report.check("rank_model.null_and_bad_utf8_rejected", || {
        let q = "rust memory safety";
        let mut scores = [0.0f32; 1];
        let mut cut = [0u8; 1];
        let mut err = std::ptr::null_mut();
        // SAFETY: testing null `docs` rejection.
        let code = unsafe {
            (plugin.rank)(
                handle,
                q.as_ptr(),
                q.len(),
                std::ptr::null(),
                &1usize,
                1,
                scores.as_mut_ptr(),
                cut.as_mut_ptr(),
                &mut err,
            )
        };
        let _ = plugin.expect_err(code, err, "rank(null docs, n=1)")?;

        // Invalid UTF-8 query
        let bad_q: [u8; 2] = [0xff, 0xfe];
        let doc = "valid document";
        let ptrs = [doc.as_ptr()];
        let lens = [doc.len()];
        err = std::ptr::null_mut();
        // SAFETY: testing invalid UTF-8 query rejection.
        let code = unsafe {
            (plugin.rank)(
                handle,
                bad_q.as_ptr(),
                bad_q.len(),
                ptrs.as_ptr(),
                lens.as_ptr(),
                1,
                scores.as_mut_ptr(),
                cut.as_mut_ptr(),
                &mut err,
            )
        };
        let _ = plugin.expect_err(code, err, "rank(invalid UTF-8 query)")?;

        Ok("null pointer and invalid UTF-8 rejected with ERR".to_string())
    });

    report.check("rank_model.finite_logits", || {
        let query = "how does Rust ownership prevent use-after-free?";
        let docs = [
            "Rust enforces ownership and borrowing rules at compile time to prevent use-after-free bugs.",
            "Boil pasta in salted water for ten minutes until al dente.",
        ];
        let ptrs: Vec<*const u8> = docs.iter().map(|d| d.as_ptr()).collect();
        let lens: Vec<usize> = docs.iter().map(|d| d.len()).collect();
        let mut scores = vec![0.0f32; docs.len()];
        let mut cut = vec![0u8; docs.len()];
        let mut err = std::ptr::null_mut();
        // SAFETY: valid inputs and initialized distinct output buffers.
        let code = unsafe {
            (plugin.rank)(
                handle,
                query.as_ptr(),
                query.len(),
                ptrs.as_ptr(),
                lens.as_ptr(),
                docs.len(),
                scores.as_mut_ptr(),
                cut.as_mut_ptr(),
                &mut err,
            )
        };
        if code != abi::OK {
            let msg = plugin
                .take_string(err)
                .unwrap_or_else(|| "unknown rank error".to_string());
            bail!("rank returned {code}: {msg}");
        }
        for (i, (&score, &c)) in scores.iter().zip(&cut).enumerate() {
            ensure!(score.is_finite(), "scores[{i}] is not finite: {score}");
            ensure!(c <= 1, "cut[{i}] = {c} (expected 0 or 1)");
        }
        Ok(format!(
            "2 finite logits: relevant={:.4}, unrelated={:.4}",
            scores[0], scores[1]
        ))
    });

    report.check("rank_model.refuses_embed_f32", || {
        let text = "hello";
        let ptrs = [text.as_ptr()];
        let lens = [text.len()];
        let mut vecs = [0.0f32; 1];
        let mut cut = [0u8; 1];
        let mut err = std::ptr::null_mut();
        // SAFETY: valid buffers; testing mode mismatch rejection.
        let code = unsafe {
            (plugin.embed)(
                handle,
                ptrs.as_ptr(),
                lens.as_ptr(),
                1,
                vecs.as_mut_ptr(),
                cut.as_mut_ptr(),
                &mut err,
            )
        };
        let msg = plugin.expect_err(code, err, "embed_f32 on ranker handle")?;
        Ok(format!("returned ERR: {msg}"))
    });

    report.check("rank_model.free", || {
        // SAFETY: live handle from `load`, released once.
        unsafe { (plugin.free)(handle) };
        Ok("released handle cleanly".to_string())
    });
}

fn print_summary(report: &Report) {
    println!();
    println!(
        "Summary: {} passed, {} failed, {} skipped",
        report.passed, report.failed, report.skipped
    );
}
