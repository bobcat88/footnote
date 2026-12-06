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
# A hung test must fail the gate, not stall it (#581); timeout stops the whole process tree.
# --no-fail-fast reports every failing test binary, not only the first.
FOOTNOTE_TEST_TIMEOUT=${FOOTNOTE_TEST_TIMEOUT:-40m}
timed() {
  local status=0
  timeout --kill-after=30s "$FOOTNOTE_TEST_TIMEOUT" "$@" || status=$?
  if [[ $status -eq 124 || $status -eq 137 ]]; then
    printf 'check.sh: "%s" ran past FOOTNOTE_TEST_TIMEOUT=%s; a test hangs\n' "$*" "$FOOTNOTE_TEST_TIMEOUT" >&2
  fi
  return "$status"
}
if [[ -f artifacts/models/gte-small/manifest.json ]]; then
  cargo_retry timed cargo test --locked --workspace --all-targets --no-fail-fast -- --include-ignored
else
  printf '%s\n' 'Optional artifacts/models/gte-small missing: skipping background_embeddings_and_opt_in_resident_recall' >&2
  cargo_retry timed cargo test --locked --workspace --all-targets --no-fail-fast -- --include-ignored --skip background_embeddings_and_opt_in_resident_recall
fi
# SQLCipher build (docs/adr/0003-encryption-backend.md): search crate plus the root encryption tests.
cargo_retry timed cargo test --locked --no-fail-fast -p footnote-search --features encryption
cargo_retry timed cargo test --locked --no-fail-fast -p footnote --features encryption --test sqlcipher_rust --test personal_cli

if command -v node >/dev/null 2>&1; then
  node scripts/lint_launcher.mjs
  node --test scripts/lint_launcher.test.mjs
  node --test "apps/launcher/src/**/*.test.js"
  if [[ ! -x apps/launcher/node_modules/.bin/vitest ]]; then
    npm --prefix apps/launcher ci --ignore-scripts --no-audit --no-fund
  fi
  npm --prefix apps/launcher run test:components
  node site/build.mjs
else
  printf '%s\n' 'node not found: skipped Launcher JS lint, tests and site build' >&2
fi

case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*)
    cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
    ;;
  Linux*)
    if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists webkit2gtk-4.1; then
      cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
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
  "$PY" scripts/check_wiki.py
  "$PY" -m unittest discover -s scripts -p "test_*.py"
else
  printf '%s\n' 'Optional .venv missing: skipped Python environment check' >&2
  if [[ -n $PY_SYS ]]; then
    "$PY_SYS" -c 'import ast; from pathlib import Path; files=list(Path("tools").glob("*.py"))+list(Path("scripts").glob("*.py"));[ast.parse(p.read_text(encoding="utf-8"),filename=str(p)) for p in files];print("Python AST checked:",len(files))'
    "$PY_SYS" scripts/check_repo_hygiene.py --strict
    "$PY_SYS" scripts/check_wiki.py
    "$PY_SYS" -m unittest discover -s scripts -p "test_*.py"
  fi
fi

# Commit subjects (scripts/check-commits.py) before they leave the machine; the mr:commits job checks the MR title.
if git rev-parse --verify --quiet origin/main >/dev/null && [[ -n ${PY:-$PY_SYS} ]]; then
  "${PY:-$PY_SYS}" scripts/check-commits.py origin/main
fi

git diff --check

# Record the tree that passed so the pre-push hook does not rerun the gate for it (scripts/pre_push.py).
# Only a clean worktree counts: otherwise the files tested are not the commit pushed.
if [[ -z $(git status --porcelain) ]]; then
  git rev-parse 'HEAD^{tree}' >>"$(git rev-parse --git-common-dir)/footnote-gate-passed"
fi
