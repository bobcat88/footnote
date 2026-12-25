// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: engine-64e7454c39966bce
// A daemon is never late, nor is it early: it starts precisely when it means to.

//! The `footnote` binary's entry point: declares the modules and runs `app::run` with an 8 MB stack, because Windows gives
//! the main thread 1 MB, which a debug build with every feature overflows (#265). MSVC builds get the 8 MB from the linker
//! (build.rs); other targets run it on a thread.
#[cfg(feature = "memory")]
mod activity;
mod app;
mod atomic;
mod audit_prefix;
#[cfg(feature = "library")]
mod bundle;
mod cache_diagnose;
#[cfg(feature = "memory")]
mod clean;
mod cli;
#[cfg(feature = "code")]
mod code_pool;
#[cfg(feature = "library")]
mod cores;
mod daemon;
#[cfg(feature = "library")]
mod docs;
#[cfg(all(feature = "library", feature = "code"))]
mod docs_auto;
mod find;
#[cfg(feature = "memory")]
mod fix_capture;
#[cfg(feature = "memory")]
mod fix_help;
#[cfg(feature = "code")]
mod frame;
mod gguf;
mod git_query;
mod gpu;
mod grep;
mod hardware;
mod home;
#[cfg(feature = "memory")]
mod hook;
mod install;
mod mcp;
#[cfg(feature = "memory")]
mod memory_health;
#[cfg(feature = "library")]
mod miss;
mod models;
mod pack;
#[cfg(all(feature = "encryption", windows))]
mod personal;
mod plugins;
#[cfg(feature = "memory")]
mod projects;
#[cfg(feature = "code")]
mod read_cap;
mod readiness;
#[cfg(feature = "library")]
mod refresh;
#[cfg(feature = "memory")]
mod review;
mod run;
mod run_search;
#[cfg(feature = "memory")]
mod session_context;
// Skills the agent revised from use (#444), served in place of curated ones; review and the hook need Memory.
#[cfg(feature = "library")]
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
mod agent_skills;
// Process listing is Windows-only for now; the role parser stays compiled and tested everywhere (#376).
#[cfg_attr(not(windows), allow(dead_code))]
mod procs;
// Written by the Memory hook, read by `footnote skills stats` (Library).
mod signing;
#[cfg_attr(not(all(feature = "memory", feature = "library")), allow(dead_code))]
mod skill_outcomes;
#[cfg(feature = "library")]
// The prompt hook that suggests skills is Memory's; a Library-only build keeps just the index commands.
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
mod skills;
#[cfg(feature = "code")]
mod stack;
mod status;
mod update;
mod usage;
mod wsl;

// Moved to library crates (ADR 0001); imported here so `crate::<module>` paths keep working.
use footnote_core::{audit, metrics, state};
#[cfg(feature = "memory")]
use footnote_memory as memory;
#[cfg(feature = "library")]
use footnote_search::lexical;
use footnote_search::{records, semantic};

/// Opt-in allocator (#964). `footnote-memory`'s counting allocator is compiled only into that crate's own tests, so the two
/// never meet in one binary.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Whether the top-level CLI subcommand starts a long-lived resident daemon or MCP server.
#[cfg_attr(all(windows, target_env = "msvc"), allow(dead_code))]
fn is_daemon_or_mcp_command<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut skip_next = false;
    for arg in args.into_iter().skip(1) {
        if skip_next {
            skip_next = false;
            continue;
        }
        let Some(s) = arg.as_ref().to_str() else {
            return false;
        };
        if s == "--db" {
            skip_next = true;
            continue;
        }
        if s.starts_with("--db=") || s.starts_with('-') {
            continue;
        }
        return matches!(s, "serve" | "mcp");
    }
    false
}

/// Cap glibc malloc arenas and disable dynamic mmap-threshold escalation before spawning threads in long-lived
/// daemon/MCP processes on Linux GNU (#403). Two arenas match the two parallel query encoders without letting
/// ORT/tokenizer thread pools fragment RSS across per-thread 64 MB arenas or trap freed load buffers in `[heap]`.
#[cfg_attr(all(windows, target_env = "msvc"), allow(dead_code))]
fn tune_daemon_allocator_if_needed() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if is_daemon_or_mcp_command(std::env::args_os()) {
        unsafe extern "C" {
            fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
        }
        const M_TRIM_THRESHOLD: std::ffi::c_int = -1;
        const M_MMAP_THRESHOLD: std::ffi::c_int = -3;
        const M_ARENA_MAX: std::ffi::c_int = -8;
        const MMAP_THRESHOLD_BYTES: std::ffi::c_int = 128 * 1024;
        // SAFETY: `mallopt` is a thread-safe glibc call taking integer tuning constants and no pointers;
        // called before spawning the worker thread so `M_ARENA_MAX` applies process-wide.
        unsafe {
            let _ = mallopt(M_ARENA_MAX, 2);
            let _ = mallopt(M_MMAP_THRESHOLD, MMAP_THRESHOLD_BYTES);
            let _ = mallopt(M_TRIM_THRESHOLD, MMAP_THRESHOLD_BYTES);
        }
    }
}

/// Flush standard streams and exit via `ExitProcess` (`std::process::exit(0)`) instead of returning to
/// the MSVC CRT's `exit()` (#1052). ONNX Runtime is statically linked into `footnote.exe`, so its
/// `DllMain` shutdown guard (`g_is_shutting_down`) is absent; CRT static destructors otherwise tear down
/// ORT globals while `ENCODERS` and ORT worker threads are still alive, causing intermittent `0xC0000005`
/// crashes at teardown.
#[cfg(all(windows, target_env = "msvc"))]
fn exit_skipping_crt_destructors() -> ! {
    use std::io::Write;
    // lint-ignore: let-underscore-write - best-effort flush immediately before ExitProcess
    let _ = std::io::stdout().flush();
    // lint-ignore: let-underscore-write - best-effort flush immediately before ExitProcess
    let _ = std::io::stderr().flush();
    std::process::exit(0);
}

/// MSVC builds link with an 8 MB main-thread stack (build.rs), so the command runs on the main thread (#247).
#[cfg(all(windows, target_env = "msvc"))]
fn main() {
    #[cfg(feature = "mimalloc")]
    semantic::register_heap_trim_hook(daemon::trim_rust_allocator);
    app::run();
    exit_skipping_crt_destructors();
}

/// Everywhere else the main thread's stack is not under our control (Windows GNU gives 1 MB, Linux takes `ulimit -s`, which
/// containers and hardened setups lower), so the command runs on a thread with 8 MB. process::exit inside it still ends the
/// process with its code.
#[cfg(not(all(windows, target_env = "msvc")))]
fn main() {
    #[cfg(feature = "mimalloc")]
    semantic::register_heap_trim_hook(daemon::trim_rust_allocator);
    if app::try_fast_path() {
        return;
    }
    tune_daemon_allocator_if_needed();
    let worker = match std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(app::run)
    {
        Ok(worker) => worker,
        Err(e) => {
            eprintln!("footnote: start the command thread: {e}");
            std::process::exit(101);
        }
    };
    if worker.join().is_err() {
        std::process::exit(101); // a panic, already reported by the default hook
    }
}

#[cfg(test)]
mod allocator_tuning_tests {
    use super::*;

    #[test]
    fn detects_serve_and_mcp_subcommands_only() {
        assert!(is_daemon_or_mcp_command([
            "footnote", "serve", "--mcp", "--daemon"
        ]));
        assert!(is_daemon_or_mcp_command([
            "footnote", "--db", "m.db", "mcp"
        ]));
        assert!(is_daemon_or_mcp_command([
            "footnote",
            "--db=serve",
            "serve"
        ]));
        assert!(!is_daemon_or_mcp_command([
            "footnote", "--db", "mcp", "search", "q"
        ]));
        assert!(!is_daemon_or_mcp_command([
            "footnote",
            "rebuild-embeddings",
            "--model",
            "m"
        ]));
        assert!(!is_daemon_or_mcp_command(["footnote"]));
    }

    #[test]
    fn tune_daemon_allocator_is_safe_to_call() {
        tune_daemon_allocator_if_needed();
    }
}

#[cfg(all(test, windows, target_env = "msvc"))]
mod msvc_exit_tests {
    use super::exit_skipping_crt_destructors;

    const CHILD_ENV: &str = "FOOTNOTE_TEST_MSVC_ATEXIT_CHILD";
    const SENTINEL_EXIT_CODE: i32 = 42;

    extern "C" fn sentinel_atexit_handler() {
        std::process::exit(SENTINEL_EXIT_CODE);
    }

    #[test]
    fn exit_helper_skips_msvc_crt_atexit_handlers() {
        if std::env::var_os(CHILD_ENV).is_some() {
            unsafe extern "C" {
                fn atexit(func: extern "C" fn()) -> std::ffi::c_int;
            }
            // SAFETY: `sentinel_atexit_handler` is an `extern "C" fn()` that terminates cleanly without unwinding.
            let registered = unsafe { atexit(sentinel_atexit_handler) };
            assert_eq!(registered, 0, "atexit registration must succeed");
            exit_skipping_crt_destructors();
        }

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "msvc_exit_tests::exit_helper_skips_msvc_crt_atexit_handlers",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(0),
            "expected child to exit 0 via exit_skipping_crt_destructors (sentinel atexit code is {SENTINEL_EXIT_CODE})"
        );
    }
}
