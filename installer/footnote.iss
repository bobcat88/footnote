; Footnote One for Windows (#125): the engine (footnote.exe) and the tray launcher (footnote-launcher.exe), installed per user
; in %LOCALAPPDATA%\Programs\footnote, with no administrator rights. Unsigned on purpose: see installer/README.md.
;
; Build (Inno Setup 6.7):
;   ISCC /DAppVersion=0.1.0-alpha.3 /DEngine=<path>\footnote.exe /DLauncher=<path>\footnote-launcher.exe
;        /DRuntimeDir=<folder> installer\footnote.iss
; RuntimeDir holds the Visual C++ runtime the engine links against (vcruntime140, vcruntime140_1, msvcp140, msvcp140_1), and
; vcomp140 for the optional GGUF runtime's OpenMP, copied beside footnote.exe so they run on a fresh Windows without the VC++
; Redistributable (app-local deployment).
; llama.cpp is not installed here (#458): the engine (`--features gpu-module`) imports none of it, and GGUF models use the
; optional GGUF runtime, a signed plugin downloaded with consent into the state folder (`footnote plugins install gguf-runtime`).
;
; Decisions (#125, 2026-11-21): desktop shortcut is an opt-in checkbox; starting with Windows in the tray is on by default and
; can be unchecked. Data (memories, indexes, settings) lives in the state folder, apart from the program: neither an upgrade
; nor an uninstall touches it.

#ifndef AppVersion
  #define AppVersion "0.0.0-dev"
#endif
#ifndef Engine
  #define Engine "..\target\release\footnote.exe"
#endif
#ifndef Launcher
  #define Launcher "..\apps\launcher\src-tauri\target\release\footnote-launcher.exe"
#endif
#ifndef OutDir
  #define OutDir "out"
#endif

[Setup]
AppId={{6F1D2C4B-8E57-4C1A-9B3E-2D7F0A5C9E41}
AppName=Footnote One
AppVersion={#AppVersion}
AppVerName=Footnote One {#AppVersion}
AppPublisher=Footnote (open source)
AppPublisherURL=https://gitlab.com/johanproust/footnote
AppSupportURL=https://gitlab.com/johanproust/footnote/-/issues
AppUpdatesURL=https://gitlab.com/johanproust/footnote/-/releases
; Agents' hooks and MCP configs point at this folder, so it is fixed.
DefaultDirName={localappdata}\Programs\footnote
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=no
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Windows 10 1809 or later (WebView2).
MinVersion=10.0.17763
OutputDir={#OutDir}
OutputBaseFilename=Footnote-Setup-{#AppVersion}-x64
SetupIconFile=..\apps\launcher\src-tauri\icons\icon.ico
UninstallDisplayIcon={app}\footnote-launcher.exe
UninstallDisplayName=Footnote One
WizardStyle=modern dynamic
Compression=lzma2/max
SolidCompression=yes
; Never close the agents' running MCP servers: a footnote.exe in use is renamed aside instead (see CurStepChanged).
CloseApplications=no
RestartApplications=no
ChangesEnvironment=yes

[Messages]
WelcomeLabel2=This installs Footnote One [ver]: local memory, docs search, code graph and leaner tool output for your coding agents.%n%nEverything runs on this computer. No account, no telemetry. No administrator rights needed.

[Tasks]
Name: "startup"; Description: "Start Footnote with Windows, in the tray (notification area)"
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked
Name: "addtopath"; Description: "Add footnote to PATH, so terminals and agents can run it"
Name: "agents"; Description: "Connect the coding agents found on this computer now (footnote install: Memory and Lean hooks, MCP server)"; Flags: unchecked

[Files]
Source: "{#Engine}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Launcher}"; DestDir: "{app}"; Flags: ignoreversion
#ifdef RuntimeDir
Source: "{#RuntimeDir}\vcruntime140.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RuntimeDir}\vcruntime140_1.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RuntimeDir}\msvcp140.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RuntimeDir}\msvcp140_1.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RuntimeDir}\vcomp140.dll"; DestDir: "{app}"; Flags: ignoreversion
#endif
Source: "README.md"; DestDir: "{app}"; DestName: "INSTALLER-README.md"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\Footnote"; Filename: "{app}\footnote-launcher.exe"; Comment: "Footnote One"
Name: "{userdesktop}\Footnote"; Filename: "{app}\footnote-launcher.exe"; Comment: "Footnote One"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Footnote"; ValueData: """{app}\footnote-launcher.exe"" --tray"; Flags: uninsdeletevalue; Tasks: startup

[Run]
Filename: "{app}\footnote.exe"; Parameters: "install"; StatusMsg: "Connecting your coding agents..."; Flags: runhidden waituntilterminated; Tasks: agents
Filename: "{app}\footnote.exe"; Parameters: "update --refresh-plugins"; StatusMsg: "Refreshing installed plugins..."; Flags: runhidden waituntilterminated skipifdoesntexist
Filename: "{app}\footnote-launcher.exe"; Description: "Open Footnote"; Flags: nowait postinstall skipifsilent
Filename: "{app}\footnote-launcher.exe"; Parameters: "--tray"; Flags: nowait skipifnotsilent; Tasks: startup

[UninstallRun]
; The launcher is stopped before these run (CurUninstallStepChanged, usUninstall).
; Take Footnote out of the agents first, so their hooks do not point at a missing program. Data and settings are kept.
Filename: "{app}\footnote.exe"; Parameters: "uninstall --memory --lean"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveAgentHooks"
; Stop any remaining footnote.exe running from {app} (e.g. resident daemon or launcher-spawned check)
; and wait briefly for Windows to release DLL section handles before Inno deletes {app}\footnote.exe and *.dll.
; CurUninstallStepChanged(usUninstall) exports {app} into FOOTNOTE_UNINSTALL_DIR so paths with apostrophes, $, or spaces never break PowerShell quoting.
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -NonInteractive -WindowStyle Hidden -Command ""if ($env:FOOTNOTE_UNINSTALL_DIR) {{ $t = Join-Path $env:FOOTNOTE_UNINSTALL_DIR 'footnote.exe'; for ($i = 0; $i -lt 50; $i++) {{ $p = @(Get-Process -Name footnote -ErrorAction SilentlyContinue | Where-Object Path -EQ $t); if (-not $p.Count) {{ break }; $p | Stop-Process -Force -ErrorAction SilentlyContinue; Start-Sleep -Milliseconds 100 }; Start-Sleep -Milliseconds 300 }"""; Flags: runhidden waituntilterminated; RunOnceId: "StopAppEngine"
; `footnote install` registers a footnote-<endpoint> logon task per corpus. Remove the ones whose command runs from {app}; tasks of another install and unrelated tasks stay.
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -NonInteractive -WindowStyle Hidden -Command ""if ($env:FOOTNOTE_UNINSTALL_DIR) {{ $d = $env:FOOTNOTE_UNINSTALL_DIR.Replace([char]47,[char]92).TrimEnd([char]92) + [char]92; Get-ScheduledTask -ErrorAction SilentlyContinue | Where-Object {{ $_.TaskName -like 'footnote-*' -and @($_.Actions | Where-Object {{ $_.Execute -and $_.Execute.Trim([char]34).Replace([char]47,[char]92).StartsWith($d, [StringComparison]::OrdinalIgnoreCase) }).Count } | Unregister-ScheduledTask -Confirm:$false -ErrorAction SilentlyContinue }"""; Flags: runhidden waituntilterminated; RunOnceId: "RemoveLogonTasks"

[UninstallDelete]
; Copies set aside by an upgrade or by `footnote update`.
Type: files; Name: "{app}\*.replaced-*"
Type: files; Name: "{app}\*.rolled-back-*"
Type: files; Name: "{app}\*.staged-*"

[Code]
const
  EnvKey = 'Environment';
  { AddedToPath holds the folder this installer added to PATH, or '' when the entry is not ours. }
  OwnerKey = 'Software\Footnote One';
  OwnerValue = 'AddedToPath';
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{6F1D2C4B-8E57-4C1A-9B3E-2D7F0A5C9E41}_is1';

function SetEnvironmentVariableW(lpName: String; lpValue: String): BOOL;
  external 'SetEnvironmentVariableW@kernel32.dll stdcall';

var
  (* Every rename made by SetAside, so a failed upgrade can put the previous files back (#1130). *)
  SetAsideOrig, SetAsideBackup: TArrayOfString;
  SetAsideCount: Integer;
  ReachedPostInstall: Boolean;

type
  TSystemTime = record
    wYear, wMonth, wDayOfWeek, wDay, wHour, wMinute, wSecond, wMilliseconds: Word;
  end;

procedure GetSystemTime(var T: TSystemTime);
  external 'GetSystemTime@kernel32.dll stdcall';

function CompareFileTime(const lpFileTime1, lpFileTime2: TFileTime): Integer;
  external 'CompareFileTime@kernel32.dll stdcall';

// UTC, like stamp() in src/update.rs: both writers of .replaced-* copies are sorted by name (#1132).
function Stamp: String;
var
  T: TSystemTime;
begin
  GetSystemTime(T);
  Result := Format('%.4d%.2d%.2d%.2d%.2d%.2d', [T.wYear, T.wMonth, T.wDay, T.wHour, T.wMinute, T.wSecond]);
end;

{ Windows lets a running program be renamed, not overwritten. The agents keep footnote.exe open (MCP server, daemon), so the
  old one is renamed aside, the way `footnote update` does it, and the new one is copied in its place. }
function SetAside(const Name: String): Boolean;
var
  Path, Dest: String;
  N, Attempt: Integer;
begin
  Result := True;
  Path := ExpandConstant('{app}\' + Name);
  if FileExists(Path) then
  begin
    Dest := Path + '.replaced-' + Stamp;
    N := 1;
    while FileExists(Dest) do
    begin
      Dest := Path + '.replaced-' + Stamp + '-' + IntToStr(N);
      N := N + 1;
    end;
    Result := False;
    for Attempt := 1 to 5 do
    begin
      if RenameFile(Path, Dest) then
      begin
        Result := True;
        break;
      end;
      if Attempt < 5 then Sleep(100);
    end;
    if Result then
    begin
      SetArrayLength(SetAsideOrig, SetAsideCount + 1);
      SetArrayLength(SetAsideBackup, SetAsideCount + 1);
      SetAsideOrig[SetAsideCount] := Path;
      SetAsideBackup[SetAsideCount] := Dest;
      SetAsideCount := SetAsideCount + 1;
    end
    else
      Log('Could not set aside ' + Path);
  end;
end;

(* Put every file set aside back, newest first, unless something already sits at its old path. Never raises: it runs while
   setup is failing. *)
procedure RestoreSetAside;
var
  I: Integer;
begin
  for I := SetAsideCount - 1 downto 0 do
    if FileExists(SetAsideBackup[I]) and not FileExists(SetAsideOrig[I]) then
      if not RenameFile(SetAsideBackup[I], SetAsideOrig[I]) then
        Log('Could not restore ' + SetAsideOrig[I]);
  SetAsideCount := 0;
end;

procedure DeinitializeSetup;
begin
  if not ReachedPostInstall then RestoreSetAside;
end;

{ Enumerate and set aside every DLL in the install dir (the VC++ runtime, and the llama.dll, ggml*.dll and ggml-cpu-*.dll that
  installers before #458 put there) before Inno Setup replaces files, so a running footnote.exe does not block upgrades. The
  copies are pruned after the install, so an upgrade also clears the old llama.cpp libraries. }
procedure SetAsideDlls;
var
  FindRec: TFindRec;
  Names: TArrayOfString;
  Count, I: Integer;
begin
  Count := 0;
  if FindFirst(ExpandConstant('{app}\*.dll'), FindRec) then
  begin
    try
      repeat
        if ((FindRec.Attributes and FILE_ATTRIBUTE_DIRECTORY) = 0) and
           (CompareText(ExtractFileExt(FindRec.Name), '.dll') = 0) then
        begin
          SetArrayLength(Names, Count + 1);
          Names[Count] := FindRec.Name;
          Count := Count + 1;
        end;
      until not FindNext(FindRec);
    finally
      FindClose(FindRec);
    end;
  end;
  for I := 0 to Count - 1 do
    SetAside(Names[I]);
end;

{ Every upgrade sets the whole program folder aside (SetAside), so without a clean-up the copies pile up (#556). Delete the
  *.replaced-* and *.rolled-back-* files that no process holds any more; one still in use fails to delete and stays for the
  next upgrade. With KeepRollback, keep the footnote.exe copy this run set aside (or the newest by LastWriteTime when this
  run did not set one aside): `footnote rollback` puts it back. }
procedure PruneReplaced(KeepRollback: Boolean);
var
  FindRec: TFindRec;
  Names: TArrayOfString;
  Count, I: Integer;
  EnginePath, KeepEngineName, NewestName: String;
  NewestTime: TFileTime;
  HasNewest, IsEngine: Boolean;
begin
  Count := 0;
  HasNewest := False;
  NewestName := '';
  KeepEngineName := '';
  EnginePath := ExpandConstant('{app}\footnote.exe');
  if KeepRollback then
    for I := SetAsideCount - 1 downto 0 do
      if CompareText(SetAsideOrig[I], EnginePath) = 0 then
      begin
        KeepEngineName := ExtractFileName(SetAsideBackup[I]);
        break;
      end;
  if FindFirst(ExpandConstant('{app}\*.replaced-*'), FindRec) then
  begin
    try
      repeat
        if (FindRec.Attributes and FILE_ATTRIBUTE_DIRECTORY) = 0 then
        begin
          IsEngine := Pos('footnote.exe.replaced-', LowerCase(FindRec.Name)) = 1;
          if KeepRollback and IsEngine then
          begin
            if KeepEngineName <> '' then
            begin
              if CompareText(FindRec.Name, KeepEngineName) <> 0 then
              begin
                SetArrayLength(Names, Count + 1);
                Names[Count] := FindRec.Name;
                Count := Count + 1;
              end;
            end
            else if not HasNewest then
            begin
              HasNewest := True;
              NewestName := FindRec.Name;
              NewestTime := FindRec.LastWriteTime;
            end
            else if (CompareFileTime(FindRec.LastWriteTime, NewestTime) > 0) or
                    ((CompareFileTime(FindRec.LastWriteTime, NewestTime) = 0) and
                     (CompareText(FindRec.Name, NewestName) > 0)) then
            begin
              SetArrayLength(Names, Count + 1);
              Names[Count] := NewestName;
              Count := Count + 1;
              NewestName := FindRec.Name;
              NewestTime := FindRec.LastWriteTime;
            end
            else
            begin
              SetArrayLength(Names, Count + 1);
              Names[Count] := FindRec.Name;
              Count := Count + 1;
            end;
          end
          else
          begin
            SetArrayLength(Names, Count + 1);
            Names[Count] := FindRec.Name;
            Count := Count + 1;
          end;
        end;
      until not FindNext(FindRec);
    finally
      FindClose(FindRec);
    end;
  end;
  if FindFirst(ExpandConstant('{app}\*.rolled-back-*'), FindRec) then
  begin
    try
      repeat
        if (FindRec.Attributes and FILE_ATTRIBUTE_DIRECTORY) = 0 then
        begin
          SetArrayLength(Names, Count + 1);
          Names[Count] := FindRec.Name;
          Count := Count + 1;
        end;
      until not FindNext(FindRec);
    finally
      FindClose(FindRec);
    end;
  end;
  for I := 0 to Count - 1 do
    if not DeleteFile(ExpandConstant('{app}\' + Names[I])) then
      Log('Kept ' + Names[I] + ' (still in use)');
end;

{ Close our launcher, with the helpers it spawned, before an upgrade or uninstall. Only the one run from the install folder:
  a launcher from another folder is left alone. The folder goes through an environment variable, so apostrophes, spaces,
  brackets or $ in it never reach the PowerShell source. }
procedure StopLauncher;
var
  Code: Integer;
begin
  SetEnvironmentVariableW('FOOTNOTE_APP_DIR', ExpandConstant('{app}'));
  if not Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -WindowStyle Hidden -Command "' +
    '$t = Join-Path $env:FOOTNOTE_APP_DIR ''footnote-launcher.exe''; ' +
    'Get-Process -Name footnote-launcher -ErrorAction SilentlyContinue | Where-Object Path -EQ $t | ForEach-Object { ' +
    '& (Join-Path $env:SystemRoot ''System32\taskkill.exe'') /PID $_.Id /T /F; ' +
    'Wait-Process -Id $_.Id -Timeout 5 -ErrorAction SilentlyContinue }"',
    '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Log('Could not stop the launcher: ' + SysErrorMessage(Code));
end;

function PathHas(const Paths, Dir: String): Boolean;
begin
  Result := Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Paths) + ';') > 0;
end;

function OnPath(const Dir: String): Boolean;
var
  Paths: String;
begin
  Result := RegQueryStringValue(HKCU, EnvKey, 'Path', Paths) and PathHas(Paths, Dir);
end;

procedure SetOwner(const Dir: String);
begin
  RegWriteStringValue(HKCU, OwnerKey, OwnerValue, Dir);
end;

{ Installers up to 0.35.4 kept no ownership record. If the previous run had the addtopath task, the entry for our own program
  folder is taken as ours (that uninstaller would have removed it too); without the task it is the user's. Must run before
  Inno rewrites the uninstall key with this run's tasks. }
procedure AdoptLegacyPathEntry(const Dir: String);
var
  Tasks: String;
begin
  if RegValueExists(HKCU, OwnerKey, OwnerValue) then exit;
  if not RegQueryStringValue(HKCU, UninstallKey, 'Inno Setup: Selected Tasks', Tasks) then exit;
  if (Pos(',addtopath,', ',' + Tasks + ',') > 0) and OnPath(Dir) then SetOwner(Dir);
end;

{ Adds the entry when wanted and keeps the record across upgrades. An entry that is gone is no longer ours, so one the user
  adds later stays theirs. }
procedure UpdatePath(const Dir: String; Wanted: Boolean);
var
  Paths: String;
begin
  if not OnPath(Dir) then
  begin
    SetOwner('');
    if not Wanted then exit;
    if not RegQueryStringValue(HKCU, EnvKey, 'Path', Paths) then Paths := '';
    if (Paths <> '') and (Copy(Paths, Length(Paths), 1) <> ';') then Paths := Paths + ';';
    if RegWriteExpandStringValue(HKCU, EnvKey, 'Path', Paths + Dir) then SetOwner(Dir);
  end
  else if not RegValueExists(HKCU, OwnerKey, OwnerValue) then
    SetOwner('');
end;

procedure RemoveFromPath(const Dir: String);
var
  Paths: String;
  P: Integer;
begin
  if not RegQueryStringValue(HKCU, EnvKey, 'Path', Paths) then exit;
  Paths := ';' + Paths + ';';
  P := Pos(';' + Uppercase(Dir) + ';', Uppercase(Paths));
  if P = 0 then exit;
  Delete(Paths, P, Length(Dir) + 1);
  Paths := Copy(Paths, 2, Length(Paths) - 2);
  RegWriteExpandStringValue(HKCU, EnvKey, 'Path', Paths);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssInstall then
  begin
    StopLauncher;
    AdoptLegacyPathEntry(ExpandConstant('{app}'));
    if not SetAside('footnote.exe') then
    begin
      RestoreSetAside;
      RaiseException('Could not replace footnote.exe. Close the programs using it and run setup again.');
    end;
    if not SetAside('footnote-launcher.exe') then
    begin
      RestoreSetAside;
      RaiseException('Could not replace footnote-launcher.exe. Close the programs using it and run setup again.');
    end;
    { A running footnote.exe also holds its VC++ runtime (and, before #458, llama.cpp / ggml DLLs). }
    SetAsideDlls;
  end;
  if CurStep = ssPostInstall then
  begin
    ReachedPostInstall := True;
    { The launcher, DLL copies, older engine copies, and .rolled-back-* leftovers are no longer needed; only the
      footnote.exe copy this run set aside (or the newest if none was set aside) stays for rollback. }
    PruneReplaced(True);
    UpdatePath(ExpandConstant('{app}'), WizardIsTaskSelected('addtopath'));
    { Unchecking "start with Windows" on a reinstall removes the entry a previous install made. }
    if not WizardIsTaskSelected('startup') then
      RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Footnote');
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Owned: String;
begin
  if CurUninstallStep = usUninstall then
  begin
    SetEnvironmentVariableW('FOOTNOTE_UNINSTALL_DIR', ExpandConstant('{app}'));
    StopLauncher;
  end;
  if CurUninstallStep = usPostUninstall then
  begin
    if RegQueryStringValue(HKCU, OwnerKey, OwnerValue, Owned) and (CompareText(Owned, ExpandConstant('{app}')) = 0) then
      RemoveFromPath(Owned);
    RegDeleteValue(HKCU, OwnerKey, OwnerValue);
    RegDeleteKeyIfEmpty(HKCU, OwnerKey);
  end;
end;
