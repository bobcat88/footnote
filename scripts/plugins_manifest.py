"""Write plugins-manifest.json for a release (#388): one entry per plugin file the release ships, with the size and SHA-256 of
the file this build produced. The release pipeline signs the manifest with scripts/sign_release.py.

    python3 scripts/plugins_manifest.py --version 0.18.0 --out plugins-manifest.json \
        --plugin gpu-vulkan:windows-x64:gpu/ggml-vulkan.dll \
        --plugin gguf-runtime:windows-x64:gguf/footnote_gguf.dll --plugin gguf-runtime:windows-x64:gguf/llama.dll ...

A plugin with several files (the GGUF runtime, #458: its library, llama.cpp's and every CPU module) has one entry per file under
the same id; the engine takes the entries of the files it needs.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path

ABI_VERSION = 1
GGUF_ABI_VERSION = 2
NAME = re.compile(r"[a-z0-9][a-z0-9._-]{0,127}")


def file_sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def entry(spec: str, version: str) -> dict:
    """`id:platform:path` -> the manifest entry of that built file."""
    try:
        plugin_id, platform, path_text = spec.split(":", 2)
    except ValueError:
        raise ValueError(f"--plugin {spec!r}: expected id:platform:path") from None
    path = Path(path_text)
    for what, value in (("id", plugin_id), ("platform", platform), ("file name", path.name)):
        if not NAME.fullmatch(value) or ".." in value:
            raise ValueError(f"--plugin {spec!r}: unexpected {what} {value!r}")
    if not path.is_file():
        raise ValueError(f"--plugin {spec!r}: {path} is not a file")
    return {
        "id": plugin_id,
        "platform": platform,
        "asset": path.name,
        "version": version,
        "abi_version": GGUF_ABI_VERSION if plugin_id == "gguf-runtime" else ABI_VERSION,
        "size": path.stat().st_size,
        "sha256": file_sha256(path),
    }


def manifest(version: str, specs: list[str]) -> dict:
    version = version.strip().removeprefix("v")
    if not re.fullmatch(r"[0-9A-Za-z.+-]{1,64}", version) or ".." in version:
        raise ValueError(f"unexpected version {version!r}")
    if not specs:
        raise ValueError("at least one --plugin is required")
    entries = [entry(s, version) for s in specs]
    seen: set[tuple[str, str, str]] = set()
    for item in entries:
        key = (item["id"], item["platform"], item["asset"])
        if key in seen:
            raise ValueError(f"duplicate plugin asset {item['id']}:{item['platform']}:{item['asset']}")
        seen.add(key)
    return {"format": 1, "version": version, "plugins": entries}


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--version", required=True)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--plugin", action="append", required=True, help="id:platform:path (repeatable)")
    args = parser.parse_args(argv)
    try:
        data = manifest(args.version, args.plugin)
    except ValueError as e:
        print(f"plugins_manifest: {e}", file=sys.stderr)
        return 1
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8", newline="\n")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
