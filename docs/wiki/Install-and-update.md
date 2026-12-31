# Install and update

This page gets Footnote onto your computer, keeps it current and removes it cleanly. Installing is a few minutes;
connecting your agent is the next page: [Connect your agent](Connect-your-agent.md).

## Windows: the installer

1. Download `Footnote-Setup-<version>-x64.exe` from the [GitLab releases](https://gitlab.com/johanproust/footnote/-/releases).
2. Run it. SmartScreen will say "Windows protected your PC", because the installer is not code-signed. Choose
   **More info**, then **Run anyway**. You can first compare the file's SHA-256 with `sha256.sum` in the release.
3. On the "Select Additional Tasks" page, choose what you want:

| Option | Default | Effect |
|---|---|---|
| Start Footnote with Windows, in the tray | on | The Footnote icon appears in the notification area after you sign in. |
| Create a desktop shortcut | off | |
| Add footnote to PATH | on | Terminals and agents can run `footnote`. |
| Connect the coding agents found on this computer now | off | Runs `footnote install` for you. You can do it later: see [Connect your agent](Connect-your-agent.md). |

No administrator rights are needed. Details, silent install and the build: [installer/README.md](../../installer/README.md).

### What is installed, and where

- The program and the tray launcher: `%LOCALAPPDATA%\Programs\footnote` (`footnote.exe`, `footnote-launcher.exe`), plus the
  Visual C++ runtime files the engine needs, so a fresh Windows works.
- A Start menu shortcut named **Footnote**.
- Your data (memories, indexes, settings, models) in a separate state folder, `%LOCALAPPDATA%\footnote`. Upgrading or
  uninstalling the program never touches it.

If your company's Windows policy blocks unsigned programs, use [Docker](../../DOCKER.md) or run Footnote in
[WSL 2](../../WSL.md) instead.

## Linux: one command

Footnote needs glibc 2.38 or newer (Ubuntu 24.04, Debian 13, Fedora 39 and later), OpenMP and OpenSSL 3. Most desktops
have both libraries; on Debian and Ubuntu:

```bash
sudo apt install libgomp1 libssl3t64
curl --proto '=https' --tlsv1.2 -LsSf https://gitlab.com/johanproust/footnote/-/releases/permalink/latest/downloads/footnote-installer.sh | sh
footnote --version
```

Your data lives in `~/.local/state/footnote`.

## Windows without the Setup program

The PowerShell installer installs the engine only. It needs the Visual C++ runtime, which the Setup program carries:

```powershell
winget install --id Microsoft.VCRedist.2015+.x64 -e
irm https://gitlab.com/johanproust/footnote/-/releases/permalink/latest/downloads/footnote-installer.ps1 | iex
```

You can also build from source with Cargo: see [HOW-TO.md](../../HOW-TO.md).

## Download the search models

Meaning-based search uses two small local models (about 200 MB in all). Install them once; this is one of the few
commands that uses the network, and each file is checked against a pinned SHA-256:

```bash
footnote models install bekko-a8m gte-small
footnote models use bekko-a8m gte-small
```

Without them, search still works by keyword. Other models, licences and languages: [docs/MODELS.md](../MODELS.md).

## Update

- **From the launcher (Windows):** the refresh icon in the window checks GitLab's latest release at start and every six
  hours. When a newer one exists, download it (the installer is verified), then choose **restart to update**. Restart your
  agents afterwards so they load the new MCP server. To check only when you click, turn off **Check for updates
  automatically** in Options (`launcher.update_check`).
- **From the command line:**

```bash
footnote update --check      # compare this version with the latest release
footnote update --download   # Windows: fetch the latest installer into the state folder and verify it
footnote update --from <new-binary>   # swap in a binary you already have; refreshes already-installed plugins unless --no-refresh-plugins
footnote update --refresh-plugins     # refresh already-installed plugins to this engine's version (never installs new ones)
footnote rollback            # put back the binary the last update replaced
```

The previous program is kept beside the new one so `rollback` works. An update is safe while agents are running, and your
data is not touched.

When you upgrade (through the Windows installer, the Launcher, or `footnote update --from`), Footnote automatically refreshes
any optional plugins you already consented to install — stopping running workers before swapping multi-file plugins and
enforcing the exact same pinned Ed25519 signature, SHA-256, signed manifest, and `policy.json` checks. It never installs
plugins you did not already have. Once `gguf-runtime` or `onnxruntime` is installed or refreshed, missing memory vectors are
backfilled automatically in the background without needing a manual `footnote rebuild-embeddings`.

## Optional GPU module (Windows)

If you have a discrete graphics card with a Vulkan driver, Footnote can use it to embed your Library documents faster
(searches still run on the CPU). It is off by default.

```bash
footnote gpu enable    # downloads and verifies the add-on from the matching release (about 42 MB), then turns it on
footnote gpu disable   # turns it off and removes the add-on
```

You can also switch it in the launcher. The graphics card is shared with games and video while a Library is embedding.

## Selectable GGUF runtime providers

Footnote ships with `llama.cpp` as its default GGUF runtime, and also supports adding signed third-party or alternate
GGUF runtime providers that implement the [GGUF plugin C ABI v3](../GGUF-PLUGIN-ABI.md):

```bash
footnote plugins add-provider <folder> --yes   # add a signed provider without activating it (optional --publisher-key <64-hex>)
footnote plugins select <id>                   # verify signatures and ABI, then make it the active GGUF runtime
footnote plugins reset                         # return to the default llama.cpp GGUF runtime
footnote plugins remove <id>                   # remove an added provider
footnote plugins list --json                   # inspect installed providers under gguf_providers
```

You can also switch providers and view matched benchmark comparisons on the Launcher's **Models** screen.

## Uninstall

```bash
footnote uninstall --memory --lean --dry-run   # preview
footnote uninstall --memory --lean             # remove the hooks and MCP entries from your agents
```

This keeps your databases and settings. Then remove the program: on Windows, Settings > Apps > Footnote One (this runs the
step above first). To erase all data and downloaded models too, delete the state folder
(`%LOCALAPPDATA%\footnote` on Windows, `~/.local/state/footnote` on Linux).
