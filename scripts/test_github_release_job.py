"""The `github:release` job's order (#362): `python scripts/test_github_release_job.py`.

Extracts the job's shell script from .gitlab-ci.yml and runs it, offline, against a fake `curl` that plays GitHub's
releases API and records every call. Needs `sh` and `jq` (the job's image installs jq); without them the tests are skipped, unless FOOTNOTE_REQUIRE_JQ=1 (set by the
`test:release-job` CI job), which turns a missing tool into a failure so CI cannot pass without running them.
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TAG = "v1.2.3"
TOKEN = "tok-secret-0123"
SETUP = "Footnote-Setup-1.2.3-x64.exe"
SHA = SETUP + ".sha256"
SIG = SETUP + ".sig"
API_HOST = "api.github.com"
UPLOAD_HOST = "uploads.github.com"

# The fake GitHub: a stateful stand-in for `curl`, run through the wrapper below.
FAKE_CURL = r'''
import json, os, re, sys
from pathlib import Path

state_path = Path(os.environ["FAKE_STATE"])
st = json.loads(state_path.read_text(encoding="utf-8"))
args = sys.argv[1:]
method, url, headers, data = None, None, [], None
i = 0
while i < len(args):
    a = args[i]
    if a in ("-X", "--request"):
        method = args[i + 1]; i += 2; continue
    if a in ("-H", "--header"):
        headers.append(args[i + 1]); i += 2; continue
    if a in ("--data", "--data-binary", "-d"):
        data = args[i + 1]; i += 2; continue
    if a == "--retry":
        i += 2; continue
    if a.startswith("http"):
        url = a
    i += 1
method = method or ("POST" if data is not None else "GET")
token = os.environ["GITHUB_RELEASE_TOKEN"]
leak = any(token in a and a != "Authorization: Bearer " + token for a in args)
auth = "Authorization: Bearer " + token in headers
host = re.match(r"https://([^/]+)", url).group(1)
path = url[len("https://" + host):]
tag = os.environ["CI_COMMIT_TAG"]


def release(rid):
    return next((r for r in st["releases"] if r["id"] == rid), None)


def finish(code, body=None):
    st["log"].append({"method": method, "host": host, "path": path, "auth": auth, "leak": leak,
                      "published_tag_at_call": [r["tag_name"] for r in st["releases"] if not r["draft"]],
                      "latest_at_call": st.get("latest")})
    state_path.write_text(json.dumps(st), encoding="utf-8")
    if code >= 400:
        sys.stderr.write("HTTP %d\n" % code)
        sys.exit(22)
    sys.stdout.write(json.dumps(body if body is not None else {}))
    sys.exit(0)


def body_json():
    return json.loads(Path(data[1:]).read_text(encoding="utf-8") if data.startswith("@") else data)


m = None
if host not in ("api.github.com", "uploads.github.com"):
    finish(599)
m = re.fullmatch(r"/repos/bobcat88/footnote/releases\?per_page=100&page=(\d+)", path)
if method == "GET" and m:
    page = int(m.group(1))
    start = (page - 1) * 100
    finish(200, st["releases"][start:start + 100])
if method == "GET" and path == "/repos/bobcat88/footnote/releases/latest":
    rel = next((r for r in st["releases"] if r["tag_name"] == st.get("latest")), None)
    finish(200 if rel else 404, rel)
if method == "POST" and path == "/repos/bobcat88/footnote/releases":
    body = body_json()
    rid = st["next_id"]; st["next_id"] += 1
    rel = {"id": rid, "tag_name": body["tag_name"], "draft": body["draft"], "prerelease": body["prerelease"],
           "upload_url": "https://uploads.github.com/repos/bobcat88/footnote/releases/%d/assets{?name,label}" % rid,
           "assets": []}
    st["releases"].insert(0, rel)
    if not rel["draft"] and body.get("make_latest") == "true":
        st["latest"] = rel["tag_name"]
    finish(201, rel)
m = re.fullmatch(r"/repos/bobcat88/footnote/releases/(\d+)/assets\?name=(.+)", path)
if method == "POST" and m:
    rel = release(int(m.group(1)))
    if not rel:
        finish(404)
    if any(a["name"] == m.group(2) for a in rel["assets"]):
        finish(422)
    if m.group(2) not in st.get("lose_uploads", []):
        aid = st["next_asset"]; st["next_asset"] += 1
        rel["assets"].append({"id": aid, "name": m.group(2), "state": "uploaded"})
    finish(201)
m = re.fullmatch(r"/repos/bobcat88/footnote/releases/assets/(\d+)", path)
if method == "DELETE" and m:
    for r in st["releases"]:
        r["assets"] = [a for a in r["assets"] if a["id"] != int(m.group(1))]
    finish(204)
m = re.fullmatch(r"/repos/bobcat88/footnote/releases/(\d+)", path)
if m and method == "GET":
    rel = release(int(m.group(1)))
    finish(200 if rel else 404, rel)
if m and method == "PATCH":
    rel = release(int(m.group(1)))
    body = body_json()
    rel["draft"] = body["draft"]
    if not rel["draft"] and body.get("make_latest") == "true":
        st["latest"] = rel["tag_name"]
    finish(200, rel)
finish(404)
'''

WRAPPER = '#!/bin/sh\nexec "$FAKE_PYTHON" "$FAKE_CURL_PY" "$@"\n'
JQ_WRAPPER = '#!/bin/sh\nexec "$REAL_JQ" --binary "$@"\n'


def job_script() -> str:
    """The `github:release` job's second script item (the first installs curl and jq), without a YAML dependency."""
    lines = (ROOT / ".gitlab-ci.yml").read_text(encoding="utf-8").splitlines()
    start = lines.index("github:release:")
    marker = next(i for i in range(start, len(lines)) if lines[i] == "    - |")
    body = []
    for line in lines[marker + 1:]:
        if line.strip() and not line.startswith("      "):
            break
        body.append(line[6:])
    return "\n".join(body) + "\n"


def tools_available() -> bool:
    return shutil.which("sh") is not None and shutil.which("jq") is not None


REQUIRE_TOOLS = os.environ.get("FOOTNOTE_REQUIRE_JQ") == "1"


def old_release():
    return {"id": 1, "tag_name": "v0.14.0", "draft": False, "prerelease": False, "upload_url": "", "assets": []}


def draft(rid, assets):
    return {"id": rid, "tag_name": TAG, "draft": True, "prerelease": False,
            "upload_url": "https://uploads.github.com/repos/bobcat88/footnote/releases/%d/assets{?name,label}" % rid,
            "assets": assets}


def asset(aid, name, state="uploaded"):
    return {"id": aid, "name": name, "state": state}


def filler_releases(count, start_id=1000):
    return [
        {"id": start_id + i, "tag_name": f"v0.0.{i}", "draft": False, "prerelease": False, "upload_url": "", "assets": []}
        for i in range(count)
    ]


@unittest.skipUnless(tools_available() or REQUIRE_TOOLS, "needs sh and jq")
class GithubReleaseJob(unittest.TestCase):
    def run_job(self, releases, lose_uploads=()):
        tmp = Path(tempfile.mkdtemp(prefix="gh-release-test-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        stub = tmp / "bin"
        work = tmp / "work"
        (work / "release").mkdir(parents=True)
        stub.mkdir()
        (stub / "curl").write_text(WRAPPER, encoding="utf-8", newline="\n")
        (stub / "curl").chmod(0o755)
        if os.name == "nt":
            # A native jq.exe ends lines with CRLF unless told --binary; the job's Linux jq never does.
            (stub / "jq").write_text(JQ_WRAPPER, encoding="utf-8", newline="\n")
        (tmp / "fake_curl.py").write_text(FAKE_CURL, encoding="utf-8")
        (work / "release" / SETUP).write_bytes(b"installer")
        (work / "release" / SHA).write_text("abc  " + SETUP + "\n", encoding="utf-8")
        (work / "release" / SIG).write_text("footnote-sig-v1\n", encoding="utf-8")
        (work / "notes.md").write_text("Notes.\n", encoding="utf-8")
        (work / "job.sh").write_text(job_script(), encoding="utf-8", newline="\n")
        state = {"releases": releases, "next_id": 50, "next_asset": 500, "latest": "v0.14.0",
                 "lose_uploads": list(lose_uploads), "log": []}
        (tmp / "state.json").write_text(json.dumps(state), encoding="utf-8")
        env = dict(os.environ, GITHUB_RELEASE_TOKEN=TOKEN, CI_COMMIT_TAG=TAG, CI_COMMIT_SHA="0" * 40,
                   CI_PROJECT_URL="https://gitlab.com/johanproust/footnote", GITHUB_REPO="bobcat88/footnote",
                   FAKE_STATE=str(tmp / "state.json"), FAKE_PYTHON=sys.executable,
                   FAKE_CURL_PY=str(tmp / "fake_curl.py"), REAL_JQ=shutil.which("jq"),
                   PATH=str(stub) + os.pathsep + os.environ["PATH"])
        proc = subprocess.run(["sh", "job.sh"], cwd=work, env=env, capture_output=True, text=True)
        final = json.loads((tmp / "state.json").read_text(encoding="utf-8"))
        self.assertNotIn(TOKEN, proc.stdout + proc.stderr)
        for call in final["log"]:
            self.assertFalse(call["leak"], call)
        return proc, final

    @staticmethod
    def steps(final):
        """The calls as `METHOD route`, ids and names kept so the order reads at a glance."""
        return [c["method"] + " " + c["path"].replace("/repos/bobcat88/footnote", "") for c in final["log"]]

    def test_new_release_is_a_draft_until_all_files_are_up(self):
        proc, final = self.run_job([old_release()])
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(self.steps(final), [
            "GET /releases?per_page=100&page=1",
            "POST /releases",
            "POST /releases/50/assets?name=" + SETUP,
            "POST /releases/50/assets?name=" + SHA,
            "POST /releases/50/assets?name=" + SIG,
            "GET /releases/50",
            "PATCH /releases/50",
            "GET /releases/latest",
        ])
        # The race: while the files go up, the release is not published and latest is still the old one.
        for call in final["log"][1:6]:
            self.assertEqual(call["latest_at_call"], "v0.14.0")
            self.assertNotIn(TAG, call["published_tag_at_call"])
        release = next(r for r in final["releases"] if r["tag_name"] == TAG)
        self.assertFalse(release["draft"])
        self.assertEqual(final["latest"], TAG)
        self.assertEqual(sorted(a["name"] for a in release["assets"]), sorted([SETUP, SHA, SIG]))

    def test_credentials_only_go_to_github_apis_in_the_authorization_header(self):
        _, final = self.run_job([old_release()])
        for call in final["log"]:
            self.assertIn(call["host"], (API_HOST, UPLOAD_HOST))
            if call["path"].endswith("/releases/latest"):
                self.assertFalse(call["auth"])  # public read, as a v0.14.0 install does it
            else:
                self.assertTrue(call["auth"], call)

    def test_interrupted_draft_is_finished_not_duplicated(self):
        proc, final = self.run_job([draft(7, [asset(70, SETUP)]), old_release()])
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(self.steps(final), [
            "GET /releases?per_page=100&page=1",
            "POST /releases/7/assets?name=" + SHA,
            "POST /releases/7/assets?name=" + SIG,
            "GET /releases/7",
            "PATCH /releases/7",
            "GET /releases/latest",
        ])
        self.assertEqual([r["id"] for r in final["releases"] if r["tag_name"] == TAG], [7])
        self.assertFalse(final["releases"][0]["draft"])
        self.assertEqual(final["latest"], TAG)

    def test_half_uploaded_asset_is_replaced(self):
        proc, final = self.run_job([draft(7, [asset(70, SETUP), asset(71, SHA, "starter")]), old_release()])
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(self.steps(final)[:3], [
            "GET /releases?per_page=100&page=1",
            "DELETE /releases/assets/71",
            "POST /releases/7/assets?name=" + SHA,
        ])
        self.assertEqual(final["latest"], TAG)

    def test_missing_asset_keeps_the_release_a_draft(self):
        proc, final = self.run_job([old_release()], lose_uploads=[SHA])
        self.assertNotEqual(proc.returncode, 0)
        self.assertNotIn("PATCH", [c["method"] for c in final["log"]])
        self.assertTrue(next(r for r in final["releases"] if r["tag_name"] == TAG)["draft"])
        self.assertEqual(final["latest"], "v0.14.0")
        self.assertIn("left as a draft", proc.stdout)

    def test_a_published_release_is_left_as_is_and_confirmed_latest(self):
        done = draft(7, [asset(70, SETUP), asset(71, SHA), asset(72, SIG)])
        done["draft"] = False
        proc, final = self.run_job([done, old_release()])
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertNotIn("POST /releases", self.steps(final))
        self.assertEqual(final["latest"], TAG)

    def test_paginates_to_find_draft_on_later_page(self):
        releases = filler_releases(105) + [draft(7, [asset(70, SETUP)]), old_release()]
        proc, final = self.run_job(releases)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(self.steps(final), [
            "GET /releases?per_page=100&page=1",
            "GET /releases?per_page=100&page=2",
            "POST /releases/7/assets?name=" + SHA,
            "POST /releases/7/assets?name=" + SIG,
            "GET /releases/7",
            "PATCH /releases/7",
            "GET /releases/latest",
        ])
        self.assertEqual([r["id"] for r in final["releases"] if r["tag_name"] == TAG], [7])
        self.assertEqual(final["latest"], TAG)

    def test_paginates_past_exact_full_page_before_creating_draft(self):
        proc, final = self.run_job(filler_releases(100))
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(self.steps(final)[:3], [
            "GET /releases?per_page=100&page=1",
            "GET /releases?per_page=100&page=2",
            "POST /releases",
        ])
        self.assertEqual(final["latest"], TAG)

    def test_stops_paginating_when_tag_found_on_first_full_page(self):
        releases = [draft(7, [asset(70, SETUP)])] + filler_releases(150)
        proc, final = self.run_job(releases)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(self.steps(final)[:2], [
            "GET /releases?per_page=100&page=1",
            "POST /releases/7/assets?name=" + SHA,
        ])
        self.assertNotIn("GET /releases?per_page=100&page=2", self.steps(final))


class JobText(unittest.TestCase):
    def test_extracts_the_job_script(self):
        script = job_script()
        self.assertTrue(script.startswith("set -euo pipefail"))
        self.assertIn("draft: true", script)
        self.assertNotIn("draft: false", script)


if __name__ == "__main__":
    if not tools_available() and REQUIRE_TOOLS:
        sys.exit("FAIL: sh or jq not found and FOOTNOTE_REQUIRE_JQ=1; the github:release job was not tested")
    if not tools_available():
        print("SKIP: sh or jq not found; the github:release job was not run", file=sys.stderr)
    unittest.main()
