use std::env;
use std::path::Path;

fn win_target() -> bool {
    env::var("CARGO_CFG_WINDOWS").is_ok()
}

fn android_target() -> bool {
    env::var("CARGO_CFG_TARGET_OS").is_ok_and(|v| v == "android")
}

fn is_compiler(compiler_name: &str) -> bool {
    env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|v| v == compiler_name)
}

fn lib_name() -> &'static str {
    if cfg!(any(feature = "sqlcipher", feature = "bundled-sqlcipher")) {
        "sqlcipher"
    } else {
        "sqlite3"
    }
}

fn main() {
    #[cfg(not(any(
        feature = "bundled",
        feature = "bundled-windows",
        feature = "bundled-sqlcipher"
    )))]
    compile_error!(
        "Footnote's libsqlite3-sys workspace patch only supports bundled SQLite 3.54.1 and bundled-sqlcipher-custom"
    );

    #[cfg(all(
        any(feature = "sqlcipher", feature = "bundled-sqlcipher"),
        not(feature = "bundled-sqlcipher-custom")
    ))]
    compile_error!(
        "Footnote's libsqlite3-sys workspace patch requires `bundled-sqlcipher-custom` when SQLCipher is enabled"
    );

    let out_dir = env::var("OUT_DIR").expect("OUT_DIR must be set");
    let out_path = Path::new(&out_dir).join("bindgen.rs");
    let lib_name = lib_name();

    let from = format!("{lib_name}/bindgen_bundled_version.rs");
    std::fs::copy(&from, &out_path).expect("Could not copy prebuilt bindings to OUT_DIR");
    println!("cargo:rerun-if-changed={from}");

    let include_dir = sqlcipher_src::source_dir();
    let source = include_dir.join(sqlcipher_src::SOURCE_FILE);
    println!("cargo:include={}", include_dir.display());
    println!("cargo:rerun-if-changed={}", source.display());

    let mut cfg = cc::Build::new();
    cfg.file(&source)
        .flag("-DSQLITE_CORE")
        .flag("-DSQLITE_DEFAULT_FOREIGN_KEYS=1")
        .flag("-DSQLITE_ENABLE_API_ARMOR")
        .flag("-DSQLITE_ENABLE_COLUMN_METADATA")
        .flag("-DSQLITE_ENABLE_DBSTAT_VTAB")
        .flag("-DSQLITE_ENABLE_FTS3")
        .flag("-DSQLITE_ENABLE_FTS3_PARENTHESIS")
        .flag("-DSQLITE_ENABLE_FTS5")
        .flag("-DSQLITE_ENABLE_JSON1")
        .flag("-DSQLITE_ENABLE_LOAD_EXTENSION=1")
        .flag("-DSQLITE_ENABLE_RTREE")
        .flag("-DSQLITE_ENABLE_STAT4")
        .flag("-DSQLITE_SOUNDEX")
        .flag("-DSQLITE_THREADSAFE=1")
        .flag("-DSQLITE_USE_URI")
        .flag("-DHAVE_USLEEP=1")
        .flag("-DHAVE_ISNAN")
        .flag("-D_POSIX_THREAD_SAFE_FUNCTIONS")
        .warnings(false);

    if cfg!(feature = "bundled-sqlcipher-custom") {
        cfg.flag("-DSQLITE_HAS_CODEC")
            .flag("-DSQLITE_EXTRA_INIT=sqlcipher_extra_init")
            .flag("-DSQLITE_EXTRA_SHUTDOWN=sqlcipher_extra_shutdown")
            .flag("-DHAVE_STDINT_H=1")
            .flag("-DSQLCIPHER_CRYPTO_CUSTOM=footnote_rust_crypto_setup");
    }

    if android_target() {
        cfg.flag("-DSQLITE_TEMP_STORE=3");
    } else if cfg!(feature = "bundled-sqlcipher-custom") {
        cfg.flag("-DSQLITE_TEMP_STORE=2");
    }

    if cfg!(feature = "with-asan") {
        cfg.flag("-fsanitize=address");
    }

    if env::var("CARGO_CFG_TARGET_FEATURE").is_ok_and(|v| v.split(',').any(|tf| tf == "crt-static"))
        && is_compiler("msvc")
    {
        cfg.static_crt(true);
    }

    if !win_target() {
        cfg.flag("-DHAVE_LOCALTIME_R");
    }

    if cfg!(feature = "unlock_notify") {
        cfg.flag("-DSQLITE_ENABLE_UNLOCK_NOTIFY");
    }
    if cfg!(feature = "column_metadata") {
        cfg.flag("-DSQLITE_ENABLE_COLUMN_METADATA");
    }
    if cfg!(feature = "preupdate_hook") {
        cfg.flag("-DSQLITE_ENABLE_PREUPDATE_HOOK");
    }
    if cfg!(feature = "session") {
        cfg.flag("-DSQLITE_ENABLE_SESSION");
    }

    if let Ok(limit) = env::var("SQLITE_MAX_VARIABLE_NUMBER") {
        cfg.flag(format!("-DSQLITE_MAX_VARIABLE_NUMBER={limit}"));
    }
    println!("cargo:rerun-if-env-changed=SQLITE_MAX_VARIABLE_NUMBER");

    if let Ok(limit) = env::var("SQLITE_MAX_EXPR_DEPTH") {
        cfg.flag(format!("-DSQLITE_MAX_EXPR_DEPTH={limit}"));
    }
    println!("cargo:rerun-if-env-changed=SQLITE_MAX_EXPR_DEPTH");

    if let Ok(limit) = env::var("SQLITE_MAX_COLUMN") {
        cfg.flag(format!("-DSQLITE_MAX_COLUMN={limit}"));
    }
    println!("cargo:rerun-if-env-changed=SQLITE_MAX_COLUMN");

    if let Ok(extras) = env::var("LIBSQLITE3_FLAGS") {
        for extra in extras.split_whitespace() {
            if extra.starts_with("-D") || extra.starts_with("-U") {
                cfg.flag(extra);
            } else if extra.starts_with("SQLITE_") {
                cfg.flag(format!("-D{extra}"));
            } else {
                panic!("Don't understand {extra} in LIBSQLITE3_FLAGS");
            }
        }
    }
    println!("cargo:rerun-if-env-changed=LIBSQLITE3_FLAGS");

    cfg.compile(lib_name);
    println!("cargo:lib_dir={out_dir}");
}
