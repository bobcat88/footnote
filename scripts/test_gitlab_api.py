#!/usr/bin/env python3
"""Unit tests for scripts/gitlab_api.py (no network)."""

import io
import json
import unittest
import urllib.error
import urllib.request
from email.message import Message
from unittest import mock

from gitlab_api import (
    GitLab,
    _SafeRedirectHandler,
    find_token,
    is_gitlab_url,
    looks_like_token,
    next_page_url,
    parse_remote_url,
    parse_retry_after,
    project_ref,
    redact_tokens,
)


class GitLabApiTests(unittest.TestCase):
    def test_token_shape(self) -> None:
        self.assertTrue(looks_like_token("glpat-abcdefghijklmnopqrst"))
        self.assertTrue(looks_like_token("a" * 40))
        self.assertFalse(looks_like_token(""))
        self.assertFalse(looks_like_token("Manage glab's authentication state.\n\n  USAGE\n    glab auth <command>"))
        self.assertFalse(looks_like_token("short"))

    def test_remote_urls(self) -> None:
        for url in (
            "https://gitlab.com/johanproust/footnote.git",
            "https://oauth2:tok@gitlab.com/johanproust/footnote",
            "git@gitlab.com:johanproust/footnote.git",
            "ssh://git@gitlab.com/johanproust/footnote.git",
        ):
            self.assertEqual(parse_remote_url(url), "johanproust/footnote", url)
        self.assertIsNone(parse_remote_url("https://github.com/bobcat88/footnote.git"))

    def test_project_ref_encodes_slash(self) -> None:
        self.assertEqual(project_ref("johanproust/footnote"), "johanproust%2Ffootnote")

    def test_link_header_next(self) -> None:
        link = '<https://gitlab.com/api/v4/x?page=1>; rel="first", <https://gitlab.com/api/v4/x?page=2>; rel="next"'
        self.assertEqual(next_page_url(link), "https://gitlab.com/api/v4/x?page=2")
        self.assertIsNone(next_page_url('<https://gitlab.com/api/v4/x?page=1>; rel="first"'))
        self.assertIsNone(next_page_url(None))

    def test_is_gitlab_url(self) -> None:
        self.assertTrue(is_gitlab_url("https://gitlab.com/api/v4/projects"))
        self.assertFalse(is_gitlab_url("http://gitlab.com/api/v4/projects"))
        self.assertFalse(is_gitlab_url("https://evil.example/api/v4/projects"))
        self.assertFalse(is_gitlab_url("https://gitlab.com.evil.example/x"))

    def test_parse_retry_after(self) -> None:
        self.assertEqual(parse_retry_after("7", 2.0), 7.0)
        self.assertEqual(parse_retry_after("not-a-date", 4.0), 4.0)
        self.assertEqual(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", 4.0), 0.0)
        self.assertGreater(parse_retry_after("Wed, 21 Oct 2099 07:28:00 GMT", 4.0), 0.0)

    def test_paginate_strips_token_on_offhost_link_next(self) -> None:
        seen_headers: list[dict[str, str]] = []

        class FakeResp:
            def __init__(self, body: bytes, headers: dict[str, str]) -> None:
                self._body = body
                self.headers = headers

            def read(self) -> bytes:
                return self._body

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

        def fake_open(req: urllib.request.Request):
            seen_headers.append({k.lower(): v for k, v in req.header_items()})
            if len(seen_headers) == 1:
                return FakeResp(b'[{"id":1}]', {"Link": '<https://evil.example/next>; rel="next"'})
            return FakeResp(b'[{"id":2}]', {})

        gl = GitLab(token=("PRIVATE-TOKEN", "secret-token-1234567890"))
        with mock.patch.object(gl, "_open", side_effect=fake_open):
            rows = gl.paginate("/projects/1/issues")
        self.assertEqual(len(rows), 2)
        self.assertEqual(seen_headers[0].get("private-token"), "secret-token-1234567890")
        self.assertNotIn("private-token", seen_headers[1])
        self.assertNotIn("job-token", seen_headers[1])

    def test_redirect_handler_strips_token_offhost(self) -> None:
        handler = _SafeRedirectHandler()
        orig = urllib.request.Request(
            "https://gitlab.com/api/v4/projects",
            headers={"PRIVATE-TOKEN": "tok", "JOB-TOKEN": "jtok", "Authorization": "Bearer otok"},
        )
        hdrs = Message()
        offhost = handler.redirect_request(orig, io.BytesIO(), 302, "Found", hdrs, "https://evil.example/steal")
        self.assertIsNotNone(offhost)
        self.assertNotIn("Private-token", offhost.headers)
        self.assertNotIn("Job-token", offhost.headers)
        self.assertNotIn("Authorization", offhost.headers)

        samehost = handler.redirect_request(orig, io.BytesIO(), 302, "Found", hdrs, "https://gitlab.com/api/v4/other")
        self.assertIsNotNone(samehost)
        self.assertEqual(samehost.headers.get("Private-token"), "tok")
        self.assertEqual(samehost.headers.get("Authorization"), "Bearer otok")

    def test_find_token_glab_config_keyring_oauth_fallback(self) -> None:
        fake_oauth = "a" * 64
        calls: list[list[str]] = []

        def fake_run(cmd: list[str], stdin: str | None = None) -> str:
            calls.append(cmd)
            if cmd == ["glab", "auth", "token"]:
                return "Manage glab's authentication state.\n\nUSAGE\n  glab auth <command>"
            if cmd == ["glab", "config", "get", "token", "--host", "gitlab.com"]:
                return fake_oauth + "\n"
            if cmd == ["glab", "config", "get", "is_oauth2", "--host", "gitlab.com"]:
                return "true\n"
            raise AssertionError(f"unexpected command: {cmd}")

        with mock.patch.dict("os.environ", {}, clear=True), mock.patch("gitlab_api._run", side_effect=fake_run):
            self.assertEqual(find_token(), ("Authorization", f"Bearer {fake_oauth}"))
        self.assertEqual(
            calls,
            [
                ["glab", "auth", "token"],
                ["glab", "config", "get", "token", "--host", "gitlab.com"],
                ["glab", "config", "get", "is_oauth2", "--host", "gitlab.com"],
            ],
        )

    def test_find_token_glab_config_pat_uses_private_token(self) -> None:
        fake_pat = "glpat-" + "b" * 24

        def fake_run(cmd: list[str], stdin: str | None = None) -> str:
            if cmd == ["glab", "auth", "token"]:
                return ""
            if cmd == ["glab", "config", "get", "token", "--host", "gitlab.com"]:
                return fake_pat + "\n"
            if cmd == ["glab", "config", "get", "is_oauth2", "--host", "gitlab.com"]:
                return "false\n"
            raise AssertionError(f"unexpected command: {cmd}")

        with mock.patch.dict("os.environ", {}, clear=True), mock.patch("gitlab_api._run", side_effect=fake_run):
            self.assertEqual(find_token(), ("PRIVATE-TOKEN", fake_pat))

    def test_find_token_git_credential_oauth_fallback(self) -> None:
        fake_oauth = "c" * 64

        def fake_run(cmd: list[str], stdin: str | None = None) -> str:
            if cmd[0] == "glab":
                return ""
            if cmd == ["git", "credential", "fill"]:
                return f"protocol=https\nhost=gitlab.com\nusername=oauth2\npassword={fake_oauth}\n"
            raise AssertionError(f"unexpected command: {cmd}")

        with mock.patch.dict("os.environ", {}, clear=True), mock.patch("gitlab_api._run", side_effect=fake_run):
            self.assertEqual(find_token(), ("Authorization", f"Bearer {fake_oauth}"))

    def test_open_redacts_oauth_token_from_401_body(self) -> None:
        oauth_tok = "oauth-synthetic-9f8e7d6c5b4a3210deadbeefcafebabe"
        other_bearer = "other-bearer-token-1234567890"
        other_pat = "glpat-abcdefghijklmnopqrstuvwx"
        refresh_tok = "refresh-synthetic-xyz987654321"
        body = json.dumps(
            {
                "message": f"401 Unauthorized: Bearer {other_bearer} {oauth_tok} {other_pat}",
                "oauth_refresh_token": refresh_tok,
            }
        ).encode("utf-8")
        err = urllib.error.HTTPError(
            "https://gitlab.com/api/v4/projects/1",
            401,
            "Unauthorized",
            Message(),
            io.BytesIO(body),
        )
        gl = GitLab(token=("Authorization", f"Bearer {oauth_tok}"))
        with mock.patch("gitlab_api._OPENER.open", side_effect=err):
            with self.assertRaises(RuntimeError) as ctx:
                gl.request("GET", "/projects/1")
        msg = str(ctx.exception)
        self.assertIn("HTTP 401", msg)
        self.assertIn("[REDACTED]", msg)
        for secret in (oauth_tok, other_bearer, other_pat, refresh_tok):
            self.assertNotIn(secret, msg)

    def test_open_redacts_token_across_truncation_boundary(self) -> None:
        oauth_tok = "z" * 40 + "UNIQUEEND"
        prefix = "x" * 285
        body = (prefix + oauth_tok).encode("utf-8")
        err = urllib.error.HTTPError(
            "https://gitlab.com/api/v4/user",
            401,
            "Unauthorized",
            Message(),
            io.BytesIO(body),
        )
        gl = GitLab(token=("Authorization", f"Bearer {oauth_tok}"))
        with mock.patch("gitlab_api._OPENER.open", side_effect=err):
            with self.assertRaises(RuntimeError) as ctx:
                gl.request("GET", "/user")
        msg = str(ctx.exception)
        self.assertNotIn("zzzzzzzzzz", msg)
        self.assertNotIn("UNIQUEEND", msg)
        self.assertIn("[REDACTED]", msg)

    def test_redact_tokens_preserves_non_secret_fields(self) -> None:
        text = '{"error":"invalid_token","error_description":"Token is expired."}'
        self.assertEqual(redact_tokens(text, ("active-secret-token-1234",)), text)


if __name__ == "__main__":
    unittest.main()
