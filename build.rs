// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: engine-64e7454c39966bce

//! Gives the `footnote` binary an 8 MB main-thread stack on MSVC targets, where the default is 1 MB (#265, #247). With it
//! `main` runs the command directly instead of on a spawned thread. A build script applies to every `cargo build`, so
//! release (`dist`) builds get it too.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
        // ort-sys's prebuilt Windows static library links DirectML/D3D12/DXGI even on CPU-only builds.
        // Delay-load them so footnote.exe starts on Windows Server Core without DirectML.dll and avoids
        // loading DX12 DLLs on every CLI and hook invocation.
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:directml.dll");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3d12.dll");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:dxgi.dll");
        println!("cargo:rustc-link-lib=delayimp");
    }
}
