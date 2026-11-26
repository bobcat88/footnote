#requires -Version 5.1
<#
.SYNOPSIS
    Footnote in WSL 2 for agents that run on Windows: install it in WSL, then register the Windows agents (WSL.md).

.DESCRIPTION
    1. Runs scripts/wsl-install.sh inside the WSL distribution: it reuses a `footnote` already there or installs the
       latest Linux release, writes the footnote-wsl-env wrapper and the Windows-to-WSL path map, and installs the
       default models. -DryRun and -Remove skip this step.
    2. Registers the MCP server and the memory hooks with Claude Code, Codex and Antigravity on Windows, through
       wsl.exe (scripts\docker-agents.ps1 -Transport wsl). -Agents, -HomeDir, -DryRun, -Force and -Remove are
       passed on; the entry for any other MCP host is printed at the end.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\wsl-agents.ps1

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\wsl-agents.ps1 -Distro Debian -Agents claude
#>
# No positional parameters: through `-File`, `-Agents claude, codex` would otherwise bind `codex` to -Distro.
[CmdletBinding(PositionalBinding = $false)]
param(
    [string]$Distro = $(if ($env:FOOTNOTE_WSL_DISTRO) { $env:FOOTNOTE_WSL_DISTRO } else { 'Ubuntu' }),
    [string]$Agents = '',
    [string]$HomeDir = '',
    [switch]$DryRun,
    [switch]$Force,
    [switch]$Remove
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($Distro -notmatch '^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$') { throw "invalid WSL distribution name '$Distro'" }
$wslExe = Join-Path $env:SystemRoot 'System32\wsl.exe'

# The Git Bash shim of the earlier scripts/wsl-agents.sh: no longer written or needed.
$oldShim = Join-Path $(if ($HomeDir) { $HomeDir } else { $env:USERPROFILE }) '.local\bin\footnote'
if ((Test-Path -LiteralPath $oldShim -PathType Leaf) -and ((Get-Content -Raw -LiteralPath $oldShim) -match 'wsl\.exe')) {
    Write-Warning "$oldShim is the Git Bash shim of the earlier WSL scripts: delete it if you do not use it yourself"
}

if (-not $DryRun -and -not $Remove) {
    if (-not (Test-Path -LiteralPath $wslExe -PathType Leaf)) { throw "WSL is not installed: $wslExe not found" }
    # The script by its Linux path (works for a checkout on C:\ and on \\wsl.localhost\...), run as a file so that no
    # command line goes through PowerShell 5.1's quoting.
    $saved = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        # Whole output first: `Select-Object -First 1` in the pipeline would stop wsl.exe and lose its exit code.
        $answer = @(& $wslExe -d $Distro -e wslpath -a -u (Join-Path $PSScriptRoot 'wsl-install.sh'))
        $linuxScript = $answer | Select-Object -First 1
        if ($LASTEXITCODE -ne 0 -or -not $linuxScript) { throw "WSL distribution '$Distro' did not answer: check 'wsl -l -v'" }
        & $wslExe -d $Distro -e bash $linuxScript.Trim()
        if ($LASTEXITCODE -ne 0) { throw "scripts/wsl-install.sh failed in WSL '$Distro' (exit $LASTEXITCODE)" }
    } finally { $ErrorActionPreference = $saved }
}

$register = @{ Transport = 'wsl'; Distro = $Distro; Agents = $Agents; DryRun = $DryRun; Force = $Force; Remove = $Remove }
if ($HomeDir) { $register.HomeDir = $HomeDir }
& (Join-Path $PSScriptRoot 'docker-agents.ps1') @register
