use super::*;

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub raw: bool,
    pub no_store: bool,
    pub stdin_mode: bool,
    pub rewrite: Option<String>,
    pub family_override: Option<CommandFamily>,
    /// Leave out the closing `[footnote: …]` line: the hook sets it when the output is piped into `tail`.
    pub no_footer: bool,
    /// Leave the program's stderr on Footnote's stderr instead of merging it into the filtered output: the hook sets it
    /// when the agent sent stderr elsewhere (`2>/dev/null`, `2>err.txt`).
    pub raw_stderr: bool,
    pub command: Vec<String>,
}

/// Execute `footnote run` directly, writing filtered (or raw) output to stdout and exiting with the child's exit code.
pub fn run_cli(opts: &RunOptions) -> i32 {
    if let Some(cmd) = &opts.rewrite {
        if let Some(rewritten) = rewrite_command(cmd) {
            println!("{rewritten}");
            return 0;
        }
        return 1;
    }
    match run_inner(opts) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("footnote run: {e:#}");
            1
        }
    }
}

/// `ls -t`, `ls -lt`, `--time-style`, `--full-time`: the listing is about dates, so the filter keeps them.
/// `command` is empty in `--stdin` mode, where only `--family` says what the piped text is.
pub(super) fn listing_shows_time(family: CommandFamily, command: &[String]) -> bool {
    family == CommandFamily::Listing
        && command.get(1..).unwrap_or_default().iter().any(|a| {
            a.starts_with("--time")
                || a == "--full-time"
                || (a.starts_with('-') && !a.starts_with("--") && a.contains('t'))
        })
}

/// `git status -s`, `--short`, `-sb`, `--porcelain[=v]`, `-z`: the two-column `XY path` format is machine-readable, and
/// its leading space says the change is unstaged, so the filter must not touch it (#544).
pub(super) fn git_status_is_machine_format(command: &[String]) -> bool {
    let Some(at) = command.iter().position(|a| a == "status") else {
        return false;
    };
    command[at + 1..]
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| {
            a == "--short"
                || a == "--porcelain"
                || a.starts_with("--porcelain=")
                || (a.starts_with('-')
                    && !a.starts_with("--")
                    && !a.starts_with("-u")
                    && a.contains(['s', 'z']))
        })
}

pub(super) fn is_real_nonlink_file(path: &Path) -> bool {
    footnote_core::no_links(path).is_ok()
        && std::fs::symlink_metadata(path)
            .is_ok_and(|m| !footnote_core::is_link_meta(&m) && m.is_file())
}

pub(super) fn is_real_nonlink_dir(path: &Path) -> bool {
    footnote_core::no_links(path).is_ok()
        && std::fs::symlink_metadata(path)
            .is_ok_and(|m| !footnote_core::is_link_meta(&m) && m.is_dir())
}

/// Suggest `PYTHONPATH=src` on failing non-stdin Python runs whose missing top-level module lives under `cwd/src/`.
pub(super) fn python_src_import_hint_with(
    cwd: &Path,
    exit_code: i32,
    output: &str,
    pythonpath: Option<&std::ffi::OsStr>,
) -> Option<String> {
    if exit_code == 0 {
        return None;
    }
    if let Some(pp) = pythonpath {
        for entry in std::env::split_paths(pp) {
            if entry.file_name().and_then(|n| n.to_str()) == Some("src") {
                return None;
            }
        }
    }
    let prefix = "ModuleNotFoundError: No module named '";
    let rest = output.split_once(prefix)?.1;
    let (raw_mod, _) = rest.split_once('\'')?;
    let top = raw_mod.split('.').next()?;
    if top.is_empty()
        || top.len() > 128
        || !top.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }
    let src_dir = cwd.join("src");
    if !is_real_nonlink_dir(&src_dir) {
        return None;
    }
    let has_pkg = is_real_nonlink_file(&src_dir.join(top).join("__init__.py"))
        || is_real_nonlink_file(&src_dir.join(format!("{top}.py")));
    has_pkg.then(|| format!("footnote hint: '{top}' lives under src/ — rerun with PYTHONPATH=src"))
}

pub(super) fn python_src_import_hint(cwd: &Path, exit_code: i32, output: &str) -> Option<String> {
    python_src_import_hint_with(
        cwd,
        exit_code,
        output,
        std::env::var_os("PYTHONPATH").as_deref(),
    )
}

pub(super) fn format_output_with_hint(text: &str, hint: Option<&str>) -> String {
    match hint {
        Some(h) if !text.contains(h) => {
            let trimmed = text.trim_end_matches('\n');
            if trimmed.is_empty() {
                format!("{h}\n")
            } else {
                format!("{trimmed}\n{h}\n")
            }
        }
        _ => text.to_string(),
    }
}

pub(super) fn emit_stdout_with_hint(
    body: &str,
    cwd: &Path,
    exit_code: i32,
    raw_output: &str,
    stdin_mode: bool,
) -> usize {
    let hint = if stdin_mode {
        None
    } else {
        python_src_import_hint(cwd, exit_code, raw_output)
    };
    let text = format_output_with_hint(body, hint.as_deref());
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
    text.len()
}

pub(super) fn write_stdout(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

/// Where the input came from: a finished run to print as is, or output to filter.
pub(super) enum Input {
    Done(i32),
    Captured {
        raw_output: String,
        exit_code: i32,
        family: CommandFamily,
    },
}

/// Read stdin or run the command (behind the Windows Application Control circuit breaker).
pub(super) fn read_input(opts: &RunOptions, cwd: &Path) -> Result<Input> {
    if opts.stdin_mode {
        let mut input = std::io::stdin().lock();
        let mut bytes = Vec::new();
        input
            .by_ref()
            .take(MAX_STORE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_STORE_BYTES {
            let mut output = std::io::stdout().lock();
            output.write_all(&bytes)?;
            std::io::copy(&mut input, &mut output)?;
            return Ok(Input::Done(0));
        }
        let raw_output = String::from_utf8(bytes).context("read stdin")?;
        let family = opts.family_override.unwrap_or(CommandFamily::Generic);
        return Ok(Input::Captured {
            raw_output,
            exit_code: 0,
            family,
        });
    }
    if opts.command.is_empty() {
        bail!("expected a command after `--` (e.g. `footnote run -- cargo test`)");
    }
    let family = opts
        .family_override
        .unwrap_or_else(|| classify_command(&opts.command));
    let cargo = matches!(family, CommandFamily::CargoBuild | CommandFamily::CargoTest);
    // A chain (`cargo clippy; cargo test`) goes on after a blocked build: the next cargo command in this folder would
    // only raise the same Windows alerts again.
    if cargo && let Some(blocked) = wac_blocked_recently(cwd) {
        write_stdout(&format!(
            "footnote: `{}` not run: `{blocked}` was just blocked by Windows Application Control (os error 4551) in this \
             folder, and would be again. Build in Docker or WSL 2 (HOW-TO.md), or run it again in {WAC_CIRCUIT_SECS} s.\n",
            opts.command.join(" ")
        ));
        return Ok(Input::Done(101));
    }
    let (combined, exit_code, blocked) = spawn_and_capture(&opts.command, opts.raw_stderr, cargo)?;
    if blocked {
        record_wac_block(cwd, &opts.command);
    }
    Ok(match combined {
        Some(raw_output) => Input::Captured {
            raw_output,
            exit_code,
            family,
        },
        None => Input::Done(exit_code),
    })
}

/// Filter `raw_output`; a panic in a filter falls back to the raw text. Uniform JSON-array compaction reports as
/// `JsonArray` so `footnote gain` attributes it cleanly (#381).
pub(super) fn filter_stage(
    opts: &RunOptions,
    family: CommandFamily,
    raw_output: &str,
    has_secrets: bool,
    exit_code: i32,
) -> (CommandFamily, String) {
    let shows_time = listing_shows_time(family, &opts.command);
    let family_sub = if family == CommandFamily::Listing {
        shows_time.then_some("time")
    } else if family == CommandFamily::Git && git_status_is_machine_format(&opts.command) {
        Some("status-machine")
    } else {
        subcommand_of(&opts.command)
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if matches!(family, CommandFamily::Generic | CommandFamily::JsonArray)
            && !has_secrets
            && let Some(compact) = filter_json_array(raw_output)
        {
            return (CommandFamily::JsonArray, compact);
        }
        (
            family,
            filter_output_for_exit(family, family_sub, raw_output, exit_code),
        )
    }))
    .unwrap_or_else(|_| (family, raw_output.to_string()))
}

/// Everything `emit_raw` and the stages need to know about the run.
pub(super) struct RunCtx<'a> {
    opts: &'a RunOptions,
    cwd: &'a Path,
    raw_output: &'a str,
    exit_code: i32,
}

/// Print `ctx.raw_output` unchanged and log it. When `fail_sig` is given (a failing diagnostic run that passed
/// through raw), quietly keep a handle so an identical retry can emit a 3-line repeat delta without losing access to
/// the full diagnostic (#381).
pub(super) fn emit_raw(ctx: &RunCtx, family: CommandFamily, fail_sig: Option<String>) -> i32 {
    let raw_bytes = ctx.raw_output.len();
    if let Some(sig) = fail_sig
        && (512..=MAX_STORE_BYTES).contains(&raw_bytes)
        && let Ok(id) = store_raw_output(ctx.raw_output)
    {
        record_repeat_entry(
            ctx.cwd,
            &ctx.opts.command,
            sig,
            id,
            ctx.exit_code,
            raw_bytes,
        );
    }
    emit_stdout_with_hint(
        ctx.raw_output,
        ctx.cwd,
        ctx.exit_code,
        ctx.raw_output,
        ctx.opts.stdin_mode,
    );
    log_lean_run(family, raw_bytes, raw_bytes, None, ctx.exit_code);
    ctx.exit_code
}

/// The handle `decide` assumes while estimating the footer length before anything is stored.
pub(super) const PLACEHOLDER_HANDLE: &str = "h-000000000000";

/// The closing `[footnote: …]` line, shared by the length estimate (placeholder handle) and the final text.
pub(super) fn build_footer(
    family: CommandFamily,
    raw_bytes: usize,
    body_len: usize,
    handle: Option<&str>,
    no_footer: bool,
    has_secrets: bool,
) -> String {
    if no_footer {
        return "\n".to_string();
    }
    let pct = 100usize.saturating_sub(
        body_len
            .saturating_mul(100)
            .checked_div(raw_bytes)
            .unwrap_or(100),
    );
    let family = family.as_str();
    match handle {
        Some(id) => format!(
            "\n[footnote: {family} {raw_bytes}B -> {body_len}B (-{pct}%) | full: footnote output {id} [--grep|--search pat]]\n"
        ),
        None if has_secrets => format!(
            "\n[footnote: {family} {raw_bytes}B -> {body_len}B (-{pct}%) | full output not stored: potential credentials detected]\n"
        ),
        None => format!("\n[footnote: {family} {raw_bytes}B -> {body_len}B (-{pct}%)]\n"),
    }
}

/// Whether the raw output is kept behind a handle: never with credentials, `--no-store` or beyond the size cap.
pub(super) fn stores_raw(opts: &RunOptions, has_secrets: bool, raw_bytes: usize) -> bool {
    !has_secrets && !opts.no_store && raw_bytes <= MAX_STORE_BYTES
}

/// What `run_inner` prints for a filtered run.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The filtered text plus its footer is not shorter than the raw output.
    Raw,
    /// The trimmed filtered text to print with a footer.
    Filtered(String),
}

/// Pure: does the filtered text, with its footer, save bytes? The footer is estimated with the real formatter, so the
/// estimate cannot drift from the final text.
pub(super) fn decide(
    family: CommandFamily,
    raw_bytes: usize,
    candidate: &str,
    stores: bool,
    no_footer: bool,
    has_secrets: bool,
) -> Outcome {
    let body = candidate.trim_end();
    let handle = stores.then_some(PLACEHOLDER_HANDLE);
    let footer = build_footer(
        family,
        raw_bytes,
        body.len(),
        handle,
        no_footer,
        has_secrets,
    );
    if body.len() + footer.len() >= raw_bytes {
        Outcome::Raw
    } else {
        Outcome::Filtered(body.to_string())
    }
}

/// Repeat-failure delta (#381): collapse a repeated identical failing run to 3 lines referencing the prior handle.
/// Returns the signature to record when the run passes through raw, or `Err(exit_code)` once the delta is printed.
pub(super) fn repeat_stage(
    ctx: &RunCtx,
    family: CommandFamily,
    filtered_body: &str,
    eligible: bool,
) -> Result<Option<String>, i32> {
    if !eligible {
        return Ok(None);
    }
    let (cwd, command, exit_code, raw_bytes) = (
        ctx.cwd,
        &ctx.opts.command,
        ctx.exit_code,
        ctx.raw_output.len(),
    );
    if exit_code == 0 {
        clear_repeat_entry(cwd, command);
        return Ok(None);
    }
    let sig = failure_signature(filtered_body);
    if let Some((prior_handle, count)) = check_and_bump_repeat(cwd, command, &sig, exit_code)
        && let Some(repeat_out) = format_repeat_delta(
            family,
            command,
            exit_code,
            count,
            filtered_body,
            raw_bytes,
            &prior_handle,
        )
        && repeat_out.len() < raw_bytes
    {
        let emitted = emit_stdout_with_hint(
            &repeat_out,
            cwd,
            exit_code,
            ctx.raw_output,
            ctx.opts.stdin_mode,
        );
        log_lean_run(family, raw_bytes, emitted, None, exit_code);
        return Err(exit_code);
    }
    Ok(Some(sig))
}

pub(super) fn run_inner(opts: &RunOptions) -> Result<i32> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (raw_output, exit_code, family) = match read_input(opts, &cwd)? {
        Input::Done(code) => return Ok(code),
        Input::Captured {
            raw_output,
            exit_code,
            family,
        } => (raw_output, exit_code, family),
    };

    if opts.raw || raw_output.is_empty() {
        write_stdout(&raw_output);
        return Ok(exit_code);
    }

    let raw_bytes = raw_output.len();
    let has_secrets = contains_secrets(&raw_output);
    let (effective_family, filtered_body) =
        filter_stage(opts, family, &raw_output, has_secrets, exit_code);
    let ctx = RunCtx {
        opts,
        cwd: &cwd,
        raw_output: &raw_output,
        exit_code,
    };

    let repeat_eligible = !opts.stdin_mode
        && !opts.command.is_empty()
        && !has_secrets
        && !opts.no_store
        && matches!(
            effective_family,
            CommandFamily::CargoTest
                | CommandFamily::CargoBuild
                | CommandFamily::TestRunner
                | CommandFamily::Linter
        );
    let fail_sig = match repeat_stage(&ctx, effective_family, &filtered_body, repeat_eligible) {
        Ok(sig) => sig,
        Err(code) => return Ok(code),
    };

    if filtered_body.len() >= raw_bytes {
        return Ok(emit_raw(&ctx, effective_family, fail_sig));
    }

    #[cfg(feature = "code")]
    let code_links = if exit_code != 0 || has_error_markers(&filtered_body) {
        resolve_code_links(&cwd, &filtered_body)
    } else {
        String::new()
    };
    #[cfg(not(feature = "code"))]
    let code_links = String::new();

    let candidate_without_footer = if code_links.is_empty() {
        filtered_body
    } else {
        format!("{}\n{code_links}", filtered_body.trim_end())
    };

    let stores = stores_raw(opts, has_secrets, raw_bytes);
    let Outcome::Filtered(body) = decide(
        effective_family,
        raw_bytes,
        &candidate_without_footer,
        stores,
        opts.no_footer,
        has_secrets,
    ) else {
        return Ok(emit_raw(&ctx, effective_family, fail_sig));
    };

    // Only write handle after confirming shortening saves bytes and output is credential-free.
    let handle_id = if stores {
        store_raw_output(&raw_output).ok()
    } else {
        None
    };
    let footer = build_footer(
        effective_family,
        raw_bytes,
        body.len(),
        handle_id.as_deref(),
        opts.no_footer,
        has_secrets,
    );
    let final_out = format!("{body}{footer}");
    if final_out.len() >= raw_bytes {
        if let Some(id) = &handle_id {
            remove_handle(id);
        }
        return Ok(emit_raw(&ctx, effective_family, None));
    }

    if let (Some(sig), Some(id)) = (fail_sig, &handle_id) {
        record_repeat_entry(&cwd, &opts.command, sig, id.clone(), exit_code, raw_bytes);
    }
    let emitted = emit_stdout_with_hint(&final_out, &cwd, exit_code, &raw_output, opts.stdin_mode);
    log_lean_run(
        effective_family,
        raw_bytes,
        emitted,
        handle_id.as_deref(),
        exit_code,
    );
    Ok(exit_code)
}

/// The program `name` names, found the way the agent's shell finds it. On Windows `Command::new` looks in the system
/// folders before `PATH` and tries only `.exe`, so `find` would start `C:\Windows\System32\find.exe` instead of the
/// `find` the shell runs, and `npx`, `npm` and other `.cmd` shims would not start at all.
pub(super) fn resolve_program(name: &str) -> std::ffi::OsString {
    #[cfg(windows)]
    if !name.contains(['/', '\\', ':']) {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let exts: Vec<String> = pathext
            .split(';')
            .map(str::to_ascii_lowercase)
            .filter(|e| matches!(e.as_str(), ".com" | ".exe" | ".bat" | ".cmd"))
            .collect();
        let has_ext = Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| exts.iter().any(|x| x[1..].eq_ignore_ascii_case(e)));
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            if has_ext {
                if dir.join(name).is_file() {
                    return dir.join(name).into_os_string();
                }
                continue;
            }
            for ext in &exts {
                let p = dir.join(format!("{name}{ext}"));
                if p.is_file() {
                    return p.into_os_string();
                }
            }
        }
    }
    name.into()
}

/// How Rust prints `ERROR_SYSTEM_INTEGRITY_POLICY_VIOLATION`: Windows Application Control (Smart App Control, WDAC) refused to
/// start a program. Cargo hits it on the first build script it compiled (#392). The text before it is in the system's
/// language; this part is not.
pub(super) const WAC_BLOCK: &[u8] = b"(os error 4551)";

/// How long cargo commands in a folder where one was just blocked are not started again: long enough for the rest of a
/// chain typed on one line, short enough not to be in the way once the cause is gone.
pub(super) const WAC_CIRCUIT_SECS: u64 = 15;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct WacBlock {
    command: String,
    at: u64,
}

pub(super) fn wac_blocks_path() -> Result<PathBuf> {
    let dir = crate::state::state_dir()?.join("usage");
    crate::state::ensure_private_dir(&dir)?;
    Ok(dir.join("wac-blocked.json"))
}

pub(super) fn wac_key(cwd: &Path) -> String {
    footnote_core::hash(cwd.to_string_lossy().as_bytes())[..16].to_string()
}

pub(super) fn load_wac_blocks(path: &Path) -> BTreeMap<String, WacBlock> {
    let now = footnote_core::now_secs();
    let mut blocks: BTreeMap<String, WacBlock> = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    blocks.retain(|_, b| now.saturating_sub(b.at) < WAC_CIRCUIT_SECS);
    blocks
}

/// The cargo command blocked in `cwd` within the last `WAC_CIRCUIT_SECS` seconds, if any.
pub(super) fn wac_blocked_recently(cwd: &Path) -> Option<String> {
    let path = wac_blocks_path().ok()?;
    load_wac_blocks(&path)
        .remove(&wac_key(cwd))
        .map(|b| b.command)
}

pub(super) fn record_wac_block(cwd: &Path, cmd: &[String]) {
    let Ok(path) = wac_blocks_path() else {
        return;
    };
    let mut blocks = load_wac_blocks(&path);
    blocks.insert(
        wac_key(cwd),
        WacBlock {
            command: cmd.join(" "),
            at: footnote_core::now_secs(),
        },
    );
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec(&blocks)
        && fs::write(&tmp, bytes).is_ok()
    {
        let _ = fs::rename(&tmp, &path);
    }
}

/// Adds one argument. On Windows an argument with a `"` and no whitespace is quoted here: Rust leaves it bare
/// (`\"discover`), and MSYS programs such as Git's grep then take the rest of the command line as part of it (#345).
/// Never for a `.bat` or `.cmd` program: `cmd.exe` parses those arguments, and only Rust's own escaping is safe there.
pub(super) fn push_arg(command: &mut Command, arg: &str) {
    #[cfg(windows)]
    if arg.contains('"') && !arg.contains([' ', '\t']) && !is_batch(command.get_program()) {
        use std::os::windows::process::CommandExt;
        let mut quoted = String::from("\"");
        let mut backslashes = 0;
        for c in arg.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                    quoted.push('"');
                    backslashes = 0;
                }
                _ => {
                    quoted.push_str(&"\\".repeat(backslashes));
                    quoted.push(c);
                    backslashes = 0;
                }
            }
        }
        quoted.push_str(&"\\".repeat(backslashes * 2));
        quoted.push('"');
        command.raw_arg(quoted);
        return;
    }
    command.arg(arg);
}

#[cfg(windows)]
pub(super) fn is_batch(program: &std::ffi::OsStr) -> bool {
    Path::new(program)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("bat") || e.eq_ignore_ascii_case("cmd"))
}

/// Runs `cmd` and returns its output (`None` once it outgrew the store and was streamed), its exit code, and whether Windows
/// Application Control blocked a program it started. With `stop_on_wac` (cargo), the first block ends the run.
pub(super) fn spawn_and_capture(
    cmd: &[String],
    raw_stderr: bool,
    stop_on_wac: bool,
) -> Result<(Option<String>, i32, bool)> {
    let mut command = Command::new(resolve_program(&cmd[0]));
    for arg in &cmd[1..] {
        push_arg(&mut command, arg);
    }
    let mut child = command
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(if raw_stderr {
            Stdio::inherit()
        } else {
            Stdio::piped()
        })
        .spawn()
        .with_context(|| format!("failed to spawn `{}`", cmd[0]))?;

    let out = child.stdout.take().context("child stdout")?;
    let err = child.stderr.take();
    // Drain both pipes concurrently. Once the combined budget is exceeded, bypass
    // compaction and forward bytes as they arrive without persisting raw output.
    let (sender, receiver) = std::sync::mpsc::sync_channel(4);
    let pump = |mut pipe: Box<dyn Read + Send>,
                stderr,
                tx: std::sync::mpsc::SyncSender<(bool, Vec<u8>)>| {
        std::thread::spawn(move || -> std::io::Result<()> {
            let mut buf = [0u8; 32 * 1024];
            loop {
                let n = match pipe.read(&mut buf) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    result => result?,
                };
                if n == 0 || tx.send((stderr, buf[..n].to_vec())).is_err() {
                    break;
                }
            }
            Ok(())
        })
    };
    let err_reader = err.map(|err| pump(Box::new(err), true, sender.clone()));
    let out_reader = pump(Box::new(out), false, sender);
    let (mut stdout_bytes, mut stderr_bytes) = (Vec::new(), Vec::new());
    let mut streaming = false;
    let mut blocked = false;
    let mut output = std::io::stdout().lock();
    let drained = (|| -> std::io::Result<()> {
        for (stderr, chunk) in receiver {
            if !streaming && stdout_bytes.len() + stderr_bytes.len() + chunk.len() > MAX_STORE_BYTES
            {
                streaming = true;
                output.write_all(&stderr_bytes)?;
                output.write_all(&stdout_bytes)?;
                stdout_bytes.clear();
                stderr_bytes.clear();
            }
            if streaming {
                output.write_all(&chunk)?;
            } else if stderr {
                stderr_bytes.extend_from_slice(&chunk);
                // Only the new bytes, plus enough before them for a mark split across two reads.
                let from = stderr_bytes
                    .len()
                    .saturating_sub(chunk.len() + WAC_BLOCK.len() - 1);
                if stop_on_wac
                    && !blocked
                    && stderr_bytes[from..]
                        .windows(WAC_BLOCK.len())
                        .any(|w| w == WAC_BLOCK)
                {
                    blocked = true;
                    // Ends the build scripts cargo started too: each blocked one would raise its own alert.
                    footnote_core::kill_process_tree(&mut child);
                }
            } else {
                stdout_bytes.extend_from_slice(&chunk);
            }
        }
        Ok(())
    })();
    if drained.is_err() {
        footnote_core::kill_process_tree(&mut child);
    }
    let exit_code = child
        .wait()
        .context("wait for child process")?
        .code()
        .unwrap_or(1);
    out_reader
        .join()
        .map_err(|_| anyhow::anyhow!("stdout reader failed"))??;
    if let Some(err_reader) = err_reader {
        err_reader
            .join()
            .map_err(|_| anyhow::anyhow!("stderr reader failed"))??;
    }
    drained?;
    if streaming {
        return Ok((None, exit_code, blocked));
    }

    let stdout_str = String::from_utf8_lossy(&stdout_bytes);
    let stderr_str = String::from_utf8_lossy(&stderr_bytes);

    let combined = match (stdout_str.is_empty(), stderr_str.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout_str.into_owned(),
        (true, false) => stderr_str.into_owned(),
        (false, false) => {
            if stderr_str.ends_with('\n') {
                format!("{stderr_str}{stdout_str}")
            } else {
                format!("{stderr_str}\n{stdout_str}")
            }
        }
    };
    Ok((Some(combined), exit_code, blocked))
}
