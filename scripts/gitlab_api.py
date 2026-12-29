#!/usr/bin/env python3
"""Minimal GitLab REST API v4 client (stdlib only) shared by the maintenance scripts.

Public reads work without a token. Writes need one, found in this order:
``GITLAB_TOKEN`` / ``GL_TOKEN`` (header ``PRIVATE-TOKEN``), ``CI_JOB_TOKEN`` (header ``JOB-TOKEN``),
``glab auth token``, ``glab config get token --host gitlab.com``, then ``git credential fill``
for gitlab.com (using ``Authorization: Bearer`` for OAuth2 tokens). The token is never printed.
"""

from __future__ import annotations

import datetime
import email.utils
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

API_BASE = "https://gitlab.com/api/v4"
HOST = "gitlab.com"
MAX_RETRIES = 5

_REMOTE_RE = re.compile(
    r"^(?:https?://(?:[^@/]+@)?|ssh://(?:[^@/]+@)?|git@)gitlab\.com(?::\d+)?[:/](?P<path>.+?)(?:\.git)?/?$"
)


def parse_remote_url(url: str) -> str | None:
    """Return the ``group/project`` path of a gitlab.com https or ssh remote, else None."""
    match = _REMOTE_RE.match(url.strip())
    return match.group("path") if match else None


def detect_project(explicit: str | None) -> str:
    """Return ``--project`` if given, else the project path of the ``origin`` remote."""
    if explicit:
        return explicit
    try:
        url = subprocess.check_output(
            ["git", "remote", "get-url", "origin"], text=True, encoding="utf-8", stderr=subprocess.DEVNULL
        ).strip()
    except (OSError, subprocess.CalledProcessError):
        url = ""
    path = parse_remote_url(url)
    if not path:
        raise SystemExit("cannot detect the GitLab project from the 'origin' remote; pass --project group/name")
    return path


def project_ref(project: str) -> str:
    """URL-encode a project path (or pass a numeric id through) for use in API paths."""
    return urllib.parse.quote(project, safe="")


def _run(cmd: list[str], stdin: str | None = None) -> str:
    try:
        proc = subprocess.run(
            cmd, input=stdin, capture_output=True, text=True, encoding="utf-8", timeout=15, check=False
        )
    except (OSError, subprocess.SubprocessError):
        return ""
    return proc.stdout if proc.returncode == 0 else ""


def looks_like_token(text: str) -> bool:
    """True for one word of token characters, false for empty output or a help page."""
    return re.fullmatch(r"[A-Za-z0-9_.\-]{20,}", text) is not None


def _glab_token(host: str = HOST) -> tuple[str, str] | None:
    """Return ``(header_name, value)`` from ``glab``, supporting keyring and OAuth2 tokens."""
    # glab releases without `auth token` print their help text and exit 0: accept only a single token-shaped word.
    glab = _run(["glab", "auth", "token"]).strip()
    if not looks_like_token(glab):
        glab = _run(["glab", "config", "get", "token", "--host", host]).strip()
    if not looks_like_token(glab):
        return None
    is_oauth = _run(["glab", "config", "get", "is_oauth2", "--host", host]).strip().lower() == "true"
    if is_oauth and not glab.startswith("glpat-"):
        return "Authorization", f"Bearer {glab}"
    return "PRIVATE-TOKEN", glab


def find_token() -> tuple[str, str] | None:
    """Return (header_name, token) or None when no credential is available."""
    if os.environ.get("GITLAB_TOKEN"):
        return "PRIVATE-TOKEN", os.environ["GITLAB_TOKEN"].strip()
    if os.environ.get("GL_TOKEN"):
        return "PRIVATE-TOKEN", os.environ["GL_TOKEN"].strip()
    if os.environ.get("CI_JOB_TOKEN"):
        return "JOB-TOKEN", os.environ["CI_JOB_TOKEN"].strip()
    glab_tok = _glab_token(HOST)
    if glab_tok is not None:
        return glab_tok
    cred = _run(["git", "credential", "fill"], stdin=f"protocol=https\nhost={HOST}\n\n")
    username = ""
    password = ""
    for line in cred.splitlines():
        if line.startswith("username="):
            username = line[len("username=") :].strip()
        elif line.startswith("password="):
            password = line[len("password=") :].strip()
    if password:
        if username == "oauth2" and not password.startswith("glpat-"):
            return "Authorization", f"Bearer {password}"
        return "PRIVATE-TOKEN", password
    return None


def is_gitlab_url(url: str) -> bool:
    """True only for https://gitlab.com URLs (no off-host or HTTP downgrade)."""
    parsed = urllib.parse.urlsplit(url)
    return (
        parsed.scheme == "https"
        and (parsed.hostname or "").lower() == HOST
        and parsed.port in (None, 443)
    )


def parse_retry_after(value: str | None, default: float) -> float:
    """Parse an HTTP Retry-After header (seconds or HTTP-date), falling back to default."""
    if not value:
        return default
    raw = value.strip()
    try:
        secs = float(raw)
        if secs == secs and secs < float("inf"):
            return max(0.0, secs)
    except ValueError:
        pass
    try:
        dt = email.utils.parsedate_to_datetime(raw)
    except (TypeError, ValueError):
        return default
    if dt is None:
        return default
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=datetime.timezone.utc)
    delta = (dt - datetime.datetime.now(datetime.timezone.utc)).total_seconds()
    return max(0.0, delta)


_AUTH_HEADERS = ("private-token", "job-token", "authorization")
_BEARER_RE = re.compile(r"(?i)\b(bearer)\s+[A-Za-z0-9_.\-+/=~]+")
_GITLAB_TOKEN_RE = re.compile(r"\bgl(?:pat|oas|rt|ptt|dt|ft|soat|cbt|agent|imt|ffct)-[A-Za-z0-9_.\-]+")
_SECRET_FIELD_RE = re.compile(
    r"""(?i)(\b(?:oauth_refresh_token|refresh_token|access_token|oauth_token|id_token|private[_-]token|job[_-]token|client_secret)["']?\s*[:=]\s*["']?)(?:bearer\s+)?([^"'\s,&;}]+)"""
)


def _secret_values(token: tuple[str, str] | None, req: urllib.request.Request) -> list[str]:
    candidates: set[str] = set()
    values: list[str] = []
    if token:
        values.append(token[1])
    for name, value in req.header_items():
        if name.lower() in _AUTH_HEADERS:
            values.append(value)
    for raw in values:
        stripped = raw.strip()
        if not stripped:
            continue
        candidates.add(stripped)
        if stripped.lower().startswith("bearer "):
            bare = stripped[7:].strip()
            if bare:
                candidates.add(bare)
    return sorted(candidates, key=len, reverse=True)


def redact_tokens(text: str, secrets: list[str] | tuple[str, ...] = ()) -> str:
    """Redact active token values and bearer/OAuth/GitLab token patterns."""
    redacted = text
    for secret in sorted((s for s in secrets if s), key=len, reverse=True):
        redacted = redacted.replace(secret, "[REDACTED]")
    redacted = _BEARER_RE.sub(r"\1 [REDACTED]", redacted)
    redacted = _GITLAB_TOKEN_RE.sub("[REDACTED]", redacted)
    redacted = _SECRET_FIELD_RE.sub(r"\1[REDACTED]", redacted)
    return redacted


class _SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Strip GitLab auth headers when a 30x redirect leaves https://gitlab.com."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        new_req = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new_req is not None and not is_gitlab_url(new_req.full_url):
            for store in (new_req.headers, new_req.unredirected_hdrs):
                for key in [k for k in store if k.lower() in _AUTH_HEADERS]:
                    del store[key]
        return new_req


_OPENER = urllib.request.build_opener(_SafeRedirectHandler())


def next_page_url(link_header: str | None) -> str | None:
    """Extract the rel="next" target from an RFC 8288 ``Link`` header."""
    for part in (link_header or "").split(","):
        match = re.match(r'\s*<([^>]+)>\s*;.*rel="?next"?', part)
        if match:
            return match.group(1)
    return None


class GitLab:
    def __init__(self, token: tuple[str, str] | None = None, lazy_token: bool = True) -> None:
        self._token = token
        self._token_resolved = token is not None or not lazy_token

    def _headers(self, with_auth: bool = True) -> dict[str, str]:
        headers = {"Accept": "application/json", "User-Agent": "footnote-scripts"}
        if with_auth:
            if not self._token_resolved:
                self._token = find_token()
                self._token_resolved = True
            if self._token:
                headers[self._token[0]] = self._token[1]
        return headers

    def _open(self, req: urllib.request.Request):
        for attempt in range(MAX_RETRIES):
            try:
                return _OPENER.open(req, timeout=60)
            except urllib.error.HTTPError as exc:
                if exc.code == 429 and attempt < MAX_RETRIES - 1:
                    retry_after = exc.headers.get("Retry-After") if exc.headers else None
                    wait = parse_retry_after(retry_after, float(2 ** attempt))
                    print(f"rate limited; retrying in {wait:.0f}s", file=sys.stderr)
                    time.sleep(min(wait, 120))
                    continue
                raw_detail = exc.read().decode("utf-8", "replace")
                detail = redact_tokens(raw_detail, _secret_values(self._token, req))[:300]
                raise RuntimeError(f"{req.get_method()} {req.full_url} -> HTTP {exc.code}: {detail}") from exc
            except urllib.error.URLError as exc:
                raise RuntimeError(f"{req.full_url}: {exc.reason}") from exc
        raise RuntimeError(f"{req.full_url}: too many retries")

    def request(self, method: str, path: str, data: dict | None = None) -> object:
        body = json.dumps(data).encode("utf-8") if data is not None else None
        headers = self._headers()
        if body is not None:
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(API_BASE + path, data=body, headers=headers, method=method)
        with self._open(req) as resp:
            raw = resp.read().decode("utf-8")
        return json.loads(raw) if raw else None

    def paginate(self, path: str, params: dict[str, object] | None = None, limit: int | None = None) -> list[dict]:
        """GET every page of a list endpoint, following ``x-next-page`` / ``Link``."""
        query = {"per_page": 100, **(params or {})}
        url: str | None = f"{API_BASE}{path}?{urllib.parse.urlencode(query)}"
        out: list[dict] = []
        while url:
            req = urllib.request.Request(url, headers=self._headers(with_auth=is_gitlab_url(url)))
            with self._open(req) as resp:
                out.extend(json.loads(resp.read().decode("utf-8")))
                next_page = resp.headers.get("x-next-page")
                link_next = next_page_url(resp.headers.get("Link"))
            if limit is not None and len(out) >= limit:
                return out[:limit]
            if link_next:
                url = link_next
            elif next_page:
                url = f"{API_BASE}{path}?{urllib.parse.urlencode({**query, 'page': next_page})}"
            else:
                url = None
        return out
