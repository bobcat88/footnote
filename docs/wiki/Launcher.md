# Launcher

The launcher is Footnote's Windows desktop app. Use it to see at a glance what Footnote is doing, review what your agents
saved, and change settings without a terminal. The Windows Setup program installs it and, by default, starts it in the
tray when you sign in. It is a window over the same `footnote` program: it holds no data of its own and runs the program's
commands.

In the tray the launcher process (`footnote-launcher.exe`) is light: 11.43 MB working set and no background WebView2 processes. The engine processes (`footnote.exe`: the daemon and each agent's MCP server) are not included; they are measured in INF-35: about 280 MB once the embedding models are loaded, held once by the shared daemon ([BENCHMARKS.md](../../BENCHMARKS.md)).

## The tray icon

- **Left click:** opens the mini view, a small card next to the taskbar with one number per card: Memory, today's tokens and
  cost, projects with work to commit, connected agents, Library and Code. Arrow keys move between cards; `Esc` hides it.
- **Right click:** a menu with **Open Footnote**, **Quick Palette**, **Mini mode** and **Quit Footnote**.
- Closing the window keeps Footnote in the tray. Only **Quit Footnote** from this menu quits it.
- Starting the launcher again opens the running one instead of a second copy. `footnote-launcher.exe --tray` starts it
  without a window.

## The window

The sidebar groups the screens by task.

| Group | Screen | Use it to |
|---|---|---|
| Project and map | **Overview** | See this week: what Memory saved and recalled, by day and hour. |
| | **Search** (`Ctrl+K`) | Search Memory, Library and Code together. |
| | **Code** | Browse a project's code graph and architecture map. |
| | **Library** | See your indexed corpora, index a local folder, import a `.db` or `.fnbundle`, switch the offline crawler. |
| Review inbox | **Review Inbox** | Approve or reject what is waiting: memory proposals, skill changes, doc-fetch offers, index health. |
| | **Memory** | Review and manage saved memories. |
| | **Skills** | Review changes agents made to skills, with a line-by-line diff. |
| Telemetry | **Usage** | See the tokens your agents used and their estimated cost. |
| | **Activity** | See which memories reached your agents, and when. |
| Setup | **Models** | See and switch the embedding models; turn the GPU add-on on or off; pick between installed GGUF runtime providers and view matched benchmark cards. |
| | **Plugins** | See and manage optional engine add-ons, verified before use. |
| | **Projects** | See the projects agents worked in; ignore or add one. |
| | **Footnote Enterprise** | Configure Alias, sign-on and policies. |

`Ctrl+1` to `Ctrl+9` jump to Overview, Search, Memory, Library, Code, Projects, Models, Activity and Usage, in that order.
The gear at the foot of the sidebar opens Options: colour palette, the Quick Palette shortcut, the version, automatic
update checks and help.

## Quick Palette

A small search-and-save box. Open it from the tray menu or the palette button at the top right of the window. A global
shortcut, `Ctrl+Shift+Space`, is available but off by default so it never overrides another program's shortcut. Turn it on
in Options, or with `footnote config set launcher.quick_palette_hotkey true`.

## Updates

The refresh icon at the top of the window checks for a new release (at start and every six hours), downloads and verifies
it, and installs it when you choose **restart to update**. It sends one request to GitLab's releases and nothing about you.
To stop the automatic checks, turn off **Check for updates automatically** in Options, or run
`footnote config set launcher.update_check false`. Clicking the icon still checks. See
[Install and update](Install-and-update.md).

## What the launcher can change

It can only run a short list of engine commands. Besides reading, it can switch a product on or off, switch skill
rewriting, switch the GPU add-on, select or reset the active GGUF runtime provider (Models screen), run the memory health check and change how long handoffs and session notes last (Memory screen), and approve or reject an agent's pending skill change after showing you its diff. The
list is in [apps/launcher/README.md](../../apps/launcher/README.md).
