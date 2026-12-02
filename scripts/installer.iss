; MagicDown Windows Per-User GUI Installer (Inno Setup 6)
; Compiles to dist\MagicDown-Setup-v<AppVersion>.exe
; PrivilegesRequired=lowest installs into %LOCALAPPDATA%\Programs\MagicDown with no UAC prompt.

#ifndef AppVersion
  #define AppVersion "0.1.6"
#endif

#define AppName "MagicDown"
#define AppPublisher "HongDucDevLabs"
#define AppURL "https://github.com/Hong-Duc-Dev-Labs/magic-down"
#define AppExeName "magicdown.exe"
#define HostExeName "magicdown-host.exe"

[Setup]
AppId={{8F6A42B1-9B19-4E8B-9F2A-7C64E8A31D20}
AppMutex=MagicDownSingleInstanceMutex
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} v{#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
DefaultDirName={localappdata}\Programs\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=..\dist
OutputBaseFilename=MagicDown-Setup-v{#AppVersion}
SetupIconFile=..\cmd\magicdown\magicdown.ico
UninstallDisplayIcon={app}\{#AppExeName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=force
CloseApplicationsFilter=*.exe,*.dll
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "autostart"; Description: "Launch MagicDown minimized to System Tray with Windows"; GroupDescription: "Startup:"; Flags: unchecked

[Files]
Source: "..\dist\magicdown.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\magicdown-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\magicdown.ico"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\dist\config\*"; DestDir: "{app}\config"; Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist
Source: "..\dist\extension\*"; DestDir: "{app}\extension"; Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist
Source: "install-host.ps1"; DestDir: "{app}\scripts"; Flags: ignoreversion
Source: "uninstall-host.ps1"; DestDir: "{app}\scripts"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\magicdown.ico"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\magicdown.ico"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "MagicDown"; ValueData: """{app}\{#AppExeName}"" --minimized"; Flags: uninsdeletevalue; Tasks: autostart
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"; ValueType: none; ValueName: "MagicDown"; Flags: deletevalue uninsdeletevalue; Tasks: autostart

[Run]
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File ""{app}\scripts\install-host.ps1"" -HostExe ""{app}\{#HostExeName}"""; Flags: runhidden waituntilterminated; StatusMsg: "Registering browser Native Messaging Host..."
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File ""{app}\scripts\uninstall-host.ps1"""; Flags: runhidden waituntilterminated; RunOnceId: "MagicDownUninstallNativeHost"

[Code]
const
  MagicDownMutexName = 'MagicDownSingleInstanceMutex';
  MagicDownUninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{8F6A42B1-9B19-4E8B-9F2A-7C64E8A31D20}_is1';

function EscapePSString(const S: string): string;
begin
  Result := S;
  StringChangeEx(Result, '''', '''''', True);
end;

function GetPreviousInstallDir: string;
begin
  Result := '';
  if not RegQueryStringValue(HKCU, MagicDownUninstallKey, 'InstallLocation', Result) then
    Result := '';
  if Result = '' then
    Result := ExpandConstant('{localappdata}\Programs\{#AppName}');
end;

procedure StopMagicDownProcesses(const AppDir: string);
var
  EscapedDir: string;
  PSCommand: string;
  Params: string;
  ResultCode: Integer;
begin
  if AppDir = '' then
    Exit;

  EscapedDir := EscapePSString(RemoveBackslashUnlessRoot(AppDir));
  PSCommand :=
    '$dir = [System.IO.Path]::GetFullPath(''' + EscapedDir + ''').TrimEnd(''\'') + ''\''; ' +
    '$procs = Get-Process -Name ''magicdown'',''magicdown-host'' -ErrorAction SilentlyContinue | ' +
    'Where-Object { $_.Path -and $_.Path.StartsWith($dir, [System.StringComparison]::OrdinalIgnoreCase) }; ' +
    'if ($procs) { ' +
    '  $procs | ForEach-Object { try { $_.CloseMainWindow() | Out-Null } catch {} }; ' +
    '  Start-Sleep -Milliseconds 800; ' +
    '  $procs = Get-Process -Name ''magicdown'',''magicdown-host'' -ErrorAction SilentlyContinue | ' +
    '  Where-Object { $_.Path -and $_.Path.StartsWith($dir, [System.StringComparison]::OrdinalIgnoreCase) }; ' +
    '  if ($procs) { ' +
    '    $procs | Stop-Process -Force -ErrorAction SilentlyContinue; ' +
    '    $procs | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue; ' +
    '  } ' +
    '}';

  Params := '-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -Command "' + PSCommand + '"';
  Exec('powershell.exe', Params, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function InitializeSetup(): Boolean;
var
  Response: Integer;
begin
  Result := True;
  if CheckForMutexes(MagicDownMutexName) then
  begin
    if not WizardSilent then
    begin
      Response := MsgBox(
        'MagicDown is currently running (possibly minimized to the System Tray).' + #13#10 + #13#10 +
        'Setup must close MagicDown before continuing. Close it now?',
        mbConfirmation, MB_YESNO);
      if Response <> IDYES then
      begin
        Result := False;
        Exit;
      end;
    end;
    StopMagicDownProcesses(GetPreviousInstallDir());
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  // Also stop legacy builds (e.g. v0.1.4/v0.1.5) that lack AppMutex or are hidden in tray,
  // as well as any magicdown-host.exe / "magicdown.exe host" spawned by browser extensions.
  StopMagicDownProcesses(ExpandConstant('{app}'));
  Result := '';
end;

function InitializeUninstall(): Boolean;
var
  Response: Integer;
begin
  Result := True;
  if CheckForMutexes(MagicDownMutexName) and (not UninstallSilent) then
  begin
    Response := MsgBox(
      'MagicDown is currently running (possibly minimized to the System Tray).' + #13#10 + #13#10 +
      'Uninstall must close MagicDown before continuing. Close it now?',
      mbConfirmation, MB_YESNO);
    if Response <> IDYES then
    begin
      Result := False;
      Exit;
    end;
  end;
  StopMagicDownProcesses(ExpandConstant('{app}'));
end;
