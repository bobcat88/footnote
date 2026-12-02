#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

pick_python() {
  for cand in "$@"; do
    if command -v "$cand" >/dev/null 2>&1 && "$cand" -c "import sys" >/dev/null 2>&1; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}

PY=""
if [[ -x .venv/Scripts/python.exe ]]; then PY=.venv/Scripts/python.exe
elif [[ -x .venv/bin/python ]]; then PY=.venv/bin/python
fi
PY_SYS="$(pick_python python3 python || true)"

# sccache can overflow the Windows command line (os error 206, #389); retry that step once without it.
cargo_retry() {
  local log status=0
  log="$(mktemp)"
  "$@" 2>&1 | tee "$log" || status=$?
  if [[ $status -ne 0 ]] && grep -q 'os error 206' "$log"; then
    rm -f "$log"
    RUSTC_WRAPPER= "$@"
    return
  fi
  rm -f "$log"
  return "$status"
}

cargo fmt --all --check
cargo_retry cargo clippy --locked --workspace --all-targets -- -D warnings
cargo_retry cargo clippy --locked --workspace --all-targets --no-default-features --features library -- -D warnings
cargo_retry cargo clippy --locked --workspace --all-targets --no-default-features --features memory -- -D warnings
cargo_retry cargo clippy --locked --workspace --all-targets --no-default-features --features code -- -D warnings
cargo_retry cargo clippy --locked --workspace --all-targets --features encryption -- -D warnings
if [[ -f artifacts/models/gte-small/manifest.json ]]; then
  cargo_retry cargo test --locked --workspace --all-targets -- --include-ignored
else
  printf '%s\n' 'Optional artifacts/models/gte-small missing: skipping background_embeddings_and_opt_in_resident_recall' >&2
  cargo_retry cargo test --locked --workspace --all-targets -- --include-ignored --skip background_embeddings_and_opt_in_resident_recall
fi
# SQLCipher build (docs/adr/0003-encryption-backend.md): search crate plus the root encryption tests.
cargo_retry cargo test --locked -p footnote-search --features encryption
cargo_retry cargo test --locked -p footnote --features encryption --test sqlcipher_rust --test personal_cli

if command -v node >/dev/null 2>&1; then
  node --test "apps/launcher/src/**/*.test.js"
  node site/build.mjs
else
  printf '%s\n' 'node not found: skipped Launcher JS tests and site build' >&2
fi

case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*)
    cargo_retry cargo test --locked --manifest-path apps/launcher/src-tauri/Cargo.toml
    ;;
  Linux*)
    if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists webkit2gtk-4.1; then
      cargo_retry cargo test --locked --manifest-path apps/launcher/src-tauri/Cargo.toml
    fi
    ;;
esac

# sccache overflows the Windows command line on release builds (#377); fmt, clippy and tests keep it.
RUSTC_WRAPPER= cargo build --locked --release

if [[ -n $PY ]]; then
  if command -v uv >/dev/null 2>&1; then
    uv pip check --python "$PY"
  else
    "$PY" -m pip check
  fi
  "$PY" -c 'import ast; from pathlib import Path; files=list(Path("tools").glob("*.py"))+list(Path("scripts").glob("*.py"));[ast.parse(p.read_text(encoding="utf-8"),filename=str(p)) for p in files];print("Python AST checked:",len(files))'
  "$PY" scripts/check_repo_hygiene.py --strict
  "$PY" scripts/test_check_repo_hygiene.py
  "$PY" scripts/test_backlog_rank.py
  "$PY" scripts/test_gitlab_api.py
  "$PY" scripts/test_check_commits.py
  "$PY" scripts/test_provision_embeddings.py
  "$PY" scripts/test_tools_limits.py
  "$PY" scripts/test_perf_bench.py
  "$PY" scripts/test_install_local.py
  "$PY" scripts/test_github_release_job.py
  "$PY" scripts/check_wiki.py
  "$PY" scripts/test_check_wiki.py
  "$PY" scripts/test_wiki_verify.py
  "$PY" scripts/test_github_bridge_release.py
else
  printf '%s\n' 'Optional .venv missing: skipped Python environment check' >&2
  if [[ -n $PY_SYS ]]; then
    "$PY_SYS" -c 'import ast; from pathlib import Path; files=list(Path("tools").glob("*.py"))+list(Path("scripts").glob("*.py"));[ast.parse(p.read_text(encoding="utf-8"),filename=str(p)) for p in files];print("Python AST checked:",len(files))'
    "$PY_SYS" scripts/check_repo_hygiene.py --strict
    "$PY_SYS" scripts/test_check_repo_hygiene.py
    "$PY_SYS" scripts/test_backlog_rank.py
    "$PY_SYS" scripts/test_gitlab_api.py
    "$PY_SYS" scripts/test_check_commits.py
    "$PY_SYS" scripts/test_provision_embeddings.py
    "$PY_SYS" scripts/test_tools_limits.py
    "$PY_SYS" scripts/test_perf_bench.py
    "$PY_SYS" scripts/test_install_local.py
    "$PY_SYS" scripts/test_github_release_job.py
    "$PY_SYS" scripts/check_wiki.py
    "$PY_SYS" scripts/test_check_wiki.py
    "$PY_SYS" scripts/test_wiki_verify.py
    "$PY_SYS" scripts/test_github_bridge_release.py
  fi
fi

# Commit subjects (scripts/check-commits.py) before they leave the machine; the mr:commits job checks the MR title.
if git rev-parse --verify --quiet origin/main >/dev/null && [[ -n ${PY:-$PY_SYS} ]]; then
  "${PY:-$PY_SYS}" scripts/check-commits.py origin/main
fi

git diff --check
