# Smoke test for the Windows installer (#125): install silently, check what a user would see, then uninstall and check it is
# all gone. CI runs it on a fresh runner (installer:windows in .gitlab-ci.yml). Locally, -KeepInstalled skips the uninstall, which
# would also take Footnote out of your agents (it runs `footnote uninstall --memory --lean`).
#
#   pwsh installer/smoke-test.ps1 -Setup .\out\Footnote-Setup-<version>-x64.exe [-KeepInstalled]
param(
    [Parameter(Mandatory)] [string] $Setup,
    [switch] $KeepInstalled
)
$ErrorActionPreference = 'Stop'
function Resolve-ShellFolder([string] $EnvName, [Environment+SpecialFolder] $SpecialFolder, [string] $RegistryName, [string] $RelativeFallback) {
    if ($EnvName) {
        $fromEnv = [Environment]::GetEnvironmentVariable($EnvName)
        if (-not [string]::IsNullOrWhiteSpace($fromEnv)) { return $fromEnv }
    }
    $fromNet = [Environment]::GetFolderPath($SpecialFolder, [Environment+SpecialFolderOption]::DoNotVerify)
    if (-not [string]::IsNullOrWhiteSpace($fromNet)) { return $fromNet }
    if ($RegistryName) {
        $fromReg = (Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders' -Name $RegistryName -ErrorAction SilentlyContinue).$RegistryName
        if (-not [string]::IsNullOrWhiteSpace($fromReg)) {
            $expanded = [Environment]::ExpandEnvironmentVariables($fromReg)
            if (-not [string]::IsNullOrWhiteSpace($expanded) -and $expanded -notmatch '%[^%]+%') { return $expanded }
        }
    }
    $profileDir = if (-not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
        $env:USERPROFILE
    } else {
        Join-Path $env:SystemRoot 'System32\config\systemprofile'
    }
    return Join-Path $profileDir $RelativeFallback
}

$localAppData = Resolve-ShellFolder 'LOCALAPPDATA' 'LocalApplicationData' 'Local AppData' 'AppData\Local'
$programsDir = Resolve-ShellFolder '' 'Programs' 'Programs' 'AppData\Roaming\Microsoft\Windows\Start Menu\Programs'
$desktopDir = Resolve-ShellFolder '' 'DesktopDirectory' 'Desktop' 'Desktop'
$app = Join-Path $localAppData 'Programs\footnote'
$startMenu = Join-Path $programsDir 'Footnote.lnk'
$desktop = Join-Path $desktopDir 'Footnote.lnk'
Write-Host "paths: app=$app startMenu=$startMenu desktop=$desktop"
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$failures = [System.Collections.Generic.List[string]]::new()

function Check([string] $what, [bool] $ok) {
    if ($ok) { Write-Host "ok    $what" } else { Write-Host "FAIL  $what"; $failures.Add($what) }
}
function RunValue { (Get-ItemProperty $runKey -Name Footnote -ErrorAction SilentlyContinue).Footnote }
function PathEntries { @(((Get-ItemProperty HKCU:\Environment -ErrorAction SilentlyContinue).Path -split ';') | Where-Object { $_ -eq $app }).Count }
# Only the installed launcher: the sibling below has the same process name.
function Launchers { @(Get-Process footnote-launcher -ErrorAction SilentlyContinue | Where-Object Path -EQ (Join-Path $app 'footnote-launcher.exe')) }
# Wait for this process only: Start-Process -Wait would also wait for the launcher the installer starts, which never exits.
function RunAndWait([string] $exe, [string[]] $arguments) {
    $p = Start-Process -FilePath $exe -ArgumentList $arguments -PassThru
    $p.WaitForExit()
    $p.ExitCode
}
function WaitFor([scriptblock] $condition, [int] $seconds = 30) {
    $deadline = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $deadline) { if (& $condition) { return $true }; Start-Sleep -Milliseconds 500 }
    return [bool](& $condition)
}
function Uninstall {
    # The uninstaller relaunches itself from a temporary copy, so wait for the files to go rather than for the first process.
    $uninsCode = RunAndWait (Join-Path $app 'unins000.exe') @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART')
    Check "uninstaller exit code 0 (got $uninsCode)" ($uninsCode -eq 0)
    Check 'program files removed' (WaitFor { -not (Test-Path (Join-Path $app 'footnote.exe')) -and -not (Test-Path (Join-Path $app 'unins000.exe')) } 60)
    # The PATH entry goes last (post-uninstall step), after the files: wait for the temporary uninstaller (_iu*.tmp) to exit.
    WaitFor { -not (Get-Process | Where-Object { $_.Path -like '*\_iu*.tmp' }) } 60 | Out-Null
}

# A footnote-launcher.exe from another folder, which upgrades and uninstall must leave running. It is a copy of ping.exe, since
# a second real launcher would hand over to the first and exit. The folder name exercises the quoting.
$siblingDir = Join-Path ([IO.Path]::GetTempPath()) "footnote sibling [1] o'k $PID"
[IO.Directory]::CreateDirectory($siblingDir) | Out-Null
$siblingExe = Join-Path $siblingDir 'footnote-launcher.exe'
[IO.File]::Copy((Join-Path $env:SystemRoot 'System32\PING.EXE'), $siblingExe, $true)
$start = [Diagnostics.ProcessStartInfo]::new($siblingExe, '-n 3600 127.0.0.1')
$start.UseShellExecute = $false
$start.CreateNoWindow = $true
$start.RedirectStandardOutput = $true
$sibling = [Diagnostics.Process]::Start($start)
$sibling.BeginOutputReadLine()
$log = Join-Path ([IO.Path]::GetTempPath()) 'footnote-setup.log'

try {
Write-Host "== install $Setup"
$code = RunAndWait $Setup @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/TASKS="startup,desktopicon,addtopath"', "/LOG=`"$log`"")
Check "installer exit code 0 (got $code)" ($code -eq 0)
foreach ($f in 'footnote.exe', 'footnote-launcher.exe', 'unins000.exe') { Check "installed $f" (Test-Path (Join-Path $app $f)) }
foreach ($f in 'vcruntime140.dll', 'vcruntime140_1.dll', 'msvcp140.dll', 'msvcp140_1.dll', 'vcomp140.dll') {
    Check "runtime $f beside the engine" (Test-Path (Join-Path $app $f))
}
# #458: llama.cpp is the optional GGUF runtime, a separate download; the first install holds none of it.
foreach ($f in 'llama.dll', 'ggml.dll', 'ggml-base.dll', 'llama-common.dll', 'footnote_gguf.dll') {
    Check "no $f in the program folder (the optional GGUF runtime)" (-not (Test-Path (Join-Path $app $f)))
}
Check 'no CPU backend modules in the program folder' (@(Get-ChildItem $app -Filter 'ggml-cpu-*.dll').Count -eq 0)
Check 'no Vulkan module in the program folder (a separate download)' (-not (Test-Path (Join-Path $app 'ggml-vulkan.dll')))
Check 'Start menu shortcut' (Test-Path $startMenu)
Check 'desktop shortcut (task selected)' (Test-Path $desktop)
Check 'starts with Windows in the tray (Run key with --tray)' ((RunValue) -like '*footnote-launcher.exe*--tray*')
Check 'on PATH exactly once' ((PathEntries) -eq 1)
$version = & (Join-Path $app 'footnote.exe') --version 2>&1
Check "engine runs: $version" ($LASTEXITCODE -eq 0 -and "$version" -like 'footnote *')
# Without the GGUF runtime the engine starts and reports its status, and offers the runtime without installing it (#458).
$probeState = Join-Path ([IO.Path]::GetTempPath()) "footnote-smoke-$PID"
$env:FOOTNOTE_STATE_DIR = $probeState
$status = & (Join-Path $app 'footnote.exe') status 2>$null
Check 'footnote status runs without the GGUF runtime' ($LASTEXITCODE -eq 0 -and "$status" -like '*{*')
$pluginsJson = & (Join-Path $app 'footnote.exe') plugins list 2>$null
$pluginsCode = $LASTEXITCODE
$runtime = if ($pluginsCode -eq 0 -and $pluginsJson) { ($pluginsJson | ConvertFrom-Json).plugins | Where-Object id -eq 'gguf-runtime' } else { $null }
Check 'footnote plugins list succeeds' ($pluginsCode -eq 0)
Check 'the GGUF runtime is offered, not installed' ($runtime -and -not $runtime.installed)
Remove-Item Env:\FOOTNOTE_STATE_DIR
Remove-Item -Recurse -Force $probeState -ErrorAction SilentlyContinue
Check 'launcher running in the tray after install' (WaitFor { (Launchers).Count -ge 1 })
Check 'launcher opens no window at startup' (@(Launchers | Where-Object { $_.MainWindowTitle -eq 'Footnote' }).Count -eq 0)

Write-Host '== open the Start menu shortcut while it runs'
# A launch in the launcher's first second can be lost: the running one does not listen for a second launch yet. Wait until it
# does (the single-instance plugin's window, 'dev.footnote.one-siw', exists), as a user clicking later would.
WaitFor { @(Launchers | Where-Object { $_.MainWindowTitle -like '*-siw' }).Count -ge 1 } 15 | Out-Null
Start-Sleep -Seconds 1
$before = @(Launchers).Count
if (Test-Path $startMenu) {
    Start-Process -FilePath $startMenu
    $shown = WaitFor { @(Launchers | Where-Object { $_.MainWindowTitle -eq 'Footnote' }).Count -ge 1 } 20
    if ($env:GITLAB_CI -eq 'true' -and -not $shown) {
        # Hosted runners have no visible desktop, so no window title shows up there; checked on a real desktop instead.
        Write-Host 'note  shortcut window not visible on this runner (no desktop); the single-instance check below still applies'
    } else {
        Check 'shortcut shows the Footnote window' $shown
    }
} else {
    Write-Host "note  skipping Start menu shortcut launch (missing: $startMenu)"
}
Check "still one launcher (was $before)" (WaitFor { (Launchers).Count -eq $before } 10)

Write-Host '== upgrade twice over the install (#556)'
# Each run sets the program folder aside; the next one must clear what the one before left, apart from the newest footnote.exe
# copy that `footnote rollback` uses. Nothing is running from the old files here, so none is held open.
foreach ($n in 1..2) {
    $code = RunAndWait $Setup @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/TASKS="startup,addtopath"', "/LOG=`"$log`"")
    Check "reinstall $n exit code 0 (got $code)" ($code -eq 0)
}
$copies = @(Get-ChildItem $app -Filter '*.replaced-*' -File)
Check "one footnote.exe rollback copy (got $(@($copies | Where-Object Name -like 'footnote.exe.replaced-*').Count))" (@($copies | Where-Object Name -like 'footnote.exe.replaced-*').Count -eq 1)
Check 'sibling launcher survives the upgrades' (-not $sibling.HasExited)
Check 'on PATH exactly once after the upgrades' ((PathEntries) -eq 1)
Check "no other .replaced-* copy left ($(@($copies | Where-Object Name -notlike 'footnote.exe.replaced-*' | ForEach-Object Name) -join ', '))" (@($copies | Where-Object Name -notlike 'footnote.exe.replaced-*').Count -eq 0)
$rolledBack = @(Get-ChildItem $app -Filter '*.rolled-back-*' -File)
Check "no .rolled-back-* copy left ($($rolledBack.Name -join ', '))" ($rolledBack.Count -eq 0)

if (-not $KeepInstalled) {
    Write-Host '== uninstall'
    Uninstall
    Check 'Start menu shortcut removed' (-not (Test-Path $startMenu))
    Check 'desktop shortcut removed' (-not (Test-Path $desktop))
    Check 'startup entry removed' (-not (RunValue))
    Check 'PATH entry removed' (WaitFor { (PathEntries) -eq 0 } 30)
    Check 'launcher stopped' (WaitFor { (Launchers).Count -eq 0 } 20)
    Check 'sibling launcher survives the uninstall' (-not $sibling.HasExited)

    Write-Host '== uninstall keeps a PATH entry the installer did not add'
    $envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    $oldPath = $envKey.GetValue('Path', $null, 'DoNotExpandEnvironmentNames')
    try {
        $envKey.SetValue('Path', ((@($oldPath, $app) | Where-Object { $_ }) -join ';'), 'ExpandString')
        # Naming any task list leaves addtopath (and startup) unchecked.
        $code = RunAndWait $Setup @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/TASKS="desktopicon"', "/LOG=`"$log`"")
        Check "install without addtopath exit code 0 (got $code)" ($code -eq 0)
        Uninstall
        Check 'pre-existing PATH entry kept' ((PathEntries) -eq 1)
    } finally {
        if ($null -eq $oldPath) { $envKey.DeleteValue('Path', $false) } else { $envKey.SetValue('Path', $oldPath, 'ExpandString') }
        $envKey.Close()
    }
}

} finally {
    if ($sibling -and -not $sibling.HasExited) { $sibling.Kill(); $sibling.WaitForExit() }
    Remove-Item -LiteralPath $siblingDir -Recurse -Force -ErrorAction SilentlyContinue
}

if ($failures.Count) {
    Write-Host "`n$($failures.Count) check(s) failed:"; $failures | ForEach-Object { Write-Host "  - $_" }
    if (-not $KeepInstalled -and (Test-Path $app)) {
        Write-Host "`n-- remaining files in $app"
        Get-ChildItem $app -Force | Format-Table Name, Length -AutoSize | Out-String | Write-Host
    }
    if (Test-Path $log) { Write-Host "`n-- installer log (tail)"; Get-Content $log -Tail 40 }
    exit 1
}
Write-Host "`nall checks passed"
