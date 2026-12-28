# Versioning

Decided 22 November 2026 (#507). One version for the whole product: the engine, the launcher and the Windows installer
always carry the same number, and CI checks it (`python scripts/next-version.py --check`).

## The number

`MAJOR.MINOR.PATCH`, following [Semantic Versioning 2.0](https://semver.org), and nothing else: `0.2.0`, never
`0.2.0-alpha.1`, `0.2.0-rc.1` or a stage name. The app has shown it works; the number alone says how far it has come.

- **Before 1.0** a MINOR release can still break things; the changelog says how to move.
- **1.0** is the first **stable** release, the maintainer's call once all of these hold:
  1. the command line's JSON output and the MCP tools' names and input schemas are documented, covered by contract tests, and
     change only after a deprecation period;
  2. state and database formats move forward by themselves, and `footnote rollback` still opens them;
  3. the installer and the in-app update are signed and verified (#500);
  4. one release has gone through a full in-app update on Windows.

## What triggers a bump

Count every commit merged since the last release tag; the highest row wins. The commit types are the ones CI already
checks (Conventional Commits, `scripts/check-commits.py`).

| The release contains | Before 1.0 | From 1.0 |
|---|---|---|
| a **breaking change** (a `!` after the type, or a `BREAKING CHANGE:` line in the body) | MINOR | MAJOR |
| a **new capability** (`feat`) | MINOR | MINOR |
| anything else: `fix`, `perf`, `refactor`, `docs`, `test`, `build`, `ci`, `chore`, `style`, `revert` | PATCH | PATCH |

A **breaking change** is anything that can make an existing setup, script or agent stop working after the update:

- a command, flag or argument removed or renamed, or its meaning changed;
- a field of a command's JSON output removed, renamed, or given another type;
- an MCP tool removed or renamed, or its input schema changed so that old calls fail;
- what the hooks return to an agent changed in a way the agent configuration must follow;
- a configuration key removed or renamed, or a default changed so that behaviour changes for people who never set it;
- a state or database format the previous version can no longer read (no rollback);
- a platform, agent or requirement dropped.

A **new capability** is something a user or an agent can do that they could not before: a command or flag, an MCP tool, a
configuration option, a launcher screen or action, an installer step, a supported agent, a product.

Nothing else moves the number: not the size of a change, not the time since the last release, not a milestone.

## Releases

- Release when `main` holds something users should have; there is no fixed cadence. A security fix ships as a PATCH as soon as
  it is merged.
- The tag is `v<version>` (`v0.2.0`). Its CHANGELOG.md section is the release notes; the in-app update shows its top-level
  bullets as "what's new".
- No pre-release tags: a build to try before releasing is the CI artifact of its merge request, not a GitLab release. (A tag
  with a suffix would also be marked a pre-release, which GitLab's latest release, and so the in-app update, skips.)
- Versions before this rule keep their names: `0.1.0-alpha.1` to `0.1.0-alpha.3`. The first release under it is `0.2.0`.

## Cutting a release

```bash
python scripts/next-version.py              # the next version, and the commits that decide it
python scripts/next-version.py --set 0.2.0  # write it into every manifest and lock file
python scripts/next-version.py --check      # every manifest carries the same version (CI runs this)
```

Then update CHANGELOG.md (`python scripts/changelog.py <git-cliff>`; `git cliff --bumped-version` gives the same answer as
the script, see `[bump]` in `cliff.toml`), merge, and push the tag.

### Writing release notes

- Write each `CHANGELOG.md` release section in plain English focused on user-facing benefits — what problem was fixed, or what got faster or safer — rather than raw internal commit jargon.
- Start every top-level bullet with a **bold user-facing headline** (`- **Headline:** plain-English explanation (#issue, !MR).`), since the desktop launcher's in-app updater displays top-level bullets directly as "What's new".
- Treat `git-cliff` output as a raw inventory to rewrite for readers, not final release notes.
- Clearly label opt-in prototypes and negative benchmark verdicts as non-default so users know what actually changed out of the box.

The tag's pipeline refuses to start the builds unless the user wiki is complete (`python scripts/check_wiki.py --release`).
Its `wiki:verify` job then checks that the project wiki equals the build of `docs/wiki/` at the tag, and the release waits for
it. CI holds no token for the wiki: the maintainer publishes it, with their own SSH key, before pushing the tag:

```bash
bash scripts/publish_wiki.sh vX.Y.Z --dry-run   # the diff against the wiki; changes nothing
bash scripts/publish_wiki.sh vX.Y.Z             # commits and pushes it (never forced)
```

Run it on the release commit, before its tag is pushed (it builds from that checkout's `docs/wiki/`). The first publication to an empty wiki may need its `home` page created once in the web
UI. If `wiki:verify` fails with "differs from the build", publish the wiki, then retry that job.

### Local release (bypassing GitLab CI)

When GitLab CI runner quota is unavailable, tag pipelines in `.gitlab-ci.yml` are gated behind `$RUN_GITLAB_RELEASE == "1"` so pushing `vX.Y.Z` tags does not spawn failing hosted pipelines. A verbatim backup of the full hosted pipeline is kept at `docs/gitlab-ci.hosted-backup.yml`.

Use `scripts/release_local.py` to run the Windows release locally using the offline Ed25519 key (`~/.footnote-signing/release-signing-key.hex`), `glab`, and `gh`:

```bash
python scripts/release_local.py --dry-run                    # validate preconditions and print steps
python scripts/release_local.py --version 0.18.0             # build, sign, verify, and publish
python scripts/release_local.py --skip-build --skip-publish  # package and sign existing --out-dir artifacts only
```

The script verifies `next-version.py --check`, `check_wiki.py --release`, a clean git tree (unless `--dry-run`), and the presence of `--key-file`. It fails before building if `--version` differs from `Cargo.toml`, if required tools (`openssl`, `cargo`, `llvm-objdump`, `npm`/`ISCC.exe` unless `--no-installer`, `dist`/`wsl` unless `--no-linux`, `glab`/`gh` unless `--skip-publish`) are missing, or when publishing (neither `--skip-publish` nor `--dry-run`) if local or remote tag `vX.Y.Z` does not equal `HEAD`. It builds `footnote.exe` and optional plugins (`crates/gguf-runtime` using `CMAKE_GENERATOR=Ninja` in parallel when `ninja` is installed, falling back to MSBuild `-j 1` otherwise; `crates/lang-cpp`; and `apps/launcher` installer when Inno Setup `ISCC.exe` is installed, skipping redundant `npm ci`). Plugin build failures fail closed unless `--allow-missing-plugins` is passed, which still builds the engine with at least `--features llama`. Before publishing, it verifies the built engine (`llvm-objdump` no-`llama`/`ggml` import check — failing if `llvm-objdump` is unavailable — plus pinned Vulkan SHA-256 check, and optional `--smoke-test` running `installer/smoke-test.ps1 -KeepInstalled`). It signs and self-verifies artifacts via `scripts/sign_release.py`, publishes the wiki with `WIKI_REMOTE=https://gitlab.com/johanproust/footnote.wiki.git`, uploads GitLab release assets in parallel (4 workers with retry and `direct_asset_url` checks), and publishes the GitHub mirror release atomically (draft -> upload batches -> verify -> `--draft=false --latest`). Pass `--install-local` to rotate and install the just-built binaries locally without rebuilding.

For a checkpointed, resumable end-to-end release pipeline (`preflight` -> `bump_and_changelog` -> `release_mr` -> `tag` -> `build_sign_publish` -> `verify_live`), run:

```bash
python scripts/flow.py release --dry-run
python scripts/flow.py release 0.32.0 --resume
```

### Release signatures (#560)

`footnote update --download` and `footnote gpu enable` refuse the Windows installer or `ggml-vulkan.dll` unless the release
also publishes `<file>.sig`, a detached Ed25519 signature by a key whose public half is compiled into `footnote.exe`
(`PINNED_RELEASE_KEYS` in `src/signing.rs`). The `.sha256` beside each file only catches a broken download: whoever can edit
a release can replace a file and its checksum together, but cannot sign without the private key. The signature covers the
file name, the version and the SHA-256, so a signature cannot be moved to another file or another release. Every address
in the release (the API, the file, its `.sha256` and `.sig`) must be HTTPS, and is checked before any request.

The tag's `sign:release` job signs both files with `scripts/sign_release.py` (OpenSSL) and checks its own output against the
pinned public key; `publish` fails if either `.sig` is missing and uploads them with the other files. The private key is
`RELEASE_SIGNING_KEY`, a CI/CD variable that is **protected**, **masked**, and scoped to the environment `release`: only the
`sign:release` job of a protected `vX.Y.Z` tag can read it, never a merge request job and never the jobs that build
third-party code. Its value is the hex of the Ed25519 PKCS#8 DER private key (48-byte v1 or 85-byte v2). The maintainer keeps
the offline copy; it is never in the repository, in a test, or in a log.

To check a release's signatures by hand:

```bash
python3 scripts/sign_release.py --verify --pubkey 4a08bd33adfabb61a2965677d0bf6fdd1ad6419a1643683b79acd028800d4e41 \
  --version X.Y.Z --file Footnote-Setup-X.Y.Z-x64.exe --file ggml-vulkan.dll
```

**Rotating the key.** Generate a new key offline, add its public key (64 hex) to `PINNED_RELEASE_KEYS`, and ship a release
still signed with the old key: installs then trust both. Afterwards replace `RELEASE_SIGNING_KEY` with the new key and
update `RELEASE_PUBLIC_KEY` in the `sign:release` job; drop the old public key once no supported install needs it.

**A leaked key.** Add its key id (the first 8 bytes of the SHA-256 of the raw public key, in hex; `1e95948987e88ef7` for the
current key) to `REVOKED_RELEASE_KEY_IDS`, pin a new key, and release. Installs that already have that release refuse
anything signed by the leaked key; older installs still trust it, so also rotate `RELEASE_SIGNING_KEY` at once.

### The GitHub mirror's releases

GitHub (`bobcat88/footnote`) is a read-only mirror of this project, and every release also appears there, for visibility
(#359). The tag's pipeline runs `github:release` after `publish`: it creates the GitHub release as a draft with the notes
and a line saying work happens on GitLab (or finds the draft an interrupted run left, in the release list, because
`releases/tags/<tag>` does not return drafts), uploads the Windows installer with its `.sha256` and `.sig`, reads the release back and
checks all three files are listed, and only then publishes it as the latest release (`draft: false, make_latest: "true"`); it
fails unless GitHub then reports that tag as the latest release. Publishing last matters: `releases/latest` names a release
as soon as it is public, and an old install reading it must find the installer there (#362). It is allowed to fail, so a GitHub outage never fails a release; retry the job. It needs
`GITHUB_RELEASE_TOKEN` for the `github` environment (see the header of `.gitlab-ci.yml`); the token expires on 2027-11-29,
so renew it before then.

The installer files matter for one move: installs up to v0.14.0 look for updates in the GitHub releases and later versions
look on GitLab, so the first GitLab-era release moves those installs to GitLab (#305). Only Windows installs need it: the
old in-app update downloads the Windows installer, and other installs update through the installer script.

### Checking the bridge, and publishing it by hand if the job fails (#305)

`github:release` is the normal path. `scripts/github_bridge_release.py` is the by-hand fallback, for when that job fails
(GitHub outage, expired or missing `GITHUB_RELEASE_TOKEN`), and its `--check` mode is how to verify the result either way.
After the release pipeline has published the GitLab release:

```bash
python3 scripts/github_bridge_release.py v0.15.0 --check      # what a v0.14.0 install sees now: "ok": true
```

If that says `not ok` and the job cannot be retried, publish by hand:

```bash
git push github v0.15.0                                       # only if the GitHub mirror does not carry the tag yet
python3 scripts/github_bridge_release.py v0.15.0 --dry-run    # download the GitLab files and check their SHA-256
read -rs GH_TOKEN && export GH_TOKEN                          # paste a fine-grained token that expires within 7 days
python3 scripts/github_bridge_release.py v0.15.0              # upload them to a GitHub draft, then publish it
python3 scripts/github_bridge_release.py v0.15.0 --check
```

The script needs a fine-grained GitHub token for `bobcat88/footnote` (Contents: read and write) that expires within 7
days, in `GH_TOKEN`; revoke it afterwards. A token that never expires, such as the one `gh auth login` keeps, is refused
before anything is written. It is separate from the CI token: the script is run by hand and nothing stores its token.
Every file is taken from the release's package (`packages/generic/footnote/X.Y.Z`) and must match the SHA-256 GitLab
recorded when CI uploaded it, as well as `sha256.sum` and its own `.sha256`. It refuses to publish when a file or link
does not match, when the GitHub tag points at another commit than GitLab's, or when GitHub already has a different file of
the same name. The GitHub release stays a draft, which old installs never see, until every file is uploaded and checked;
then it becomes the latest release. A rerun uploads only what is missing.

Then check by hand on a v0.14.0 install: `footnote update --check` names v0.15.0, the launcher offers it, and after the
update `footnote update --check` reads GitLab. That closes #305.

**When the bridge move ends:** one release that carries the installer is enough to move an install, but GitHub keeps
getting every release (above), so its latest release always carries the installer and the `.sha256` that installs up to
v0.14.0 download. Keep the GitHub repository and its releases public while an install older than v0.15.0 is expected.
