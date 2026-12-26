#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

REQ_MODE="${FOOTNOTE_GATE_MODE:-auto}"
for arg in "$@"; do
  case "$arg" in
    --full) REQ_MODE="full" ;;
    --fast) REQ_MODE="fast" ;;
    --scoped) REQ_MODE="scoped" ;;
    --help|-h)
      printf 'Usage: bash scripts/check.sh [--fast|--scoped|--full]\n'
      exit 0
      ;;
    *)
      printf 'check.sh: unknown argument: %s\n' "$arg" >&2
      exit 2
      ;;
  esac
done

# >>> step timings
# Wall-clock seconds per phase, printed on every exit. `step NAME` ends the running phase and starts NAME. A background
# job writes its own seconds to "<log>.secs" (`time_job`); `add_job` reads them, or counts up to now if it was stopped.
STEP_NAMES=()
STEP_SECS=()
STEP_NAME=""
STEP_START=0
add_time() {
  local i
  for ((i = 0; i < ${#STEP_NAMES[@]}; i++)); do
    if [[ ${STEP_NAMES[i]} == "$1" ]]; then
      STEP_SECS[i]=$((STEP_SECS[i] + $2))
      return 0
    fi
  done
  STEP_NAMES+=("$1")
  STEP_SECS+=("$2")
}
step_end() {
  [[ -n $STEP_NAME ]] || return 0
  add_time "$STEP_NAME" $((SECONDS - STEP_START))
  STEP_NAME=""
}
step() {
  step_end
  STEP_NAME=$1
  STEP_START=$SECONDS
}
time_job() {
  JOB_START=$SECONDS
  JOB_SECS_FILE="$1.secs"
  trap 'echo $((SECONDS - JOB_START)) >"$JOB_SECS_FILE"' EXIT
}
add_job() {
  local name=$1 log=$2 started=$3 secs=""
  if [[ -f "$log.secs" ]]; then
    secs="$(cat "$log.secs")"
    rm -f "$log.secs"
  fi
  add_time "$name (parallel)" "${secs:-$((SECONDS - started))}"
}
print_timings() {
  local status=$1 i
  if [[ $status -ne 0 && -n $STEP_NAME ]]; then
    STEP_NAME="$STEP_NAME (failed)"
  fi
  step_end
  printf 'check.sh: step timings in seconds (exit %s, total %s)\n' "$status" "$SECONDS"
  for ((i = 0; i < ${#STEP_NAMES[@]}; i++)); do
    printf '  %-28s %6s\n' "${STEP_NAMES[i]}" "${STEP_SECS[i]}"
  done
}
# <<< step timings

aux_log=""
aux_pid=""
rel_log=""
rel_pid=""
aux_start=0
rel_start=0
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
on_exit() {
  local status=$?
  if [[ -n ${aux_pid:-} ]]; then
    kill_tree "$aux_pid"
    wait "$aux_pid" 2>/dev/null || true
    add_job "launcher stopped" "$aux_log" "$aux_start"
  fi
  if [[ -n ${rel_pid:-} ]]; then
    kill_tree "$rel_pid"
    wait "$rel_pid" 2>/dev/null || true
    add_job "release-check stopped" "$rel_log" "$rel_start"
  fi
  if [[ -n ${aux_log:-} ]]; then
    rm -f "$aux_log"
  fi
  if [[ -n ${rel_log:-} ]]; then
    rm -f "$rel_log"
  fi
  print_timings "$status"
  return "$status"
}
trap on_exit EXIT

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
step lints
if [[ -n $PYL ]]; then
  "$PYL" scripts/check_network_boundary.py
  "$PYL" scripts/check_crate_layering.py
  "$PYL" scripts/check_dep_duplicates.py
  "$PYL" scripts/lint_rust_rules.py
  "$PYL" scripts/lint_python_rules.py
else
  GATE_SKIPPED=1
  printf '%s\n' 'python not found: skipped the agent lint rules (network boundary, crate layering, duplicate versions, Rust and Python rules)' >&2
fi

MODE="full"
RUN_RUST=1
RUN_LAUNCHER=1
RUN_ENCRYPTION=1
RUN_RELEASE_CHECK=1
RUN_PYTHON=1
CHANGED_PACKAGES=""
ALT_FEATURES="library,memory,code,none"

step scope
if [[ $REQ_MODE != "full" && -n $PYL && -f scripts/gate_scope.py ]]; then
  scope_out=""
  if scope_out="$("$PYL" scripts/gate_scope.py --base origin/main 2>/dev/null | tr -d '\r')"; then
    while IFS='=' read -r k v; do
      v="${v%$'\r'}"
      case "$k" in
        MODE) MODE="$v" ;;
        RUN_RUST) RUN_RUST="$v" ;;
        RUN_LAUNCHER) RUN_LAUNCHER="$v" ;;
        RUN_ENCRYPTION) RUN_ENCRYPTION="$v" ;;
        RUN_RELEASE_CHECK) RUN_RELEASE_CHECK="$v" ;;
        RUN_PYTHON) RUN_PYTHON="$v" ;;
        CHANGED_PACKAGES) CHANGED_PACKAGES="$v" ;;
        ALT_FEATURES) ALT_FEATURES="$v" ;;
      esac
    done <<<"$scope_out"
  fi
fi

if [[ $REQ_MODE == "fast" ]]; then
  MODE="fast"
  GATE_SKIPPED=1
elif [[ $REQ_MODE == "scoped" && $MODE == "full" ]]; then
  MODE="rust-scoped"
  GATE_SKIPPED=1
  printf '%s\n' 'check.sh: scoped run downgraded from full; gate pass will not be stamped' >&2
fi

printf 'check.sh: mode=%s (rust=%s launcher=%s encryption=%s release_check=%s python=%s pkgs=%s)\n' \
  "$MODE" "$RUN_RUST" "$RUN_LAUNCHER" "$RUN_ENCRYPTION" "$RUN_RELEASE_CHECK" "$RUN_PYTHON" "${CHANGED_PACKAGES:-none}"

# True when the Launcher or the site changed against origin/main, or when that cannot be told (no origin/main).
launcher_changed() {
  local base
  base="$(git merge-base origin/main HEAD 2>/dev/null)" || return 0
  { git diff --name-only "$base"; git ls-files --others --exclude-standard; } |
    grep -E '^(apps/launcher/|site/|scripts/lint_launcher|scripts/lint-baseline\.json)' >/dev/null
}

run_launcher_js_checks() {
  if [[ ! -x apps/launcher/node_modules/.bin/vitest || apps/launcher/package-lock.json -nt apps/launcher/node_modules/.package-lock.json ]]; then
    npm --prefix apps/launcher ci --ignore-scripts --no-audit --no-fund
  fi
  node scripts/lint_launcher.mjs
  node --test scripts/lint_launcher.test.mjs
  node --test "apps/launcher/src/**/*.test.js"
  npm --prefix apps/launcher run test:components
  node site/build.mjs
}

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

# The Launcher is its own workspace: when CARGO_TARGET_DIR is exported (T3 worktrees, CI), its clippy and its tests share
# `<dir>-launcher`, apart from the root build.
launcher_cargo() {
  (
    if [[ -n ${CARGO_TARGET_DIR:-} ]]; then
      tdir="${CARGO_TARGET_DIR%/}"
      tdir="${tdir%\\}"
      export CARGO_TARGET_DIR="${tdir}-launcher"
    fi
    "$@"
  )
}

USE_NEXTEST=0
if [[ -z ${FOOTNOTE_USE_CARGO_TEST:-} ]] && cargo nextest --version >/dev/null 2>&1; then
  USE_NEXTEST=1
fi
NEXTEST_CFG=(--config-file .cargo/nextest.toml)

run_python_checks() {
  step python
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
  local pyx="${PY:-$PY_SYS}"
  if [[ -n $pyx ]]; then
    "$pyx" -c 'import ast; from pathlib import Path; files=list(Path("tools").rglob("*.py"))+list(Path("scripts").rglob("*.py"));[ast.parse(p.read_text(encoding="utf-8"),filename=str(p)) for p in files];print("Python AST checked:",len(files))'
    "$pyx" scripts/check_repo_hygiene.py --strict
    "$pyx" scripts/check_wiki.py
    "$pyx" scripts/code_mode_bench/check.py --self-test
    "$pyx" -m unittest discover -s scripts -p "test_*.py"
  fi
}

run_commits_and_diff() {
  step commits
  local pyx="${PY:-$PY_SYS}"
  if git rev-parse --verify --quiet origin/main >/dev/null && [[ -n $pyx ]]; then
    "$pyx" scripts/check-commits.py origin/main
  fi
  git diff --check
}

stamp_passed() {
  if [[ -z $(git status --porcelain) && $GATE_SKIPPED -eq 0 ]]; then
    git rev-parse 'HEAD^{tree}' >>"$(git rev-parse --git-common-dir)/footnote-gate-passed"
  fi
}

if [[ $MODE == "docs" ]]; then
  run_python_checks
  run_commits_and_diff
  stamp_passed
  exit 0
fi

if [[ $MODE == "release-prep" ]]; then
  step python
  if [[ -n $PYL ]]; then
    "$PYL" scripts/next-version.py --check
    "$PYL" scripts/check_wiki.py --release
    "$PYL" scripts/check_repo_hygiene.py --strict
  else
    GATE_SKIPPED=1
  fi
  step lockfile
  cargo metadata --locked --format-version 1 >/dev/null
  run_commits_and_diff
  stamp_passed
  exit 0
fi

if [[ $MODE == "python-only" ]]; then
  run_python_checks
  run_commits_and_diff
  stamp_passed
  exit 0
fi

if [[ $MODE == "fast" ]]; then
  if [[ $RUN_LAUNCHER -eq 1 ]]; then
    step launcher
    if command -v node >/dev/null 2>&1; then
      node scripts/lint_launcher.mjs
      node --test scripts/lint_launcher.test.mjs
      node --test "apps/launcher/src/**/*.test.js"
      if [[ -x apps/launcher/node_modules/.bin/vitest ]]; then
        npm --prefix apps/launcher run test:components
      fi
    fi
    cargo fmt --manifest-path apps/launcher/src-tauri/Cargo.toml --check
    launcher_cargo cargo_retry cargo clippy --locked --manifest-path apps/launcher/src-tauri/Cargo.toml --all-targets -- -D warnings
  fi
  if [[ -n $CHANGED_PACKAGES ]]; then
    step fmt
    cargo fmt --all --check
    IFS=',' read -r -a pkg_arr <<<"$CHANGED_PACKAGES"
    pkg_args=()
    for pkg in "${pkg_arr[@]}"; do
      [[ -n $pkg ]] && pkg_args+=(-p "$pkg")
    done
    step clippy
    cargo_retry cargo clippy --locked "${pkg_args[@]}" --all-targets -- -D warnings
    step tests
    if [[ $USE_NEXTEST -eq 1 ]]; then
      cargo_retry timed cargo nextest run "${NEXTEST_CFG[@]}" --locked "${pkg_args[@]}" --no-fail-fast
    else
      cargo_retry timed cargo test --locked "${pkg_args[@]}" --no-fail-fast
    fi
  fi
  if [[ $RUN_PYTHON -eq 1 || ( $RUN_LAUNCHER -eq 0 && -z $CHANGED_PACKAGES ) ]]; then
    step python
    if [[ -n $PYL ]]; then
      "$PYL" -c 'import ast; from pathlib import Path; files=list(Path("tools").rglob("*.py"))+list(Path("scripts").rglob("*.py"));[ast.parse(p.read_text(encoding="utf-8"),filename=str(p)) for p in files];print("Python AST checked:",len(files))'
      "$PYL" scripts/check_repo_hygiene.py --strict
      "$PYL" -m unittest discover -s scripts -p "test_*.py"
    fi
  fi
  exit 0
fi

if [[ $MODE == "launcher-only" ]]; then
  step launcher
  cargo fmt --manifest-path apps/launcher/src-tauri/Cargo.toml --check
  launcher_cargo cargo_retry cargo clippy --locked --manifest-path apps/launcher/src-tauri/Cargo.toml --all-targets -- -D warnings
  if command -v node >/dev/null 2>&1; then
    run_launcher_js_checks
  else
    printf '%s\n' 'node not found: install Node 22 or newer so the Launcher lint, tests and site build can run' >&2
    exit 1
  fi
  mkdir -p apps/launcher/dist
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*|Darwin*)
      launcher_cargo cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
      ;;
    Linux*)
      if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists webkit2gtk-4.1; then
        launcher_cargo cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
      else
        GATE_SKIPPED=1
      fi
      ;;
    *)
      printf 'check.sh: skipped Launcher Rust tests on unsupported OS: %s\n' "$(uname -s)" >&2
      GATE_SKIPPED=1
      ;;
  esac
  step python
  if [[ -n $PYL ]]; then
    "$PYL" scripts/check_repo_hygiene.py --strict
    "$PYL" scripts/check_wiki.py
  else
    GATE_SKIPPED=1
  fi
  run_commits_and_diff
  stamp_passed
  exit 0
fi

# full and rust-scoped modes
step fmt
cargo fmt --all --check
if [[ $RUN_LAUNCHER -eq 1 || $MODE == "full" ]]; then
  step launcher
  cargo fmt --manifest-path apps/launcher/src-tauri/Cargo.toml --check
  launcher_cargo cargo_retry cargo clippy --locked --manifest-path apps/launcher/src-tauri/Cargo.toml --all-targets -- -D warnings
fi
step fmt
# The optional GGUF runtime (#458) is outside the workspace: its formatting is checked here; building it needs CMake and a C++
# toolchain, so its clippy and tests run where it is built (crates/gguf-runtime/Cargo.toml, CI release jobs).
cargo fmt --manifest-path crates/gguf-runtime/Cargo.toml --check
cargo fmt --manifest-path crates/lang-cpp/Cargo.toml --check
step clippy
cargo_retry cargo clippy --locked --workspace --all-targets -- -D warnings
if [[ $MODE == "full" ]]; then
  cargo_retry cargo clippy --locked --workspace --all-targets --no-default-features --features library -- -D warnings
  cargo_retry cargo clippy --locked --workspace --all-targets --no-default-features --features memory -- -D warnings
  cargo_retry cargo clippy --locked --workspace --all-targets --no-default-features --features code -- -D warnings
  cargo_retry cargo clippy --locked --workspace --all-targets --features encryption -- -D warnings
  cargo_retry cargo clippy --locked --workspace --all-targets --no-default-features -- -D warnings
else
  # Scoped alternate-feature clippy on the root crate. ALT_FEATURES (gate_scope.py) names the passes that compile a
  # changed file: all four, unless every change stays inside crates that a pass does not build.
  for alt in ${ALT_FEATURES//,/ }; do
    alt_args=(--no-default-features)
    case "$alt" in
      library | memory | code) alt_args+=(--features "$alt") ;;
      none) ;;
      *)
        printf 'check.sh: unknown alternate feature pass: %s\n' "$alt" >&2
        exit 2
        ;;
    esac
    cargo_retry cargo clippy --locked -p footnote --all-targets "${alt_args[@]}" -- -D warnings
  done
  if [[ $RUN_ENCRYPTION -eq 1 ]]; then
    cargo_retry cargo clippy --locked --workspace --all-targets --features encryption -- -D warnings
  fi
fi

# Overlap checks that do not share the foreground Cargo target directory (Launcher JS/Vitest,
# site build, and Tauri's separate workspace) while root Rust test binaries compile and execute.
if [[ $RUN_LAUNCHER -eq 1 || $MODE == "full" ]]; then
  aux_log="$(mktemp)"
  aux_start=$SECONDS
  (
    time_job "$aux_log"
    if command -v node >/dev/null 2>&1; then
      run_launcher_js_checks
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
      MINGW*|MSYS*|CYGWIN*|Darwin*)
        launcher_cargo cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
        ;;
      Linux*)
        if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists webkit2gtk-4.1; then
          launcher_cargo cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
        else
          touch "$aux_log.skipped"
        fi
        ;;
      *)
        printf 'check.sh: skipped Launcher Rust tests on unsupported OS: %s\n' "$(uname -s)" >&2
        touch "$aux_log.skipped"
        ;;
    esac
  ) >"$aux_log" 2>&1 &
  aux_pid=$!
fi

step tests
if [[ $USE_NEXTEST -eq 1 ]]; then
  if [[ -f artifacts/models/gte-small/manifest.json ]]; then
    cargo_retry timed cargo nextest run "${NEXTEST_CFG[@]}" --locked --workspace --all-targets --no-fail-fast --run-ignored all
  else
    GATE_SKIPPED=1
    printf '%s\n' 'Optional artifacts/models/gte-small missing: skipping background_embeddings_and_opt_in_resident_recall' >&2
    cargo_retry timed cargo nextest run "${NEXTEST_CFG[@]}" --locked --workspace --all-targets --no-fail-fast --run-ignored all -E 'not test(=background_embeddings_and_opt_in_resident_recall)'
  fi
  if [[ $RUN_ENCRYPTION -eq 1 || $MODE == "full" ]]; then
    step encryption-tests
    # SQLCipher build (docs/adr/0003-encryption-backend.md): encryption tests in search plus the root encryption binaries.
    cargo_retry timed cargo nextest run "${NEXTEST_CFG[@]}" --locked --no-fail-fast -p footnote-search -p footnote-memory -p footnote --features encryption --lib --test search_crate_suite --test sqlcipher_rust --test personal_cli -E '(package(footnote-search) & (test(/^encrypted_store::/) | test(sqlcipher) | test(encrypt))) | package(footnote-memory) | package(footnote)'
  fi
else
  if [[ -f artifacts/models/gte-small/manifest.json ]]; then
    cargo_retry timed cargo test --locked --workspace --all-targets --no-fail-fast -- --include-ignored
  else
    GATE_SKIPPED=1
    printf '%s\n' 'Optional artifacts/models/gte-small missing: skipping background_embeddings_and_opt_in_resident_recall' >&2
    cargo_retry timed cargo test --locked --workspace --all-targets --no-fail-fast -- --include-ignored --skip background_embeddings_and_opt_in_resident_recall
  fi
  if [[ $RUN_ENCRYPTION -eq 1 || $MODE == "full" ]]; then
    step encryption-tests
    # SQLCipher build (docs/adr/0003-encryption-backend.md): encryption tests in search plus the root encryption tests.
    cargo_retry timed cargo test --locked --no-fail-fast -p footnote-search --features encryption --test search_crate_suite -- encrypted_store::
    cargo_retry timed cargo test --locked --no-fail-fast -p footnote-search --features encryption --lib -- store::chunk_tests::
    cargo_retry timed cargo test --locked --no-fail-fast -p footnote-search --features encryption --lib -- store::existing_encrypted_
    cargo_retry timed cargo test --locked --no-fail-fast -p footnote-memory --features encryption --lib
    cargo_retry timed cargo test --locked --no-fail-fast -p footnote --features encryption --test sqlcipher_rust --test personal_cli
  fi
fi

step_end

# Fast optimized release check by default (#598); set FOOTNOTE_CHECK_RELEASE=1 for full thin-LTO release build.
# sccache overflows the Windows command line on full release builds (#377).
# It starts now, while the aux job (its own target dir) may still be running, and is waited for after it. The tests are
# done by here, so the build does not load the machine while they run.
if [[ $RUN_RELEASE_CHECK -eq 1 || $MODE == "full" ]]; then
  rel_log="$(mktemp)"
  rel_start=$SECONDS
  (
    time_job "$rel_log"
    if [[ -n ${FOOTNOTE_CHECK_RELEASE:-} ]]; then
      RUSTC_WRAPPER= cargo build --locked --release
    else
      cargo_retry cargo build --locked --profile release-check
    fi
  ) >"$rel_log" 2>&1 &
  rel_pid=$!
fi

if [[ -n ${aux_pid:-} ]]; then
  aux_status=0
  wait "$aux_pid" || aux_status=$?
  aux_pid=""
  add_job launcher "$aux_log" "$aux_start"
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
fi

if [[ -n ${rel_pid:-} ]]; then
  rel_status=0
  wait "$rel_pid" || rel_status=$?
  rel_pid=""
  add_job release-check "$rel_log" "$rel_start"
  cat "$rel_log"
  rm -f "$rel_log"
  rel_log=""
  if [[ $rel_status -ne 0 ]]; then
    exit "$rel_status"
  fi
fi

run_python_checks
run_commits_and_diff
stamp_passed
