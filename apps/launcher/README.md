# Footnote One launcher

The desktop window over the `footnote` engine (Tauri 2 + React). It holds no data of its own: each screen runs engine commands
(`status`, `projects`, `activity`, `models list`, `code`, `code-map`, `options`, `memory-review`) as a child process, through
one Tauri command with an allowlist (`src-tauri/src/main.rs`). The allowlist permits only a few reversible writes:
- a product's on/off switch;
- the skill-rewriting switch (`memory.skill_rewrite`), whose cost the Skills screen shows before it is turned on;
- the memory health card on the Memory screen (#312): `memory health --last` (a read), `memory health` (retire what is past its lifetime now) and the two lifetimes (`memory.handoff_ttl_hours`, `memory.session_ttl_days`), each a whole number inside the engine's range;
- the GPU embedding toggle (`gpu enable` / `gpu disable` / `gpu restart`), which downloads and SHA-256-checks `ggml-vulkan.dll` from the matching release when a discrete GPU and Vulkan driver are present, or removes it;
- `skills approve` or `skills reject` for an agent's pending skill change, after `skills diff` (a read) shows it line by line.
  Nothing in the window or the engine runs that change.

Besides that command, the window can open only fixed addresses (the support page, mail, the install page), the public benchmark scorecard (`BENCHMARKS.md`) on the project's site, and the folder of a
pending skill change, which the engine names from `skills diff`; the page passes a skill name, never a path.

Design: [DESIGN.md](../../DESIGN.md) section 11.

## Build and run (Windows; Linux and macOS untested)

Needs Node 20+, Rust 1.92+ (the engine itself builds with 1.100+), WebView2 (shipped with Windows 11), and the `footnote` engine. Set `FOOTNOTE_BIN` to the engine's path,
or leave it unset to discover the engine beside the app, at `%LOCALAPPDATA%\Programs\footnote\footnote.exe`, or in an absolute
Windows `PATH` entry outside the working directory.

```sh
npm ci --ignore-scripts        # 25 packages, none needs an install script (checked 16 Nov 2026); .npmrc enforces it
npx tauri dev                  # window with live reload
npx tauri build --no-bundle    # src-tauri/target/release/footnote-launcher.exe; the installer packs it (../../installer)
```

`src-tauri` is its own Cargo workspace, so Tauri stays out of the engine's build and CI.

`footnote-launcher.exe --tray` starts in the tray without opening a window (the installer's Windows startup entry uses it).
Only one launcher runs at a time: starting it again opens the running one's window.

## Screenshots without the app

`npm run build:mock && npx vite preview`, then open `/#/overview?mock=1&state=ok|empty|missing|loading`: invented sample
data (`src/fixtures.js`) for the QLoop UI gates. `npx vite dev` serves it too. Outside the app and without `mock=1`, the
page shows "engine not found".

`npm run build`, which `tauri build` runs, leaves the sample data out, so `?mock=1` does nothing there. With
`TAURI_ENV_PLATFORM` set it stays out even in `build:mock`.
