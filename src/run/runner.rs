use super::*;
use crate::atomic::{is_real_nonlink_dir, is_real_nonlink_file};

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
    /// `--max-bytes`: clip what is printed to this many bytes, and about 4.5% more once JSON-escaped ([`OutputCap`]).
    pub max_bytes: Option<usize>,
    pub command: Vec<String>,
}

impl RunOptions {
    /// The inline ceiling in force; `--raw` has none.
    pub(super) fn cap(&self) -> Option<OutputCap> {
        self.max_bytes.filter(|_| !self.raw).map(OutputCap::new)
    }
}

/// Smallest `--max-bytes` the command line accepts: the footer, the cut notice and a Python hint fit in it.
pub const MIN_OUTPUT_CAP: usize = 512;

/// A host's inline ceiling on one tool output, in raw bytes and in bytes inside a JSON string: Antigravity measures the
/// escaped text and moves a longer one to a file the agent has to read back (#1003).
#[derive(Debug, Clone, Copy)]
pub(super) struct OutputCap {
    pub raw: usize,
    pub wire: usize,
}

impl OutputCap {
    /// `--max-bytes 8800` allows 9,200 bytes once escaped.
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            raw: max_bytes,
            wire: max_bytes.saturating_add(max_bytes / 22),
        }
    }

    pub(super) fn fits(self, text: &str) -> bool {
        text.len() <= self.raw && json_wire_len(text) <= self.wire
    }
}

pub(super) fn wire_len_of(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        '\0'..='\u{1f}' => 6,
        _ => c.len_utf8(),
    }
}

/// The bytes `text` takes between the quotes of a JSON string.
pub(super) fn json_wire_len(text: &str) -> usize {
    text.chars().map(wire_len_of).sum()
}

/// Byte length of the longest run of `chars` within both budgets.
fn len_within(chars: impl Iterator<Item = char>, raw: usize, wire: usize) -> usize {
    let (mut bytes, mut escaped) = (0, 0);
    for c in chars {
        escaped += wire_len_of(c);
        if bytes + c.len_utf8() > raw || escaped > wire {
            break;
        }
        bytes += c.len_utf8();
    }
    bytes
}

/// Where the head of `s` within the budgets ends: after a whole line when that keeps at least half of it.
fn head_end(s: &str, raw: usize, wire: usize) -> usize {
    let end = len_within(s.chars(), raw, wire);
    if end == s.len() {
        return end;
    }
    match s[..end].rfind('\n') {
        Some(at) if at >= end / 2 => at + 1,
        _ => end,
    }
}

/// Where the tail of `s` within the budgets starts: at the next line when that keeps at least half of it.
fn tail_start(s: &str, raw: usize, wire: usize) -> usize {
    let start = s.len() - len_within(s.chars().rev(), raw, wire);
    if start == 0 || s[..start].ends_with('\n') {
        return start;
    }
    match s[start..].find('\n') {
        Some(at) if at < (s.len() - start) / 2 => start + at + 1,
        _ => start,
    }
}

/// The marker of the Markdown fence (``` or ~~~) still open at the end of `text`.
pub(super) fn open_fence(text: &str) -> Option<String> {
    let mut open: Option<(char, usize)> = None;
    for line in text.lines() {
        let fence = line.trim_start_matches(' ');
        if line.len() - fence.len() > 3 {
            continue;
        }
        let Some(mark) = fence.chars().next().filter(|c| matches!(c, '`' | '~')) else {
            continue;
        };
        let rest = fence.trim_start_matches(mark);
        let count = fence.len() - rest.len();
        match open {
            None if count >= 3 && !(mark == '`' && rest.contains('`')) => {
                open = Some((mark, count));
            }
            Some((m, n)) if m == mark && count >= n && rest.trim().is_empty() => open = None,
            _ => {}
        }
    }
    open.map(|(mark, count)| std::iter::repeat_n(mark, count).collect())
}

fn close_fence(text: &mut String) {
    if let Some(fence) = open_fence(text) {
        text.push('\n');
        text.push_str(&fence);
    }
}

/// The head and tail of `body` within the budgets, with a line naming what was cut between them. A Markdown fence open
/// at the cut is closed, and reopened when the tail starts inside one. `handle` goes into that line when no footer will.
fn clip_middle(body: &str, raw: usize, wire: usize, handle: Option<&str>) -> String {
    let head = head_end(body, raw / 2, wire / 2);
    let tail = head
        + tail_start(
            &body[head..],
            raw.saturating_sub(head),
            wire.saturating_sub(json_wire_len(&body[..head])),
        );
    if tail == head {
        return body.to_string();
    }
    let mut out = body[..head].trim_end_matches(['\r', '\n']).to_string();
    close_fence(&mut out);
    if !out.is_empty() {
        out.push('\n');
    }
    let cut = tail - head;
    out.push_str(&match handle {
        Some(id) => format!("[... {cut}B clipped: footnote output {id} ...]"),
        None => format!("[... {cut}B clipped to fit the inline cap ...]"),
    });
    let kept_tail = body[tail..].trim_end_matches(['\r', '\n']);
    if !kept_tail.is_empty() {
        out.push('\n');
        if let Some(fence) = open_fence(&body[..tail]) {
            out.push_str(&fence);
            out.push('\n');
        }
        out.push_str(kept_tail);
    }
    close_fence(&mut out);
    out
}

/// `body` clipped so that it, its `footer` and the `hint` printed after them fit `cap`. `footer` gets the length of the
/// body it closes. The hint is not part of what is returned.
pub(super) fn fit_to_cap(
    cap: OutputCap,
    body: &str,
    handle: Option<&str>,
    hint: Option<&str>,
    footer: impl Fn(usize) -> String,
) -> String {
    let body = body.trim_end();
    let (mut raw, mut wire) = (cap.raw, cap.wire);
    loop {
        let kept = clip_middle(body, raw, wire, handle);
        let framed = format!("{kept}{}", footer(kept.len()));
        let printed = format_output_with_hint(&framed, hint);
        let over = printed
            .len()
            .saturating_sub(cap.raw)
            .max(json_wire_len(&printed).saturating_sub(cap.wire));
        if over == 0 || raw == 0 {
            return framed;
        }
        raw = raw.saturating_sub(over);
        wire = wire.saturating_sub(over);
    }
}

/// A summary `OutputSpooler` already closed with its footer, clipped to `cap` with that footer kept.
pub(super) fn cap_summary(cap: OutputCap, summary: &str, no_footer: bool) -> String {
    if cap.fits(summary) {
        return summary.to_string();
    }
    let at = (!no_footer)
        .then(|| summary.rfind("\n[footnote: "))
        .flatten()
        .unwrap_or(summary.len());
    let (body, footer) = summary.split_at(at);
    let footer = if footer.is_empty() { "\n" } else { footer };
    let before = format!("-> {}B ", body.len());
    fit_to_cap(cap, body, None, None, |len| {
        footer.replacen(&before, &format!("-> {len}B "), 1)
    })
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
    write_stdout(&text);
    text.len()
}

pub(super) fn write_stdout(text: &str) {
    let mut stdout = std::io::stdout().lock();
    if let Err(err) = stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
        && err.kind() != std::io::ErrorKind::BrokenPipe
    {
        eprintln!("footnote run: stdout write failed: {err}");
    }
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
        let family = opts.family_override.unwrap_or(CommandFamily::Generic);
        if bytes.len() > MAX_STORE_BYTES {
            let mut output = std::io::stdout().lock();
            if opts.raw {
                output.write_all(&bytes)?;
                std::io::copy(&mut input, &mut output)?;
                return Ok(Input::Done(0));
            }
            let mut spooler = OutputSpooler::new(!opts.no_store, None);
            spooler.push_chunk(&bytes);
            let mut buf = [0u8; 32 * 1024];
            loop {
                let n = match input.read(&mut buf) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    result => result?,
                };
                if n == 0 {
                    break;
                }
                spooler.push_chunk(&buf[..n]);
            }
            let (mut summary, total_bytes, handle_id) = spooler.finish(family, opts.no_footer);
            if let Some(cap) = opts.cap() {
                summary = cap_summary(cap, &summary, opts.no_footer);
            }
            output.write_all(summary.as_bytes())?;
            output.flush()?;
            log_lean_run(family, total_bytes, summary.len(), handle_id.as_deref(), 0);
            return Ok(Input::Done(0));
        }
        if opts.raw {
            let mut output = std::io::stdout().lock();
            output.write_all(&bytes)?;
            output.flush()?;
            return Ok(Input::Done(0));
        }
        let raw_output = String::from_utf8_lossy(&bytes).into_owned();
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
    let cfg = CaptureConfig {
        raw: opts.raw,
        no_store: opts.no_store,
        no_footer: opts.no_footer,
        raw_stderr: opts.raw_stderr,
        stop_on_wac: cargo,
        family,
        max_store_bytes: MAX_STORE_BYTES,
        outputs_dir: None,
    };
    // Without `--raw`, the capture itself prints only the summary of an output too large to store whole: under a cap it
    // is held back to be clipped.
    let cap = opts.cap();
    let mut summary = Vec::new();
    let mut stdout = std::io::stdout().lock();
    let sink: &mut dyn Write = if cap.is_some() {
        &mut summary
    } else {
        &mut stdout
    };
    let (combined, exit_code, blocked) = spawn_and_capture_with(&opts.command, &cfg, sink)?;
    if let Some(cap) = cap
        && !summary.is_empty()
    {
        write_stdout(&cap_summary(
            cap,
            &String::from_utf8_lossy(&summary),
            opts.no_footer,
        ));
    }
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
        let tried_json = matches!(family, CommandFamily::Generic | CommandFamily::JsonArray);
        if tried_json
            && !has_secrets
            && let Some(compact) = filter_json_array_with_secret_flag(raw_output, false)
        {
            return (CommandFamily::JsonArray, compact);
        }
        (
            family,
            filter_output_inner_with_secret_flag(
                family,
                family_sub,
                raw_output,
                Some(exit_code),
                has_secrets,
                !tried_json,
            ),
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
    has_secrets: bool,
}

impl RunCtx<'_> {
    fn hint(&self) -> Option<String> {
        (!self.opts.stdin_mode)
            .then(|| python_src_import_hint(self.cwd, self.exit_code, self.raw_output))
            .flatten()
    }

    /// The inline cap that `text` and its hint do not fit, if there is one.
    fn exceeded_cap(&self, text: &str) -> Option<OutputCap> {
        let cap = self.opts.cap()?;
        (!cap.fits(&format_output_with_hint(text, self.hint().as_deref()))).then_some(cap)
    }
}

/// The handle for output about to be clipped, under the same rule as any shortened output ([`stores_raw`]).
pub(super) fn clip_handle(
    opts: &RunOptions,
    has_secrets: bool,
    raw_output: &str,
    store: impl FnOnce(&str) -> Result<String>,
) -> Option<String> {
    stores_raw(opts, has_secrets, raw_output.len())
        .then(|| store(raw_output).ok())
        .flatten()
}

/// Print `source` (the filtered text, or the raw output when filtering saved nothing) clipped to `cap`, and log it.
fn emit_clipped(
    ctx: &RunCtx,
    cap: OutputCap,
    family: CommandFamily,
    source: &str,
    handle: Option<String>,
    fail_sig: Option<String>,
    failed_tests: Vec<String>,
) -> i32 {
    let raw_bytes = ctx.raw_output.len();
    let no_footer = ctx.opts.no_footer;
    let text = fit_to_cap(
        cap,
        source,
        handle.as_deref().filter(|_| no_footer),
        ctx.hint().as_deref(),
        |len| {
            build_footer(
                family,
                raw_bytes,
                len,
                handle.as_deref(),
                no_footer,
                ctx.has_secrets,
            )
        },
    );
    if let (Some(sig), Some(id)) = (fail_sig, &handle) {
        record_repeat_entry(
            ctx.cwd,
            &ctx.opts.command,
            sig,
            id.clone(),
            ctx.exit_code,
            raw_bytes,
            failed_tests,
        );
    }
    let emitted = emit_stdout_with_hint(
        &text,
        ctx.cwd,
        ctx.exit_code,
        ctx.raw_output,
        ctx.opts.stdin_mode,
    );
    log_lean_run(family, raw_bytes, emitted, handle.as_deref(), ctx.exit_code);
    ctx.exit_code
}

/// Print `ctx.raw_output` unchanged (clipped when it is over the inline cap) and log it. When `fail_sig` is given (a failing diagnostic run that passed
/// through raw), quietly keep a handle so an identical retry can emit a 3-line repeat delta without losing access to
/// the full diagnostic (#381).
pub(super) fn emit_raw(
    ctx: &RunCtx,
    family: CommandFamily,
    fail_sig: Option<String>,
    failed_tests: Vec<String>,
) -> i32 {
    let raw_bytes = ctx.raw_output.len();
    if let Some(cap) = ctx.exceeded_cap(ctx.raw_output) {
        let handle = clip_handle(ctx.opts, ctx.has_secrets, ctx.raw_output, store_raw_output);
        return emit_clipped(
            ctx,
            cap,
            family,
            ctx.raw_output,
            handle,
            fail_sig,
            failed_tests,
        );
    }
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
            failed_tests,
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
        && ctx.exceeded_cap(&repeat_out).is_none()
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
        has_secrets,
    };

    let repeat_eligible = !opts.stdin_mode
        && !opts.command.is_empty()
        && !has_secrets
        && !opts.no_store
        && matches!(
            effective_family,
            CommandFamily::CargoTest
                | CommandFamily::CargoBuild
                | CommandFamily::CBuild
                | CommandFamily::CTest
                | CommandFamily::TestRunner
                | CommandFamily::Linter
        );
    let fail_sig = match repeat_stage(&ctx, effective_family, &filtered_body, repeat_eligible) {
        Ok(sig) => sig,
        Err(code) => return Ok(code),
    };

    let failed_tests = if repeat_eligible
        && exit_code != 0
        && matches!(
            effective_family,
            CommandFamily::CargoTest | CommandFamily::CTest | CommandFamily::TestRunner
        ) {
        extract_failed_tests(&raw_output)
    } else {
        Vec::new()
    };

    let filtered_body = if let Some(ref sig) = fail_sig
        && let Some(delta) = check_partial_delta(&cwd, &opts.command, sig, &failed_tests)
    {
        let partial = format_partial_delta(&delta, &raw_output, &filtered_body);
        if partial.len() < raw_bytes {
            partial
        } else {
            filtered_body
        }
    } else {
        filtered_body
    };

    if filtered_body.len() >= raw_bytes {
        return Ok(emit_raw(&ctx, effective_family, fail_sig, failed_tests));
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
        return Ok(emit_raw(&ctx, effective_family, fail_sig, failed_tests));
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
        return Ok(emit_raw(&ctx, effective_family, None, Vec::new()));
    }
    if let Some(cap) = ctx.exceeded_cap(&final_out) {
        return Ok(emit_clipped(
            &ctx,
            cap,
            effective_family,
            &body,
            handle_id,
            fail_sig,
            failed_tests,
        ));
    }

    if let (Some(sig), Some(id)) = (fail_sig, &handle_id) {
        record_repeat_entry(
            &cwd,
            &opts.command,
            sig,
            id.clone(),
            exit_code,
            raw_bytes,
            failed_tests,
        );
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
    let _lock = super::hook::lock_run_state_file(&path)?;
    load_wac_blocks(&path)
        .remove(&wac_key(cwd))
        .map(|b| b.command)
}

pub(super) fn record_wac_block(cwd: &Path, cmd: &[String]) {
    let Ok(path) = wac_blocks_path() else {
        return;
    };
    let Some(_lock) = super::hook::lock_run_state_file(&path) else {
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
    if let Ok(bytes) = serde_json::to_vec(&blocks)
        && let Err(err) = crate::atomic::write_bytes_atomic(&path, &bytes)
    {
        eprintln!("footnote run: failed to persist WAC block state: {err}");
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

const SPOOL_HEAD_LINES: usize = 20;
const SPOOL_TAIL_LINES: usize = 20;
const SPOOL_MAX_ERROR_LINES: usize = 40;
const SPOOL_MAX_LINE_BYTES: usize = 2048;
const SPOOL_SECRET_OVERLAP_BYTES: usize = 256;

/// Configuration for `spawn_and_capture_with`.
pub(super) struct CaptureConfig<'a> {
    pub raw: bool,
    pub no_store: bool,
    pub no_footer: bool,
    pub raw_stderr: bool,
    pub stop_on_wac: bool,
    pub family: CommandFamily,
    pub max_store_bytes: usize,
    pub outputs_dir: Option<&'a Path>,
}

/// Bounded streaming collector + disk spooler for output that exceeds `MAX_STORE_BYTES`.
pub(super) struct OutputSpooler {
    spool: Option<SpoolFile>,
    has_secrets: bool,
    secret_overlap: Vec<u8>,
    secret_stream: SecretStreamScanner,
    total_bytes: usize,
    total_lines: usize,
    head_lines: Vec<String>,
    tail_lines: std::collections::VecDeque<(usize, String)>,
    error_lines: Vec<(usize, String)>,
    line_buf: Vec<u8>,
    line_truncated: bool,
}

impl OutputSpooler {
    pub(super) fn new(store_to_disk: bool, dir_override: Option<&Path>) -> Self {
        let spool = if store_to_disk {
            let dir = match dir_override {
                Some(d) => Ok(d.to_path_buf()),
                None => outputs_dir(),
            };
            dir.and_then(SpoolFile::create).ok()
        } else {
            None
        };
        Self {
            spool,
            has_secrets: false,
            secret_overlap: Vec::new(),
            secret_stream: SecretStreamScanner::new(),
            total_bytes: 0,
            total_lines: 0,
            head_lines: Vec::new(),
            tail_lines: std::collections::VecDeque::new(),
            error_lines: Vec::new(),
            line_buf: Vec::new(),
            line_truncated: false,
        }
    }

    fn check_chunk_secrets(&mut self, chunk: &[u8]) {
        if self.has_secrets {
            return;
        }
        let mut found = contains_secrets(&String::from_utf8_lossy(chunk));
        if !found && !self.secret_overlap.is_empty() {
            let take = chunk.len().min(SPOOL_SECRET_OVERLAP_BYTES);
            let mut boundary = Vec::with_capacity(self.secret_overlap.len() + take);
            boundary.extend_from_slice(&self.secret_overlap);
            boundary.extend_from_slice(&chunk[..take]);
            found = contains_secrets(&String::from_utf8_lossy(&boundary));
        }
        if !found {
            found = self.secret_stream.push_and_check(chunk);
        }
        if found {
            self.has_secrets = true;
            self.spool = None;
            self.secret_overlap.clear();
            self.secret_stream.clear();
            return;
        }
        if chunk.len() >= SPOOL_SECRET_OVERLAP_BYTES {
            self.secret_overlap.clear();
            self.secret_overlap
                .extend_from_slice(&chunk[chunk.len() - SPOOL_SECRET_OVERLAP_BYTES..]);
        } else {
            let combined_len = self.secret_overlap.len().saturating_add(chunk.len());
            if combined_len > SPOOL_SECRET_OVERLAP_BYTES {
                let drop_n = combined_len - SPOOL_SECRET_OVERLAP_BYTES;
                self.secret_overlap.drain(..drop_n);
            }
            self.secret_overlap.extend_from_slice(chunk);
        }
    }

    fn record_line(&mut self) {
        self.total_lines = self.total_lines.saturating_add(1);
        let line_no = self.total_lines;
        let raw_line = String::from_utf8_lossy(&self.line_buf);
        let trimmed = raw_line.strip_suffix('\r').unwrap_or(&raw_line);
        let line = if self.line_truncated {
            format!("{trimmed} ... [line truncated]")
        } else {
            trimmed.to_string()
        };
        self.line_buf.clear();
        self.line_truncated = false;

        if self.head_lines.len() < SPOOL_HEAD_LINES {
            self.head_lines.push(line);
            return;
        }
        if self.error_lines.len() < SPOOL_MAX_ERROR_LINES && is_important_line(&line) {
            self.error_lines.push((line_no, line.clone()));
        }
        if self.tail_lines.len() == SPOOL_TAIL_LINES {
            self.tail_lines.pop_front();
        }
        self.tail_lines.push_back((line_no, line));
    }

    pub(super) fn push_chunk(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        self.check_chunk_secrets(chunk);
        if let Some(spool) = self.spool.as_mut()
            && spool.write_all(chunk).is_err()
        {
            self.spool = None;
        }
        for &b in chunk {
            if b == b'\n' {
                self.record_line();
            } else if !self.line_truncated {
                if self.line_buf.len() < SPOOL_MAX_LINE_BYTES {
                    self.line_buf.push(b);
                } else {
                    self.line_truncated = true;
                }
            }
        }
    }

    pub(super) fn finish(
        mut self,
        family: CommandFamily,
        no_footer: bool,
    ) -> (String, usize, Option<String>) {
        if !self.line_buf.is_empty() || self.line_truncated {
            self.record_line();
        }
        let handle_id = self.spool.take().and_then(|s| s.finish().ok());
        let first_tail_ln = self.tail_lines.front().map_or(usize::MAX, |(ln, _)| *ln);
        let kept_errors: Vec<(usize, String)> = self
            .error_lines
            .iter()
            .filter(|(ln, _)| *ln < first_tail_ln)
            .cloned()
            .collect();
        let omitted = self
            .total_lines
            .saturating_sub(self.head_lines.len())
            .saturating_sub(self.tail_lines.len())
            .saturating_sub(kept_errors.len());

        let mut out: Vec<String> = Vec::new();
        out.extend(self.head_lines.iter().cloned());
        if !self.tail_lines.is_empty() && (omitted > 0 || !kept_errors.is_empty()) {
            out.push(format!(
                "[... {omitted} lines omitted ({} total lines, {}B), {} diagnostic lines kept ...]",
                self.total_lines,
                self.total_bytes,
                kept_errors.len()
            ));
            for (ln, line) in &kept_errors {
                out.push(format!("L{ln}: {line}"));
            }
            out.push("[... tail ...]".to_string());
        }
        for (_, line) in &self.tail_lines {
            out.push(line.clone());
        }
        let body = out.join("\n");
        let footer = if no_footer {
            "\n".to_string()
        } else {
            let pct = 100usize.saturating_sub(
                body.len()
                    .saturating_mul(100)
                    .checked_div(self.total_bytes)
                    .unwrap_or(100),
            );
            let fam = family.as_str();
            match handle_id.as_deref() {
                Some(id) => format!(
                    "\n[footnote: {fam} {}B -> {}B (-{pct}%) | {} lines | full: footnote output {id} [--grep pat --tail|--head|--tail|--lines]]\n",
                    self.total_bytes,
                    body.len(),
                    self.total_lines
                ),
                None if self.has_secrets => format!(
                    "\n[footnote: {fam} {}B -> {}B (-{pct}%) | {} lines | full output not stored: potential credentials detected]\n",
                    self.total_bytes,
                    body.len(),
                    self.total_lines
                ),
                None => format!(
                    "\n[footnote: {fam} {}B -> {}B (-{pct}%) | {} lines | full output not stored]\n",
                    self.total_bytes,
                    body.len(),
                    self.total_lines
                ),
            }
        };
        (format!("{body}{footer}"), self.total_bytes, handle_id)
    }
}

fn check_wac_in_tail(tail: &mut Vec<u8>, chunk: &[u8]) -> bool {
    let prev_len = tail.len();
    tail.extend_from_slice(chunk);
    let from = tail.len().saturating_sub(chunk.len() + WAC_BLOCK.len() - 1);
    let found = tail[from..]
        .windows(WAC_BLOCK.len())
        .any(|w| w == WAC_BLOCK);
    if !found {
        let keep = (WAC_BLOCK.len() - 1).min(tail.len());
        let drain_n = tail.len().saturating_sub(keep);
        if drain_n > 0 {
            tail.drain(..drain_n);
        }
    } else if prev_len == 0 && tail.len() > WAC_BLOCK.len() {
        tail.clear();
    }
    found
}

/// Runs `cmd` and returns its output (`None` once it outgrew the store and was spooled or streamed), its exit code,
/// and whether Windows Application Control blocked a program it started. With `stop_on_wac` (cargo), the first block
/// ends the run.
#[cfg(all(test, any(windows, unix)))]
pub(super) fn spawn_and_capture(
    cmd: &[String],
    raw_stderr: bool,
    stop_on_wac: bool,
) -> Result<(Option<String>, i32, bool)> {
    let cfg = CaptureConfig {
        raw: false,
        no_store: false,
        no_footer: false,
        raw_stderr,
        stop_on_wac,
        family: CommandFamily::Generic,
        max_store_bytes: MAX_STORE_BYTES,
        outputs_dir: None,
    };
    spawn_and_capture_with(cmd, &cfg, &mut std::io::stdout().lock())
}

/// How long after the command exits its output is still read. Its own output is in the pipe by then; only a background
/// process that inherited stdout or stderr can keep the pipe open longer (#1002, #1214).
#[cfg(any(windows, unix))]
const POST_EXIT_DRAIN: std::time::Duration = std::time::Duration::from_millis(150);

/// Writes `bytes` to `out_stream`, treating `BrokenPipe` as a clean end (returns `Ok(true)`) to match `write_stdout`.
fn write_raw(out_stream: &mut dyn Write, bytes: &[u8]) -> std::io::Result<bool> {
    match out_stream.write_all(bytes) {
        Ok(()) => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(true),
        Err(err) => Err(err),
    }
}

pub(super) fn spawn_and_capture_with(
    cmd: &[String],
    cfg: &CaptureConfig<'_>,
    out_stream: &mut dyn Write,
) -> Result<(Option<String>, i32, bool)> {
    let mut command = Command::new(resolve_program(&cmd[0]));
    for arg in &cmd[1..] {
        push_arg(&mut command, arg);
    }
    let mut child = command
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(if cfg.raw_stderr {
            Stdio::inherit()
        } else {
            Stdio::piped()
        })
        .spawn()
        .with_context(|| format!("failed to spawn `{}`", cmd[0]))?;

    let out = child.stdout.take().context("child stdout")?;
    let err = child.stderr.take();
    #[cfg(any(windows, unix))]
    let (out, err) = footnote_core::pipe_drain::bound_to_exit(&child, out, err, POST_EXIT_DRAIN);
    // Drain both pipes concurrently. Once the combined budget is exceeded, spool
    // to disk and emit a bounded summary instead of holding >8 MiB in RAM.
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
    let mut spooler: Option<OutputSpooler> = None;
    let mut streaming_raw = false;
    let mut stdout_closed = false;
    let mut wac_tail: Vec<u8> = Vec::new();
    let mut blocked = false;
    let drained = (|| -> std::io::Result<()> {
        for (stderr, chunk) in receiver {
            if !streaming_raw
                && spooler.is_none()
                && stdout_bytes
                    .len()
                    .saturating_add(stderr_bytes.len())
                    .saturating_add(chunk.len())
                    > cfg.max_store_bytes
            {
                if cfg.raw {
                    streaming_raw = true;
                    if write_raw(out_stream, &stderr_bytes)?
                        || write_raw(out_stream, &stdout_bytes)?
                    {
                        stdout_closed = true;
                        break;
                    }
                    stdout_bytes.clear();
                    stderr_bytes.clear();
                    stdout_bytes.shrink_to_fit();
                    stderr_bytes.shrink_to_fit();
                } else {
                    let mut sp = OutputSpooler::new(!cfg.no_store, cfg.outputs_dir);
                    if !stderr_bytes.is_empty() {
                        sp.push_chunk(&stderr_bytes);
                        if !stdout_bytes.is_empty() && !stderr_bytes.ends_with(b"\n") {
                            sp.push_chunk(b"\n");
                        }
                    }
                    if !stdout_bytes.is_empty() {
                        sp.push_chunk(&stdout_bytes);
                    }
                    stdout_bytes.clear();
                    stderr_bytes.clear();
                    stdout_bytes.shrink_to_fit();
                    stderr_bytes.shrink_to_fit();
                    spooler = Some(sp);
                }
            }
            if streaming_raw {
                if write_raw(out_stream, &chunk)? {
                    stdout_closed = true;
                    break;
                }
            } else if let Some(sp) = spooler.as_mut() {
                sp.push_chunk(&chunk);
                if cfg.stop_on_wac && !blocked && stderr && check_wac_in_tail(&mut wac_tail, &chunk)
                {
                    blocked = true;
                    footnote_core::kill_process_tree(&mut child);
                }
            } else if stderr {
                stderr_bytes.extend_from_slice(&chunk);
                // Only the new bytes, plus enough before them for a mark split across two reads.
                let from = stderr_bytes
                    .len()
                    .saturating_sub(chunk.len() + WAC_BLOCK.len() - 1);
                if cfg.stop_on_wac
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
    let status = child.wait().context("wait for child process")?;
    let exit_code = status_exit_code(&status);
    out_reader
        .join()
        .map_err(|_| anyhow::anyhow!("stdout reader failed"))??;
    if let Some(err_reader) = err_reader {
        err_reader
            .join()
            .map_err(|_| anyhow::anyhow!("stderr reader failed"))??;
    }
    drained?;
    if streaming_raw {
        if !stdout_closed
            && let Err(err) = out_stream.flush()
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(err.into());
        }
        return Ok((None, exit_code, blocked));
    }
    if let Some(sp) = spooler {
        let (summary, total_bytes, handle_id) = sp.finish(cfg.family, cfg.no_footer);
        out_stream.write_all(summary.as_bytes())?;
        out_stream.flush()?;
        log_lean_run(
            cfg.family,
            total_bytes,
            summary.len(),
            handle_id.as_deref(),
            exit_code,
        );
        return Ok((None, exit_code, blocked));
    }

    if cfg.raw {
        if !write_raw(out_stream, &stderr_bytes)?
            && !write_raw(out_stream, &stdout_bytes)?
            && let Err(err) = out_stream.flush()
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(err.into());
        }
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

fn status_exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}
