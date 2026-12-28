"""Tests for sign_release.py (#560). The golden vector is shared with `src/signing.rs`, so OpenSSL and ring agree."""

from __future__ import annotations

import contextlib
import io
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sign_release  # noqa: E402

GOLDEN = Path(__file__).resolve().parent / "testdata" / "golden.sig"
# RFC 8032 section 7.1 test 1, public test data (not a release key).
GOLDEN_SEED = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"
GOLDEN_PUBLIC = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"


def fresh_key() -> tuple[str, str]:
    """A throwaway key as PKCS#8 v1 hex, and its public key hex."""
    der = subprocess.run(
        ["openssl", "genpkey", "-algorithm", "ed25519", "-outform", "DER"], capture_output=True, check=True
    ).stdout
    seed = der[16:48]
    with tempfile.TemporaryDirectory() as tmp:
        key = Path(tmp) / "k.pem"
        key.write_bytes(sign_release.pem("PRIVATE KEY", sign_release.V1_PREFIX + seed))
        spki = sign_release.openssl("pkey", "-in", str(key), "-pubout", "-outform", "DER")
    return (sign_release.V1_PREFIX + seed).hex(), spki[12:].hex()


def run(*args: str) -> tuple[int, str]:
    err = io.StringIO()
    with contextlib.redirect_stderr(err), contextlib.redirect_stdout(io.StringIO()):
        code = sign_release.main(list(args))
    return code, err.getvalue()


@unittest.skipUnless(shutil.which("openssl"), "openssl is not installed")
class SignReleaseTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.exe = self.dir / "Footnote-Setup-1.2.3-x64.exe"
        self.exe.write_bytes(b"installer bytes")
        self.dll = self.dir / "ggml-vulkan.dll"
        self.dll.write_bytes(b"dll bytes")
        self.key, self.public = fresh_key()
        self.keyfile = self.dir / "key.hex"
        self.keyfile.write_text(self.key, encoding="ascii")

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def sign(self, *files: Path, version: str = "v1.2.3", legacy_v1: bool = False) -> int:
        args = ["--key-file", str(self.keyfile), "--version", version]
        if legacy_v1:
            args.append("--legacy-v1")
        for f in files:
            args += ["--file", str(f)]
        return run(*args)[0]

    def verify(self, *files: Path, version: str = "1.2.3", public: str | None = None) -> tuple[int, str]:
        args = ["--verify", "--pubkey", public or self.public, "--version", version]
        for f in files:
            args += ["--file", str(f)]
        return run(*args)

    def test_golden_vector_matches_ring(self) -> None:
        empty = self.dir / "golden" / "Footnote-Setup-1.2.3-x64.exe"
        empty.parent.mkdir()
        empty.write_bytes(b"")
        self.keyfile.write_text(sign_release.V1_PREFIX.hex() + GOLDEN_SEED, encoding="ascii")
        self.assertEqual(self.sign(empty, legacy_v1=True), 0)
        self.assertEqual(empty.with_name(empty.name + ".sig").read_bytes(), GOLDEN.read_bytes())
        self.assertEqual(self.verify(empty, public=GOLDEN_PUBLIC)[0], 0)

    def test_round_trip_both_release_files(self) -> None:
        self.assertEqual(self.sign(self.exe, self.dll), 0)
        sig = (self.dir / (self.exe.name + ".sig")).read_bytes()
        self.assertNotIn(b"\r", sig)
        self.assertEqual(len(sig.split(b"\n")), 8)
        self.assertEqual(self.verify(self.exe, self.dll)[0], 0)

    def test_signing_emits_v2_with_a_timestamp_and_verifies(self) -> None:
        before = int(time.time())
        self.assertEqual(self.sign(self.exe), 0)
        lines = (self.dir / (self.exe.name + ".sig")).read_text(encoding="ascii").split("\n")
        self.assertEqual(lines[0], "footnote-sig-v2")
        self.assertTrue(lines[4].startswith("timestamp="), lines)
        self.assertGreaterEqual(int(lines[4].split("=", 1)[1]), before)
        self.assertEqual(self.verify(self.exe)[0], 0)

    def test_timestamp_is_signed_and_legacy_v1_still_verifies(self) -> None:
        self.assertEqual(self.sign(self.exe), 0)
        sig_path = self.dir / (self.exe.name + ".sig")
        text = sig_path.read_text(encoding="ascii")
        ts = text.split("timestamp=")[1].split("\n")[0]
        edited = text.replace("timestamp=" + ts, "timestamp=" + str(int(ts) - 1))
        sig_path.write_text(edited, encoding="ascii", newline="\n")
        code, err = self.verify(self.exe)
        self.assertEqual(code, 1)
        self.assertIn("does not verify", err)
        self.assertEqual(self.sign(self.exe, legacy_v1=True), 0)
        self.assertTrue(sig_path.read_text(encoding="ascii").startswith("footnote-sig-v1\n"))
        self.assertEqual(self.verify(self.exe)[0], 0)

    def test_future_timestamp_beyond_24h_is_refused(self) -> None:
        future = int(time.time()) + sign_release.MAX_TIMESTAMP_SKEW_SECS + 60
        code, _ = run(
            "--key-file", str(self.keyfile), "--version", "1.2.3", "--timestamp", str(future), "--file", str(self.exe)
        )
        self.assertEqual(code, 0)
        code, err = self.verify(self.exe)
        self.assertEqual(code, 1)
        self.assertIn("dated in the future", err)

    def test_v2_key_with_embedded_public_key_signs(self) -> None:
        v2 = sign_release.V2_PREFIX.hex() + self.key[32:] + sign_release.V2_PUBLIC_TAG.hex() + self.public
        self.keyfile.write_text(v2, encoding="ascii")
        self.assertEqual(self.sign(self.exe), 0)
        self.assertEqual(self.verify(self.exe)[0], 0)
        mismatched = v2[:-2] + ("00" if v2[-2:] != "00" else "01")
        self.keyfile.write_text(mismatched, encoding="ascii")
        self.assertEqual(self.sign(self.exe), 1)

    def test_tampered_file_wrong_version_and_wrong_key_fail(self) -> None:
        self.assertEqual(self.sign(self.exe), 0)
        self.assertEqual(self.verify(self.exe, version="1.2.4")[0], 1)
        _, other_public = fresh_key()
        self.assertEqual(self.verify(self.exe, public=other_public)[0], 1)
        self.exe.write_bytes(b"tampered")
        code, err = self.verify(self.exe)
        self.assertEqual(code, 1)
        self.assertIn("sha256", err)

    def test_signature_moved_to_another_asset_fails(self) -> None:
        self.assertEqual(self.sign(self.exe), 0)
        shutil.copy(self.dir / (self.exe.name + ".sig"), self.dir / (self.dll.name + ".sig"))
        code, err = self.verify(self.dll)
        self.assertEqual(code, 1)
        self.assertIn("asset", err)

    def test_forged_signature_fails(self) -> None:
        self.assertEqual(self.sign(self.exe), 0)
        sig_path = self.dir / (self.exe.name + ".sig")
        text = sig_path.read_text(encoding="ascii")
        flipped = text[:-3] + ("0" if text[-3] != "0" else "1") + text[-2:]
        sig_path.write_text(flipped, encoding="ascii", newline="\n")
        code, err = self.verify(self.exe)
        self.assertEqual(code, 1)
        self.assertIn("does not verify", err)

    def test_missing_key_and_bad_key_are_refused_without_echoing_it(self) -> None:
        code, err = run("--key-env", "FOOTNOTE_TEST_UNSET_KEY_560", "--version", "1.0.0", "--file", str(self.exe))
        self.assertEqual(code, 1)
        self.assertIn("is not set", err)
        self.keyfile.write_text("ab" * 40, encoding="ascii")
        code, err = run("--key-file", str(self.keyfile), "--version", "1.0.0", "--file", str(self.exe))
        self.assertEqual(code, 1)
        self.assertNotIn("ab" * 40, err)


if __name__ == "__main__":
    unittest.main()
