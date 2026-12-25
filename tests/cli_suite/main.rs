#[path = "../common/mod.rs"]
mod common;
#[path = "../support/mod.rs"]
mod support;

mod activity;
mod audit;
mod audit_prefix;
mod backup;
mod cli;
mod cli_help;
mod config;
mod context;
mod find;
#[cfg(all(feature = "code", feature = "memory", feature = "library"))]
mod frame;
mod grep;
#[cfg(feature = "library")]
mod index_build;
mod index_limits;
mod install_memory;
mod metrics;
mod models;
mod pack;
#[cfg(feature = "library")]
mod partial_scan;
mod per_source;
mod plugins;
mod readiness;
mod records;
mod run;
mod run_search;
mod safety;
mod search_batch;
mod search_default;
#[cfg(all(feature = "code", feature = "memory"))]
mod stack;
mod stats;
mod update;
mod usage;
mod window_read;
#[cfg(unix)]
mod wsl;
