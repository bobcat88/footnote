#!/usr/bin/env bash
# Footnote in WSL 2 for agents that run on Windows (WSL.md). Runs inside WSL; scripts\wsl-agents.ps1 calls it from
# Windows, then registers the Windows agents.
#
# - Reuses a `footnote` already on the Linux PATH. Otherwise installs the latest Linux release with its official
#   installer (into ~/.cargo/bin; shell startup files are left unchanged).
# - Writes ~/.local/bin/footnote-wsl-env, the command Windows agents run through wsl.exe: a Linux-only PATH, the
#   state folder and the Windows-to-WSL path map.
# - Writes the path map once: \\wsl.localhost\<distro> and \\wsl$\<distro> to /, each mounted drive X:\ to /mnt/x.
#   A map that already holds a mapping is kept as it is.
# - Installs the default models when they are missing, and selects them only while no model is selected.
#
# Usage: bash scripts/wsl-install.sh [--print-paths]
#   --print-paths  print the wrapper and database paths only, change nothing
set -euo pipefail

PRINT_ONLY=0
case "${1:-}" in
  "") ;;
  --print-paths) PRINT_ONLY=1 ;;
  -h | --help) sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
  *) echo "wsl-install.sh: unknown option: $1" >&2; exit 2 ;;
esac

die() { echo "wsl-install.sh: $*" >&2; exit 1; }
[ -n "${HOME:-}" ] || die "HOME is not set"
[ -n "${WSL_DISTRO_NAME:-}" ] || die "run this inside WSL 2 (WSL_DISTRO_NAME is not set)"

# The PATH of the shell that started this script: the agents are checked on it (step 4) before it is reset below.
ORIGINAL_PATH="${PATH}"
# Never a Windows program (curl.exe, footnote.exe) from the Windows PATH that WSL appends.
export PATH="${HOME}/.local/bin:${HOME}/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
BIN_DIR="${HOME}/.local/bin"
WRAPPER="${BIN_DIR}/footnote-wsl-env"
STATE_DIR="${FOOTNOTE_STATE_DIR:-${XDG_STATE_HOME:-${HOME}/.local/state}/footnote}"
PATH_MAP_ENV="${STATE_DIR}/wsl-path-map.env"
MODELS=(bekko-a8m gte-small)

print_paths() {
  echo "FOOTNOTE_WSL_ENV=${WRAPPER}"
  echo "FOOTNOTE_WSL_DB=${STATE_DIR}/memory.db"
}
if [ "${PRINT_ONLY}" = 1 ]; then print_paths; exit 0; fi

# 1. The binary.
FOOTNOTE="$(command -v footnote || true)"
if [ -n "${FOOTNOTE}" ]; then
  echo "[1/4] Using ${FOOTNOTE}"
else
  glibc="$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}' || true)"
  if [ -z "${glibc}" ] || [ "$(printf '%s\n2.38\n' "${glibc}" | sort -V | head -n 1)" != "2.38" ]; then
    die "the Linux release needs glibc 2.38 or newer (Ubuntu 24.04+, Debian 13+); this distribution has ${glibc:-an unknown glibc}"
  fi
  command -v curl >/dev/null 2>&1 || die "curl is needed to download Footnote: sudo apt install curl"
  echo "[1/4] Installing the latest Footnote release into ~/.cargo/bin..."
  curl --proto '=https' --tlsv1.2 -LsSf https://gitlab.com/johanproust/footnote/-/releases/permalink/latest/downloads/footnote-installer.sh |
    INSTALLER_NO_MODIFY_PATH=1 FOOTNOTE_NO_MODIFY_PATH=1 sh
  FOOTNOTE="$(command -v footnote || true)"
  [ -n "${FOOTNOTE}" ] || die "the installer did not put footnote on ~/.cargo/bin"
fi
"${FOOTNOTE}" --version >/dev/null 2>&1 ||
  die "${FOOTNOTE} does not start; on Debian or Ubuntu it needs: sudo apt install libgomp1 libssl3t64"

# 2. The wrapper Windows agents run, and the path map it loads. A wrapper this script (or the earlier WSL installer)
# did not write is left as it is.
mkdir -p "${BIN_DIR}" "${STATE_DIR}"
chmod 700 "${STATE_DIR}"
if [ -e "${WRAPPER}" ] && ! grep -qs -e '^# Written by scripts/wsl-install.sh' -e 'Zero-9P environment wrapper' "${WRAPPER}"; then
  echo "[2/4] Kept ${WRAPPER}: it was not written by this script"
else
echo "[2/4] Writing ${WRAPPER} and the path map"
{
  printf '%s\n' '#!/usr/bin/env bash'
  printf '%s\n' '# Written by scripts/wsl-install.sh: Footnote for agents that run on Windows (WSL.md).'
  printf 'export PATH=%q\n' "${PATH}"
  printf 'export FOOTNOTE_STATE_DIR=%q\n' "${STATE_DIR}"
  printf 'if [ -f %q ]; then\n' "${PATH_MAP_ENV}"
  printf '%s\n' '  # shellcheck disable=SC1091'
  printf '  . %q\n' "${PATH_MAP_ENV}"
  printf '%s\n' '  export FOOTNOTE_PATH_MAP'
  printf '%s\n' 'fi'
  printf 'exec %q "$@"\n' "${FOOTNOTE}"
} >"${WRAPPER}.tmp"
chmod 755 "${WRAPPER}.tmp"
mv -f "${WRAPPER}.tmp" "${WRAPPER}"
fi

# Read the map the way the wrapper does (no `set -u`: a hand-edited map may use a variable that is unset here).
current_map="$( (set +eu; FOOTNOTE_PATH_MAP=""; [ -f "${PATH_MAP_ENV}" ] && . "${PATH_MAP_ENV}"; printf '%s' "${FOOTNOTE_PATH_MAP:-}") 2>/dev/null || true)"
if [ -n "${current_map}" ]; then
  echo "      Kept the existing map in ${PATH_MAP_ENV}"
else
  map="\\\\wsl.localhost\\${WSL_DISTRO_NAME}=/;\\\\wsl\$\\${WSL_DISTRO_NAME}=/"
  for drive in /mnt/[a-z]; do
    [ -d "${drive}" ] || continue
    letter="${drive#/mnt/}"
    map="${map};$(printf '%s' "${letter}" | tr '[:lower:]' '[:upper:]'):\\=${drive}"
  done
  {
    echo "# Written by scripts/wsl-install.sh: Windows path prefixes and the WSL paths they stand for, \`;\`-separated."
    echo "# Edit it freely; the script keeps it once it holds a mapping. Restart the agents after a change."
    printf "FOOTNOTE_PATH_MAP='%s'\n" "${map//\'/\'\\\'\'}"
  } >"${PATH_MAP_ENV}"
  chmod 600 "${PATH_MAP_ENV}"
  echo "      ${map}"
fi

# 3. Models: install the missing files (nothing is downloaded once they are there); select them only while no model is.
echo "[3/4] Models: ${MODELS[*]}"
if "${WRAPPER}" models install "${MODELS[@]}" >/dev/null; then
  if grep -qs '"models"' "${STATE_DIR}/memory.json"; then
    echo "      Kept the model selection in ${STATE_DIR}/memory.json"
  elif ! "${WRAPPER}" models use "${MODELS[@]}" >/dev/null; then
    echo "      Could not select the models: recall stays lexical (footnote models use ${MODELS[*]})" >&2
  fi
else
  echo "      Could not download the models: recall stays lexical until this script runs again" >&2
fi

# 4. Leftovers of the earlier WSL scripts: pointed out, never changed (they may be part of your own setup).
echo "[4/4] Checking for an earlier WSL setup"
if command -v systemctl >/dev/null 2>&1 && systemctl --user is-enabled footnote-memory.service >/dev/null 2>&1; then
  echo "      footnote-memory.service is enabled. It is no longer needed (the memory hook starts the daemon), and you"
  echo "      may keep it: 'systemctl --user disable --now footnote-memory.service' turns it off"
fi
[ ! -e "${BIN_DIR}/footnote-wsl-codebase" ] ||
  echo "      ${BIN_DIR}/footnote-wsl-codebase is no longer used: delete it when you no longer need its clones"
! grep -qs '# >>> footnote-wsl >>>' "${HOME}/.profile" ||
  echo "      ~/.profile still has the '# >>> footnote-wsl >>>' block of the earlier script: delete it if you do not need it"
for tool in claude codex agy; do
  case "$(readlink "${BIN_DIR}/${tool}" 2>/dev/null)" in
    /mnt/*) echo "      ${BIN_DIR}/${tool} links to a Windows program (earlier script); Footnote's PATH finds it first" ;;
  esac
done

# An agent that is the Windows program runs its sessions on Windows (the same rule and wording as `footnote status`):
# a file under /mnt/<letter>/, or a Windows executable (MZ) wherever it lies.
windows_agent_path() {
  local found real
  found="$(PATH="${ORIGINAL_PATH}" command -v "$1" 2>/dev/null)" || return 1
  case "${found}" in /*) ;; *) return 1 ;; esac
  [ -f "${found}" ] && [ -x "${found}" ] || return 1
  real="$(readlink -f "${found}" 2>/dev/null)" && [ -n "${real}" ] || return 1
  case "${real}" in
    /mnt/[A-Za-z]/?*) ;;
    *) [ "$(head -c 2 "${real}" 2>/dev/null)" = "MZ" ] || return 1 ;;
  esac
  printf '%s' "${real}"
}
for pair in "claude:Claude Code" "codex:Codex" "agy:Antigravity"; do
  tool="${pair%%:*}"
  if real="$(windows_agent_path "${tool}")"; then
    echo "      \`${tool}\` here starts the Windows ${pair#*:} (${real}). Its sessions run on Windows: memory works through wsl.exe, but Lean and footnote gain are off for it. To run it natively in WSL, see WSL.md, Agents inside WSL."
  fi
done

echo "Footnote $("${FOOTNOTE}" --version | awk '{print $NF}') is ready in WSL (${WSL_DISTRO_NAME})."
print_paths
