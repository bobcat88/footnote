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

/// MSVC builds link with an 8 MB main-thread stack (build.rs), so the command runs on the main thread (#247).
#[cfg(all(windows, target_env = "msvc"))]
fn main() {
    app::run();
}

/// Everywhere else the main thread's stack is not under our control (Windows GNU gives 1 MB, Linux takes `ulimit -s`, which
/// containers and hardened setups lower), so the command runs on a thread with 8 MB. process::exit inside it still ends the
/// process with its code.
#[cfg(not(all(windows, target_env = "msvc")))]
fn main() {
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
