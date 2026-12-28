#!/usr/bin/env python3
"""Bridge release (#305): copy a GitLab release to GitHub Releases, so installs from v0.2.0 to v0.14.0 can update.

Footnote v0.2.0 to v0.14.0 look for updates at https://api.github.com/repos/bobcat88/footnote/releases/latest
(`src/update.rs` of those versions): they take the asset named `Footnote-Setup-*-x64.exe`, check it against the asset named
`<installer>.sha256`, and the launcher's update button does the same through the engine. From v0.15.0 on, the updater reads
GitLab (#304). The first GitLab-era release, published on GitHub too with the same file names, is what those installs see:
they install it and read GitLab from then on.

    python3 scripts/github_bridge_release.py v0.15.0 --dry-run   # download and verify the GitLab files; change nothing
    python3 scripts/github_bridge_release.py v0.15.0             # publish them on GitHub (a draft until every file is up)
    python3 scripts/github_bridge_release.py v0.15.0 --check     # read-only: what a v0.14.0 install now sees on GitHub

Every file comes from the release's generic package (`packages/generic/footnote/X.Y.Z`, what the release pipeline uploads)
and must match the SHA-256 GitLab recorded for it, its `.sha256` and `sha256.sum`. The GitHub release stays a draft, which
`releases/latest` never returns, until every file is uploaded and checked; only then is it published as the latest.

Run it by hand once the GitLab release pipeline has published the tag and the GitHub mirror has the tag. Footnote keeps no
long-lived token: writing needs a fine-grained GitHub token for the repository (Contents: read and write) that expires
within MAX_TOKEN_DAYS days, in GH_TOKEN or GITHUB_TOKEN. A token that never expires (such as `gh auth login`'s) is refused
before anything is written. It is only sent over https to api.github.com and uploads.github.com, never printed or stored,
and no CI job holds one. A rerun uploads only the files GitHub lacks.
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import re
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _common import file_sha256 as sha256_file  # noqa: E402
from gitlab_api import API_BASE, GitLab, project_ref  # noqa: E402

GITLAB_PROJECT = "johanproust/footnote"
PACKAGE = "footnote"
GITHUB_REPO = "bobcat88/footnote"
GITHUB_API = "https://api.github.com"
GITHUB_HOSTS = ("api.github.com", "uploads.github.com")
# Footnote keeps no long-lived token: the GitHub token must expire within this many days.
MAX_TOKEN_DAYS = 7
# The last version whose updater reads GitHub; the bridge must be newer than it.
LAST_GITHUB_UPDATER = "0.14.0"
USER_AGENT = "footnote-bridge-release"
TAG_RE = re.compile(r"^v\d+\.\d+\.\d+$")
NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
SHA_RE = re.compile(r"^[0-9a-f]{64}$")


class BridgeError(RuntimeError):
    pass


# ------------------------------------------------------------------ what a v0.14.0 install does
def parse_version(v: str) -> tuple[list[int], list[str] | None]:
    """`0.1.0-alpha.3` as (numbers, pre-release parts), as the v0.14.0 updater reads it (`parse` in its src/update.rs)."""
    v = v.strip().lstrip("v")
    core, dash, pre = v.partition("-")
    nums = [int(n) if n.isascii() and n.isdigit() else 0 for n in core.split(".")]
    return nums, (pre.split(".") if dash else None)


def _cmp(a: str, b: str) -> int:
    """One pre-release part against another: as numbers when both are, else as text (-1, 0 or 1)."""
    if a.isascii() and a.isdigit() and b.isascii() and b.isdigit():
        return (int(a) > int(b)) - (int(a) < int(b))
    return (a > b) - (a < b)


def newer(latest: str, current: str) -> bool:
    """Whether `latest` is later than `current`, by the v0.14.0 updater's rule (`newer` in its src/update.rs)."""
    (ln, lp), (cn, cp) = parse_version(latest), parse_version(current)
    if ln != cn:
        return ln > cn
    if lp is None or cp is None:
        return lp is None and cp is not None
    for a, b in zip(lp, cp):
        order = _cmp(a, b)
        if order:
            return order > 0
    return len(lp) > len(cp)


def setup_name(tag: str) -> str:
    return f"Footnote-Setup-{tag.lstrip('v')}-x64.exe"


def old_updater_pick(release: dict) -> tuple[dict, dict]:
    """The installer and checksum assets a v0.14.0 install takes from a GitHub release, or why it would find none."""
    assets = release.get("assets") or []
    installer = next(
        (
            a
            for a in assets
            if str(a.get("name", "")).startswith("Footnote-Setup-") and str(a.get("name", "")).endswith("-x64.exe")
        ),
        None,
    )
    if installer is None:
        raise BridgeError("no Footnote-Setup-*-x64.exe asset: a v0.14.0 install finds no installer")
    name = installer["name"]
    if "/" in name or "\\" in name or ".." in name:
        raise BridgeError(f"unexpected installer name {name}")
    checksum = next((a for a in assets if a.get("name") == f"{name}.sha256"), None)
    if checksum is None:
        raise BridgeError(f"no {name}.sha256 asset: a v0.14.0 install refuses the installer")
    for asset in (installer, checksum):
        if not str(asset.get("browser_download_url", "")).startswith("https://"):
            raise BridgeError(f"{asset['name']} has no download address")
    return installer, checksum


def check_latest(release: dict, tag: str, installed: str = LAST_GITHUB_UPDATER) -> list[str]:
    """What stops an install of `installed` from updating to `tag` through this `releases/latest` answer (empty: nothing)."""
    problems = []
    got = str(release.get("tag_name", ""))
    if got != tag:
        problems.append(f"GitHub's latest release is {got or 'missing'}, not {tag}")
    if release.get("draft") or release.get("prerelease"):
        problems.append("the release is a draft or a pre-release, which releases/latest never returns")
    if not newer(got, installed):
        problems.append(f"{got or 'it'} is not newer than {installed}: the install reports itself up to date")
    try:
        old_updater_pick(release)
    except BridgeError as exc:
        problems.append(str(exc))
    return problems


def installer_digest_problems(installer: dict, checksum_text: str, expected: str | None = None) -> list[str]:
    """Whether the `.sha256` an old install reads names the installer GitHub serves (its `digest`) and the one verified."""
    token = checksum_text.split()
    claimed = token[0].lower() if token else ""
    if not SHA_RE.match(claimed):
        return [f"{installer['name']}.sha256 holds no SHA-256"]
    problems = []
    digest = str(installer.get("digest") or "")
    if not digest.startswith("sha256:"):
        problems.append(f"{installer['name']} on GitHub has no sha256 digest: cannot verify the installer")
    elif digest[len("sha256:") :] != claimed:
        problems.append(f"{installer['name']} on GitHub does not match its .sha256: old installs would refuse it")
    if expected is not None and claimed != expected:
        problems.append(f"{installer['name']}.sha256 on GitHub is not the checksum of the verified GitLab installer")
    return problems


# ------------------------------------------------------------------ checksums
def parse_sums(text: str) -> dict[str, str]:
    """`sha256sum` lines (`<hash>  <name>` or `<hash> *<name>`) as name -> lowercase hash."""
    sums = {}
    for line in text.splitlines():
        parts = line.strip().split(maxsplit=1)
        if len(parts) == 2 and SHA_RE.match(parts[0].lower()):
            sums[parts[1].lstrip("*").strip()] = parts[0].lower()
    return sums


def verify_files(folder: Path, setup: str, published: dict[str, str]) -> dict[str, str]:
    """Check every file against the SHA-256 GitLab recorded for it (`published`), `sha256.sum` and its own `.sha256`; the
    installer and its checksum must be there. Returns name -> hash."""
    hashes = {p.name: sha256_file(p) for p in sorted(folder.iterdir()) if p.is_file()}
    if setup not in hashes or f"{setup}.sha256" not in hashes:
        raise BridgeError(f"the GitLab release lacks {setup} or its .sha256")
    for name, value in hashes.items():
        if published.get(name) != value:
            raise BridgeError(f"{name} does not match the SHA-256 GitLab recorded for its package file")
    claims: dict[str, list[tuple[str, str]]] = {}
    if "sha256.sum" in hashes:
        for name, value in parse_sums((folder / "sha256.sum").read_text(encoding="utf-8")).items():
            claims.setdefault(name, []).append(("sha256.sum", value))
    for name in hashes:
        if name.endswith(".sha256"):
            token = (folder / name).read_text(encoding="utf-8").split()
            claims.setdefault(name[: -len(".sha256")], []).append((name, token[0].lower() if token else ""))
    for name, listed in claims.items():
        if name not in hashes:
            raise BridgeError(f"{listed[0][0]} lists {name}, which the release does not have")
        for source, value in listed:
            if value != hashes[name]:
                raise BridgeError(f"{name} does not match {source}")
    return hashes


def plan_uploads(local: dict[str, tuple[int, str]], existing: list[dict]) -> list[str]:
    """The files (name -> (size, sha256)) a GitHub release with `existing` assets lacks. A same-named asset that differs in
    size or in GitHub's own SHA-256 digest, or that never finished uploading, stops the run instead of being replaced."""
    present = {a.get("name"): a for a in existing}
    uploads = []
    for name, (size, sha) in sorted(local.items()):
        asset = present.get(name)
        if asset is None:
            uploads.append(name)
            continue
        digest = str(asset.get("digest") or "")
        if (
            asset.get("state", "uploaded") != "uploaded"
            or int(asset.get("size", -1)) != size
            or (digest.startswith("sha256:") and digest[len("sha256:") :] != sha)
        ):
            raise BridgeError(f"GitHub already has a different {name}: delete that asset by hand, then run again")
    return uploads


# ------------------------------------------------------------------ GitLab (public reads, no token)
def _gitlab() -> GitLab:
    return GitLab(token=None, lazy_token=False)


def gitlab_release(project: str, tag: str) -> dict:
    release = _gitlab().request("GET", f"/projects/{project_ref(project)}/releases/{urllib.parse.quote(tag, safe='')}")
    if not isinstance(release, dict):
        raise BridgeError(f"no GitLab release {tag}")
    return release


def package_files(project: str, version: str) -> tuple[str, dict[str, str]]:
    """The generic package `footnote/<version>`: its download base and each file's SHA-256 as GitLab recorded it on upload."""
    ref = project_ref(project)
    found = _gitlab().paginate(
        f"/projects/{ref}/packages",
        {"package_type": "generic", "package_name": PACKAGE, "package_version": version},
    )
    packages = [p for p in found if p.get("name") == PACKAGE and p.get("version") == version]
    if len(packages) != 1:
        raise BridgeError(f"expected one generic package {PACKAGE}/{version}, found {len(packages)}")
    project_id = (_gitlab().request("GET", f"/projects/{ref}") or {}).get("id")
    newest: dict[str, dict] = {}
    for f in _gitlab().paginate(f"/projects/{ref}/packages/{packages[0]['id']}/package_files"):
        name = str(f.get("file_name", ""))
        if name not in newest or int(f.get("id", 0)) > int(newest[name].get("id", 0)):
            newest[name] = f
    hashes = {name: str(f.get("file_sha256") or "").lower() for name, f in newest.items()}
    if not project_id or not hashes or not all(SHA_RE.match(h) for h in hashes.values()):
        raise BridgeError(f"the package {PACKAGE}/{version} lists no SHA-256 for some file")
    return f"{API_BASE}/projects/{project_id}/packages/generic/{PACKAGE}/{version}", hashes


def fetch_gitlab_files(release: dict, folder: Path, base: str, published: dict[str, str]) -> None:
    """Download each release file from the package it must point at; a link elsewhere (any host, even through GitLab's
    release redirect) is refused before anything is fetched."""
    links = release.get("assets", {}).get("links", [])
    if not links:
        raise BridgeError("the GitLab release has no files")
    for link in links:
        name = str(link.get("name", ""))
        if not NAME_RE.match(name) or ".." in name:
            raise BridgeError(f"refusing the asset name {name!r}")
        if link.get("url") != f"{base}/{name}" or name not in published:
            raise BridgeError(f"{name}: the release link does not point at the package file {base}/{name}")
    for link in links:
        print(f"download {link['name']}", file=sys.stderr)
        download(str(link["url"]), folder / str(link["name"]))


def download(url: str, to: Path) -> None:
    """Fetch a public file (no token is ever attached)."""
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=600) as resp, to.open("wb") as out:
        for block in iter(lambda: resp.read(1 << 20), b""):
            out.write(block)


# ------------------------------------------------------------------ GitHub
def github_token() -> str:
    """A token from GH_TOKEN or GITHUB_TOKEN only: `gh auth login`'s token never expires, so it is not read."""
    for var in ("GH_TOKEN", "GITHUB_TOKEN"):
        if os.environ.get(var, "").strip():
            return os.environ[var].strip()
    raise BridgeError(
        f"no GitHub token: set GH_TOKEN to a fine-grained token for {GITHUB_REPO} (Contents: read and write) that "
        f"expires within {MAX_TOKEN_DAYS} days"
    )


def token_expiry_problem(header: str | None, now: datetime.datetime) -> str | None:
    """Why a token whose `GitHub-Authentication-Token-Expiration` header is `header` may not be used: Footnote keeps no
    long-lived token, so one that never expires, or lives longer than MAX_TOKEN_DAYS, is refused (None: it may be used)."""
    if not header:
        return "this GitHub token never expires; use a fine-grained token that expires within a few days"
    text = header.strip()
    for fmt in ("%Y-%m-%d %H:%M:%S %Z", "%Y-%m-%d %H:%M:%S %z"):
        try:
            expires = datetime.datetime.strptime(text, fmt)
            break
        except ValueError:
            continue
    else:
        return f"unreadable token expiry {text!r}"
    if expires.tzinfo is None:
        expires = expires.replace(tzinfo=datetime.timezone.utc)
    if expires - now > datetime.timedelta(days=MAX_TOKEN_DAYS):
        return f"this GitHub token expires on {text}, more than {MAX_TOKEN_DAYS} days away; use a shorter-lived one"
    return None


def _token_may_go_to(url: str) -> bool:
    parts = urllib.parse.urlsplit(url)
    return parts.scheme == "https" and parts.hostname in GITHUB_HOSTS


class _KeepTokenOnGitHub(urllib.request.HTTPRedirectHandler):
    """Follow a redirect, but never carry the token off https GitHub API hosts (urllib forwards headers by default)."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        new = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new is not None and not _token_may_go_to(newurl):
            new.remove_header("Authorization")
        return new


_OPENER = urllib.request.build_opener(_KeepTokenOnGitHub)


class GitHub:
    """GitHub REST calls for one repository. The token goes over https to api.github.com and uploads.github.com only."""

    def __init__(self, repo: str) -> None:
        self.repo = repo
        self._token: str | None = None

    def sign_in(self) -> None:
        self._token = github_token()

    def _request(self, method: str, url: str, data: bytes | None, headers: dict[str, str]) -> urllib.request.Request:
        if not url.startswith("https://"):
            url = f"{GITHUB_API}/repos/{self.repo}{url}"
        if not _token_may_go_to(url):
            raise BridgeError(f"refusing to send the GitHub token to {url}")
        all_headers = {"Accept": "application/vnd.github+json", "X-GitHub-Api-Version": "2022-11-28", "User-Agent": USER_AGENT}
        if self._token:
            all_headers["Authorization"] = f"Bearer {self._token}"
        return urllib.request.Request(url, data=data, headers={**all_headers, **headers}, method=method)

    def _send(self, req: urllib.request.Request) -> object:
        return self._send_with_headers(req)[0]

    def _send_with_headers(self, req: urllib.request.Request) -> tuple[object, dict[str, str]]:
        try:
            with _OPENER.open(req, timeout=600) as resp:
                raw = resp.read().decode("utf-8")
                headers = {k.lower(): v for k, v in resp.headers.items()}
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode("utf-8", "replace")[:300]
            raise BridgeError(f"{req.get_method()} {req.full_url} -> HTTP {exc.code}: {detail}") from exc
        return (json.loads(raw) if raw else {}), headers

    def token_expiry(self) -> str | None:
        """The signed-in token's expiry as GitHub reports it (`GitHub-Authentication-Token-Expiration`), None if it never
        expires. `/rate_limit` does not count against the rate limit."""
        _, headers = self._send_with_headers(self._request("GET", f"{GITHUB_API}/rate_limit", None, {}))
        return headers.get("github-authentication-token-expiration")

    def get(self, path: str) -> object:
        """A GET answer, or None when GitHub answers 404."""
        try:
            return self._send(self._request("GET", path, None, {}))
        except BridgeError as exc:
            if "-> HTTP 404:" in str(exc):
                return None
            raise

    def send_json(self, method: str, path: str, body: dict) -> dict:
        data = json.dumps(body).encode("utf-8")
        out = self._send(self._request(method, path, data, {"Content-Type": "application/json"}))
        if not isinstance(out, dict):
            raise BridgeError(f"{method} {path}: no answer")
        return out

    def find_release(self, tag: str) -> dict | None:
        """The release of `tag`, drafts included (`/releases/tags/<tag>` does not return drafts)."""
        for page in range(1, 11):
            batch = self.get(f"/releases?per_page=100&page={page}")
            if not isinstance(batch, list) or not batch:
                return None
            for release in batch:
                if release.get("tag_name") == tag:
                    return release
        return None

    def upload(self, release: dict, path: Path) -> None:
        base = str(release["upload_url"]).split("{", 1)[0]
        url = f"{base}?{urllib.parse.urlencode({'name': path.name})}"
        self._send(self._request("POST", url, path.read_bytes(), {"Content-Type": "application/octet-stream"}))


def bridge_notes(release: dict, project: str, tag: str) -> str:
    return (
        f"The GitLab release {tag}, also published here so that installs up to v{LAST_GITHUB_UPDATER}, which look for "
        f"updates on GitHub, find it. From {tag} on, updates come from https://gitlab.com/{project}/-/releases.\n\n"
        + str(release.get("description") or "")
    )


# ------------------------------------------------------------------ the two modes
def check(github: GitHub, tag: str, installed: str, expected_setup: str | None = None) -> int:
    latest = github.get("/releases/latest")
    latest = latest if isinstance(latest, dict) else {}
    problems = check_latest(latest, tag, installed)
    if not problems:
        installer, checksum = old_updater_pick(latest)
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "sum"
            download(checksum["browser_download_url"], target)
            problems += installer_digest_problems(installer, target.read_text(encoding="utf-8"), expected_setup)
    print(json.dumps({"tag": tag, "installed": installed, "ok": not problems, "problems": problems}, indent=2))
    return 0 if not problems else 1


def bridge(github: GitHub, project: str, tag: str, dry_run: bool, keep: Path | None) -> int:
    release = gitlab_release(project, tag)
    commit = str((release.get("commit") or {}).get("id", ""))
    base, published = package_files(project, tag.lstrip("v"))
    if keep is not None and keep.exists() and any(keep.iterdir()):
        raise BridgeError(f"{keep} is not empty: give an empty or new folder")
    setup = setup_name(tag)
    with tempfile.TemporaryDirectory() as tmp:
        folder = keep or Path(tmp)
        folder.mkdir(parents=True, exist_ok=True)
        fetch_gitlab_files(release, folder, base, published)
        hashes = verify_files(folder, setup, published)
        local = {name: ((folder / name).stat().st_size, sha) for name, sha in hashes.items()}
        print(f"verified {len(local)} files of the GitLab release {tag}", file=sys.stderr)
        if dry_run:
            print(json.dumps({"tag": tag, "commit": commit, "files": {n: s for n, (s, _) in local.items()}}, indent=2))
            return 0
        github.sign_in()
        problem = token_expiry_problem(github.token_expiry(), datetime.datetime.now(datetime.timezone.utc))
        if problem:
            raise BridgeError(problem)
        quoted = urllib.parse.quote(tag, safe="")
        if github.get(f"/git/ref/tags/{quoted}") is None:
            raise BridgeError(f"GitHub has no tag {tag} yet: wait for the mirror, or push the tag to GitHub")
        tagged = github.get(f"/commits/{quoted}")
        tagged_sha = tagged.get("sha") if isinstance(tagged, dict) else None
        if not commit or tagged_sha != commit:
            raise BridgeError(f"GitHub's {tag} is {tagged_sha}, GitLab's is {commit or 'unknown'}: refusing to publish")
        gh_release = github.find_release(tag)
        if gh_release is None:
            # A draft until every file is up: releases/latest never returns a draft, so old installs see nothing half done.
            gh_release = github.send_json(
                "POST",
                "/releases",
                {
                    "tag_name": tag,
                    "name": release.get("name") or tag,
                    "body": bridge_notes(release, project, tag),
                    "draft": True,
                    "prerelease": False,
                },
            )
            print(f"created the GitHub draft release {tag}", file=sys.stderr)
        for name in plan_uploads(local, list(gh_release.get("assets") or [])):
            print(f"upload {name}", file=sys.stderr)
            github.upload(gh_release, folder / name)
        uploaded = github.get(f"/releases/{gh_release['id']}")
        if not isinstance(uploaded, dict) or plan_uploads(local, list(uploaded.get("assets") or [])):
            raise BridgeError("GitHub does not list every uploaded file yet: run again")
        old_updater_pick(uploaded)
        if uploaded.get("draft"):
            github.send_json("PATCH", f"/releases/{gh_release['id']}", {"draft": False, "make_latest": "true"})
            print(f"published the GitHub release {tag} as the latest", file=sys.stderr)
    return check(github, tag, LAST_GITHUB_UPDATER, hashes[setup])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n\n")[0])
    parser.add_argument("tag", help="the release tag, vX.Y.Z (a pre-release is never GitHub's latest)")
    parser.add_argument("--project", default=GITLAB_PROJECT, help="GitLab project holding the release")
    parser.add_argument("--github", default=GITHUB_REPO, help="GitHub repository the old installs read")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="download and verify the GitLab files only")
    mode.add_argument("--check", action="store_true", help="read-only: what an old install sees on GitHub now")
    parser.add_argument("--installed", default=LAST_GITHUB_UPDATER, help="with --check: the installed version to test")
    parser.add_argument("--keep", type=Path, help="download into this empty folder and keep the files")
    args = parser.parse_args(argv)
    if not TAG_RE.match(args.tag):
        parser.error(f"{args.tag}: expected vX.Y.Z (GitHub's releases/latest skips pre-releases)")
    if not (args.check or args.dry_run) and not newer(args.tag, LAST_GITHUB_UPDATER):
        parser.error(f"{args.tag} is not newer than v{LAST_GITHUB_UPDATER}: old installs would not take it")
    github = GitHub(args.github)
    try:
        if args.check:
            return check(github, args.tag, args.installed)
        return bridge(github, args.project, args.tag, args.dry_run, args.keep)
    except (BridgeError, RuntimeError, OSError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
