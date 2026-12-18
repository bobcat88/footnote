//! Footnote processes that are running now, with the role each plays and what it holds in RAM (#376). Task Manager lists every one of
//! them as `footnote.exe`; `footnote status` uses this to say which is the tray, the shared daemon, an agent's MCP server, an indexer
//! or a one-off command.
use serde_json::{Value, json};

/// What a Footnote process is for, read from its command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// `footnote-launcher.exe --tray`: the tray icon, no window.
    Tray,
    /// `footnote-launcher.exe`: the desktop window.
    Launcher,
    /// `footnote serve --mcp --daemon`: the shared resident engine that holds the models.
    Daemon,
    /// `footnote mcp` (an agent's stdio front-end) or `footnote serve --mcp` (a stand-alone server).
    Mcp,
    /// Background or bulk work: indexing, embedding, code sync, the memory clean-up.
    Indexer,
    /// A hook an agent runs around its prompts.
    Hook,
    /// Any other command.
    Cli,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Tray => "tray",
            Role::Launcher => "launcher",
            Role::Daemon => "daemon",
            Role::Mcp => "mcp",
            Role::Indexer => "indexer",
            Role::Hook => "hook",
            Role::Cli => "cli",
        }
    }
}

/// Split a Windows-style command line into arguments: spaces separate, double quotes group, no escapes. Footnote's own launches
/// quote only paths, which never hold a quote.
fn split_args(line: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// The role of a process from its executable name and full command line. `None` when it is not a Footnote process.
pub fn role_of(exe: &str, command_line: &str) -> Option<Role> {
    let exe = exe
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe)
        .to_ascii_lowercase();
    let exe = exe.strip_suffix(".exe").unwrap_or(&exe);
    let args = split_args(command_line);
    let args: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    match exe {
        "footnote-launcher" => Some(if args.contains(&"--tray") {
            Role::Tray
        } else {
            Role::Launcher
        }),
        "footnote" => Some(engine_role(&args)),
        _ => None,
    }
}

/// Role of an engine invocation: the first word after the global `--db <path>` is the command.
fn engine_role(args: &[&str]) -> Role {
    let mut rest = args.iter().copied().peekable();
    let mut command = None;
    while let Some(a) = rest.next() {
        if a == "--db" {
            rest.next();
        } else if a.starts_with("--db=") {
        } else if !a.starts_with('-') {
            command = Some(a);
            break;
        }
    }
    let after: Vec<&str> = rest.collect();
    match command {
        Some("serve") if after.contains(&"--daemon") => Role::Daemon,
        Some("serve" | "mcp") => Role::Mcp,
        Some(
            "index" | "crawl" | "rebuild-embeddings" | "embed" | "code-index" | "code-sync"
            | "memory-clean",
        ) => Role::Indexer,
        Some("docs")
            if after
                .first()
                .is_some_and(|s| ["add", "embed", "refresh", "ingest"].contains(s)) =>
        {
            Role::Indexer
        }
        Some("hook") if after.first() == Some(&"embed") => Role::Indexer,
        Some("hook") => Role::Hook,
        _ => Role::Cli,
    }
}

/// Every Footnote process of this user except this one, as `{pid, parent_pid, role, name, working_set_bytes, private_bytes,
/// command}`, plus a total per role, so `status` can answer "what is all this `footnote.exe`".
pub fn running() -> Value {
    let rows = list();
    let mut totals = serde_json::Map::new();
    for r in &rows {
        let t = totals
            .entry(r["role"].as_str().unwrap_or("cli").to_string())
            .or_insert(json!({"processes": 0, "working_set_bytes": 0u64}));
        t["processes"] = json!(t["processes"].as_u64().unwrap_or(0) + 1);
        t["working_set_bytes"] = json!(
            t["working_set_bytes"].as_u64().unwrap_or(0)
                + r["working_set_bytes"].as_u64().unwrap_or(0)
        );
    }
    json!({"processes": rows, "by_role": totals})
}

#[cfg(windows)]
fn list() -> Vec<Value> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    let mut out = Vec::new();
    let me = std::process::id();
    // SAFETY: plain Win32 calls on handles opened and closed here; the entry struct is sized before use and the buffers are
    // owned locals.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut entry) != 0;
        while ok {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            let lower = name.to_ascii_lowercase();
            if entry.th32ProcessID != me
                && (lower == "footnote.exe" || lower == "footnote-launcher.exe")
            {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32ProcessID);
                if !h.is_null() {
                    let command = command_line(h).unwrap_or_default();
                    if let Some(role) = role_of(&name, &command) {
                        let mut mem: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
                        mem.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
                        let got = K32GetProcessMemoryInfo(
                            h,
                            (&mut mem as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                            mem.cb,
                        ) != 0;
                        out.push(json!({
                            "pid": entry.th32ProcessID,
                            "parent_pid": entry.th32ParentProcessID,
                            "role": role.name(),
                            "name": name,
                            "working_set_bytes": got.then_some(mem.WorkingSetSize),
                            "private_bytes": got.then_some(mem.PrivateUsage),
                            "command": command,
                        }));
                    }
                    CloseHandle(h);
                }
            }
            ok = Process32NextW(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
    }
    out.sort_by_key(|r| r["pid"].as_u64());
    out
}

/// The command line of another process of this user. `NtQueryInformationProcess(ProcessCommandLineInformation)` needs only
/// query-limited access (Windows 8.1+) and avoids reading the target's memory.
#[cfg(windows)]
unsafe fn command_line(process: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationProcess(
            process: windows_sys::Win32::Foundation::HANDLE,
            class: u32,
            info: *mut core::ffi::c_void,
            len: u32,
            returned: *mut u32,
        ) -> i32;
    }
    const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;
    let mut buf = vec![0u8; 8192];
    for _ in 0..2 {
        let mut needed = 0u32;
        // SAFETY: `buf` is `len` bytes; the call fills a UNICODE_STRING header followed by the characters.
        let status = unsafe {
            NtQueryInformationProcess(
                process,
                PROCESS_COMMAND_LINE_INFORMATION,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut needed,
            )
        };
        if status >= 0 {
            // UNICODE_STRING { u16 Length (bytes); u16 MaximumLength; PWSTR Buffer }, the characters right after it.
            let offset = std::mem::size_of::<usize>() * 2; // the text follows the 16-byte header (8 on 32-bit)
            let bytes = (u16::from_le_bytes([buf[0], buf[1]]) as usize)
                .min(buf.len().saturating_sub(offset));
            let text: Vec<u16> = buf[offset..offset + bytes]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            return Some(String::from_utf16_lossy(&text));
        }
        // STATUS_INFO_LENGTH_MISMATCH / BUFFER_OVERFLOW / BUFFER_TOO_SMALL: retry once with the size it asked for.
        if needed as usize <= buf.len() {
            return None;
        }
        buf = vec![0u8; needed as usize];
    }
    None
}

// shortcut: other systems report no processes; the role mapping above is portable, only the process listing and the RAM read
// are Windows-only. Add /proc (Linux) and libproc (macOS) when someone runs the Footnote tray there.
#[cfg(not(windows))]
fn list() -> Vec<Value> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(exe: &str, line: &str) -> Option<&'static str> {
        role_of(exe, line).map(Role::name)
    }

    #[test]
    fn launcher_is_tray_with_the_flag_and_a_window_without() {
        let exe = r"C:\Users\a b\AppData\Local\Programs\footnote\footnote-launcher.exe";
        assert_eq!(
            role("footnote-launcher.exe", &format!("\"{exe}\" --tray")),
            Some("tray")
        );
        assert_eq!(
            role("footnote-launcher.exe", &format!("\"{exe}\"")),
            Some("launcher")
        );
    }

    #[test]
    fn daemon_mcp_and_proxy_are_told_apart() {
        let e = r#""C:\p\footnote.exe""#;
        let db = r#""--db" "C:/s/memory.db""#;
        assert_eq!(
            role(
                "footnote.exe",
                &format!("{e} {db} serve --mcp --daemon --idle-seconds 7200")
            ),
            Some("daemon")
        );
        assert_eq!(
            role("footnote.exe", &format!("{e} {db} serve --mcp")),
            Some("mcp")
        );
        assert_eq!(
            role("footnote.exe", "C:/p/footnote.exe --db C:/s/memory.db mcp"),
            Some("mcp")
        );
        assert_eq!(
            role("footnote.exe", "footnote.exe --db=C:/s/m.db mcp"),
            Some("mcp")
        );
    }

    #[test]
    fn background_work_is_an_indexer_and_the_rest_is_cli() {
        for line in [
            "footnote.exe docs embed --model m",
            "footnote.exe code-sync --queued --root r",
            "footnote.exe hook embed",
            "footnote.exe memory-clean --scheduled",
            "footnote.exe --db d index docs",
        ] {
            assert_eq!(role("footnote.exe", line), Some("indexer"), "{line}");
        }
        assert_eq!(role("footnote.exe", "footnote.exe hook"), Some("hook"));
        assert_eq!(role("footnote.exe", "footnote.exe docs list"), Some("cli"));
        assert_eq!(
            role("footnote.exe", "footnote.exe run --no-footer -- git fetch"),
            Some("cli")
        );
        assert_eq!(role("footnote.exe", "footnote.exe"), Some("cli"));
    }

    #[test]
    fn other_programs_are_not_footnote() {
        assert_eq!(role("notepad.exe", "notepad.exe serve --daemon"), None);
    }
}
