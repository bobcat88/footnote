#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

# What is skipped, and what that does to the run:
#   mandatory  no Python, no Node or no Launcher Rust toolchain while the Launcher changed, no GGUF toolchain while the
#              FFI crates changed, a fast or downgraded --scoped run, a commit made during the run. Never stamped, and
#              FOOTNOTE_GATE_STRICT=1 (set by the pre-push hook, `flow land` and `flow release`) makes it fail.
#   optional   what a fresh worktree may lack: .venv (pip check), artifacts/models/gte-small (one ignored test), and a
#              tool for a part that did not change. Never stamped, but a strict run passes, so such a worktree can
#              still push and land; it just runs the gate again next time.
STRICT="${FOOTNOTE_GATE_STRICT:-0}"
unset FOOTNOTE_GATE_STRICT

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
FAILED_STEPS=()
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
  local status=$1 i j name
  if [[ $status -ne 0 && -n $STEP_NAME && ${#FAILED_STEPS[@]} -eq 0 ]]; then
    STEP_NAME="$STEP_NAME (failed)"
  fi
  step_end
  printf 'check.sh: step timings in seconds (exit %s, total %s)\n' "$status" "$SECONDS"
  for ((i = 0; i < ${#STEP_NAMES[@]}; i++)); do
    name="${STEP_NAMES[i]}"
    for ((j = 0; j < ${#FAILED_STEPS[@]}; j++)); do
      if [[ ${FAILED_STEPS[j]} == "$name" ]]; then
        name="$name (failed)"
        break
      fi
    done
    printf '  %-28s %6s\n' "$name" "${STEP_SECS[i]}"
  done
}
# <<< step timings

# Background jobs: `<prefix>_pid`, `<prefix>_log`, `<prefix>_start`. aux is the Launcher Rust job.
aux_log="" aux_pid="" aux_start=0
js_log="" js_pid="" js_start=0
rel_log="" rel_pid="" rel_start=0
py_log="" py_pid="" py_start=0
JOBS=(aux:launcher js:launcher-js rel:release-check py:python)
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
  local status=$? job prefix pid_var log_var start_var
  for job in "${JOBS[@]}"; do
    prefix=${job%%:*}
    pid_var=${prefix}_pid log_var=${prefix}_log start_var=${prefix}_start
    if [[ -n ${!pid_var:-} ]]; then
      kill_tree "${!pid_var}"
      wait "${!pid_var}" 2>/dev/null || true
      add_job "${job#*:} stopped" "${!log_var}" "${!start_var}"
    fi
    if [[ -n ${!log_var:-} ]]; then
      rm -f "${!log_var}" "${!log_var}.skipped" "${!log_var}.optional"
    fi
  done
  if [[ -n ${FOOTNOTE_SKIP_LOG:-} ]]; then
    rm -f "$FOOTNOTE_SKIP_LOG"
  fi
  print_timings "$status"
  return "$status"
}
trap on_exit EXIT

abs_native_path() {
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -aw "$1"
  else
    printf '%s/%s\n' "$(cd "$(dirname "$1")" && pwd)" "$(basename "$1")"
  fi
}

FOOTNOTE_SKIP_LOG="$(mktemp)"
FOOTNOTE_SKIP_LOG="$(abs_native_path "$FOOTNOTE_SKIP_LOG")"
export FOOTNOTE_SKIP_LOG

pick_python() {
  for cand in "$@"; do
    if command -v "$cand" >/dev/null 2>&1 && "$cand" -c "import sys" >/dev/null 2>&1; then
      printf '%s\n' "$cand"
      return 0
    fi
  done
  return 1
}

# >>> gate stamp
GATE_SKIPPED=0
GATE_OPTIONAL=0
GATE_TREE=""
GATE_CLEAN=0
FAILED_STEPS=()
FAILED_CODES=()
record_failure() {
  FAILED_STEPS+=("$1")
  FAILED_CODES+=("$2")
}
run_step() {
  local name=$1 status=0
  shift
  "$@" || status=$?
  if [[ $status -ne 0 ]]; then
    record_failure "$name" "$status"
  fi
  return 0
}
print_failures() {
  local i
  [[ ${#FAILED_STEPS[@]} -gt 0 ]] || return 0
  printf 'check.sh: failed steps (%s):\n' "${#FAILED_STEPS[@]}" >&2
  for ((i = 0; i < ${#FAILED_STEPS[@]}; i++)); do
    printf '  - %s (exit %s)\n' "${FAILED_STEPS[i]}" "${FAILED_CODES[i]}" >&2
  done
}
skip_mandatory() {
  GATE_SKIPPED=1
  printf 'check.sh: skipped (mandatory): %s\n' "$1" >&2
}
skip_optional() {
  GATE_OPTIONAL=1
  printf 'check.sh: skipped (optional): %s\n' "$1" >&2
}
# A background job cannot set the parent's flags: it leaves "<log>.skipped" (mandatory) or "<log>.optional".
collect_skips() {
  if [[ -f "$1.skipped" ]]; then
    GATE_SKIPPED=1
    rm -f "$1.skipped"
  fi
  if [[ -f "$1.optional" ]]; then
    GATE_OPTIONAL=1
    rm -f "$1.optional"
  fi
}
# A Launcher step that cannot run here: mandatory when the Launcher changed.
launcher_skip() {
  if launcher_changed; then
    touch "$1.skipped"
  else
    touch "$1.optional"
  fi
}
# The tree under test is the one checked out when the gate starts, not the one at its end.
gate_snapshot() {
  GATE_TREE="$(git rev-parse 'HEAD^{tree}' 2>/dev/null || true)"
  if [[ -z $(git status --porcelain) ]]; then
    GATE_CLEAN=1
  fi
}
stamp_passed() {
  [[ ${#FAILED_STEPS[@]} -eq 0 && $GATE_SKIPPED -eq 0 && $GATE_OPTIONAL -eq 0 && $GATE_CLEAN -eq 1 && -n $GATE_TREE ]] || return 0
  if [[ -z $(git status --porcelain) && $(git rev-parse 'HEAD^{tree}') == "$GATE_TREE" ]]; then
    printf '%s %s\n' "$GATE_TREE" "$MODE" >>"$(git rev-parse --git-common-dir)/footnote-gate-passed"
  fi
}
print_test_skips() {
  [[ -n ${FOOTNOTE_SKIP_LOG:-} ]] || return 0
  if [[ ! -f $FOOTNOTE_SKIP_LOG ]]; then
    GATE_OPTIONAL=1
    printf 'check.sh: skip log missing or not a regular file: %s\n' "$FOOTNOTE_SKIP_LOG" >&2
    return 0
  fi
  if [[ ! -r $FOOTNOTE_SKIP_LOG ]]; then
    GATE_OPTIONAL=1
    printf 'check.sh: skip log unreadable: %s\n' "$FOOTNOTE_SKIP_LOG" >&2
    return 0
  fi
  [[ -s $FOOTNOTE_SKIP_LOG ]] || return 0
  if grep -q '^SKIP: ' "$FOOTNOTE_SKIP_LOG"; then
    GATE_OPTIONAL=1
  fi
  if [[ $MODE == "full" && -n ${FOOTNOTE_LANG_CPP_PATH:-} ]] && grep -q 'lang-cpp plugin unavailable' "$FOOTNOTE_SKIP_LOG"; then
    printf 'check.sh: --full built/configured lang-cpp plugin failed to load from %s\n' "$FOOTNOTE_LANG_CPP_PATH" >&2
    record_failure lang-cpp 1
  fi
  local count
  count="$(sort -u "$FOOTNOTE_SKIP_LOG" | wc -l | tr -d '[:space:]')"
  printf 'check.sh: skipped tests / missing fixtures (%s):\n' "$count" >&2
  sort -u "$FOOTNOTE_SKIP_LOG" | sed 's/^/  - /' >&2
}
finish_gate() {
  if [[ -n $GATE_TREE && $(git rev-parse 'HEAD^{tree}' 2>/dev/null || true) != "$GATE_TREE" ]]; then
    skip_mandatory "HEAD changed during the run, so the tree it started on was not what every step tested"
  fi
  print_test_skips
  if [[ ${#FAILED_STEPS[@]} -gt 0 ]]; then
    print_failures
    return "${FAILED_CODES[0]}"
  fi
  stamp_passed
  if [[ $STRICT -eq 1 && $GATE_SKIPPED -ne 0 ]]; then
    printf '%s\n' 'check.sh: strict run failed: a mandatory step was skipped (see "skipped (mandatory)" above)' >&2
    return 1
  fi
}
# <<< gate stamp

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
gate_snapshot
step lints
if [[ -n $PYL ]]; then
  "$PYL" scripts/check_network_boundary.py
  "$PYL" scripts/check_crate_layering.py
  "$PYL" scripts/check_dep_duplicates.py
  "$PYL" scripts/lint_rust_rules.py
  "$PYL" scripts/lint_python_rules.py
  if git rev-parse --verify --quiet origin/main >/dev/null; then
    "$PYL" scripts/check-commits.py origin/main
  fi
else
  skip_mandatory 'python not found: the agent lint rules (network boundary, crate layering, duplicate versions, Rust and Python rules)'
fi

MODE="full"
RUN_RUST=1
RUN_LAUNCHER=1
RUN_ENCRYPTION=1
RUN_RELEASE_CHECK=1
RUN_PYTHON=1
RUN_FFI=1
RUN_LLAMA=1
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
        RUN_FFI) RUN_FFI="$v" ;;
        RUN_LLAMA) RUN_LLAMA="$v" ;;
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
# Fail before the long steps when the run can no longer pass.
if [[ $STRICT -eq 1 && $GATE_SKIPPED -ne 0 ]]; then
  printf 'check.sh: strict run refused: mode=%s cannot pass (fast, downgraded --scoped or a missing tool)\n' "$MODE" >&2
  exit 1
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

# The Launcher and the FFI crates are their own workspaces: when CARGO_TARGET_DIR is exported (T3 worktrees, CI), each
# gets `<dir>-<suffix>`, apart from the root build.
side_cargo() {
  local suffix=$1
  shift
  (
    if [[ -n ${CARGO_TARGET_DIR:-} ]]; then
      tdir="${CARGO_TARGET_DIR%/}"
      tdir="${tdir%\\}"
      export CARGO_TARGET_DIR="${tdir}-$suffix"
    fi
    "$@"
  )
}
launcher_cargo() {
  side_cargo launcher "$@"
}

# The optional GGUF runtime builds llama.cpp: CMake, a C++ compiler and libclang. On Windows the CMake first on PATH may be
# an old one from another toolchain (Strawberry Perl) that does not know the installed Visual Studio, so prefer Kitware's.
WINDOWS_CMAKE="C:/Program Files/CMake/bin/cmake.exe"
gguf_toolchain() {
  [[ -x $WINDOWS_CMAKE ]] || command -v cmake >/dev/null 2>&1 || return 1
  [[ -n ${LIBCLANG_PATH:-} ]] || command -v clang >/dev/null 2>&1 || [[ -f "/c/Program Files/LLVM/bin/libclang.dll" ]]
}

# Normalize Windows drive paths (D:/... or D:\...) to /d/... so colon-delimited PATH never splits on the drive letter.
posix_path() {
  local p=$1
  if [[ $p =~ ^([A-Za-z]):[/\\](.*)$ ]]; then
    if command -v cygpath >/dev/null 2>&1; then
      cygpath -u "$p"
    else
      local drive="${BASH_REMATCH[1],,}"
      local rest="${BASH_REMATCH[2]//\\//}"
      printf '/%s/%s\n' "$drive" "$rest"
    fi
  else
    printf '%s\n' "$p"
  fi
}

# Prefer installed out/bin or out/lib over intermediate out/build/* and pick the newest hash when several exist.
gguf_dll_dir() {
  local root="$1/debug/build" pick="" dir=""
  [[ -d $root ]] || return 0
  pick="$(find "$root" \( -name llama.dll -o -name libllama.so -o -name libllama.dylib \) ! -path '*/out/build/*' -exec ls -1t {} + 2>/dev/null | head -n 1 || true)"
  if [[ -z $pick ]]; then
    pick="$(find "$root" \( -name llama.dll -o -name libllama.so -o -name libllama.dylib \) -exec ls -1t {} + 2>/dev/null | head -n 1 || true)"
  fi
  [[ -n $pick ]] || return 0
  dir="$(cd "$(dirname "$pick")" && pwd)"
  posix_path "$dir"
}

# Runs in side_cargo's subshell, so the exports stay here.
gguf_checks() {
  local target lib link
  if [[ -z ${CMAKE:-} && -x $WINDOWS_CMAKE ]]; then
    export CMAKE="$WINDOWS_CMAKE"
  fi
  target="${CARGO_TARGET_DIR:-crates/gguf-runtime/target}"
  # llama-cpp-sys-2 0.1.161 hard-links shared libraries into `<target>/<profile>/build/deps`,
  # which Cargo does not create on fresh builds (#1286), and leaves dangling symlinks if it fails.
  mkdir -p "$target/debug/build/deps"
  for link in "$target/debug/build"/libggml*.so* "$target/debug/build"/libllama.so*; do
    if [[ -L $link && ! -e $link ]]; then
      rm -f "$link"
    fi
  done
  cargo_retry cargo clippy --locked --manifest-path crates/gguf-runtime/Cargo.toml --all-targets -- -D warnings
  cargo_retry cargo test --locked --manifest-path crates/gguf-runtime/Cargo.toml --no-run
  # The test binary loads llama.cpp's shared libraries, which stay in llama-cpp-sys-2's build folder.
  lib="$(gguf_dll_dir "$target")"
  if [[ -n $lib ]]; then
    export PATH="$lib:$PATH" LD_LIBRARY_PATH="$lib:${LD_LIBRARY_PATH:-}"
  fi
  cargo_retry timed cargo test --locked --manifest-path crates/gguf-runtime/Cargo.toml --no-fail-fast
}

# Clippy and tests for the crates behind a C ABI, which the root workspace excludes.
run_ffi_checks() {
  step ffi
  side_cargo ffi cargo_retry cargo clippy --locked --manifest-path crates/lang-cpp/Cargo.toml --all-targets -- -D warnings
  side_cargo ffi cargo_retry timed cargo test --locked --manifest-path crates/lang-cpp/Cargo.toml --no-fail-fast
  if gguf_toolchain; then
    side_cargo ffi gguf_checks
  elif git diff --quiet origin/main -- crates/gguf-runtime 2>/dev/null; then
    skip_optional 'cmake or libclang not found: crates/gguf-runtime clippy and tests (unchanged)'
  else
    skip_mandatory 'cmake or libclang not found, and crates/gguf-runtime changed (or origin/main is missing)'
  fi
}

USE_NEXTEST=0
if [[ -z ${FOOTNOTE_USE_CARGO_TEST:-} ]] && cargo nextest --version >/dev/null 2>&1; then
  USE_NEXTEST=1
  # Windows process startup and file I/O contend at high concurrency. Keep nextest's
  # default on smaller hosts and respect an explicit thread count (including num-cpus).
  if [[ $(uname -s) =~ ^(MINGW|MSYS|CYGWIN) && -z ${NEXTEST_TEST_THREADS:-} && ${NUMBER_OF_PROCESSORS:-0} -gt 12 ]]; then
    export NEXTEST_TEST_THREADS=12
  fi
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
    skip_optional '.venv missing: Python environment check'
  fi
  local pyx="${PY:-$PY_SYS}"
  if [[ -n $pyx ]]; then
    "$pyx" -c 'import ast; from pathlib import Path; files=list(Path("tools").rglob("*.py"))+list(Path("scripts").rglob("*.py"));[ast.parse(p.read_text(encoding="utf-8"),filename=str(p)) for p in files];print("Python AST checked:",len(files))'
    "$pyx" scripts/check_repo_hygiene.py --strict
    "$pyx" scripts/check_wiki.py
    "$pyx" scripts/code_mode_bench/check.py --self-test
    "$pyx" -m unittest discover -s scripts -p "test_*.py"
  else
    skip_mandatory 'python not found: AST, repository hygiene, wiki and script tests'
  fi
}

run_commits_and_diff() {
  step commits
  local pyx="${PY:-$PY_SYS}" status=0
  if git rev-parse --verify --quiet origin/main >/dev/null; then
    if [[ -n $pyx ]]; then
      "$pyx" scripts/check-commits.py origin/main || status=$?
    fi
    git diff --check origin/main...HEAD || status=$?
  fi
  git diff --check || status=$?
  return "$status"
}

# footnote-code scans every .py/.js/.rs source of the repository, so a Python or Launcher change needs it too.
run_live_repo_rust_test() {
  step live-repo-test
  cargo_retry timed cargo test --locked -p footnote-code --lib strip_comments_matches_the_full_scan_on_this_repos_sources
}

if [[ $MODE == "docs" ]]; then
  run_python_checks
  run_commits_and_diff
  finish_gate
  exit 0
fi

if [[ $MODE == "release-prep" ]]; then
  step python
  if [[ -n $PYL ]]; then
    "$PYL" scripts/next-version.py --check
    "$PYL" scripts/check_wiki.py --release
    "$PYL" scripts/check_repo_hygiene.py --strict
  else
    skip_mandatory 'python not found: version, wiki and hygiene checks'
  fi
  step lockfile
  cargo metadata --locked --format-version 1 >/dev/null
  run_commits_and_diff
  finish_gate
  exit 0
fi

if [[ $MODE == "python-only" ]]; then
  run_python_checks
  run_live_repo_rust_test
  run_commits_and_diff
  finish_gate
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
    # tauri::generate_context! needs the frontend folder at compile time, for clippy as for the tests.
    mkdir -p apps/launcher/dist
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
  finish_gate
  exit 0
fi

if [[ $MODE == "launcher-only" ]]; then
  step launcher
  cargo fmt --manifest-path apps/launcher/src-tauri/Cargo.toml --check
  # tauri::generate_context! needs the frontend folder at compile time, for clippy as for the tests.
  mkdir -p apps/launcher/dist
  launcher_cargo cargo_retry cargo clippy --locked --manifest-path apps/launcher/src-tauri/Cargo.toml --all-targets -- -D warnings
  if command -v node >/dev/null 2>&1; then
    run_launcher_js_checks
  else
    printf '%s\n' 'node not found: install Node 22 or newer so the Launcher lint, tests and site build can run' >&2
    exit 1
  fi
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*|Darwin*)
      launcher_cargo cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
      ;;
    Linux*)
      if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists webkit2gtk-4.1; then
        launcher_cargo cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
      else
        skip_mandatory 'webkit2gtk-4.1 not found: Launcher Rust tests'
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
    skip_mandatory 'python not found: repository hygiene and wiki checks'
  fi
  run_live_repo_rust_test
  run_commits_and_diff
  finish_gate
  exit 0
fi

# full and rust-scoped modes
step fmt
cargo fmt --all --check
if [[ $RUN_LAUNCHER -eq 1 || $MODE == "full" ]]; then
  step launcher
  cargo fmt --manifest-path apps/launcher/src-tauri/Cargo.toml --check
fi
step fmt
# The optional GGUF runtime (#458) and the C++ grammar are outside the workspace; their clippy and tests are the ffi step.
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
  cargo_retry cargo clippy --locked -p footnote --features ort-dynamic,mimalloc,metrics -- -D warnings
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
# The GGUF loader and the GPU module code (#458, #677). Neither feature links llama.cpp or needs the Vulkan SDK.
if [[ $RUN_LLAMA -eq 1 || $MODE == "full" ]]; then
  cargo_retry cargo clippy --locked --workspace --all-targets --features llama -- -D warnings
  cargo_retry cargo clippy --locked --workspace --all-targets --features gpu-module -- -D warnings
fi
if [[ $RUN_FFI -eq 1 || $MODE == "full" ]]; then
  run_ffi_checks
fi

# Overlap checks that do not share the foreground Cargo target directory (Launcher JS/Vitest and site build, and Tauri's
# separate workspace) while root Rust test binaries compile and execute.
if [[ $RUN_LAUNCHER -eq 1 || $MODE == "full" ]]; then
  js_log="$(mktemp)"
  js_start=$SECONDS
  (
    time_job "$js_log"
    if command -v node >/dev/null 2>&1; then
      run_launcher_js_checks
    elif launcher_changed; then
      # A change that cannot be linted must not pass: fail instead of skipping (#327).
      printf '%s\n' 'node not found, and Launcher or site files changed (or origin/main is missing): install Node 22 or newer so the Launcher lint, tests and site build can run' >&2
      exit 1
    else
      printf '%s\n' 'node not found: skipped Launcher JS lint, tests and site build (no Launcher or site change)' >&2
      touch "$js_log.optional"
    fi
  ) >"$js_log" 2>&1 &
  js_pid=$!

  aux_log="$(mktemp)"
  aux_start=$SECONDS
  (
    time_job "$aux_log"
    # tauri::generate_context! needs the frontend folder at compile time, for clippy as for the tests.
    mkdir -p apps/launcher/dist
    launcher_cargo cargo_retry cargo clippy --locked --manifest-path apps/launcher/src-tauri/Cargo.toml --all-targets -- -D warnings
    case "$(uname -s)" in
      MINGW*|MSYS*|CYGWIN*|Darwin*)
        launcher_cargo cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
        ;;
      Linux*)
        if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists webkit2gtk-4.1; then
          launcher_cargo cargo_retry timed cargo test --locked --no-fail-fast --manifest-path apps/launcher/src-tauri/Cargo.toml
        else
          launcher_skip "$aux_log"
        fi
        ;;
      *)
        printf 'check.sh: skipped Launcher Rust tests on unsupported OS: %s\n' "$(uname -s)" >&2
        launcher_skip "$aux_log"
        ;;
    esac
  ) >"$aux_log" 2>&1 &
  aux_pid=$!
fi

lang_cpp_lib_name() {
  case "$(uname -s)" in
    MINGW*|MSYS*|CYGWIN*) printf 'footnote_lang_cpp.dll\n' ;;
    Darwin*) printf 'libfootnote_lang_cpp.dylib\n' ;;
    *) printf 'libfootnote_lang_cpp.so\n' ;;
  esac
}

# Build the standalone C++ grammar plugin for --full runs and expose it to tests via FOOTNOTE_LANG_CPP_PATH.
export_lang_cpp_path() {
  [[ -f crates/lang-cpp/Cargo.toml ]] || return 0
  if [[ -n ${FOOTNOTE_LANG_CPP_PATH:-} ]]; then
    if [[ -f $FOOTNOTE_LANG_CPP_PATH ]]; then
      FOOTNOTE_LANG_CPP_PATH="$(abs_native_path "$FOOTNOTE_LANG_CPP_PATH")"
      export FOOTNOTE_LANG_CPP_PATH
      return 0
    fi
    printf 'check.sh: FOOTNOTE_LANG_CPP_PATH does not exist: %s\n' "$FOOTNOTE_LANG_CPP_PATH" >&2
    record_failure lang-cpp 1
    return 0
  fi
  local tdir lib_name candidate
  lib_name="$(lang_cpp_lib_name)"
  if [[ -n ${CARGO_TARGET_DIR:-} ]]; then
    tdir="${CARGO_TARGET_DIR%/}"
    tdir="${tdir%\\}"
    candidate="${tdir}-ffi/release/$lib_name"
  else
    candidate="crates/lang-cpp/target/release/$lib_name"
  fi
  step lang-cpp
  side_cargo ffi cargo_retry cargo build --locked --release --manifest-path crates/lang-cpp/Cargo.toml
  if [[ -f $candidate ]]; then
    FOOTNOTE_LANG_CPP_PATH="$(abs_native_path "$candidate")"
    export FOOTNOTE_LANG_CPP_PATH
  else
    printf 'check.sh: crates/lang-cpp built library not found at %s\n' "$candidate" >&2
    record_failure lang-cpp 1
  fi
}

step tests
if [[ $MODE == "full" ]]; then
  export_lang_cpp_path
  step tests
fi
if [[ $USE_NEXTEST -eq 1 ]]; then
  if [[ -f artifacts/models/gte-small/manifest.json ]]; then
    run_step tests cargo_retry timed cargo nextest run "${NEXTEST_CFG[@]}" --locked --workspace --all-targets --no-fail-fast --run-ignored all
  else
    skip_optional 'artifacts/models/gte-small missing: background_embeddings_and_opt_in_resident_recall'
    run_step tests cargo_retry timed cargo nextest run "${NEXTEST_CFG[@]}" --locked --workspace --all-targets --no-fail-fast --run-ignored all -E 'not test(=background_embeddings_and_opt_in_resident_recall)'
  fi
  if [[ $RUN_ENCRYPTION -eq 1 || $MODE == "full" ]]; then
    step encryption-tests
    # SQLCipher build (docs/adr/0003-encryption-backend.md): encryption tests in search plus the root encryption binaries.
    run_step encryption-tests cargo_retry timed cargo nextest run "${NEXTEST_CFG[@]}" --locked --no-fail-fast -p footnote-search -p footnote-memory -p footnote --features encryption --lib --test search_crate_suite --test memory_crate_suite --test sqlcipher_rust --test personal_cli -E '(package(footnote-search) & (test(/^encrypted_store::/) | test(sqlcipher) | test(encrypt) | test(keyed_connection_waits_for_busy_timeout_under_lock))) | package(footnote-memory) | package(footnote)'
  fi
else
  if [[ -f artifacts/models/gte-small/manifest.json ]]; then
    run_step tests cargo_retry timed cargo test --locked --workspace --all-targets --no-fail-fast -- --include-ignored
  else
    skip_optional 'artifacts/models/gte-small missing: background_embeddings_and_opt_in_resident_recall'
    run_step tests cargo_retry timed cargo test --locked --workspace --all-targets --no-fail-fast -- --include-ignored --skip background_embeddings_and_opt_in_resident_recall
  fi
  if [[ $RUN_ENCRYPTION -eq 1 || $MODE == "full" ]]; then
    step encryption-tests
    # SQLCipher build (docs/adr/0003-encryption-backend.md): encryption tests in search plus the root encryption tests.
    run_step encryption-tests cargo_retry timed cargo test --locked --no-fail-fast -p footnote-search --features encryption --test search_crate_suite -- encrypted_store::
    # libtest runs a test that matches any filter.
    run_step encryption-tests cargo_retry timed cargo test --locked --no-fail-fast -p footnote-search --features encryption --lib -- store::tests::chunk_tests:: store::tests::existing_encrypted_ sqlcipher encrypt keyed_connection_waits_for_busy_timeout_under_lock
    run_step encryption-tests cargo_retry timed cargo test --locked --no-fail-fast -p footnote-memory --features encryption --lib --test memory_crate_suite
    run_step encryption-tests cargo_retry timed cargo test --locked --no-fail-fast -p footnote --features encryption --test sqlcipher_rust --test personal_cli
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

# The Python checks overlap the release build, never the tests.
py_log="$(mktemp)"
py_start=$SECONDS
(
  time_job "$py_log"
  run_python_checks
  if [[ $GATE_SKIPPED -ne 0 ]]; then
    touch "$py_log.skipped"
  fi
  if [[ $GATE_OPTIONAL -ne 0 ]]; then
    touch "$py_log.optional"
  fi
) >"$py_log" 2>&1 &
py_pid=$!

# Wait for one job, print its output and take over its skips. Record any failure and keep collecting the remaining jobs.
finish_job() {
  local name=$1 prefix=$2 status=0
  local pid_var=${prefix}_pid log_var=${prefix}_log start_var=${prefix}_start
  [[ -n ${!pid_var} ]] || return 0
  wait "${!pid_var}" || status=$?
  printf -v "$pid_var" '%s' ""
  add_job "$name" "${!log_var}" "${!start_var}"
  collect_skips "${!log_var}"
  cat "${!log_var}"
  rm -f "${!log_var}"
  printf -v "$log_var" '%s' ""
  if [[ $status -ne 0 ]]; then
    record_failure "$name (parallel)" "$status"
  fi
}
finish_job launcher-js js
finish_job launcher aux
finish_job release-check rel
finish_job python py

run_step commits run_commits_and_diff
finish_gate
