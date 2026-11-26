#requires -Version 5.1
<#
.SYNOPSIS
    Register the Footnote Docker daemon, or Footnote in WSL, with the agents of this user: MCP server and memory hooks.

.DESCRIPTION
    Detects Claude Code, Codex and Antigravity (also its T3 Code provider folders and $GEMINI_HOME), and
    points each of them at the long-lived Compose daemon of this user:

        MCP server:   <absolute path of docker> exec -i <container> footnote --db /state/memory.db mcp
        memory hooks: <absolute path of docker> exec -i <container> footnote hook

    With -Transport wsl (what scripts\wsl-agents.ps1 runs), at Footnote inside WSL 2 instead (WSL.md):

        MCP server:   C:/Windows/System32/wsl.exe -d <distro> -e <wrapper> --db <database> mcp
        memory hooks: C:/Windows/System32/wsl.exe -d <distro> -e /<wrapper> hook

    where <wrapper> is ~/.local/bin/footnote-wsl-env from scripts/wsl-install.sh. The hook path starts with `//`,
    which Git Bash (the shell of Claude Code's hooks on Windows) passes on as `/` instead of rewriting it.

    The hooks are the ones `footnote install --memory` writes on a host (same files, events and timeouts): the memory
    pack at session start, recall on each prompt, and the save request at stop.

    - -Agents limits the agents to register (claude, codex, antigravity, comma-separated); `none` registers nothing.
      Every detected agent is registered when it is left out. The entry for any other MCP host is printed at the end.
    - The container name comes from -Container, else from Docker Compose (`docker compose config`: FOOTNOTE_CONTAINER_NAME
      in the environment or in the .env next to compose.yaml), else `footnote`.

    - An existing entry is left as it is: a Footnote memory hook already there (this script's, or the native
      `footnote hook`) is not doubled. -Force replaces it, -Remove deletes only entries that invoke Footnote through
      Docker, or through WSL with -Transport wsl (other entries are left alone).
    - Claude Code's MCP server goes through its own command (`claude mcp add --scope user`), so ~/.claude.json is never
      edited here; its hooks live in ~/.claude/settings.json. When -HomeDir points elsewhere than the current home,
      `claude mcp` is skipped so the real home is never changed. Every edited file is backed up once
      (<file>.footnote-backup) and replaced atomically. A file that the agent rewrote in the meantime is not overwritten;
      a JSON file with comments is left to you.
    - Nothing goes over the network. -DryRun shows what would change and writes nothing.
    - Anyone who can use this Docker engine can read every memory in the container: see SECURITY.md.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\docker-agents.ps1 -DryRun

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\docker-agents.ps1

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\docker-agents.ps1 -Agents claude,codex
#>
# No positional parameters: through `-File`, `-Agents claude, codex` would otherwise bind `codex` to -Container.
[CmdletBinding(PositionalBinding = $false)]
param(
    [ValidateSet('docker', 'wsl')]
    [string]$Transport = 'docker',
    [string]$Container = '',
    # -Transport wsl: the WSL distribution (default FOOTNOTE_WSL_DISTRO, else Ubuntu).
    [string]$Distro = '',
    [string]$HomeDir = $(if ($env:USERPROFILE) { $env:USERPROFILE } else { $HOME }),
    # A string, not an array: `powershell -File` passes `claude,codex` as one argument.
    [string]$Agents = '',
    [switch]$DryRun,
    [switch]$Force,
    [switch]$Remove
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Name = 'footnote-memory'
$Database = '/state/memory.db'

# Windows PowerShell 5.1 turns a native command's redirected stderr into terminating errors under 'Stop':
# run such commands under 'Continue' and judge them by $LASTEXITCODE.
function Invoke-Native([scriptblock]$Block) {
    $saved = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try { & $Block } finally { $ErrorActionPreference = $saved }
}

# The container name Docker Compose itself uses (FOOTNOTE_CONTAINER_NAME from the environment or the .env next to
# compose.yaml), read from `docker compose config`, so .env is parsed exactly as Compose parses it. '' when Compose
# cannot answer (no .env with FOOTNOTE_WORKSPACES yet, or no Compose v2).
function Get-ComposeContainerName {
    $compose = Join-Path (Split-Path -Parent $PSScriptRoot) 'compose.yaml'
    if (-not (Test-Path -LiteralPath $compose -PathType Leaf)) { return '' }
    if (-not (Get-Command docker -CommandType Application -ErrorAction SilentlyContinue)) { return '' }
    $lines = @(Invoke-Native { & docker compose -f $compose config 2>$null })
    foreach ($line in $lines) {
        if ($line -match '^\s+container_name:\s*"?([A-Za-z0-9][A-Za-z0-9_.-]*)"?\s*$') { return $Matches[1] }
    }
    return ''
}

if (-not $Container -and $Transport -ne 'wsl') { $Container = Get-ComposeContainerName }
if (-not $Container) { $Container = if ($env:FOOTNOTE_CONTAINER_NAME) { $env:FOOTNOTE_CONTAINER_NAME } else { 'footnote' } }

$knownAgents = @('claude', 'codex', 'antigravity')
$wanted = @($Agents -split '[,\s]+' | Where-Object { $_ } | ForEach-Object { $_.ToLowerInvariant() })
foreach ($a in $wanted) {
    if (($knownAgents + 'none') -notcontains $a) { throw "unknown agent '$a' in -Agents (use $($knownAgents -join ', ') or none)" }
}
if ($wanted -contains 'none' -and $wanted.Count -gt 1) { throw "-Agents none cannot be combined with other agents" }
# True when -Agents was left out (every detected agent) or names this agent.
function Test-Wanted([string]$Agent) { return ($wanted.Count -eq 0) -or ($wanted -contains $Agent) }

$wsl = $Transport -eq 'wsl'
# The word in messages such as "left alone (not a Docker entry)".
$kind = if ($wsl) { 'WSL' } else { 'Docker' }
# Values end up in JSON, TOML and command lines: accept only what Docker and WSL accept, nothing to escape.
if ($Container -notmatch '^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$') { throw "invalid container name '$Container'" }
if ($wsl) {
    if (-not $Distro) { $Distro = if ($env:FOOTNOTE_WSL_DISTRO) { $env:FOOTNOTE_WSL_DISTRO } else { 'Ubuntu' } }
    if ($Distro -notmatch '^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$') { throw "invalid WSL distribution name '$Distro'" }
}
if ($Force -and $Remove) { throw '-Force and -Remove cannot be combined' }
if (-not (Test-Path -LiteralPath $HomeDir -PathType Container)) { throw "home folder not found: $HomeDir" }

$resolvedHome = (Resolve-Path -LiteralPath $HomeDir).Path.TrimEnd('\', '/')
$realHome = if ($env:USERPROFILE) { $env:USERPROFILE } else { $HOME }
$resolvedReal = if ($realHome -and (Test-Path -LiteralPath $realHome -PathType Container)) {
    (Resolve-Path -LiteralPath $realHome).Path.TrimEnd('\', '/')
} else { '' }
$customHome = -not $resolvedHome.Equals($resolvedReal, [StringComparison]::OrdinalIgnoreCase)

$dockerCmd = $null
if ($wsl) {
    $wslExe = Join-Path $env:SystemRoot 'System32\wsl.exe'
    # -Remove needs no WSL: the entries it deletes are recognised by their command alone.
    if (-not $Remove -and -not (Test-Path -LiteralPath $wslExe -PathType Leaf)) { throw "WSL is not installed: $wslExe not found" }
    # Forward slashes: no JSON/TOML escaping, and Git Bash leaves a C:/ path alone.
    $launcher = $wslExe -replace '\\', '/'
    # The wrapper and database paths, as scripts/wsl-install.sh writes them (it changes nothing with --print-paths).
    $paths = @{}
    if (-not $Remove) {
        $script = Join-Path $PSScriptRoot 'wsl-install.sh'
        # Whole output first: `Select-Object -First 1` in the pipeline would stop wsl.exe and lose its exit code.
        $answer = @(Invoke-Native { & $wslExe -d $Distro -e wslpath -a -u $script 2>$null })
        $linuxScript = $answer | Select-Object -First 1
        if ($LASTEXITCODE -ne 0 -or -not $linuxScript) { throw "WSL distribution '$Distro' did not answer: check 'wsl -l -v'" }
        foreach ($line in @(Invoke-Native { & $wslExe -d $Distro -e bash $linuxScript.Trim() --print-paths 2>$null })) {
            if ($line -match '^(FOOTNOTE_WSL_ENV|FOOTNOTE_WSL_DB)=(/[A-Za-z0-9._/-]+)$') { $paths[$Matches[1]] = $Matches[2] }
        }
        if (-not $paths['FOOTNOTE_WSL_ENV'] -or -not $paths['FOOTNOTE_WSL_DB']) { throw "could not read the Footnote paths in WSL '$Distro'" }
    }
    $wrapper = $paths['FOOTNOTE_WSL_ENV']
    $mcpArgs = @('-d', $Distro, '-e', $wrapper, '--db', $paths['FOOTNOTE_WSL_DB'], 'mcp')
    $hookCommand = "$launcher -d $Distro -e /$wrapper hook"
} else {
    $dockerCmd = Get-Command docker -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $dockerCmd -and -not $Remove) { throw 'docker is not on PATH: install Docker Desktop (or Docker Engine) first' }
    # GUI agents do not inherit the shell PATH: register the absolute path, with forward slashes (no JSON/TOML escaping).
    $launcher = if ($dockerCmd) { $dockerCmd.Source -replace '\\', '/' } else { 'docker' }
    if ($launcher -match '["\r\n]') { throw "unsupported characters in the docker path: $launcher" }
    $mcpArgs = @('exec', '-i', $Container, 'footnote', '--db', $Database, 'mcp')
    # Agents run a hook command through a shell (bash for Claude Code on Windows): quote the path only when it has a space.
    $hookExe = if ($launcher.Contains(' ')) { "`"$launcher`"" } else { $launcher }
    $hookCommand = "$hookExe exec -i $Container footnote hook"
}
$claudeEvents = [ordered]@{ SessionStart = 15; UserPromptSubmit = 10; Stop = 5 }
$utf8 = New-Object System.Text.UTF8Encoding $false
$results = New-Object System.Collections.Generic.List[object]

function Add-Result([string]$Agent, [string]$Target, [string]$Status) {
    $s = if ($DryRun -and $Status -match '^(registered|replaced|removed)') { "$Status (dry run)" } else { $Status }
    $results.Add([pscustomobject]@{ Agent = $Agent; Target = $Target; Status = $s })
}

function Get-FileText([string]$Path) {
    if (Test-Path -LiteralPath $Path -PathType Leaf) { return [IO.File]::ReadAllText($Path) }
    return $null
}

# (modified time, length): notices an agent that rewrites its file while this script works on it.
function Get-FileStamp([string]$Path) {
    if (Test-Path -LiteralPath $Path -PathType Leaf) {
        $item = Get-Item -LiteralPath $Path
        return "$($item.LastWriteTimeUtc.Ticks):$($item.Length)"
    }
    return ''
}

function Set-FileAtomically([string]$Path, [string]$Text, [string]$Stamp) {
    if ((Get-FileStamp $Path) -ne $Stamp) {
        throw "$Path changed while it was being updated (the agent is probably running): close it and run this again"
    }
    $dir = Split-Path -Parent $Path
    if ($dir -and -not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }
    $tmp = "$Path.footnote-tmp"
    [IO.File]::WriteAllText($tmp, $Text, $utf8)
    if (Test-Path -LiteralPath $Path -PathType Leaf) {
        $backup = "$Path.footnote-backup"
        if (-not (Test-Path -LiteralPath $backup)) { Copy-Item -LiteralPath $Path -Destination $backup }
        # [NullString]: a plain $null would reach .NET as "" (an invalid backup path).
        [IO.File]::Replace($tmp, $Path, [NullString]::Value)
    } else {
        [IO.File]::Move($tmp, $Path)
    }
}

# True when the text has a `//` or `/*` comment outside a JSON string. A glob inside a string, such as a permission
# "Read(src/**)" in Claude Code's settings.json, is not a comment.
function Test-JsonComment([string]$Text) {
    $inString = $false
    for ($i = 0; $i -lt $Text.Length - 1; $i++) {
        $c = $Text[$i]
        if ($inString) {
            if ($c -eq [char]'\') { $i++ } elseif ($c -eq [char]'"') { $inString = $false }
        } elseif ($c -eq [char]'"') {
            $inString = $true
        } elseif ($c -eq [char]'/' -and ($Text[$i + 1] -eq [char]'/' -or $Text[$i + 1] -eq [char]'*')) {
            return $true
        }
    }
    return $false
}

# The JSON object of a settings file ({} when missing or empty), or $null when the file is left to the user (comments).
function Read-JsonObject([string]$Agent, [string]$Path, [string]$What) {
    $raw = Get-FileText $Path
    if ($null -eq $raw -or $raw.Trim() -eq '') { return (New-Object PSObject) }
    # Rewriting would drop comments: leave such a file to the user.
    if (Test-JsonComment $raw) {
        Add-Result $Agent $Path "skipped: the file has comments; add the $What yourself (DOCKER.md)"
        return $null
    }
    $convert = @{ InputObject = $raw }
    if ((Get-Command ConvertFrom-Json).Parameters.ContainsKey('DateKind')) { $convert.DateKind = 'String' }
    try { $root = ConvertFrom-Json @convert } catch { throw "$Path is not valid JSON: $($_.Exception.Message)" }
    # In Windows PowerShell 5.1, ConvertFrom-Json unrolls a top-level 1-element array `[{}]` into `{}`: check `{` too.
    if (-not $raw.TrimStart().StartsWith('{') -or $root -isnot [System.Management.Automation.PSCustomObject]) {
        throw "$Path does not hold a JSON object"
    }
    return $root
}

function Write-JsonObject([string]$Path, [object]$Root, [string]$Stamp) {
    if (-not $DryRun) { Set-FileAtomically $Path ((ConvertTo-Json -InputObject $Root -Depth 100) + "`n") $Stamp }
}

# A property's value ($null when absent). The unary comma stops PowerShell's pipeline from unrolling empty and
# 1-element JSON arrays into `$null` / their lone element (Windows PowerShell 5.1 and PowerShell 7 alike).
# Callers receive the real `[System.Array]` directly and must not wrap the call in `@(...)` (which would nest it).
function Get-JsonField([object]$Obj, [string]$Field) {
    $p = $Obj.PSObject.Properties[$Field]
    if ($p) { return ,$p.Value }
    return $null
}

function Set-JsonField([object]$Obj, [string]$Field, [object]$Value) {
    if ($Obj.PSObject.Properties[$Field]) { $Obj.$Field = $Value }
    else { $Obj | Add-Member -NotePropertyName $Field -NotePropertyValue $Value }
}

function Test-ExeLeaf([string]$Exe, [string]$Leaf) {
    if ([string]::IsNullOrWhiteSpace($Exe)) { return $false }
    $l = (($Exe.Trim().Trim('"', "'") -replace '\\', '/') -split '/')[-1]
    return ($l -ieq $Leaf -or $l -ieq "$Leaf.exe")
}
function Test-DockerExe([string]$Exe) { return Test-ExeLeaf $Exe 'docker' }

function Test-DockerHook([string]$Command) {
    $c = $Command.Trim()
    if (-not $c.EndsWith(' hook')) { return $false }
    $prefix = $c.Substring(0, $c.Length - 5)
    $idx = $prefix.IndexOf(' exec -i ')
    if ($idx -lt 0) { return $false }
    $dockerPart = $prefix.Substring(0, $idx)
    $rest = $prefix.Substring($idx + 9)
    return (Test-DockerExe $dockerPart) -and ($rest -match '^[A-Za-z0-9][A-Za-z0-9_.-]* footnote$')
}

# `<path>wsl.exe [options] -e|-- /…/footnote-wsl-env hook`: this script's WSL hook, the `--` form of the earlier
# scripts\wsl-agents.ps1, or one written by hand (other wsl.exe options, a quoted wrapper path).
function Test-WslHook([string]$Command) {
    $c = $Command.Trim()
    if ($c -notmatch '^("[^"]+"|\S+)(?:\s+\S+)*?\s+(?:-e|--exec|--)\s+("[^"]*/footnote-wsl-env"|/*\S*/footnote-wsl-env)\s+hook$') { return $false }
    return Test-ExeLeaf $Matches[1] 'wsl'
}

# A hook this run registers or removes: Docker's, or WSL's with -Transport wsl.
function Test-OwnHook([string]$Command) { if ($wsl) { return Test-WslHook $Command } else { return Test-DockerHook $Command } }

# An MCP entry this run registers or removes: `docker exec -i …`, or `wsl.exe … footnote-wsl-env …` with -Transport wsl.
function Test-OwnMcpEntry([object]$Entry) {
    if ($null -eq $Entry -or $Entry -isnot [System.Management.Automation.PSCustomObject]) { return $false }
    $cmd = Get-JsonField $Entry 'command'
    $rawArgs = Get-JsonField $Entry 'args'
    if ($cmd -isnot [string] -or $null -eq $rawArgs -or $rawArgs -isnot [System.Array]) { return $false }
    if ($wsl) { return (Test-ExeLeaf $cmd 'wsl') -and (@($rawArgs | Where-Object { "$_" -like '*/footnote-wsl-env' }).Count -gt 0) }
    return (Test-DockerExe $cmd) -and $rawArgs.Count -ge 2 -and $rawArgs[0] -ceq 'exec' -and $rawArgs[1] -ceq '-i'
}

function Test-OwnAgyHooks([object]$Entry) {
    if ($null -eq $Entry -or $Entry -isnot [System.Management.Automation.PSCustomObject]) { return $false }
    $props = @($Entry.PSObject.Properties)
    if ($props.Count -eq 0) { return $false }
    $saw = $false
    foreach ($p in $props) {
        if ($null -eq $p.Value -or $p.Value -isnot [System.Array]) { return $false }
        foreach ($h in $p.Value) {
            if ($null -eq $h -or $h -isnot [System.Management.Automation.PSCustomObject]) { return $false }
            $cmd = Get-JsonField $h 'command'
            if ($cmd -isnot [string] -or -not (Test-OwnHook $cmd)) { return $false }
            $saw = $true
        }
    }
    return $saw
}

# A Footnote memory hook: this script's Docker or WSL hook, the native `footnote hook`, or the Python hook it replaced
# (the same rule as `footnote install`), so a Docker, WSL or native hook is never doubled by another one.
function Test-MemoryHook([string]$Command) {
    $c = $Command.Trim()
    if ($c.Contains('memory_hook.py') -or (Test-DockerHook $c) -or (Test-WslHook $c)) { return $true }
    if (-not $c.EndsWith(' hook')) { return $false }
    $exe = ($c.Substring(0, $c.Length - 5).Trim().Trim('"', "'") -replace '\\', '/')
    $leaf = ($exe -split '/')[-1]
    return ($leaf -ieq 'footnote' -or $leaf -ieq 'footnote.exe')
}

function Get-EventGroups([object]$Hooks, [string]$Event, [string]$Path) {
    $val = Get-JsonField $Hooks $Event
    if ($null -eq $val) { return ,@() }
    if ($val -isnot [System.Array]) { throw "$Path`: hooks.$Event is not an array" }
    foreach ($g in $val) {
        if ($null -eq $g -or $g -isnot [System.Management.Automation.PSCustomObject]) {
            throw "$Path`: hooks.$Event contains a non-object group"
        }
        $inner = Get-JsonField $g 'hooks'
        if ($null -ne $inner -and $inner -isnot [System.Array]) {
            throw "$Path`: hooks.$Event group hooks is not an array"
        }
    }
    return ,$val
}

# `mcpServers.<Name>` in a JSON settings file (Antigravity).
function Set-JsonServer([string]$Agent, [string]$Path) {
    $stamp = Get-FileStamp $Path
    $root = Read-JsonObject $Agent $Path "`"$Name`" entry under mcpServers"
    if ($null -eq $root) { return }
    $servers = Get-JsonField $root 'mcpServers'
    if ($null -ne $servers -and $servers -isnot [System.Management.Automation.PSCustomObject]) {
        throw "$Path`: mcpServers is not an object"
    }
    $present = $null -ne $servers -and $null -ne $servers.PSObject.Properties[$Name]
    if ($Remove) {
        if (-not $present) { Add-Result $Agent $Path 'mcp: not registered'; return }
        if (-not (Test-OwnMcpEntry (Get-JsonField $servers $Name))) {
            Add-Result $Agent $Path "mcp: left alone (not a $kind entry)"
            return
        }
        $servers.PSObject.Properties.Remove($Name)
        $status = 'removed'
    } else {
        if ($present -and -not $Force) { Add-Result $Agent $Path 'mcp: already registered (-Force replaces it)'; return }
        if ($null -eq $servers) {
            $servers = New-Object PSObject
            Set-JsonField $root 'mcpServers' $servers
        }
        if ($present) { $servers.PSObject.Properties.Remove($Name) }
        $servers | Add-Member -NotePropertyName $Name -NotePropertyValue ([pscustomobject][ordered]@{ command = $launcher; args = $mcpArgs })
        $status = if ($present) { 'replaced' } else { 'registered' }
    }
    Write-JsonObject $Path $root $stamp
    Add-Result $Agent $Path "$status (mcp)"
}

# The memory hook in each listed event of a Claude-format `hooks` object (Claude Code, Codex).
function Set-EventHooks([string]$Agent, [string]$Path, [System.Collections.IDictionary]$Events) {
    $stamp = Get-FileStamp $Path
    $root = Read-JsonObject $Agent $Path 'memory hooks'
    if ($null -eq $root) { return }
    $hooks = Get-JsonField $root 'hooks'
    if ($null -ne $hooks -and $hooks -isnot [System.Management.Automation.PSCustomObject]) { throw "$Path`: hooks is not an object" }
    if ($null -eq $hooks) {
        if ($Remove) { Add-Result $Agent $Path 'hooks: not registered'; return }
        $hooks = New-Object PSObject
        Set-JsonField $root 'hooks' $hooks
    }
    $other = 0
    foreach ($event in $Events.Keys) {
        foreach ($group in (Get-EventGroups $hooks $event $Path)) {
            $inner = Get-JsonField $group 'hooks'
            if ($null -eq $inner) { $inner = @() }
            foreach ($h in $inner) {
                if ($null -eq $h) { continue }
                $rawCmd = Get-JsonField $h 'command'
                $cmd = if ($rawCmd -is [string]) { $rawCmd } else { '' }
                if ((Test-MemoryHook $cmd) -and $cmd -cne $hookCommand) { $other++ }
            }
        }
    }
    if ($other -gt 0 -and -not $Force -and -not $Remove) {
        Add-Result $Agent $Path 'hooks: another Footnote memory hook is registered (-Force replaces it)'
        return
    }
    $changed = $false
    $added = $false
    $foundOther = $false
    foreach ($event in $Events.Keys) {
        $groups = New-Object System.Collections.ArrayList
        $found = $false
        foreach ($group in (Get-EventGroups $hooks $event $Path)) {
            $inner = Get-JsonField $group 'hooks'
            if ($null -eq $inner) { $inner = @() }
            $kept = New-Object System.Collections.ArrayList
            foreach ($h in $inner) {
                if ($null -eq $h) { continue }
                $rawCmd = Get-JsonField $h 'command'
                $cmd = if ($rawCmd -is [string]) { $rawCmd } else { '' }
                if (Test-MemoryHook $cmd) {
                    if ($Remove) {
                        if (Test-OwnHook $cmd) { $changed = $true; continue }
                        $foundOther = $true
                    } elseif ($cmd -cne $hookCommand) {
                        Set-JsonField $h 'command' $hookCommand
                        $changed = $true
                    }
                    $found = $true
                }
                [void]$kept.Add($h)
            }
            if ($kept.Count -eq 0 -and $inner.Count -gt 0) { continue } # every hook of this group was ours: drop the group
            Set-JsonField $group 'hooks' $kept.ToArray()
            [void]$groups.Add($group)
        }
        if (-not $found -and -not $Remove) {
            $hook = [pscustomobject][ordered]@{ type = 'command'; command = $hookCommand; timeout = $Events[$event] }
            $group = [pscustomobject][ordered]@{ hooks = @($hook) }
            [void]$groups.Add($group)
            $changed = $true
            $added = $true
        }
        if ($groups.Count -gt 0) { Set-JsonField $hooks $event $groups.ToArray() }
        elseif ($hooks.PSObject.Properties[$event]) { $hooks.PSObject.Properties.Remove($event) }
    }
    if (-not $changed) {
        if ($Remove) {
            Add-Result $Agent $Path $(if ($foundOther) { "hooks: left alone (not a $kind entry)" } else { 'hooks: not registered' })
        } else {
            Add-Result $Agent $Path 'hooks: already registered'
        }
        return
    }
    Write-JsonObject $Path $root $stamp
    $status = if ($Remove) { 'removed' } elseif ($added -and $other -eq 0) { 'registered' } else { 'replaced' }
    Add-Result $Agent $Path "$status (hooks: $(@($Events.Keys) -join ', '))"
}

# Antigravity's named `"<Name>"` entry in <cfg>/hooks.json (flat handler arrays), the same entry `footnote install` writes.
function Set-AgyHooks([string]$Agent, [string]$Path) {
    $stamp = Get-FileStamp $Path
    $root = Read-JsonObject $Agent $Path "`"$Name`" hook entry"
    if ($null -eq $root) { return }
    $handler = { param($t) , @([pscustomobject][ordered]@{ type = 'command'; command = $hookCommand; timeout = $t }) }
    $desired = [pscustomobject][ordered]@{
        SessionStart = (& $handler 15); PreInvocation = (& $handler 10); Stop = (& $handler 5)
    }
    $current = Get-JsonField $root $Name
    $json = { param($v) ConvertTo-Json -InputObject $v -Depth 20 -Compress }
    if ($Remove) {
        if ($null -eq $current) { Add-Result $Agent $Path 'hooks: not registered'; return }
        if (-not (Test-OwnAgyHooks $current)) {
            Add-Result $Agent $Path "hooks: left alone (not a $kind entry)"
            return
        }
        $root.PSObject.Properties.Remove($Name)
        Write-JsonObject $Path $root $stamp
        Add-Result $Agent $Path 'removed (hooks)'
        return
    }
    if ($null -ne $current -and (& $json $current) -ceq (& $json $desired)) { Add-Result $Agent $Path 'hooks: already registered'; return }
    if ($null -ne $current -and -not $Force) {
        Add-Result $Agent $Path "hooks: a `"$Name`" entry is already there (-Force replaces it)"
        return
    }
    Set-JsonField $root $Name $desired
    Write-JsonObject $Path $root $stamp
    Add-Result $Agent $Path "$(if ($null -ne $current) { 'replaced' } else { 'registered' }) (hooks: SessionStart, PreInvocation, Stop)"
}

# True when the `[mcp_servers.<Name>]` block in Codex's config.toml is this run's kind of entry: docker / docker.exe
# with args starting `exec -i`, or (-Transport wsl) wsl / wsl.exe with a `…/footnote-wsl-env` argument.
function Test-CodexOwnEntry([System.Collections.Generic.List[string]]$Lines, [int]$Start) {
    $leaf = if ($wsl) { 'wsl' } else { 'docker' }
    $cmdOk = $false
    $section = New-Object System.Collections.Generic.List[string]
    for ($i = $Start + 1; $i -lt $Lines.Count; $i++) {
        $t = $Lines[$i].Trim()
        if ($t.StartsWith('[')) { break }
        $section.Add($t)
        if ($t -match '^command\s*=\s*"([^"]*)"') {
            $exe = $Matches[1] -replace '\\\\', '/'
            if (Test-ExeLeaf $exe $leaf) { $cmdOk = $true }
        } elseif ($t -match "^command\s*=\s*'([^']*)'") {
            if (Test-ExeLeaf $Matches[1] $leaf) { $cmdOk = $true }
        }
    }
    if (-not $cmdOk) { return $false }
    $body = $section -join "`n"
    if ($wsl) { return ($body -match '(?s)(?:^|\n)args\s*=\s*\[[^\]]*/footnote-wsl-env["'']') }
    return ($body -match '(?s)(?:^|\n)args\s*=\s*\[\s*("exec"|''exec'')\s*,\s*("-i"|''-i'')\s*(?:,|\])')
}

# `[mcp_servers.<Name>]` in Codex's config.toml (with its subtables, such as `.env`).
function Set-CodexServer([string]$Path) {
    $stamp = Get-FileStamp $Path
    $raw = Get-FileText $Path
    if ($null -eq $raw) { $raw = '' }
    $eol = if ($raw.Contains("`r`n")) { "`r`n" } else { "`n" }
    $lines = New-Object System.Collections.Generic.List[string]
    if ($raw.Length -gt 0) { $lines.AddRange([string[]]($raw -split "`r?`n")) }
    $own = @("[mcp_servers.$Name]", "[mcp_servers.`"$Name`"]")
    $sub = @("[mcp_servers.$Name.", "[mcp_servers.`"$Name`".")
    $start = -1
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($own -ccontains $lines[$i].Trim()) { $start = $i; break }
    }
    $present = $start -ge 0
    if ($Remove -and -not $present) { Add-Result 'codex' $Path 'mcp: not registered'; return }
    if ($Remove -and -not (Test-CodexOwnEntry $lines $start)) {
        Add-Result 'codex' $Path "mcp: left alone (not a $kind entry)"
        return
    }
    if ($present -and -not $Force -and -not $Remove) {
        Add-Result 'codex' $Path 'mcp: already registered (-Force replaces it)'
        return
    }
    if ($present) {
        $end = $start + 1
        while ($end -lt $lines.Count) {
            $t = $lines[$end].Trim()
            $ours = $false
            foreach ($p in $sub) { if ($t.StartsWith($p)) { $ours = $true } }
            if ($t.StartsWith('[') -and -not $ours) { break }
            $end++
        }
        $lines.RemoveRange($start, $end - $start)
    }
    if (-not $Remove) {
        while ($lines.Count -gt 0 -and $lines[$lines.Count - 1].Trim() -eq '') { $lines.RemoveAt($lines.Count - 1) }
        if ($lines.Count -gt 0) { $lines.Add('') }
        $quoted = ($mcpArgs | ForEach-Object { "`"$_`"" }) -join ', '
        $lines.Add("[mcp_servers.$Name]")
        $lines.Add("command = `"$launcher`"")
        $lines.Add("args = [$quoted]")
    }
    $status = if ($Remove) { 'removed' } elseif ($present) { 'replaced' } else { 'registered' }
    if (-not $DryRun) { Set-FileAtomically $Path ((($lines -join $eol).TrimEnd()) + $eol) $stamp }
    Add-Result 'codex' $Path "$status (mcp)"
}

# Parse `claude mcp get <Name>` output: returns IsOwnUser (this run's kind of entry, user scope) and ScopeIsUser.
function Get-ClaudeEntryInfo([string[]]$Lines) {
    $cmdOk = $false
    $argsOk = $false
    $hasScope = $false
    $scopeUser = $false
    foreach ($raw in $Lines) {
        $line = ([string]$raw -replace '\x1b\[[0-9;]*[A-Za-z]', '').Trim()
        if ($line -match '^(?i)Command:\s*(.+)$') {
            if (Test-ExeLeaf $Matches[1] $(if ($wsl) { 'wsl' } else { 'docker' })) { $cmdOk = $true }
        } elseif ($line -match '^(?i)Args:\s*(.+)$') {
            $a = $Matches[1].Trim()
            if (($wsl -and $a -match '/footnote-wsl-env(\s|$)') -or (-not $wsl -and $a -match '^exec\s+-i(\s|$)')) { $argsOk = $true }
        } elseif ($line -match '^(?i)Scope:\s*(.+)$') {
            $hasScope = $true
            if ($Matches[1] -match '(?i)user') { $scopeUser = $true }
        }
    }
    $s = (-not $hasScope) -or $scopeUser
    return [pscustomobject]@{ IsOwnUser = ($cmdOk -and $argsOk -and $s); ScopeIsUser = $s }
}

# Claude Code's MCP server: its own command keeps ~/.claude.json consistent (Claude Code rewrites that file while it runs).
function Set-ClaudeServer {
    $target = 'claude mcp (user scope)'
    if ($customHome) {
        Add-Result 'claude-code' $target "skipped: -HomeDir cannot guarantee 'claude mcp' stays inside $HomeDir; run against the real home or by hand (DOCKER.md)"
        return
    }
    # An executable only: through npm's claude.ps1 shim, PowerShell would drop the `--` of `claude mcp add`.
    $claude = Get-Command claude.exe, claude.cmd -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $claude) {
        Add-Result 'claude-code' $target "skipped: the claude command is not on PATH; run: claude mcp add $Name --scope user -- `"$launcher`" $($mcpArgs -join ' ')"
        return
    }
    Push-Location -LiteralPath $HomeDir
    try {
        $getOut = @(Invoke-Native { & $claude mcp get $Name 2>$null })
        $present = $LASTEXITCODE -eq 0
        $info = if ($present) { Get-ClaudeEntryInfo $getOut } else { [pscustomobject]@{ IsOwnUser = $false; ScopeIsUser = $true } }
        if ($Remove -and -not $present) { Add-Result 'claude-code' $target 'mcp: not registered'; return }
        if ($Remove -and -not $info.IsOwnUser) {
            Add-Result 'claude-code' $target "mcp: left alone (not a $kind entry)"
            return
        }
        if ($present -and -not $Force -and -not $Remove) {
            Add-Result 'claude-code' $target 'mcp: already registered (-Force replaces it)'
            return
        }
        $status = if ($Remove) { 'removed' } elseif ($present) { 'replaced' } else { 'registered' }
        if (-not $DryRun) {
            if ($present -and $info.ScopeIsUser) {
                Invoke-Native { & $claude mcp remove --scope user $Name *> $null }
                if ($LASTEXITCODE -ne 0) { throw "claude mcp remove --scope user $Name failed (exit $LASTEXITCODE)" }
            }
            if (-not $Remove) {
                Invoke-Native { & $claude mcp add --scope user $Name -- $launcher @mcpArgs *> $null }
                if ($LASTEXITCODE -ne 0) { throw "claude mcp add --scope user $Name failed (exit $LASTEXITCODE)" }
            }
        }
        Add-Result 'claude-code' $target "$status (mcp)"
    } finally {
        Pop-Location
    }
}

# Antigravity config folders, found as `footnote install` finds them: ~/.gemini/config, T3 Code's isolated provider
# folders (~/.t3/userdata/providers/antigravity/<id>/config), and $GEMINI_HOME/config when it is inside the home folder.
function Get-AntigravityConfigDirs {
    $out = New-Object System.Collections.Generic.List[object]
    $add = {
        param([string]$Label, [string]$Cfg)
        if (-not ($out | Where-Object { $_.Path -ieq $Cfg })) { $out.Add([pscustomobject]@{ Agent = $Label; Path = $Cfg }) }
    }
    $g = Join-Path $HomeDir '.gemini'
    if (@('config', 'antigravity', 'antigravity-cli') | Where-Object { Test-Path -LiteralPath (Join-Path $g $_) }) {
        & $add 'antigravity' (Join-Path $g 'config')
    }
    $t3 = Join-Path $HomeDir '.t3\userdata\providers\antigravity'
    if (Test-Path -LiteralPath $t3 -PathType Container) {
        foreach ($dir in (Get-ChildItem -LiteralPath $t3 -Directory | Sort-Object Name)) {
            $cfg = Join-Path $dir.FullName 'config'
            if ((Test-Path -LiteralPath $cfg -PathType Container) -or (Test-Path -LiteralPath (Join-Path $dir.FullName 'antigravity-acp') -PathType Container)) {
                & $add 'antigravity (t3-code)' $cfg
            }
        }
    }
    if ($env:GEMINI_HOME -and (Test-Path -LiteralPath $env:GEMINI_HOME -PathType Container)) {
        $gh = (Resolve-Path -LiteralPath $env:GEMINI_HOME).Path.TrimEnd('\', '/')
        if ($gh -ieq $resolvedHome -or $gh.StartsWith("$resolvedHome\", [StringComparison]::OrdinalIgnoreCase) -or $gh.StartsWith("$resolvedHome/", [StringComparison]::OrdinalIgnoreCase)) {
            & $add 'antigravity (GEMINI_HOME)' (Join-Path $gh 'config')
        }
    }
    return , $out
}

if ($customHome) {
    $claudeDir = Join-Path $HomeDir '.claude'
    $codexHome = Join-Path $HomeDir '.codex'
} else {
    $claudeDir = if ($env:CLAUDE_CONFIG_DIR) { $env:CLAUDE_CONFIG_DIR } else { Join-Path $HomeDir '.claude' }
    $codexHome = if ($env:CODEX_HOME) { $env:CODEX_HOME } else { Join-Path $HomeDir '.codex' }
}
$found = $false

if ((Test-Wanted 'claude') -and ((Get-Command claude -ErrorAction SilentlyContinue) -or (Test-Path -LiteralPath $claudeDir))) {
    $found = $true
    Set-ClaudeServer
    Set-EventHooks 'claude-code' (Join-Path $claudeDir 'settings.json') $claudeEvents
}
if ((Test-Wanted 'codex') -and ((Get-Command codex -ErrorAction SilentlyContinue) -or (Test-Path -LiteralPath $codexHome))) {
    $found = $true
    Set-CodexServer (Join-Path $codexHome 'config.toml')
    Set-EventHooks 'codex' (Join-Path $codexHome 'hooks.json') $claudeEvents
}
if (Test-Wanted 'antigravity') {
    foreach ($agy in (Get-AntigravityConfigDirs)) {
        $found = $true
        Set-JsonServer $agy.Agent (Join-Path $agy.Path 'mcp_config.json')
        Set-AgyHooks $agy.Agent (Join-Path $agy.Path 'hooks.json')
    }
}
if (-not $found -and $wanted -notcontains 'none') {
    Write-Warning 'no agent found (Claude Code, Codex, Antigravity): nothing registered'
}

# One line per entry, the status before the path: a long path (T3 Code folders) must not squeeze the status.
$agentWidth = [Math]::Max(5, (@($results | ForEach-Object { $_.Agent.Length }) + 0 | Measure-Object -Maximum).Maximum)
foreach ($r in $results) { Write-Host ("{0} {1} {2}" -f $r.Agent.PadRight($agentWidth), $r.Status, "[$($r.Target)]") }

if (-not $Remove) {
    # Any other MCP host: the same server, in the `mcpServers` form most hosts read.
    $entry = [pscustomobject][ordered]@{ command = $launcher; args = $mcpArgs }
    Write-Host ''
    Write-Host 'Any other MCP host: add this server as "footnote-memory":'
    Write-Host "  $(ConvertTo-Json -InputObject $entry -Compress)"
    Write-Host "  Memory hook command, for a host with Claude Code-style command hooks: $hookCommand"
    Write-Host '  Without such hooks, memory still works through the MCP tools (footnote_wake_up, footnote_recall, footnote_remember).'
}

# Ask the registered server for its tools, the way an agent starts it.
$serverExe = if ($wsl) { $wslExe } elseif ($dockerCmd) { $dockerCmd.Source } else { $null }
$reachable = -not $Remove -and $serverExe
if ($reachable -and -not $wsl) {
    $reachable = (Invoke-Native { & $dockerCmd.Source inspect -f '{{.State.Running}}' $Container 2>$null }) -eq 'true'
    if (-not $reachable) {
        Write-Warning "container '$Container' is not running: start it with 'docker compose up -d' (agents connect to it)"
    }
}
if ($reachable) {
    $what = if ($wsl) { "Footnote in WSL '$Distro'" } else { "'$Container'" }
    $requests = @(
        '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"docker-agents","version":"1"}}}'
        '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
    ) -join "`n"
    $reply = Invoke-Native { $requests | & $serverExe @mcpArgs 2>$null | Select-Object -Last 1 }
    try {
        $t = (ConvertFrom-Json -InputObject $reply).result.tools
        $tools = if ($t -is [System.Array]) { $t.Count } else { 0 }
    } catch { $tools = 0 }
    if ($tools -gt 0) {
        Write-Host "Checked: $what answers over MCP with $tools tools."
    } elseif ($wsl) {
        Write-Warning "$what did not answer tools/list: run 'wsl -d $Distro -e $wrapper status'"
    } else {
        Write-Warning "$what is running but did not answer tools/list: check 'docker logs $Container'"
    }
}
if (-not $DryRun -and ($results | Where-Object { $_.Status -match '^(registered|replaced|removed)' })) {
    Write-Host 'Restart each agent to load the change.'
}
