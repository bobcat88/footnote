#!/usr/bin/env bash
# Register the Footnote Docker daemon with the agents of this user: MCP server and memory hooks.
#
# Detects Claude Code, Codex and Antigravity (also its T3 Code provider folders and $GEMINI_HOME), and points
# each of them at the long-lived Compose daemon of this user:
#     MCP server:   <absolute path of docker> exec -i <container> footnote --db /state/memory.db mcp
#     memory hooks: <absolute path of docker> exec -i <container> footnote hook
# The hooks are the ones `footnote install --memory` writes on a host (same files, events and timeouts).
# - --agents limits the agents to register (claude, codex, antigravity, comma-separated); `none` registers nothing.
#   Every detected agent is registered when it is left out. The entry for any other MCP host is printed at the end.
# - The container name comes from --container, else FOOTNOTE_CONTAINER_NAME in the environment, else in the .env next
#   to compose.yaml (the file Docker Compose reads), else `footnote`.
# - An existing entry is left as it is; a Footnote memory hook already there is not doubled. --force replaces it,
#   --remove deletes only entries that invoke Footnote through Docker (native footnote entries are left alone).
# - Claude Code's MCP server goes through `claude mcp add --scope user` (~/.claude.json is never edited here); its hooks
#   live in ~/.claude/settings.json. When --home points elsewhere than $HOME, `claude mcp` is skipped so the real home is
#   never changed. Every edited file is backed up once (<file>.footnote-backup) and replaced atomically; a file that the
#   agent rewrote meanwhile is not overwritten; a JSON file with comments is left to you. JSON needs python3.
# - Nothing goes over the network. --dry-run shows what would change and writes nothing.
# - Anyone who can use this Docker engine can read every memory in the container: see SECURITY.md.
#
# Usage: scripts/docker-agents.sh [--container NAME] [--agents LIST] [--home DIR] [--dry-run] [--force] [--remove]
set -euo pipefail

# KEY's value in the .env next to compose.yaml, read like Docker Compose does for this simple case: the last
# `KEY=value` line wins, quotes are stripped, a ` #` comment after an unquoted value is dropped. Empty when absent.
dotenv_value() {
  local file key="$1" line v value=""
  file="$(cd "$(dirname "$0")/.." && pwd)/.env"
  [ -f "${file}" ] || return 0
  while IFS= read -r line || [ -n "${line}" ]; do
    line="${line%$'\r'}"
    [[ "${line}" =~ ^[[:space:]]*(export[[:space:]]+)?${key}[[:space:]]*=(.*)$ ]] || continue
    v="${BASH_REMATCH[2]}"
    v="${v#"${v%%[![:space:]]*}"}"
    v="${v%"${v##*[![:space:]]}"}"
    if [[ "${v}" =~ ^\"(.*)\"$ ]] || [[ "${v}" =~ ^\'(.*)\'$ ]]; then
      v="${BASH_REMATCH[1]}"
    else
      v="$(printf '%s' "${v}" | sed -E 's/[[:space:]]+#.*$//')"
    fi
    value="${v}"
  done < "${file}"
  printf '%s' "${value}"
}

CONTAINER=""
AGENTS=""
DB=/state/memory.db
NAME=footnote-memory
HOME_DIR="${HOME:-}"
DRY_RUN=0
FORCE=0
REMOVE=0

usage() { sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'; }
while [ $# -gt 0 ]; do
  case "$1" in
    --container) CONTAINER="${2:?--container needs a value}"; shift 2 ;;
    --agents) AGENTS="${2:?--agents needs a value}"; shift 2 ;;
    --home) HOME_DIR="${2:?--home needs a value}"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    --force) FORCE=1; shift ;;
    --remove) REMOVE=1; shift ;;
    -h | --help) usage; exit 0 ;;
    *) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

die() { echo "docker-agents: $*" >&2; exit 1; }
CONTAINER="${CONTAINER:-${FOOTNOTE_CONTAINER_NAME:-}}"
CONTAINER="${CONTAINER:-$(dotenv_value FOOTNOTE_CONTAINER_NAME)}"
CONTAINER="${CONTAINER:-footnote}"
WANTED=()
IFS=', ' read -r -a WANTED <<< "${AGENTS}"
for a in ${WANTED[@]+"${WANTED[@]}"}; do
  case "${a}" in claude | codex | antigravity | none) ;; *) die "unknown agent '${a}' in --agents (use claude, codex, antigravity or none)" ;; esac
done
case " ${WANTED[*]:-} " in *" none "*) [ "${#WANTED[@]}" = 1 ] || die "--agents none cannot be combined with other agents" ;; esac
# True when --agents was left out (every detected agent) or names this agent.
wanted() { [ "${#WANTED[@]}" = 0 ] || case " ${WANTED[*]} " in *" $1 "*) true ;; *) false ;; esac; }
# Values end up in JSON, TOML and command lines: accept only what Docker accepts, nothing to escape.
[[ "${CONTAINER}" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$ ]] || die "invalid container name '${CONTAINER}'"
[ "${FORCE}${REMOVE}" != "11" ] || die "--force and --remove cannot be combined"
[ -d "${HOME_DIR}" ] || die "home folder not found: '${HOME_DIR}'"

RESOLVED_HOME="$(cd "${HOME_DIR}" && pwd -P)"
REAL_HOME=""
if [ -n "${HOME:-}" ] && [ -d "${HOME}" ]; then
  REAL_HOME="$(cd "${HOME}" && pwd -P)"
fi
CUSTOM_HOME=0
if [ "${RESOLVED_HOME}" != "${REAL_HOME}" ]; then
  CUSTOM_HOME=1
fi

DOCKER="$(command -v docker || true)"
[ -n "${DOCKER}" ] || [ "${REMOVE}" = 1 ] || die "docker is not on PATH: install Docker Engine (or Docker Desktop) first"
if command -v cygpath >/dev/null 2>&1; then
  # Git Bash: keep MSYS from rewriting container paths (/state/...) passed to Windows programs, and register a
  # Windows path with forward slashes.
  export MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*'
  if [ -n "${DOCKER}" ] && [ -f "${DOCKER}.exe" ]; then DOCKER="${DOCKER}.exe"; fi
  if [ -n "${DOCKER}" ]; then DOCKER="$(cygpath -m "${DOCKER}")"; fi
fi
# GUI agents do not inherit the shell PATH: register the absolute path.
DOCKER="${DOCKER:-docker}"
case "${DOCKER}" in *'"'* | *$'\n'* | *$'\r'* | *\\*) die "unsupported characters in the docker path: ${DOCKER}" ;; esac
MCP_ARGS=(exec -i "${CONTAINER}" footnote --db "${DB}" mcp)
# Agents run a hook command through a shell: quote the path only when it has a space.
case "${DOCKER}" in *' '*) HOOK_EXE="\"${DOCKER}\"" ;; *) HOOK_EXE="${DOCKER}" ;; esac
HOOK_COMMAND="${HOOK_EXE} exec -i ${CONTAINER} footnote hook"

RESULTS=()
result() { # agent target status
  local status="$3"
  if [ "${DRY_RUN}" = 1 ]; then
    case "${status}" in registered* | replaced* | removed*) status="${status} (dry run)" ;; esac
  fi
  RESULTS+=("$1|$2|${status}")
}

# (modified time, length): notices an agent that rewrites its file while this script works on it.
file_stamp() {
  if [ -f "$1" ]; then
    stat -c '%Y.%s' "$1" 2>/dev/null || stat -f '%m.%z' "$1"
  fi
}

replace_file() { # path tmp stamp
  local path="$1" tmp="$2" stamp="$3"
  if [ "$(file_stamp "${path}")" != "${stamp}" ]; then
    rm -f -- "${tmp}"
    die "${path} changed while it was being updated (the agent is probably running): close it and run this again"
  fi
  if [ -f "${path}" ] && [ ! -e "${path}.footnote-backup" ]; then cp -p -- "${path}" "${path}.footnote-backup"; fi
  mv -f -- "${tmp}" "${path}"
}

# One JSON edit (python3): mode `mcp` (mcpServers.<NAME>), `hooks` (Claude-format event hooks) or `agy`
# (Antigravity's named entry). Prints the status.
json_edit() { # agent path mode [format]
  local agent="$1" path="$2" mode="$3" format="${4:-claude}" status label="${3}"
  if [ "${label}" = "agy" ]; then label="hooks"; fi
  # A real interpreter, not the Microsoft Store stub that only prints a hint.
  if ! python3 -c 'import json' >/dev/null 2>&1; then
    result "${agent}" "${path}" "skipped: python3 is needed to edit JSON; add the ${label} entry yourself (DOCKER.md)"
    return
  fi
  status="$(FOOTNOTE_AGENTS_PATH="${path}" FOOTNOTE_AGENTS_MODE="${mode}" FOOTNOTE_AGENTS_FORMAT="${format}" \
    FOOTNOTE_AGENTS_NAME="${NAME}" FOOTNOTE_AGENTS_DOCKER="${DOCKER}" FOOTNOTE_AGENTS_HOOK="${HOOK_COMMAND}" \
    FOOTNOTE_AGENTS_DRY="${DRY_RUN}" FOOTNOTE_AGENTS_FORCE="${FORCE}" FOOTNOTE_AGENTS_REMOVE="${REMOVE}" \
    python3 - "${MCP_ARGS[@]}" <<'PY'
import json, os, re, sys, tempfile

env = os.environ
path, mode, fmt, name = env["FOOTNOTE_AGENTS_PATH"], env["FOOTNOTE_AGENTS_MODE"], env["FOOTNOTE_AGENTS_FORMAT"], env["FOOTNOTE_AGENTS_NAME"]
docker, hook = env["FOOTNOTE_AGENTS_DOCKER"], env["FOOTNOTE_AGENTS_HOOK"]
dry, force, remove = (env[k] == "1" for k in ("FOOTNOTE_AGENTS_DRY", "FOOTNOTE_AGENTS_FORCE", "FOOTNOTE_AGENTS_REMOVE"))
mcp_args = sys.argv[1:]
CLAUDE_EVENTS = {"SessionStart": 15, "UserPromptSubmit": 10, "Stop": 5}
CONTAINER_FOOTNOTE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.-]* footnote$")

def stamp():
    try:
        st = os.stat(path)
        return (st.st_mtime_ns, st.st_size)
    except FileNotFoundError:
        return None

def is_docker_exe(exe):
    leaf = str(exe).strip().strip("'\"").replace("\\", "/").rsplit("/", 1)[-1].lower()
    return leaf in ("docker", "docker.exe")

def is_docker_hook(command):
    c = command.strip()
    if not c.endswith(" hook") or " exec -i " not in c:
        return False
    exe, rest = c[:-5].split(" exec -i ", 1)
    return is_docker_exe(exe) and bool(CONTAINER_FOOTNOTE.match(rest))

def is_docker_mcp(entry):
    if not isinstance(entry, dict):
        return False
    args = entry.get("args")
    return (
        is_docker_exe(entry.get("command", ""))
        and isinstance(args, list)
        and len(args) >= 2
        and args[0] == "exec"
        and args[1] == "-i"
    )

def is_docker_agy_hooks(entry):
    if not isinstance(entry, dict) or not entry:
        return False
    saw = False
    for handlers in entry.values():
        if not isinstance(handlers, list):
            return False
        for h in handlers:
            if not isinstance(h, dict):
                return False
            cmd = h.get("command")
            if not isinstance(cmd, str) or not is_docker_hook(cmd):
                return False
            saw = True
    return saw

def memory_hook(command):
    # This script's `docker exec ... footnote hook`, the native `footnote hook`, or the Python hook it replaced.
    c = command.strip()
    if "memory_hook.py" in c or is_docker_hook(c):
        return True
    if not c.endswith(" hook"):
        return False
    exe = c[:-5].strip().strip("'\"").replace("\\", "/")
    return exe.rsplit("/", 1)[-1].lower() in ("footnote", "footnote.exe")

def has_comment(text):
    # A `//` or `/*` comment outside a JSON string. A glob inside a string, such as a permission "Read(src/**)" in
    # Claude Code's settings.json, is not a comment.
    in_string = escaped = False
    for i, ch in enumerate(text):
        if in_string:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_string = False
        elif ch == '"':
            in_string = True
        elif ch == "/" and text[i + 1 : i + 2] in ("/", "*"):
            return True
    return False

def done(status, root=None):
    if root is not None and not dry:
        folder = os.path.dirname(path) or "."
        os.makedirs(folder, exist_ok=True)
        fd, tmp = tempfile.mkstemp(dir=folder, prefix=".footnote-", suffix=".tmp")
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(json.dumps(root, indent=2, ensure_ascii=False) + "\n")
        if stamp() != before:
            os.unlink(tmp)
            sys.exit(f"{path} changed while it was being updated (the agent is probably running): close it and run this again")
        if before:
            mode_bits = os.stat(path).st_mode & 0o777
            backup = path + ".footnote-backup"
            if not os.path.exists(backup):
                # Create the backup at 0600 first, then match the original file's permissions before placing it.
                bfd, btmp = tempfile.mkstemp(dir=folder, prefix=".footnote-bak-", suffix=".tmp")
                try:
                    with open(path, "rb") as src, os.fdopen(bfd, "wb") as dst:
                        dst.write(src.read())
                    os.chmod(btmp, mode_bits)
                    os.replace(btmp, backup)
                except BaseException:
                    if os.path.exists(btmp):
                        os.unlink(btmp)
                    raise
            os.chmod(tmp, mode_bits)
        os.replace(tmp, path)
    print(status)
    sys.exit(0)

before = stamp()
raw = open(path, encoding="utf-8").read() if before else ""
if raw.strip():
    # Rewriting would drop comments: leave such a file to the user.
    if has_comment(raw):
        what = "hooks" if mode == "agy" else mode
        done(f"skipped: the file has comments; add the {what} entry yourself (DOCKER.md)")
    try:
        root = json.loads(raw)
    except ValueError as e:
        sys.exit(f"{path} is not valid JSON: {e}")
    if not isinstance(root, dict):
        sys.exit(f"{path} does not hold a JSON object")
else:
    root = {}

if mode == "mcp":
    servers = root.get("mcpServers")
    if servers is not None and not isinstance(servers, dict):
        sys.exit(f"{path}: mcpServers is not an object")
    present = servers is not None and name in servers
    if remove:
        if not present:
            done("mcp: not registered")
        if not is_docker_mcp(servers[name]):
            done("mcp: left alone (not a Docker entry)")
        del servers[name]
        done("removed (mcp)", root)
    if present and not force:
        done("mcp: already registered (--force replaces it)")
    if servers is None:
        servers = root["mcpServers"] = {}
    servers[name] = {"command": docker, "args": mcp_args}
    done(("replaced" if present else "registered") + " (mcp)", root)

if mode == "agy":
    handler = lambda t: [{"type": "command", "command": hook, "timeout": t}]
    desired = {"SessionStart": handler(15), "PreInvocation": handler(10), "Stop": handler(5)}
    current = root.get(name)
    if remove:
        if current is None:
            done("hooks: not registered")
        if not is_docker_agy_hooks(current):
            done("hooks: left alone (not a Docker entry)")
        del root[name]
        done("removed (hooks)", root)
    if current == desired:
        done("hooks: already registered")
    if current is not None and not force:
        done(f'hooks: a "{name}" entry is already there (--force replaces it)')
    root[name] = desired
    done(("replaced" if current is not None else "registered") + " (hooks: SessionStart, PreInvocation, Stop)", root)

# mode == "hooks"
events = CLAUDE_EVENTS
hooks = root.get("hooks")
if hooks is not None and not isinstance(hooks, dict):
    sys.exit(f"{path}: hooks is not an object")
if hooks is None:
    if remove:
        done("hooks: not registered")
    hooks = root["hooks"] = {}

def event_groups(ev):
    val = hooks.get(ev)
    if val is None:
        return []
    if not isinstance(val, list):
        sys.exit(f"{path}: hooks.{ev} is not an array")
    for g in val:
        if not isinstance(g, dict):
            sys.exit(f"{path}: hooks.{ev} contains a non-object group")
        inner = g.get("hooks")
        if inner is not None and not isinstance(inner, list):
            sys.exit(f"{path}: hooks.{ev} group hooks is not an array")
    return val

other = sum(
    1 for ev in events for g in event_groups(ev) for h in (g.get("hooks") or [])
    if isinstance(h, dict) and memory_hook(str(h.get("command", ""))) and h.get("command") != hook
)
if other and not force and not remove:
    done("hooks: another Footnote memory hook is registered (--force replaces it)")
changed = added = found_non_docker = False
for ev, timeout in events.items():
    kept_groups, found = [], False
    for g in event_groups(ev):
        inner = [h for h in (g.get("hooks") or []) if isinstance(h, dict)]
        kept = []
        for h in inner:
            cmd = str(h.get("command", ""))
            if memory_hook(cmd):
                if remove:
                    if is_docker_hook(cmd):
                        changed = True
                        continue
                    found_non_docker = True
                elif cmd != hook:
                    h["command"] = hook
                    changed = True
                found = True
            kept.append(h)
        if inner and not kept:
            continue  # every hook of this group was ours: drop the group
        g["hooks"] = kept
        kept_groups.append(g)
    if not found and not remove:
        entry = {"type": "command", "command": hook, "timeout": timeout}
        kept_groups.append({"hooks": [entry]})
        changed = added = True
    if kept_groups:
        hooks[ev] = kept_groups
    else:
        hooks.pop(ev, None)
if not changed:
    if remove:
        done("hooks: left alone (not a Docker entry)" if found_non_docker else "hooks: not registered")
    done("hooks: already registered")
status = "removed" if remove else ("registered" if added and not other else "replaced")
done(f"{status} (hooks: {', '.join(events)})", root)
PY
)" || die "${agent}: ${path} was not changed"
  result "${agent}" "${path}" "${status}"
}

# True when `[mcp_servers.<NAME>]` in Codex's config.toml runs docker / docker.exe with args starting `exec -i`.
codex_entry_is_docker() { # path
  awk -v name="${NAME}" -v sq="'" '
    {
      if (done) next
      t = $0; sub(/^[ \t]+/, "", t); sub(/[ \t\r]+$/, "", t)
      if (!in_sec) {
        if (t == "[mcp_servers." name "]" || t == "[mcp_servers.\"" name "\"]") { in_sec = 1 }
        next
      }
      if (t ~ /^\[/) { done = 1; next }
      if (t ~ /^command[ \t]*=/) {
        v = t; sub(/^command[ \t]*=[ \t]*/, "", v)
        if (substr(v, 1, 1) == "\"") {
          v = substr(v, 2)
          sub(/".*$/, "", v)
          gsub(/\\\\/, "/", v)
        } else if (substr(v, 1, 1) == sq) {
          v = substr(v, 2)
          idx = index(v, sq)
          if (idx > 0) v = substr(v, 1, idx - 1)
        } else { next }
        gsub(/\\/, "/", v)
        n = split(v, p, "/")
        leaf = tolower(p[n])
        if (leaf == "docker" || leaf == "docker.exe") cmd_ok = 1
      }
      if (in_args || t ~ /^args[ \t]*=/) {
        args_buf = args_buf " " t
        if (index(args_buf, "]") > 0) { in_args = 0 } else { in_args = 1 }
      }
    }
    END {
      gsub(sq, "\"", args_buf)
      if (cmd_ok && args_buf ~ /args[ \t]*=[ \t]*\[[ \t]*"exec"[ \t]*,[ \t]*"-i"[ \t]*(,|\])/) exit 0
      exit 1
    }
  ' "$1"
}

# `[mcp_servers.<NAME>]` in Codex's config.toml (with its subtables, such as `.env`).
codex_server() { # path
  local path="$1" stamp present=0 status tmp
  stamp="$(file_stamp "${path}")"
  if [ -f "${path}" ] && grep -Eq "^[[:space:]]*\[mcp_servers\.(${NAME}|\"${NAME}\")\][[:space:]]*$" "${path}"; then
    present=1
  fi
  if [ "${REMOVE}" = 1 ] && [ "${present}" = 0 ]; then result codex "${path}" "mcp: not registered"; return; fi
  if [ "${REMOVE}" = 1 ] && ! codex_entry_is_docker "${path}"; then
    result codex "${path}" "mcp: left alone (not a Docker entry)"
    return
  fi
  if [ "${present}" = 1 ] && [ "${FORCE}" = 0 ] && [ "${REMOVE}" = 0 ]; then
    result codex "${path}" "mcp: already registered (--force replaces it)"
    return
  fi
  if [ "${REMOVE}" = 1 ]; then status=removed; elif [ "${present}" = 1 ]; then status=replaced; else status=registered; fi
  if [ "${DRY_RUN}" = 0 ]; then
    mkdir -p -- "$(dirname -- "${path}")"
    tmp="$(mktemp "${path}.footnote-XXXXXX")"
    if [ -f "${path}" ]; then
      awk -v name="${NAME}" '
        { t = $0; sub(/^[ \t]+/, "", t); sub(/[ \t\r]+$/, "", t) }
        t == "[mcp_servers." name "]" || t == "[mcp_servers.\"" name "\"]" { skip = 1; next }
        skip && t ~ /^\[/ && index(t, "[mcp_servers." name ".") != 1 && index(t, "[mcp_servers.\"" name "\".") != 1 { skip = 0 }
        !skip { print }
      ' "${path}" | awk '{ lines[NR] = $0 } END { n = NR; while (n > 0 && lines[n] ~ /^[ \t\r]*$/) n--; for (i = 1; i <= n; i++) print lines[i] }' >"${tmp}"
      chmod --reference="${path}" "${tmp}" 2>/dev/null || true
    fi
    if [ "${REMOVE}" = 0 ]; then
      local quoted="" a
      for a in "${MCP_ARGS[@]}"; do quoted="${quoted:+${quoted}, }\"${a}\""; done
      {
        [ -s "${tmp}" ] && echo
        echo "[mcp_servers.${NAME}]"
        echo "command = \"${DOCKER}\""
        echo "args = [${quoted}]"
      } >>"${tmp}"
    fi
    replace_file "${path}" "${tmp}" "${stamp}"
  fi
  result codex "${path}" "${status} (mcp)"
}

# Parse `claude mcp get <NAME>` output: prints "<is_docker_user>|<scope_is_user>" (0 or 1 each).
claude_entry_info() { # get_output
  printf '%s\n' "$1" | awk -v esc="$(printf '\033')" -v sq="'" '
    {
      line = $0
      gsub(esc "\\[[0-9;]*[A-Za-z]", "", line)
      sub(/^[ \t]+/, "", line); sub(/[ \t\r]+$/, "", line)
      if (line ~ /^[Cc]ommand:[ \t]*/) {
        v = line; sub(/^[Cc]ommand:[ \t]*/, "", v)
        gsub("^[\"" sq "]|[\"" sq "]$", "", v)
        gsub(/\\/, "/", v)
        n = split(v, p, "/")
        leaf = tolower(p[n])
        if (leaf == "docker" || leaf == "docker.exe") cmd_ok = 1
      } else if (line ~ /^[Aa]rgs:[ \t]*/) {
        v = line; sub(/^[Aa]rgs:[ \t]*/, "", v)
        if (v ~ /^exec[ \t]+-i([ \t]|$)/) args_ok = 1
      } else if (line ~ /^[Ss]cope:[ \t]*/) {
        has_scope = 1
        if (tolower(line) ~ /user/) scope_user = 1
      }
    }
    END {
      s = (!has_scope || scope_user) ? 1 : 0
      d = (cmd_ok && args_ok && s) ? 1 : 0
      printf "%d|%d\n", d, s
    }
  '
}

# Claude Code's MCP server: its own command keeps ~/.claude.json consistent (Claude Code rewrites that file while it runs).
claude_server() {
  local target="claude mcp (user scope)" present=0 status get_out="" info is_docker=0 scope_user=1
  if [ "${CUSTOM_HOME}" = 1 ]; then
    result claude-code "${target}" "skipped: --home cannot guarantee 'claude mcp' stays inside ${HOME_DIR}; run against the real home or by hand (DOCKER.md)"
    return
  fi
  if ! command -v claude >/dev/null 2>&1; then
    result claude-code "${target}" "skipped: the claude command is not on PATH; run: claude mcp add ${NAME} --scope user -- \"${DOCKER}\" ${MCP_ARGS[*]}"
    return
  fi
  if get_out="$(cd "${HOME_DIR}" && claude mcp get "${NAME}" 2>/dev/null)"; then
    present=1
    info="$(claude_entry_info "${get_out}")"
    is_docker="${info%%|*}"
    scope_user="${info##*|}"
  fi
  if [ "${REMOVE}" = 1 ] && [ "${present}" = 0 ]; then result claude-code "${target}" "mcp: not registered"; return; fi
  if [ "${REMOVE}" = 1 ] && [ "${is_docker}" != 1 ]; then
    result claude-code "${target}" "mcp: left alone (not a Docker entry)"
    return
  fi
  if [ "${present}" = 1 ] && [ "${FORCE}" = 0 ] && [ "${REMOVE}" = 0 ]; then
    result claude-code "${target}" "mcp: already registered (--force replaces it)"
    return
  fi
  if [ "${REMOVE}" = 1 ]; then status=removed; elif [ "${present}" = 1 ]; then status=replaced; else status=registered; fi
  if [ "${DRY_RUN}" = 0 ]; then
    if [ "${present}" = 1 ] && [ "${scope_user}" = 1 ]; then
      (cd "${HOME_DIR}" && claude mcp remove --scope user "${NAME}" >/dev/null) || die "claude mcp remove --scope user ${NAME} failed"
    fi
    if [ "${REMOVE}" = 0 ]; then
      (cd "${HOME_DIR}" && claude mcp add --scope user "${NAME}" -- "${DOCKER}" "${MCP_ARGS[@]}" >/dev/null) ||
        die "claude mcp add --scope user ${NAME} failed"
    fi
  fi
  result claude-code "${target}" "${status} (mcp)"
}

# Antigravity config folders, found as `footnote install` finds them: ~/.gemini/config, T3 Code's isolated provider
# folders (~/.t3/userdata/providers/antigravity/<id>/config), and $GEMINI_HOME/config when it is inside the home folder.
# Prints "label|folder" lines.
antigravity_dirs() {
  local g="${HOME_DIR}/.gemini" seen="" d cfg gh
  add() { case "|${seen}|" in *"|$2|"*) ;; *) seen="${seen}|$2"; echo "$1|$2" ;; esac; }
  if [ -e "${g}/config" ] || [ -e "${g}/antigravity" ] || [ -e "${g}/antigravity-cli" ]; then add antigravity "${g}/config"; fi
  if [ -d "${HOME_DIR}/.t3/userdata/providers/antigravity" ]; then
    for d in "${HOME_DIR}/.t3/userdata/providers/antigravity"/*/; do
      [ -d "${d}" ] || continue
      d="${d%/}"
      cfg="${d}/config"
      if [ -d "${cfg}" ] || [ -d "${d}/antigravity-acp" ]; then add "antigravity (t3-code)" "${cfg}"; fi
    done
  fi
  if [ -n "${GEMINI_HOME:-}" ] && [ -d "${GEMINI_HOME}" ]; then
    gh="$(cd "${GEMINI_HOME}" && pwd -P)"
    if [ "${gh}" = "${RESOLVED_HOME}" ] || [[ "${gh}" == "${RESOLVED_HOME}/"* ]]; then
      add "antigravity (GEMINI_HOME)" "${gh}/config"
    fi
  fi
}

if [ "${CUSTOM_HOME}" = 1 ]; then
  CLAUDE_DIR="${HOME_DIR}/.claude"
  CODEX_DIR="${HOME_DIR}/.codex"
else
  CLAUDE_DIR="${CLAUDE_CONFIG_DIR:-${HOME_DIR}/.claude}"
  CODEX_DIR="${CODEX_HOME:-${HOME_DIR}/.codex}"
fi
found=0
if wanted claude && { command -v claude >/dev/null 2>&1 || [ -e "${CLAUDE_DIR}" ]; }; then
  found=1
  claude_server
  json_edit claude-code "${CLAUDE_DIR}/settings.json" hooks claude
fi
if wanted codex && { command -v codex >/dev/null 2>&1 || [ -e "${CODEX_DIR}" ]; }; then
  found=1
  codex_server "${CODEX_DIR}/config.toml"
  json_edit codex "${CODEX_DIR}/hooks.json" hooks claude
fi
if wanted antigravity; then
  while IFS='|' read -r label cfg; do
    [ -n "${cfg}" ] || continue
    found=1
    json_edit "${label}" "${cfg}/mcp_config.json" mcp
    json_edit "${label}" "${cfg}/hooks.json" agy
  done < <(antigravity_dirs)
fi
if [ "${found}" = 0 ]; then
  case " ${WANTED[*]:-} " in
    *" none "*) ;;
    *) echo "docker-agents: no agent found (Claude Code, Codex, Antigravity): nothing registered" >&2 ;;
  esac
fi

if [ "${#RESULTS[@]}" -gt 0 ]; then
  # One line per entry, the status before the path: a long path (T3 Code folders) must not hide the status.
  printf '%s\n' "${RESULTS[@]}" | awk -F'|' '
    { a[NR] = $1; t[NR] = $2; s[NR] = $3; if (length($1) > w) w = length($1) }
    END { f = "%-" w "s %s [%s]\n"; for (i = 1; i <= NR; i++) printf f, a[i], s[i], t[i] }'
fi

if [ "${REMOVE}" = 0 ]; then
  # Any other MCP host: the same server, in the `mcpServers` form most hosts read.
  entry_args=""
  for a in "${MCP_ARGS[@]}"; do entry_args="${entry_args}${entry_args:+,}\"${a}\""; done
  echo
  echo 'Any other MCP host: add this server as "footnote-memory":'
  echo "  {\"command\":\"${DOCKER}\",\"args\":[${entry_args}]}"
  echo "  Memory hook command, for a host with Claude Code-style command hooks: ${HOOK_COMMAND}"
  echo "  Without such hooks, memory still works through the MCP tools (footnote_wake_up, footnote_recall, footnote_remember)."
fi

if [ "${REMOVE}" = 0 ] && [ -n "$(command -v docker || true)" ]; then
  if [ "$(docker inspect -f '{{.State.Running}}' "${CONTAINER}" 2>/dev/null || true)" != "true" ]; then
    echo "docker-agents: container '${CONTAINER}' is not running: start it with 'docker compose up -d' (agents connect to it)" >&2
  else
    reply="$(printf '%s\n%s\n' \
      '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"docker-agents","version":"1"}}}' \
      '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' |
      docker "${MCP_ARGS[@]}" 2>/dev/null | tail -n 1 || true)"
    tools="$(printf '%s' "${reply}" | { grep -o '"inputSchema"' || true; } | wc -l | tr -d ' ')"
    if [ "${tools}" -gt 0 ]; then
      echo "Checked: '${CONTAINER}' answers over MCP with ${tools} tools."
    else
      echo "docker-agents: '${CONTAINER}' is running but did not answer tools/list: check 'docker logs ${CONTAINER}'" >&2
    fi
  fi
fi
if [ "${DRY_RUN}" = 0 ] && printf '%s\n' "${RESULTS[@]:-}" | grep -Eq '\|(registered|replaced|removed)'; then
  echo "Restart each agent to load the change."
fi
