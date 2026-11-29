#!/usr/bin/env python3
"""Tell dist where a release's files live on GitLab (ADR 0013, dist-workspace.toml).

    python scripts/dist_gitlab_hosting.py vX.Y.Z [--dist-dir DIR]

Writes DIR/gitlab-hosting-dist-manifest.json (DIR: target/distrib, or $CARGO_TARGET_DIR/distrib). dist merges every
*dist-manifest.json it finds there, so the generated footnote-installer.sh and footnote-installer.ps1 download from the
release's generic package, ${CI_SERVER_URL}/api/v4/projects/${CI_PROJECT_ID}/packages/generic/footnote/X.Y.Z (gitlab.com and
project 89605021 outside CI), and the release notes' install lines and download table point there too.

`order = ["simple"]` makes that URL the only default. The `github` entry is never used as a default; dist's installer templates
read its path for their FOOTNOTE_INSTALLER_GITHUB_BASE_URL / _GHE_BASE_URL overrides, which then mean "a mirror of GitLab".
"""
from __future__ import annotations

import argparse
import json
import os
import re
import sys
from pathlib import Path

TAG = re.compile(r"^v(\d+\.\d+\.\d+)$")  # docs/VERSIONING.md: a version is X.Y.Z and nothing else
ROOT = Path(__file__).resolve().parent.parent


def hosting_manifest(tag: str, server: str, project_id: str) -> dict:
    match = TAG.match(tag)
    if not match:
        raise ValueError(f"not a release tag (vX.Y.Z): {tag!r}")
    if not project_id.isdigit():
        raise ValueError(f"not a GitLab project id: {project_id!r}")
    version = match[1]
    path = f"/api/v4/projects/{project_id}/packages/generic/footnote/{version}"
    return {
        "announcement_tag": tag,  # dist ignores the file for any other tag
        "releases": [
            {
                "app_name": "footnote",
                "app_version": version,
                "hosting": {
                    "order": ["simple"],
                    "simple": {"download_url": f"{server}{path}"},
                    "github": {
                        "artifact_base_url": server,
                        "artifact_download_path": path,
                        "owner": "johanproust",
                        "repo": "footnote",
                    },
                },
            }
        ],
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tag", help="release tag, vX.Y.Z")
    parser.add_argument("--dist-dir", type=Path, help="dist's output folder (default: target/distrib)")
    args = parser.parse_args()
    server = os.environ.get("CI_SERVER_URL", "https://gitlab.com").rstrip("/")
    project_id = os.environ.get("CI_PROJECT_ID", "89605021")
    try:
        manifest = hosting_manifest(args.tag, server, project_id)
    except ValueError as err:
        print(err, file=sys.stderr)
        return 2
    target = Path(os.environ["CARGO_TARGET_DIR"]) if os.environ.get("CARGO_TARGET_DIR") else ROOT / "target"
    out_dir = args.dist_dir or target / "distrib"
    out_dir.mkdir(parents=True, exist_ok=True)
    out = out_dir / "gitlab-hosting-dist-manifest.json"
    out.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(f"{out}: {manifest['releases'][0]['hosting']['simple']['download_url']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
