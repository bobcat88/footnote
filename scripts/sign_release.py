#!/usr/bin/env python3
"""Sign release files with Ed25519 and check the signatures (#560).

Writes `<file>.sig` beside each `--file` in the `footnote-sig-v2` format that `src/signing.rs` verifies (#1131):

    footnote-sig-v2
    key_id=<first 8 bytes of SHA-256 of the raw public key, hex>
    asset=<file name>
    version=<version, no leading v>
    timestamp=<Unix seconds at signing, decimal, no leading zeros>
    sha256=<file SHA-256, hex>
    sig=<Ed25519 signature over the six lines above, each with its LF, hex>

`--legacy-v1` writes the old format without the timestamp line; `--verify` accepts both formats.
`--timestamp N` overrides the signing time (reproducible output).

Sign:   sign_release.py --key-env RELEASE_SIGNING_KEY --version 1.2.3 --file a.exe [--file b.dll]
Verify: sign_release.py --verify --pubkey <64 hex> --version 1.2.3 --file a.exe [--file b.dll]

The private key is the hex of an Ed25519 PKCS#8 DER key, either v1 (RFC 8410, 48 bytes) or v2 (with the public key,
85 bytes, as `ring` writes it). It is read from an environment variable or a file and never printed. Needs the OpenSSL
3 command line (`pkeyutl -rawin`).
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402
from _common import file_sha256  # noqa: E402

FORMAT = "footnote-sig-v1"
FORMAT_V2 = "footnote-sig-v2"
MAX_TIMESTAMP_SKEW_SECS = 24 * 3600
V1_PREFIX = bytes.fromhex("302e020100300506032b657004220420")
V2_PREFIX = bytes.fromhex("3053020101300506032b657004220420")
V2_PUBLIC_TAG = bytes.fromhex("a123032100")
SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")
ASSET_RE = re.compile(r"^[!-~]{1,255}$")
VERSION_RE = re.compile(r"^[0-9A-Za-z.+-]{1,64}$")


class SignError(Exception):
    """A problem worth one line on stderr; never carries key material."""


def key_id(public: bytes) -> str:
    return hashlib.sha256(public).digest()[:8].hex()


def normalize_version(version: str) -> str:
    return _common.normalize_version(version, pattern=VERSION_RE, error_cls=SignError, message="unexpected version {!r}")


def check_asset(asset: str) -> str:
    if not ASSET_RE.match(asset) or any(c in asset for c in "/\\=") or ".." in asset:
        raise SignError(f"unexpected file name {asset!r}")
    return asset


def payload(kid: str, asset: str, version: str, sha256: str, timestamp: int | None = None) -> bytes:
    """The signed bytes: v1 when `timestamp` is None, else v2 with a `timestamp=` line after `version=`."""
    if timestamp is None:
        return f"{FORMAT}\nkey_id={kid}\nasset={asset}\nversion={version}\nsha256={sha256}\n".encode("ascii")
    head = f"{FORMAT_V2}\nkey_id={kid}\nasset={asset}\nversion={version}\n"
    return f"{head}timestamp={timestamp}\nsha256={sha256}\n".encode("ascii")


def seed_from_pkcs8(text: str) -> tuple[bytes, bytes | None]:
    """The 32-byte seed and, for a v2 key, the public key it carries."""
    try:
        der = bytes.fromhex("".join(text.split()))
    except ValueError:
        raise SignError("the private key is not hex") from None
    if len(der) == 48 and der.startswith(V1_PREFIX):
        return der[16:48], None
    if len(der) == 85 and der.startswith(V2_PREFIX) and der[48:53] == V2_PUBLIC_TAG:
        return der[16:48], der[53:85]
    raise SignError("the private key is not an Ed25519 PKCS#8 v1 (48 bytes) or v2 (85 bytes) key")


def pem(label: str, der: bytes) -> bytes:
    body = base64.encodebytes(der).decode("ascii").replace("\n", "")
    lines = [body[i : i + 64] for i in range(0, len(body), 64)]
    return ("\n".join([f"-----BEGIN {label}-----", *lines, f"-----END {label}-----"]) + "\n").encode("ascii")


def private_file(directory: Path, name: str, data: bytes) -> Path:
    path = directory / name
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_BINARY", 0), 0o600)
    with os.fdopen(fd, "wb") as f:
        f.write(data)
    return path


def openssl(*args: str) -> bytes:
    try:
        done = subprocess.run(["openssl", *args], capture_output=True, check=False, timeout=30)
    except FileNotFoundError:
        raise SignError("openssl is not installed") from None
    except subprocess.TimeoutExpired:
        raise SignError(f"openssl {args[0]} timed out") from None
    if done.returncode != 0:
        # OpenSSL's own message names files and algorithms, not key bytes.
        raise SignError(f"openssl {args[0]} failed: {done.stderr.decode(errors='replace').strip()}")
    return done.stdout


def sign_files(
    key_text: str, version: str, files: list[Path], *, timestamp: int | None = None, legacy_v1: bool = False
) -> list[Path]:
    version = normalize_version(version)
    if legacy_v1:
        timestamp = None
    elif timestamp is None:
        timestamp = int(time.time())
    if timestamp is not None and not 0 < timestamp < 10**12:
        raise SignError("the timestamp must be Unix seconds")
    seed, carried_public = seed_from_pkcs8(key_text)
    written = []
    with tempfile.TemporaryDirectory(prefix="footnote-sign-") as tmp:
        work = Path(tmp)
        os.chmod(work, 0o700)
        try:
            key_pem = private_file(work, "key.pem", pem("PRIVATE KEY", V1_PREFIX + seed))
            spki = openssl("pkey", "-in", str(key_pem), "-pubout", "-outform", "DER")
            if len(spki) != 44 or not spki.startswith(SPKI_PREFIX):
                raise SignError("openssl returned an unexpected public key")
            public = spki[12:]
            if carried_public is not None and carried_public != public:
                raise SignError("the private key's embedded public key does not match its seed")
            kid = key_id(public)
            for path in files:
                asset = check_asset(path.name)
                signed = payload(kid, asset, version, file_sha256(path), timestamp)
                msg = private_file(work, "payload.bin", signed)
                sig = openssl("pkeyutl", "-sign", "-inkey", str(key_pem), "-rawin", "-in", str(msg))
                msg.unlink()
                if len(sig) != 64:
                    raise SignError("openssl returned an unexpected signature")
                out = path.with_name(path.name + ".sig")
                out.write_bytes(signed + f"sig={sig.hex()}\n".encode("ascii"))
                written.append(out)
        finally:
            for leftover in work.iterdir():
                leftover.unlink()
    return written


def parse_sig(text: bytes) -> dict[str, str]:
    if b"\r" in text or not text.endswith(b"\n"):
        raise SignError("malformed signature file")
    try:
        lines = text[:-1].decode("ascii").split("\n")
    except UnicodeDecodeError:
        raise SignError("malformed signature file") from None
    v2 = lines[0] == FORMAT_V2
    names = ["key_id", "asset", "version", "sha256", "sig"]
    if v2:
        names.insert(3, "timestamp")
    if lines[0] not in (FORMAT, FORMAT_V2) or len(lines) != len(names) + 1:
        raise SignError("malformed signature file")
    fields = {}
    for name, line in zip(names, lines[1:]):
        if not line.startswith(name + "="):
            raise SignError("malformed signature file")
        fields[name] = line[len(name) + 1 :]
    if v2 and not re.fullmatch(r"0|[1-9][0-9]{0,11}", fields["timestamp"]):
        raise SignError("malformed signature file")
    return fields


def verify_files(public_hex: str, version: str, files: list[Path]) -> None:
    if not re.fullmatch(r"[0-9a-f]{64}", public_hex):
        raise SignError("--pubkey must be 64 lowercase hex characters")
    public = bytes.fromhex(public_hex)
    version = normalize_version(version)
    with tempfile.TemporaryDirectory(prefix="footnote-verify-") as tmp:
        work = Path(tmp)
        pub_pem = work / "pub.pem"
        pub_pem.write_bytes(pem("PUBLIC KEY", SPKI_PREFIX + public))
        for path in files:
            check_asset(path.name)
            sig_path = path.with_name(path.name + ".sig")
            if not sig_path.is_file():
                raise SignError(f"{sig_path.name} is missing")
            f = parse_sig(sig_path.read_bytes())
            expected = {"key_id": key_id(public), "asset": path.name, "version": version, "sha256": file_sha256(path)}
            for name, want in expected.items():
                if f[name] != want:
                    raise SignError(f"{sig_path.name}: {name} is {f[name]!r}, expected {want!r}")
            if not re.fullmatch(r"[0-9a-f]{128}", f["sig"]):
                raise SignError(f"{sig_path.name}: malformed sig")
            msg = work / "payload.bin"
            ts = int(f["timestamp"]) if "timestamp" in f else None
            msg.write_bytes(payload(f["key_id"], f["asset"], f["version"], f["sha256"], ts))
            sig = work / "sig.bin"
            sig.write_bytes(bytes.fromhex(f["sig"]))
            try:
                openssl("pkeyutl", "-verify", "-pubin", "-inkey", str(pub_pem), "-rawin", "-in", str(msg), "-sigfile", str(sig))
            except SignError:
                raise SignError(f"{sig_path.name}: the signature does not verify") from None
            if ts is not None and ts > int(time.time()) + MAX_TIMESTAMP_SKEW_SECS:
                raise SignError(f"{sig_path.name}: the release signature is dated in the future")


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    ap.add_argument("--file", action="append", required=True, type=Path, help="file to sign or check (repeatable)")
    ap.add_argument("--version", required=True, help="release version (a leading v is dropped)")
    key = ap.add_mutually_exclusive_group()
    key.add_argument("--key-env", help="environment variable holding the private key hex")
    key.add_argument("--key-file", type=Path, help="file holding the private key hex")
    ap.add_argument("--legacy-v1", action="store_true", help="write the old footnote-sig-v1 format (no timestamp)")
    ap.add_argument("--timestamp", type=int, help="signing time in Unix seconds (default: now)")
    ap.add_argument("--verify", action="store_true", help="check existing .sig files instead of signing")
    ap.add_argument("--pubkey", help="raw Ed25519 public key, 64 hex characters (with --verify)")
    args = ap.parse_args(argv)
    try:
        for path in args.file:
            if not path.is_file():
                raise SignError(f"{path} does not exist")
        if args.verify:
            if not args.pubkey:
                raise SignError("--verify needs --pubkey")
            verify_files(args.pubkey, args.version, args.file)
            for path in args.file:
                print(f"verified {path.name}.sig")
            return 0
        if args.key_env:
            key_text = os.environ.get(args.key_env, "")
            if not key_text.strip():
                raise SignError(f"{args.key_env} is not set")
        elif args.key_file:
            try:
                key_text = args.key_file.read_text(encoding="ascii")
            except (OSError, UnicodeDecodeError) as e:
                raise SignError(f"cannot read key file {args.key_file}: {e}") from None
        else:
            raise SignError("signing needs --key-env or --key-file")
        for out in sign_files(
            key_text, args.version, args.file, timestamp=args.timestamp, legacy_v1=args.legacy_v1
        ):
            print(f"wrote {out}")
        return 0
    except SignError as e:
        print(f"sign_release: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
