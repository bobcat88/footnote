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

# sccache can overflow the Windows command line (os error 206, #389) or drop its server connection
# (`sccache: error:`, e.g. os error 10054); retry that step once without it.
cargo_retry() {
  local log status=0
  log="$(mktemp)"
  "$@" 2>&1 | tee "$log" || status=$?
  if [[ $status -ne 0 ]] && grep -qE 'os error 206|sccache: error:' "$log"; then
    rm -f "$log"
    RUSTC_WRAPPER= "$@"
    return
  fi
  rm -f "$log"
  return "$status"
}

# Agent-directing lint rules (#327, docs/RUST-RULES.md): each runs in well under a second, so they go first and
# fail fast with the file:line and what to write instead. Ratchet baselines live in scripts/lint-baseline.json.
PYL="${PY:-$PY_SYS}"
GATE_SKIPPED=0
if [[ -n $PYL ]]; then
  "$PYL" scripts/check_network_boundary.py
  "$PYL" scripts/check_crate_layering.py
  "$PYL" scripts/lint_rust_rules.py
  "$PYL" scripts/lint_python_rules.py
else
  GATE_SKIPPED=1
  printf '%s\n' 'python not found: skipped the agent lint rules (network boundary, crate layering, Rust and Python rules)' >&2
fi

# True when the Launcher or the site changed against origin/main, or when that cannot be told (no origin/main).
launcher_changed() {
  local base
  base="$(git merge-base origin/main HEAD 2>/dev/null)" || return 0
  { git diff --name-only "$base"; git ls-files --others --exclude-standard; } |
    grep -E '^(apps/launcher/|site/|scripts/lint_launcher|scripts/lint-baseline\.json)' >/dev/null
}

cargo fmt --all --check
cargo fmt --manifest-path apps/launcher/src-tauri/Cargo.toml --check
cargo_retry cargo clippy --locked --manifest-path apps/launcher/src-tauri/Cargo.toml --all-targets -- -D warnings
# The optional GGUF runtime (#458) is outside the workspace: its formatting is checked here; building it needs CMake and a C++
# toolchain, so its clippy and tests run where it is built (crates/gguf-runtime/Cargo.toml, CI release jobs).
cargo fmt --manifest-path crates/gguf-runtime/Cargo.toml --check
cargo fmt --manifest-path crates/lang-cpp/Cargo.toml --check
cargo_retry cargo clippy --locked --workspace --all-targets -- -D warnings
cargo_retry cargo clippy --locked --workspace --all-targets --no-default-features --features library -- -D warnings
cargo_retry cargo clippy --locked --workspace --all-targets --no-default-features --features memory -- -D warnings
cargo_retry cargo clippy --locked --workspace --all-targets --no-default-features --features code -- -D warnings
cargo_retry cargo clippy --locked --workspace --all-targets --features encryption -- -D warnings
cargo_retry cargo clippy --locked --workspace --all-targets --no-default-features -- -D warnings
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
USE_NEXTEST=0
if [[ -z ${FOOTNOTE_USE_CARGO_TEST:-} ]] && cargo nextest --version >/dev/null 2>&1; then
  USE_NEXTEST=1
fi
NEXTEST_CFG=(--config-file .cargo/nextest.toml)

aux_log=""
aux_pid=""
rel_log=""
rel_pid=""
kill_tree() {
  local pid=$1 winpid=""
  if [[ -r /proc/$pid/winpid ]] && command -v taskkill >/dev/null 2>&1; then
    winpid="$(cat "/proc/$pid/winpid" 2>/dev/null || true)"
    if [[ -n $winpid ]]; then
      taskkill //F //T //PID "$winpid" >/dev/null 2>&1 || true
      return 0
    fi
  fi
  if command -v pkill >/dev/null 2>&1; then
    pkill -TERM -P "$pid" 2>/dev/null || true
  fi
  kill "$pid" 2>/dev/null || true
}
cleanup_aux() {
  local status=$?
  if [[ -n ${aux_pid:-} ]]; then
    kill_tree "$aux_pid"
    wait "$aux_pid" 2>/dev/null || true
  fi
  if [[ -n ${rel_pid:-} ]]; then
    kill_tree "$rel_pid"
    wait "$rel_pid" 2>/dev/null || true
  fi
  if [[ -n ${aux_log:-} ]]; then
    rm -f "$aux_log"
  fi
  if [[ -n ${rel_log:-} ]]; then
    rm -f "$rel_log"
  fi
  return "$status"
}
trap cleanup_aux EXIT

# Overlap checks that do not share the foreground Cargo target directory (Launcher JS/Vitest,
# site build, and Tauri's separate workspace) while root Rust test binaries compile and execute.
aux_log="$(mktemp)"
(
  # Isolate Tauri's target dir if CARGO_TARGET_DIR is exported (e.g. T3 worktrees or CI).
  if [[ -n ${CARGO_TARGET_DIR:-} ]]; then
    tdir="${CARGO_TARGET_DIR%/}"
    tdir="${tdir%\\}"
    export CARGO_TARGET_DIR="${tdir}-launcher"
  fi
  if command -v node >/dev/null 2>&1; then
    node scripts/lint_launcher.mjs
    node --test scripts/lint_launcher.test.mjs
    node --test "apps/launcher/src/**/*.test.js"
    if [[ ! -x apps/launcher/node_modules/.bin/vitest || apps/launcher/package-lock.json -nt apps/launcher/node_modules/.package-lock.json ]]; then
      npm --prefix apps/launcher ci --ignore-scripts --no-audit --no-fund
    fi
    npm --prefix apps/launcher run test:components
    node site/build.mjs
  elif launcher_changed; then
    # A change that cannot be linted must not pass: fail instead of skipping (#327).
    printf '%s\n' 'node not found, and Launcher or site files changed (or origin/main is missing): install Node 22 or newer so the Launcher lint, tests and site build can run' >&2
    exit 1
  else
    printf '%s\n' 'node not found: skipped Launcher JS lint, tests and site build (no Launcher or site change)' >&2
    touch "$aux_log.skipped"
  fi

  mkdir -p apps/launcher/dist
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*)
      cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
      ;;
    Linux*)
      if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists webkit2gtk-4.1; then
        cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
      else
        touch "$aux_log.skipped"
      fi
      ;;
  esac
) >"$aux_log" 2>&1 &
aux_pid=$!

if [[ $USE_NEXTEST -eq 1 ]]; then
  if [[ -f artifacts/models/gte-small/manifest.json ]]; then
    cargo_retry timed cargo nextest run "${NEXTEST_CFG[@]}" --locked --workspace --all-targets --no-fail-fast --run-ignored all
  else
    GATE_SKIPPED=1
    printf '%s\n' 'Optional artifacts/models/gte-small missing: skipping background_embeddings_and_opt_in_resident_recall' >&2
    cargo_retry timed cargo nextest run "${NEXTEST_CFG[@]}" --locked --workspace --all-targets --no-fail-fast --run-ignored all -E 'not test(=background_embeddings_and_opt_in_resident_recall)'
  fi
  # SQLCipher build (docs/adr/0003-encryption-backend.md): encryption tests in search plus the root encryption binaries.
  cargo_retry timed cargo nextest run "${NEXTEST_CFG[@]}" --locked --no-fail-fast -p footnote-search -p footnote --features encryption --lib --test encrypted_store --test sqlcipher_rust --test personal_cli -E '(package(footnote-search) & (binary(encrypted_store) | test(sqlcipher) | test(encrypt))) | package(footnote)'
else
  if [[ -f artifacts/models/gte-small/manifest.json ]]; then
    cargo_retry timed cargo test --locked --workspace --all-targets --no-fail-fast -- --include-ignored
  else
    GATE_SKIPPED=1
    printf '%s\n' 'Optional artifacts/models/gte-small missing: skipping background_embeddings_and_opt_in_resident_recall' >&2
    cargo_retry timed cargo test --locked --workspace --all-targets --no-fail-fast -- --include-ignored --skip background_embeddings_and_opt_in_resident_recall
  fi
  # SQLCipher build (docs/adr/0003-encryption-backend.md): encryption tests in search plus the root encryption tests.
  cargo_retry timed cargo test --locked --no-fail-fast -p footnote-search --features encryption --test encrypted_store
  cargo_retry timed cargo test --locked --no-fail-fast -p footnote-search --features encryption --lib -- store::chunk_tests::
  cargo_retry timed cargo test --locked --no-fail-fast -p footnote --features encryption --test sqlcipher_rust --test personal_cli
fi

# Fast optimized release check by default (#598); set FOOTNOTE_CHECK_RELEASE=1 for full thin-LTO release build.
# sccache overflows the Windows command line on full release builds (#377).
# It starts now, while the aux job (its own target dir) may still be running, and is waited for after it. The tests are
# done by here, so the build does not load the machine while they run.
rel_log="$(mktemp)"
(
  if [[ -n ${FOOTNOTE_CHECK_RELEASE:-} ]]; then
    RUSTC_WRAPPER= cargo build --locked --release
  else
    cargo_retry cargo build --locked --profile release-check
  fi
) >"$rel_log" 2>&1 &
rel_pid=$!

aux_status=0
wait "$aux_pid" || aux_status=$?
aux_pid=""
if [[ -f "$aux_log.skipped" ]]; then
  GATE_SKIPPED=1
  rm -f "$aux_log.skipped"
fi
cat "$aux_log"
rm -f "$aux_log"
aux_log=""
if [[ $aux_status -ne 0 ]]; then
  # The cleanup trap stops the release build; its output is not wanted when the aux job already failed.
  exit "$aux_status"
fi

rel_status=0
wait "$rel_pid" || rel_status=$?
rel_pid=""
cat "$rel_log"
rm -f "$rel_log"
rel_log=""
if [[ $rel_status -ne 0 ]]; then
  exit "$rel_status"
fi

if [[ -n $PY ]]; then
  if command -v uv >/dev/null 2>&1; then
    uv pip check --python "$PY"
  else
    "$PY" -m pip check
  fi
else
  GATE_SKIPPED=1
  printf '%s\n' 'Optional .venv missing: skipped Python environment check' >&2
fi
PYX="${PY:-$PY_SYS}"
if [[ -n $PYX ]]; then
  "$PYX" -c 'import ast; from pathlib import Path; files=list(Path("tools").rglob("*.py"))+list(Path("scripts").rglob("*.py"));[ast.parse(p.read_text(encoding="utf-8"),filename=str(p)) for p in files];print("Python AST checked:",len(files))'
  "$PYX" scripts/check_repo_hygiene.py --strict
  "$PYX" scripts/check_wiki.py
  "$PYX" scripts/code_mode_bench/check.py --self-test
  "$PYX" -m unittest discover -s scripts -p "test_*.py"
fi

# Commit subjects (scripts/check-commits.py) before they leave the machine; the mr:commits job checks the MR title.
if git rev-parse --verify --quiet origin/main >/dev/null && [[ -n $PYX ]]; then
  "$PYX" scripts/check-commits.py origin/main
fi

git diff --check

# Record the tree that passed so the pre-push hook does not rerun the gate for it (scripts/pre_push.py).
# Only a clean worktree with no skipped checks counts: otherwise the files tested are not the full gate.
if [[ -z $(git status --porcelain) && $GATE_SKIPPED -eq 0 ]]; then
  git rev-parse 'HEAD^{tree}' >>"$(git rev-parse --git-common-dir)/footnote-gate-passed"
fi
