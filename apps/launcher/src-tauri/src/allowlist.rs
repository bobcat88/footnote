//! The engine commands the window may run, and the argument checks behind them.

use super::{model_name, plugin_name};

/// A skill or project name as an argument: never an option, no control characters, bounded.
pub(crate) fn plain(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && !s.starts_with('-') && !s.chars().any(char::is_control)
}

/// A local file or folder path as an argument: bounded, no option prefix, no control characters, never a URL scheme,
/// and never a Windows UNC, device or drive-relative path.
pub(crate) fn local_path(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 1024
        && !s.starts_with('-')
        && !s.chars().any(char::is_control)
        && !s.contains("://")
        && !is_windows_special_path(s)
}

/// True for paths that leave the plain local filesystem on Windows: UNC and device prefixes in either slash direction
/// (`\\host\share`, `//host`, `\\?\`, `\\.\`, `\??\`) and drive-relative paths such as `C:foo`, which resolve against a
/// per-drive working directory.
pub(crate) fn is_windows_special_path(s: &str) -> bool {
    let n = s.replace('/', "\\");
    if n.starts_with("\\\\") || n.starts_with("\\??\\") {
        return true;
    }
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && !matches!(b.get(2), Some(b'/' | b'\\'))
}

/// A GGUF runtime provider id (#1256), by the engine's rule: lowercase ASCII, digits, `-`, `_` and `.`, never an option,
/// a dot-led name or `..`.
fn provider_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with(['-', '.'])
        && !s.contains("..")
        && s.bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.'))
}

/// A `memory-list` page: 1..=200 rows and a bounded offset.
fn memory_page(limit: &str, offset: &str) -> bool {
    limit.parse::<u16>().is_ok_and(|l| (1..=200).contains(&l)) && offset.parse::<u32>().is_ok()
}

/// A code anchor argument (`--from` / `--to`): bounded (1..=300), no option prefix, no control characters.
pub(crate) fn anchor_arg(s: &str) -> bool {
    !s.is_empty() && s.len() <= 300 && !s.starts_with('-') && !s.chars().any(char::is_control)
}

/// The engine commands the window may run: read-only ones and a few reversible writes: a product's on/off switch, the
/// skill-rewriting switch (a company policy still wins, enforced by the engine), approving or refusing an agent's
/// pending skill change, switching installed models, browsing/forgetting memories, and managing corpora.
pub(crate) fn allowed(args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["status"]
        | ["status", "--memory"]
        | ["projects"]
        | ["projects", "--quick"]
        | ["activity"]
        | ["jobs"]
        | ["models", "list"]
        | ["corpora"]
        | ["docs", "list"]
        | ["docs", "auto"] => true,
        ["docs", "auto", "--yes" | "--no", project] => plain(project),
        ["docs", "remove", site, "--version", version] => plain(site) && plain(version),
        // Build one corpus's keyword search index now (#425): rebuildable derived data, nothing is deleted.
        ["docs", "reindex", site, "--version", version] => plain(site) && plain(version),
        ["corpora", "reindex", db] => local_path(db) && db.to_ascii_lowercase().ends_with(".db"),
        ["code", name, "--root", root] => plain(name) && local_path(root),
        ["activity" | "usage", "--days", d] => d.parse::<u16>().is_ok(),
        ["usage", "--days", d, "--sync-prices"] => d.parse::<u16>().is_ok(),
        ["code-map", "--root", root] => local_path(root),
        // Parser graph of one project (no `--deep`, so no project code runs). The engine refuses a missing folder.
        ["code-index", root] => local_path(root),
        // Bounded read-only size estimation before confirming `code-index` (#656).
        ["code-index", "--preview", root] => local_path(root),
        // Per-repository indexing offer preferences synchronized with `src/hook/index_offer.rs` (#656).
        [
            "code-index-offer",
            "status" | "later" | "ignore" | "revoke",
            root,
        ] => local_path(root),
        // On-demand working-tree diff impact radius (#652), bounded traversal depth 1..=5.
        ["code-impact", "--diff", "--depth", d, "--root", root] => {
            d.parse::<u8>().is_ok_and(|d| (1..=5).contains(&d)) && local_path(root)
        }
        // The impact radius before a change: a read, like `code`.
        ["code-impact", name, "--root", root] => plain(name) && local_path(root),
        // On-demand dead-code candidates and unreferenced programs (#652).
        ["code-dead", "--root", root] => local_path(root),
        // On-demand readiness and graph freshness diagnostics (#661).
        ["readiness", root, "--json"] => local_path(root),
        // On-demand stale-anchor sweep and reversible re-anchor / undo (#661).
        ["memory-clean", "--stale-anchors", "--root", root] => local_path(root),
        ["memory-clean", "--reanchor", id, "--from", from, "--to", to] => {
            id.parse::<i64>().is_ok_and(|n| n > 0)
                && anchor_arg(from)
                && anchor_arg(to)
                && from != to
        }
        ["memory-clean", "--undo-reanchor", id] => id.parse::<i64>().is_ok_and(|n| n > 0),
        // The query follows `--`, so text starting with a dash is never read as an option.
        ["find", "--", q] | ["find", "--no-live-fetch", "--", q] => {
            !q.trim().is_empty() && q.chars().count() <= 500
        }
        // One model by its catalogue name; the engine refuses names it does not know.
        ["models", "install", name] => model_name(name),
        // The same, with consent to the GGUF runtime the model runs on (#458); the engine showed its size first.
        ["models", "install", name, "--yes"] => model_name(name),
        // Switch which installed models Memory uses (1 to 3 valid catalogue names).
        // Load a GGUF model (#556): the file the user picked in the window's browser; the engine checks it is an embedding model.
        ["models", "import", file] => {
            local_path(file) && file.to_ascii_lowercase().ends_with(".gguf")
        }
        ["models", "use", m1] => model_name(m1),
        ["models", "use", m1, m2] => model_name(m1) && model_name(m2),
        ["models", "use", m1, m2, m3] => model_name(m1) && model_name(m2) && model_name(m3),
        // Browse memories and forget one by numeric id from the Memory screen.
        ["memory-list", "--limit", l, "--offset", o] => memory_page(l, o),
        ["memory-list", "--project", p, "--limit", l, "--offset", o] => {
            plain(p) && memory_page(l, o)
        }
        ["memory-list", "--kind", k, "--limit", l, "--offset", o] => plain(k) && memory_page(l, o),
        [
            "memory-list",
            "--project",
            p,
            "--kind",
            k,
            "--limit",
            l,
            "--offset",
            o,
        ] => plain(p) && plain(k) && memory_page(l, o),
        // Forget rejects a pending global preference (#207); memory-restore approves it.
        ["forget" | "memory-restore", id] => {
            !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
                && id.parse::<i64>().is_ok_and(|n| n > 0)
        }
        // Remove a corpus registration from Library (never deletes the database file on disk).
        ["corpora", "remove", p] => local_path(p),
        // Index a local folder offline and register its corpus, attach a Footnote `.db`, or install a local `.fnbundle` (#135).
        ["corpora", "index", folder] => local_path(folder),
        ["corpora", "add", file] => local_path(file) && file.to_ascii_lowercase().ends_with(".db"),
        ["docs", "install", file] => {
            local_path(file) && file.to_ascii_lowercase().ends_with(".fnbundle")
        }
        // Unregister every missing corpus path from `corpora.json` (never touches files on disk, #122).
        ["corpora", "prune", "--missing"] => true,
        [
            "config",
            "set",
            "memory.enabled"
            | "library.enabled"
            | "code.enabled"
            | "memory.skills"
            | "memory.skill_rewrite"
            | "memory.resident"
            | "library.embed_paused"
            | "library.auto_docs"
            | "library.crawler_enabled"
            | "launcher.quick_palette_hotkey"
            | "launcher.update_check"
            | "memory.lean_rules",
            "true" | "false",
        ] => true,
        // User-configured directory for locally indexed folder corpora (#123); empty resets to `<state>/corpora/`.
        ["config", "set", "library.corpora_dir", dir] => dir.is_empty() || local_path(dir),
        [
            "config",
            "get",
            "launcher.quick_palette_hotkey" | "launcher.update_check",
        ] => true,
        [
            "config",
            "set",
            "library.embed_effort",
            "low" | "medium" | "high",
        ] => true,
        [
            "config",
            "set",
            "memory.lean_prose",
            "off" | "lite" | "full" | "ultra",
        ] => true,
        // Keep in memory (#555): how long the models stay loaded after the last recall, in whole seconds.
        ["config", "set", "memory.idle_seconds", s] => s.parse::<u32>().is_ok_and(|s| s > 0),
        // Memory health (#312): how long handoffs (hours) and session notes (days) stay in recall; the engine checks the
        // range again. The last run is a read; "Run now" runs the check with the configured lifetimes (no other flag).
        ["config", "set", "memory.handoff_ttl_hours", n] => {
            n.parse::<u32>().is_ok_and(|n| (1..=8760).contains(&n))
        }
        ["config", "set", "memory.session_ttl_days", n] => {
            n.parse::<u32>().is_ok_and(|n| (1..=365).contains(&n))
        }
        ["memory", "health"] | ["memory", "health", "--last"] => true,
        // The options catalogue (what each option gains and costs) and the review queue: reads.
        ["options"] | ["memory-review"] | ["skills", "list"] | ["skills", "sync"] => true,
        // An agent's pending change to a skill's scripts: the user reads its diff (#472), then serves or refuses it (#457).
        // Nothing runs it.
        ["skills", "approve" | "reject" | "diff", name] => plain(name),
        [
            "skills",
            "approve" | "reject" | "diff",
            name,
            "--project",
            project,
        ] => plain(name) && plain(project),
        ["code-map", "--root", root, "--depth", d] => local_path(root) && d.parse::<u8>().is_ok(),
        // One block's files (#504): a folder path from the map, nothing else.
        ["code-map", "--root", root, "--block", b] => {
            local_path(root)
                && plain(b)
                && !b.split(['/', '\\']).any(|seg| seg == "..")
                && b.chars()
                    .all(|c| c.is_alphanumeric() || "/\\._- ".contains(c))
        }
        // The commit button (22 Nov 2026): queue or withdraw the engine's fixed commit-and-push request for the next agent
        // turn in a project. The window names the project only; the text is the engine's.
        ["agent-ask", project] | ["agent-ask", project, "--cancel"] => plain(project),
        // The commit button: the agent last used in the project commits and pushes now, unattended, with the engine's fixed
        // request (Claude Code may run git only).
        ["agent-commit", project] => plain(project),
        // The Projects screen's Ignore button and its undo: Footnote stops listing and recording a project (22 Nov 2026).
        ["projects", "ignore" | "unignore", project] => plain(project),
        // Add project: the folder the user picked in the window's folder browser.
        ["projects", "add", folder] => local_path(folder),
        // Options (22 Nov 2026): compare with the latest GitLab release, fetch and verify its installer (run by
        // `install_update`, never by the page), and reconnect the agents whose hooks or MCP server are missing.
        ["update", "--check"] | ["update", "--download"] => true,
        // Opt-in Vulkan GPU add-on (#677): exact fixed subcommands only.
        ["gpu", "enable" | "disable" | "restart"] => true,
        // Engine plugins (#388). `install <id>` and `upgrade` without `--yes` only return the offer and fetch nothing;
        // `--yes` is sent after the person confirmed that offer in the Plugins view.
        ["plugins", "list"] | ["plugins", "verify"] => true,
        // GGUF runtime picker (#1257): sent after the person confirmed the switch; the engine checks signatures and ABI.
        ["plugins", "reset"] => true,
        ["plugins", "select", id] => provider_id(id),
        ["plugins", "upgrade"] | ["plugins", "upgrade", "--yes"] => true,
        ["plugins", "verify" | "remove", id] => plugin_name(id),
        ["plugins", "install", id] | ["plugins", "install", id, "--yes"] => plugin_name(id),
        ["plugins", "install", id, "--yes", "--from", file] => plugin_name(id) && local_path(file),
        [
            "plugins",
            "install",
            id,
            "--yes",
            "--from",
            file,
            "--sig",
            sig,
        ] => plugin_name(id) && local_path(file) && local_path(sig),
        ["install", "--memory", "--agent", agent] => {
            matches!(
                *agent,
                "codex"
                    | "claude-code"
                    | "grok"
                    | "deepseek-harness"
                    | "antigravity"
                    | "antigravity (t3-code)"
                    | "antigravity (GEMINI_HOME)"
            ) || (plain(agent)
                && agent.ends_with(')')
                && (agent.starts_with("claude-code (.claude")
                    || agent.starts_with("antigravity (t3-code: ")))
        }
        _ => false,
    }
}

/// The engine commands the calling window may run (#1020). The full window has the whole allowlist; the mini bubble and the
/// Quick Palette only the reads their views make (`Mini.jsx`, `Palette.jsx`); any other label is refused.
pub(crate) fn allowed_for_window(label: &str, args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let in_view = match label {
        "main" => true,
        "mini" => matches!(
            a.as_slice(),
            ["status", "--memory"] | ["usage", "--days", _] | ["projects"] | ["options"]
        ),
        "palette" => matches!(
            a.as_slice(),
            ["projects", "--quick"] | ["find", "--no-live-fetch", "--", _]
        ),
        _ => false,
    };
    in_view && allowed(args)
}

#[cfg(test)]
mod tests {
    use super::{allowed, allowed_for_window};
    use crate::allowed_browse_file;
    use crate::tests::ok;

    #[test]
    fn only_read_commands_pass() {
        assert!(
            ok("status")
                && ok("status --memory")
                && !ok("status --bad")
                && !ok("memory-list")
                && ok("jobs")
                && ok("models list")
                && ok("code lookup --root D:/p")
                && ok("code-map --root . --depth 2")
        );
        assert!(!ok("jobs --bad"));
        assert!(
            !ok("install --memory") && !ok("install --memory --dry-run") && !ok("install --lean")
        );
        assert!(ok("install --memory --agent codex"));
        assert!(!ok("install --memory --agent unknown") && !ok("install --memory --agent --help"));
        assert!(allowed(
            &[
                "install",
                "--memory",
                "--agent",
                "antigravity (t3-code: profile-2)"
            ]
            .map(String::from)
        ));
        assert!(!ok("models remove jina-v5-nano") && !ok("uninstall --memory"));
        assert!(
            ok("update --check")
                && ok("update --download")
                && !ok("update --from C:/x.exe")
                && !ok("rollback")
        );
        assert!(
            ok("gpu enable")
                && ok("gpu disable")
                && ok("gpu restart")
                && !ok("gpu")
                && !ok("gpu status")
                && !ok("gpu enable --url https://example.com")
                && !ok("gpu enable extra")
                && !ok("config set library.embed_gpu true")
        );
        assert!(ok("forget 12") && !ok("forget abc"));
        assert!(ok("agent-ask footnote") && ok("agent-ask footnote --cancel"));
        assert!(
            ok("docs auto")
                && !ok("docs auto myproj")
                && ok("docs auto --yes myproj")
                && ok("docs auto --no myproj")
                && !ok("docs auto --yes")
                && !ok("docs auto --bad myproj")
                && !ok("docs auto --yes myproj extra")
                && ok("config set library.auto_docs true")
                && ok("config set library.auto_docs false")
                && !ok("config set library.auto_docs maybe")
        );
        assert!(
            ok("agent-commit footnote") && !ok("agent-commit --all") && !ok("agent-commit a b")
        );
        assert!(
            ok("projects --quick")
                && ok("projects ignore scratch")
                && ok("projects unignore scratch")
        );
        assert!(
            ok("projects add D:/work/shop")
                && !ok("projects add --help")
                && !ok("projects add a b")
        );
        assert!(
            !ok("projects ignore --all")
                && !ok("projects ignore a b")
                && !ok("projects forget scratch")
        );
        assert!(
            !ok("agent-ask --cancel")
                && !ok("agent-ask a b")
                && !ok("agent-ask footnote --text hi")
        );
        assert!(
            ok("memory-restore 12")
                && !ok("memory-restore 1;x")
                && ok("docs list")
                && !ok("docs add x")
        );
        assert!(ok("code-index D:/x") && !ok("code-index --deep") && !ok("code-index a b"));
        assert!(
            ok("code-index --preview D:/x")
                && !ok("code-index --preview")
                && !ok("code-index --preview --deep D:/x")
                && !ok("code-index --preview --bad")
                && !ok("code-index --preview https://example.com/repo")
                && !ok("code-index --preview D:/x extra")
        );
        assert!(
            ok("code-index-offer status D:/x")
                && ok("code-index-offer later D:/x")
                && ok("code-index-offer ignore D:/x")
                && ok("code-index-offer revoke D:/x")
                && !ok("code-index-offer")
                && !ok("code-index-offer later")
                && !ok("code-index-offer bad D:/x")
                && !ok("code-index-offer later --bad")
                && !ok("code-index-offer ignore https://example.com/repo")
                && !ok("code-index-offer later D:/x extra")
        );
        assert!(!ok("code --root . --root") && !ok("code-map --root . --depth 2;rm"));
        assert!(
            ok("code-map --root . --block crates/code/src") && ok("code-map --root . --block src")
        );
        assert!(
            !ok("code-map --root . --block src;rm") && !ok("code-map --root . --block --depth")
        );
        assert!(!ok("code-map --root . --block src --depth 2"));
        assert!(
            ok("usage --days 30")
                && ok("usage --days 7 --sync-prices")
                && ok("activity --days 7")
                && !ok("gain")
                && !ok("gain --days 7")
                && !ok("usage --days x")
        );
        assert!(ok("config set code.enabled false") && ok("config set memory.enabled true"));
        assert!(
            ok("models install jina-v5-nano")
                && ok("models install jina-v5-nano --yes")
                && !ok("models install --yes jina-v5-nano")
                && ok("models use gte-small")
                && ok("models use bekko-a8m gte-small")
                && !ok("models install --all")
                && !ok("models install a b")
                && !ok("models install ../x")
                && !ok("models remove gte-small")
                && !ok("models use ../x")
        );
        assert!(
            ok("find -- daemon")
                && ok("find -- --db")
                && ok("find --no-live-fetch -- daemon")
                && ok("find --no-live-fetch -- --db")
                && !ok("find daemon")
                && !ok("find -- ")
                && !ok("find --no-live-fetch daemon")
                && !ok("find --no-live-fetch -- ")
        );
        assert!(
            ok("corpora")
                && ok("corpora remove D:/old/k.db")
                && ok("corpora index D:/notes")
                && !ok("corpora index --flag")
                && !ok("corpora index https://example.com/docs")
                && !ok("corpora index D:/notes --extra")
                && ok("corpora add D:/docs/atlas.db")
                && !ok("corpora add D:/docs/notes.txt")
                && !ok("corpora add https://example.com/a.db")
                && ok("docs install D:/bundles/react.fnbundle")
                && !ok("docs install https://example.com/react.fnbundle")
                && !ok("docs install D:/docs/atlas.db")
                && ok("corpora prune --missing")
                && !ok("corpora prune")
                && !ok("corpora prune --missing --dry-run")
                && !ok("corpora prune --missing extra")
        );
        assert!(allowed(&[
            "docs".into(),
            "install".into(),
            "D:/bundles/react.fnbundle".into()
        ]));
        assert!(!allowed(&[
            "docs".into(),
            "install".into(),
            "D:/bundles/react.fnbundle".into(),
            "--trust-key".into(),
            "deadbeef".into()
        ]));
        let exts = vec!["db".to_string(), "fnbundle".to_string()];
        assert!(allowed_browse_file(
            std::path::Path::new("D:/docs/atlas.DB"),
            None,
            Some(&exts)
        ));
        assert!(allowed_browse_file(
            std::path::Path::new("D:/docs/react.fnbundle"),
            None,
            Some(&exts)
        ));
        assert!(!allowed_browse_file(
            std::path::Path::new("D:/docs/readme.txt"),
            None,
            Some(&exts)
        ));
        assert!(!allowed_browse_file(
            std::path::Path::new("D:/docs/run.exe"),
            None,
            Some(&["exe".to_string()])
        ));
        assert!(allowed_browse_file(
            std::path::Path::new("D:/models/embed.gguf"),
            Some(true),
            None
        ));
        assert!(
            ok("config set library.crawler_enabled true")
                && ok("config set library.crawler_enabled false")
                && !ok("config set library.crawler_enabled maybe")
        );
        assert!(
            ok("config set library.corpora_dir D:/corpora")
                && allowed(&[
                    "config".into(),
                    "set".into(),
                    "library.corpora_dir".into(),
                    "".into()
                ])
                && !ok("config set library.corpora_dir https://example.com/c")
                && !ok("config set library.corpora_dir --bad")
                && !allowed(&[
                    "config".into(),
                    "set".into(),
                    "library.corpora_dir".into(),
                    "D:/bad\ndir".into()
                ])
        );
        assert!(
            ok("config set memory.resident false")
                && ok("config set memory.idle_seconds 1800")
                && ok("config set library.embed_paused true")
                && ok("config set library.embed_paused false")
                && ok("config set library.embed_effort low")
                && ok("config set library.embed_effort medium")
                && ok("config set library.embed_effort high")
                && !ok("docs pause")
                && !ok("docs resume")
                && !ok("docs remove serde")
                && ok("docs remove serde --version 1.0")
                && !ok("docs remove --bad --version 1.0")
                && !ok("docs remove serde --version --bad")
                && !ok("docs remove serde --version 1.0 extra")
                && ok("docs reindex serde --version 1.0")
                && !ok("docs reindex serde")
                && !ok("docs reindex --bad --version 1.0")
                && !ok("docs reindex serde --version --bad")
                && ok("corpora reindex D:/docs/atlas.db")
                && !ok("corpora reindex --bad.db")
                && !ok("corpora reindex D:/docs/atlas.txt")
                && !ok("corpora reindex https://example.com/a.db")
                && !ok("config set library.embed_paused maybe")
                && !ok("config set library.embed_effort turbo")
                && !ok("config set library.embed_effort 4")
                && !ok("config set memory.idle_seconds 0")
                && !ok("config set memory.idle_seconds -5")
                && !ok("config set memory.idle_seconds 30m")
                && !ok("config set memory.resident maybe")
                && !ok("config set code.enabled maybe")
                && !ok("config set code.enabled")
                && ok("config set memory.lean_rules true")
                && ok("config set memory.lean_rules false")
                && !ok("config set memory.lean_rules maybe")
                && ok("config set memory.lean_prose off")
                && ok("config set memory.lean_prose lite")
                && ok("config set memory.lean_prose full")
                && ok("config set memory.lean_prose ultra")
                && !ok("config set memory.lean_prose turbo")
                && !ok("config set memory.lean_prose ")
        );
        assert!(
            !ok("code-impact --diff --root .")
                && ok("code-impact --diff --depth 1 --root D:/p")
                && ok("code-impact --diff --depth 5 --root D:/p")
                && !ok("code-impact --diff")
                && !ok("code-impact --diff main --root .")
                && !ok("code-impact --diff --depth 0 --root .")
                && !ok("code-impact --diff --depth 6 --root .")
                && !ok("code-impact --diff --depth -1 --root .")
                && !ok("code-impact --diff --depth abc --root .")
                && !ok("code-impact --diff --depth 2 --root . --extra")
                && !ok("code-impact --diff --root --bad")
                && !ok("code-impact --diff --root https://example.com/repo")
                && ok("code-dead --root .")
                && ok("code-dead --root D:/p")
                && !ok("code-dead")
                && !ok("code-dead --root . --extra")
                && !ok("code-dead --root --bad")
                && !ok("code-dead --root https://example.com/repo")
        );
        assert!(
            ok("readiness D:/p --json")
                && !ok("readiness")
                && !ok("readiness D:/p")
                && !ok("readiness -bad --json")
                && !ok("readiness https://example.com/repo --json")
                && ok("memory-clean --stale-anchors --root D:/p")
                && !ok("memory-clean")
                && !ok("memory-clean --merge")
                && !ok("memory-clean --stale-anchors")
                && !ok("memory-clean --stale-anchors --root -bad")
                && !ok("memory-clean --stale-anchors --root https://example.com/repo")
                && ok("memory-clean --reanchor 42 --from src/old.rs --to src/new.rs")
                && !ok("memory-clean --reanchor 0 --from src/old.rs --to src/new.rs")
                && !ok("memory-clean --reanchor -1 --from src/old.rs --to src/new.rs")
                && !ok("memory-clean --reanchor abc --from src/old.rs --to src/new.rs")
                && !ok("memory-clean --reanchor 42 --from src/a.rs --to src/a.rs")
                && !ok("memory-clean --reanchor 42 --from -flag --to src/new.rs")
                && !ok("memory-clean --reanchor 42 --from src/old.rs --to -flag")
                && ok("memory-clean --undo-reanchor 42")
                && !ok("memory-clean --undo-reanchor 0")
                && !ok("memory-clean --undo-reanchor -1")
                && !ok("memory-clean --undo-reanchor abc")
        );
    }

    /// `allowed_for_window` over a space-separated command line.
    fn ok_in(label: &str, line: &str) -> bool {
        let args: Vec<String> = line.split(' ').map(String::from).collect();
        allowed_for_window(label, &args)
    }

    const MINI_READS: &[&str] = &["status --memory", "usage --days 1", "projects", "options"];
    const PALETTE_READS: &[&str] = &[
        "projects --quick",
        "find --no-live-fetch -- daemon",
        "find --no-live-fetch -- --db",
    ];
    /// Commands the full window may run and the compact windows may not.
    const MAIN_ONLY_COMMANDS: &[&str] = &[
        "config set memory.enabled false",
        "config set library.corpora_dir D:/corpora",
        "config get launcher.update_check",
        "agent-commit footnote",
        "agent-ask footnote",
        "plugins install gpu-vulkan",
        "plugins install gpu-vulkan --yes",
        "plugins select gguf-runtime",
        "plugins reset",
        "gpu enable",
        "forget 12",
        "memory-restore 12",
        "skills approve review",
        "skills approve review --project footnote",
        "models install jina-v5-nano",
        "models install jina-v5-nano --yes",
        "docs install D:/bundles/react.fnbundle",
        "corpora remove D:/old/k.db",
        "projects add D:/work/shop",
        "projects ignore scratch",
        "usage --days 7 --sync-prices",
        "update --download",
        "install --memory --agent codex",
        "find -- daemon",
        "find -- --db",
        "memory-list --limit 50 --offset 0",
        "status",
    ];

    #[test]
    fn main_window_keeps_the_whole_allowlist() {
        for line in MINI_READS
            .iter()
            .chain(PALETTE_READS)
            .chain(MAIN_ONLY_COMMANDS)
        {
            assert!(ok(line) && ok_in("main", line), "main refused: {line}");
        }
        for line in ["uninstall --memory", "rollback", "usage --days x", ""] {
            assert!(!ok_in("main", line), "main allowed: {line}");
        }
    }

    #[test]
    fn compact_windows_run_only_their_own_reads() {
        for (label, own, other) in [
            ("mini", MINI_READS, PALETTE_READS),
            ("palette", PALETTE_READS, MINI_READS),
        ] {
            for line in own {
                assert!(ok_in(label, line), "{label} refused: {line}");
            }
            for line in other.iter().chain(MAIN_ONLY_COMMANDS) {
                assert!(!ok_in(label, line), "{label} allowed: {line}");
            }
            assert!(!allowed_for_window(label, &[]));
        }
    }

    #[test]
    fn compact_windows_keep_the_argument_checks() {
        for line in ["usage --days x", "usage --days", "options --bad"] {
            assert!(!ok_in("mini", line), "mini allowed: {line}");
        }
        for line in [
            "find -- ",
            "find daemon",
            "find -- a b",
            "find --no-live-fetch -- ",
            "find --no-live-fetch daemon",
            "find --no-live-fetch -- a b",
        ] {
            assert!(!ok_in("palette", line), "palette allowed: {line}");
        }
        let long = ["find".into(), "--".into(), "x".repeat(501)];
        assert!(!allowed_for_window("palette", &long));
        let long_offline = [
            "find".into(),
            "--no-live-fetch".into(),
            "--".into(),
            "x".repeat(501),
        ];
        assert!(!allowed_for_window("palette", &long_offline));
    }

    #[test]
    fn forget_and_restore_require_positive_decimal_id() {
        for cmd in ["forget", "memory-restore"] {
            assert!(ok(&format!("{cmd} 1")));
            assert!(ok(&format!("{cmd} 12")));
            assert!(ok(&format!("{cmd} 9223372036854775807")));
            for bad in ["0", "-1", "+1", "abc", "1;x", "1a", "9223372036854775808"] {
                assert!(!ok(&format!("{cmd} {bad}")), "{cmd} allowed {bad}");
            }
            assert!(!allowed(&[cmd.into(), "".into()]));
        }
    }

    #[test]
    fn gguf_runtime_switching_takes_a_safe_id_only() {
        for id in ["gguf-runtime", "acme", "acme_2.1"] {
            assert!(ok(&format!("plugins select {id}")), "{id}");
        }
        for id in [
            "../x", "a..b", ".x", "-x", "--yes", "ACME", "a/b", r"a\b", "a;b", "a|b", "a$(x)",
            "a`x`", "a&b",
        ] {
            assert!(!ok(&format!("plugins select {id}")), "{id}");
        }
        for id in ["", "a b", "a\n"] {
            assert!(!allowed(&["plugins".into(), "select".into(), id.into()]));
        }
        assert!(!allowed(&[
            "plugins".into(),
            "select".into(),
            "a".repeat(129)
        ]));
        assert!(ok("plugins reset"));
        assert!(!ok("plugins select") && !ok("plugins select acme --yes"));
        assert!(!ok("plugins reset acme") && !ok("plugins add-provider D:/pkg"));
    }

    #[test]
    fn unknown_windows_run_nothing() {
        for label in ["", "other", "Main", "main ", "mini2", "palette-2"] {
            for line in MINI_READS
                .iter()
                .chain(PALETTE_READS)
                .chain(MAIN_ONLY_COMMANDS)
            {
                assert!(!ok_in(label, line), "{label:?} allowed: {line}");
            }
        }
    }
}
