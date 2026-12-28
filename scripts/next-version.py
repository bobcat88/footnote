"""The version rule (docs/VERSIONING.md): the next version from the commits since the last release tag, and one version in
every manifest.

    python scripts/next-version.py              the next version, and the commits that decide it
    python scripts/next-version.py --set X.Y.Z [--sync-prices]
                                                write X.Y.Z into every manifest and lock file (and optionally refresh bundled LiteLLM pricing)
    python scripts/next-version.py --check      every manifest carries the workspace version (CI)

Breaking (`type!:` or a `BREAKING CHANGE:` line) bumps MINOR before 1.0 and MAJOR from 1.0; `feat` bumps MINOR; any other
type bumps PATCH. A version is X.Y.Z and nothing else.
"""
import json
import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
CRATES = {"footnote", "footnote-code", "footnote-core", "footnote-fellowship", "footnote-library", "footnote-memory", "footnote-prose-lint",
          "footnote-search", "footnote-sqlcipher-rust", "footnote-launcher"}
LOCK_CRATES = {
    "Cargo.lock": CRATES - {"footnote-launcher"},
    "apps/launcher/src-tauri/Cargo.lock": {"footnote-launcher"},
}
SUBJECT = re.compile(r"^(?P<type>[a-z]+)(\([^)]*\))?(?P<bang>!)?: ")
VERSION = re.compile(r"^(\d+)\.(\d+)\.(\d+)(?:-[0-9A-Za-z.-]+)?$")


def kind(subject: str, body: str) -> str:
    """`breaking`, `feature` or `patch` for one commit."""
    m = SUBJECT.match(subject)
    if (m and m["bang"]) or re.search(r"^BREAKING[ -]CHANGE: ", body, re.M):
        return "breaking"
    return "feature" if m and m["type"] == "feat" else "patch"


def bump(version: str, kinds: list[str]) -> str | None:
    """The next release version after `version` (a suffix is dropped first), or None with nothing to release."""
    m = VERSION.match(version.lstrip("v"))
    if not m:
        raise ValueError(f"not a version: {version}")
    major, minor, patch = map(int, m.groups())
    if not kinds:
        return None
    if "breaking" in kinds:
        return f"{major + 1}.0.0" if major >= 1 else f"{major}.{minor + 1}.0"
    if "feature" in kinds:
        return f"{major}.{minor + 1}.0"
    return f"{major}.{minor}.{patch + 1}"


def git(*args: str) -> str:
    return _common.git(*args, cwd=ROOT, check=True).stdout


def manifests() -> dict[str, str]:
    """Each manifest's version, by path."""
    found = {}
    found["Cargo.toml"] = _common.workspace_version(ROOT)
    launcher = (ROOT / "apps/launcher/src-tauri/Cargo.toml").read_text(encoding="utf-8")
    found["apps/launcher/src-tauri/Cargo.toml"] = re.search(r'^version = "([^"]+)"', launcher, re.M)[1]
    for path in ("apps/launcher/src-tauri/tauri.conf.json", "apps/launcher/package.json"):
        found[path] = json.loads((ROOT / path).read_text(encoding="utf-8"))["version"]
    lock = json.loads((ROOT / "apps/launcher/package-lock.json").read_text(encoding="utf-8"))
    found["apps/launcher/package-lock.json"] = lock["version"]
    root_pkg = lock.get("packages", {}).get("")
    found['apps/launcher/package-lock.json (packages[""])'] = (
        root_pkg["version"] if isinstance(root_pkg, dict) and "version" in root_pkg else "<missing>"
    )
    for path in ("Cargo.lock", "apps/launcher/src-tauri/Cargo.lock"):
        text = (ROOT / path).read_text(encoding="utf-8")
        for name, version in re.findall(r'\[\[package\]\]\nname = "([^"]+)"\nversion = "([^"]+)"', text):
            if name in CRATES:
                found[f"{path} ({name})"] = version
    return found


def set_version(new: str) -> None:
    if not re.fullmatch(r"\d+\.\d+\.\d+", new):
        sys.exit(f"{new}: a version is X.Y.Z, with no suffix (docs/VERSIONING.md)")

    pending: list[tuple[Path, str]] = []

    def stage(path: str, pattern: str, repl: str, expected: int, *, flags: int = 0) -> None:
        p = ROOT / path
        text = p.read_text(encoding="utf-8")
        updated, count = re.subn(pattern, repl, text, flags=flags)
        if count != expected:
            sys.exit(f"{path}: expected {expected} version replacement(s), got {count}; no files modified")
        pending.append((p, updated))

    stage("Cargo.toml", r'(\[workspace\.package\]\s*\nversion = ")[^"]+', rf"\g<1>{new}", expected=1)
    stage("apps/launcher/src-tauri/Cargo.toml", r'(?m)^(version = ")[^"]+', rf"\g<1>{new}", expected=1)
    for path in ("apps/launcher/src-tauri/tauri.conf.json", "apps/launcher/package.json"):
        stage(path, r'(?m)^(  "version": ")[^"]+', rf"\g<1>{new}", expected=1)
    # package-lock.json: update both top-level "version" and `packages[""].version`.
    lock_path = ROOT / "apps/launcher/package-lock.json"
    lock_text = lock_path.read_text(encoding="utf-8")
    lock_text, n_root = re.subn(r'(?m)^(  "version": ")[^"]+', rf"\g<1>{new}", lock_text)
    if n_root != 1:
        sys.exit(f"apps/launcher/package-lock.json: expected 1 root version replacement, got {n_root}; no files modified")
    lock_text, n_pkg = re.subn(
        r'("packages"\s*:\s*\{\s*""\s*:\s*\{[^{}]*?"version"\s*:\s*")[^"]+',
        rf"\g<1>{new}",
        lock_text,
        flags=re.S,
    )
    if n_pkg != 1:
        sys.exit(
            f'apps/launcher/package-lock.json: expected 1 packages[""] version replacement, got {n_pkg}; no files modified'
        )
    pending.append((lock_path, lock_text))
    for path, lock_crates in LOCK_CRATES.items():
        names = "|".join(re.escape(n) for n in sorted(lock_crates))
        stage(
            path,
            rf'(\[\[package\]\]\r?\nname = "(?:{names})"\r?\nversion = ")[^"]+',
            rf"\g<1>{new}",
            expected=len(lock_crates),
        )

    for p, updated in pending:
        p.write_text(updated, encoding="utf-8", newline="")


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    if args[:1] == ["--set"] and len(args) in (2, 3) and (len(args) == 2 or args[2] == "--sync-prices"):
        set_version(args[1])
        print(f"version {args[1]} written; run `cargo check` once to confirm the lock files agree")
        if len(args) == 3:
            sync_script = Path(__file__).with_name("sync_prices.py")
            rc = subprocess.run([sys.executable, str(sync_script)], cwd=ROOT).returncode
            if rc != 0:
                return rc
        return 0
    if args == ["--check"]:
        found = manifests()
        want = found["Cargo.toml"]
        off = {k: v for k, v in found.items() if v != want}
        for path, v in off.items():
            print(f"{path}: {v}, but the workspace is {want}")
        if not off:
            print(f"every manifest carries {want}")
        return 1 if off else 0
    if args:
        print(__doc__)
        return 2
    tag = git("describe", "--tags", "--abbrev=0", "--match", "v[0-9]*").strip()
    log = git("log", "--no-merges", "--format=%h%x1f%s%x1f%b%x1e", f"{tag}..HEAD")
    commits = [c.strip("\n").split("\x1f") for c in log.split("\x1e") if c.strip()]
    kinds = [kind(s, b) for _, s, b in commits]
    nxt = bump(tag, kinds)
    if not nxt:
        print(f"nothing since {tag}")
        return 0
    print(f"{tag} -> {nxt}  ({kinds.count('breaking')} breaking, {kinds.count('feature')} feat, "
          f"{kinds.count('patch')} other)")
    for (sha, subject, _), k in zip(commits, kinds):
        if k != "patch":
            print(f"  {k:8}  {sha}  {subject}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
