# ADR 0013: GitLab CI builds and publishes releases; the test gate stays local

Accepted 29 November 2026. Issue #304.

## Context

Footnote moved from github.com/bobcat88/footnote to [gitlab.com/johanproust/footnote](https://gitlab.com/johanproust/footnote)
(public, project id 89605021), and nothing is to stay on GitHub. The GitHub workflows did five things: build a release with
cargo-dist and attach it to a GitHub Release (`release.yml`), build and smoke-test the Windows installer and its Vulkan module
(`installer.yml`), run the README's one-command installs on clean machines (`install-smoke.yml`), build and smoke-test the
Docker image (`docker.yml`), and refresh `THIRD-PARTY-NOTICES.md` on Dependabot's pull requests (`dependabot-notices.yml`).
The test workflow (`ci.yml`) had been off since 28 November 2026: Actions was blocked by billing, and ADR 0002 made
`scripts/check.sh`, run by `.githooks/pre-push`, the gate.

The updater (`src/update.rs`) and the launcher already read the GitLab Releases API: a release's files are its
`assets.links[]`, fetched through `direct_asset_url`. The README and the site install from
`https://gitlab.com/johanproust/footnote/-/releases/permalink/latest/downloads/<file>`.

## Decision

`.gitlab-ci.yml` replaces every workflow; `.github/` is gone. Issue templates are in `.gitlab/issue_templates/`, the agent
signatures and their logos in `docs/AGENT-SIGNATURES.md` and `docs/assets/agents/`.

### Release contract

A protected tag `vX.Y.Z` (protect `v*` under Settings > Repository > Protected tags; other tags start no pipeline) runs:
`plan` (dist plan, `next-version.py --check`), `build:linux` and `build:windows` (dist's archives), `installer:windows`
(engine with `--features vulkan`, `ggml-vulkan.dll`, the launcher, Inno Setup, the installer smoke test), `build:global`
(dist's shell and PowerShell installers, `sha256.sum`, source archive and merged manifest), `publish`, then the install smoke
tests and `docker:image`.

`publish` uploads every file to the generic package `footnote/X.Y.Z`
(`PUT /projects/89605021/packages/generic/footnote/X.Y.Z/<file>`, with `CI_JOB_TOKEN`) and creates the release with one
asset link per file: `name` is the file name (the names the GitHub releases used: `Footnote-Setup-X.Y.Z-x64.exe`,
`footnote-installer.sh`, `footnote-installer.ps1`, `footnote-x86_64-pc-windows-msvc.zip`,
`footnote-x86_64-unknown-linux-gnu.tar.xz`, `ggml-vulkan.dll`, their `.sha256`, `sha256.sum`, `dist-manifest.json`, the source
archive), `url` the package file, `direct_asset_path` `/<file>`, `link_type` `package` (`other` for checksums and the manifest).
So `/-/releases/permalink/latest/downloads/<file>` and `/-/releases/vX.Y.Z/downloads/<file>` resolve, and the mirror of the
old GitHub releases (#304) follows the same contract. `sha256.sum` now also lists the installer and the Vulkan module, which
the GitHub flow attached after the checksums were written. The release notes are dist's body, put through
`scripts/format_release_notes.py --project johanproust/footnote` so the Windows installer leads. Everything is built before
anything is published: a failed job leaves no half release.

### Where the installers download from

cargo-dist 0.34 generates CI and hosting for GitHub only: `ci = "github"`, and even its `hosting = ["simple"]`, stop on a GitLab
repository URL ("Only GitHub URLs are supported"). `dist-workspace.toml` therefore sets neither, and
`scripts/dist_gitlab_hosting.py vX.Y.Z`, run by `plan` and handed to every later dist job, writes
`target/distrib/gitlab-hosting-dist-manifest.json`. dist merges every `*dist-manifest.json` in its output folder, so it takes
the release's hosting from that file: the download base is
`https://gitlab.com/api/v4/projects/89605021/packages/generic/footnote/X.Y.Z`, baked into `footnote-installer.sh` and
`footnote-installer.ps1` and into the notes' install lines and download table. dist still computes every checksum; nothing is
rewritten after the build, and `build:global` fails if an installer does not name that base. The package URL, not the release
URL, because it works before the release exists and needs no redirect. Rejected: rewriting the generated installers after the
build (a second source of truth, checksums recomputed by hand), and pointing `repository` at a fake GitHub URL.

### Runners and minutes

GitLab.com hosted runners: `saas-linux-small-amd64` (cost factor 1) for every Linux job, `saas-windows-medium-amd64`
(Windows Server 2022, cost factor 1 while in beta) for the Windows ones. No macOS (paid). The Linux release build runs in
`ubuntu:24.04`, as on GitHub: ONNX Runtime needs glibc 2.38 and GCC 13, and a newer distribution would raise the glibc
floor for users. The Windows image has Visual Studio Build Tools and CMake but no Rust, LLVM (libclang) or a Node recent enough
for Vite 8; the jobs install them, pinned by version and SHA-256, as they do the Vulkan SDK, Inno Setup and dist.

A release costs roughly 200 to 260 compute minutes (two Windows release builds of 50 to 90 minutes each, the Linux build, the
Docker build), and the Free tier has 400 a month. Choices that follow: no test jobs, no caches (rare releases, and a cache
shared with merge-request pipelines could poison a release), the Windows container smoke test is manual, and the merge-request
installer and Docker jobs are manual. The dist archive build and the installer build stay separate Windows jobs (they compile
the engine with different features), which costs about 25 minutes more than one job but keeps a flaky Vulkan build from redoing
the archive. Two ways out if minutes run short: apply to the GitLab for Open Source program (Ultimate features, cost factor
0.5), or register a runner on a maintainer's machine and set the `LINUX_RUNNER` / `WINDOWS_RUNNER` CI/CD variables to its tag.

### The test gate stays local

ADR 0002 holds: `scripts/check.sh` before every push. The only merge-request job is `mr:commits` (Alpine, under a minute): the
commit messages and the MR title follow the Conventional Commits rule, and every manifest carries one version. It replaces the
`commits` job of the old `ci.yml`.

### Dependabot

There is no GitLab equivalent without a bot account and a write token (Renovate needs both). GitLab's Dependency Scanning,
including the SBOM-based analyzer that reads `Cargo.lock`, is an Ultimate feature: it does not run on this Free project. A
weekly pipeline schedule (CI/CD > Schedules) runs `deps:report`: `cargo update --dry-run` for the engine and the launcher
(kept as job artifacts) and `scripts/third_party.py --check`, which fails, and so mails the schedule's owner, when the notices
no longer match the locks or a licence is off the allowlist. It opens nothing and pushes nothing. Updates are applied by a
person (`cargo update`, `npm outdated` in `apps/launcher` and `site`, `cargo outdated` where installed, Docker base-image
digests), with the local checks. The same schedule runs the Linux install smoke test.

## Consequences

- Pushing a protected `vX.Y.Z` tag publishes the release, the generic package and the image
  `registry.gitlab.com/johanproust/footnote:X.Y.Z` (and `:latest`). Retrying `publish` refreshes the notes and adds missing
  links; it does not duplicate the release.
- Security posture carried over: tools and images pinned (versions and digests), `CI_JOB_TOKEN` and `CI_REGISTRY_PASSWORD`
  scoped to the job, no stored token, GitLab variables reach the shell as environment variables and the only person-supplied
  values (tag, MR title) are quoted and pattern-checked. Merge-request pipelines get no release rights.
- Not verified before the first tag: the hosted Windows image details (Build Tools redistributable folder, Docker service,
  WebView2 for the launcher, which the job installs if missing), and the Docker smoke suite's bind mounts through the
  `docker:dind` service. The first release pipeline is the test.
- Links to `.github/assets/agents/*.svg` in issues and merge requests filed before this change, and the GitHub URLs in ADRs
  0007 to 0012, no longer resolve; new signatures use `docs/assets/agents/`.
