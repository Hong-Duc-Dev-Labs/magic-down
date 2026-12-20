; Magic Down — Windows x64 Installer (Inno Setup 6)
; Per-user no-admin default ({localappdata}\Programs\MagicDown), optional All-Users override.
; Supports silent auto-updates: MagicDown-Setup-x64.exe /SILENT /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS

#ifndef MyAppVersion
  #define MyAppVersion "0.1.7"
#endif

#ifndef SourceDir
  #define SourceDir "..\dist\MagicDown-win-x64"
#endif

#ifndef OutputDir
  #define OutputDir "..\dist"
#endif

#define MyAppName "Magic Down"
#define MyAppPublisher "Magic Down Contributors"
#define MyAppURL "https://github.com/Hong-Duc-Dev-Labs/magic-down"
#define MyAppExeName "magicdown-daemon.exe"

[Setup]
SetupIconFile=..\brand\magicdown.ico
AppId={{7E8C3B2A-4D1F-4B9E-9A7C-6F2E1D8B5C4A}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={autopf}\MagicDown
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=MagicDown-Setup-x64
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
; Do NOT set AppMutex here: Inno checks AppMutex before PrepareToInstall runs `--quit`,
; which races silent auto-updates. PrepareToInstall stops the daemon cleanly and waits for
; `Local\MagicDownDaemonSingleton` to clear before replacing files.
CloseApplications=force
RestartApplications=no
ChangesEnvironment=yes
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "autostart"; Description: "Start Magic Down minimized with Windows"; GroupDescription: "Startup:"
Name: "addtopath"; Description: "Add magicdown-cli to user PATH"; GroupDescription: "CLI & Integrations:"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\magicdown-daemon.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\magicdown-ui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\magicdown-nmh.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\magicdown-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\README.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\magicdown-chrome.zip"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\magicdown-firefox.xpi"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\extension-chrome\*"; DestDir: "{app}\extension-chrome"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#SourceDir}\extension-firefox\*"; DestDir: "{app}\extension-firefox"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\{#MyAppName}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autoprograms}\{#MyAppName}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "MagicDown"; ValueData: """{app}\{#MyAppExeName}"" --minimized"; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{app}\{#MyAppExeName}"; Parameters: "--register-nmh"; Flags: runhidden waituntilterminated; StatusMsg: "Registering browser Native Messaging hosts..."
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\{#MyAppExeName}"; Parameters: "--minimized"; Flags: nowait skipifnotsilent

[UninstallRun]
Filename: "{app}\{#MyAppExeName}"; Parameters: "--quit"; Flags: runhidden waituntilterminated; RunOnceId: "StopMagicDownDaemon"
Filename: "{app}\{#MyAppExeName}"; Parameters: "--unregister-nmh"; Flags: runhidden waituntilterminated; RunOnceId: "UnregisterMagicDownNmh"

[Code]
const
  EnvKey = 'Environment';

function PathContainsDir(const PathValue, Dir: string): Boolean;
var
  UpperPath, UpperDir: string;
begin
  UpperPath := ';' + UpperCase(PathValue) + ';';
  UpperDir := ';' + UpperCase(RemoveBackslashUnlessRoot(Dir)) + ';';
  Result := Pos(UpperDir, UpperPath) > 0;
end;

procedure AddDirToUserPath(const Dir: string);
var
  CurrentPath, CleanDir, NewPath: string;
begin
  CleanDir := RemoveBackslashUnlessRoot(Dir);
  if not RegQueryStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', CurrentPath) then
    CurrentPath := '';
  if PathContainsDir(CurrentPath, CleanDir) then
    Exit;
  if CurrentPath = '' then
    NewPath := CleanDir
  else if CurrentPath[Length(CurrentPath)] = ';' then
    NewPath := CurrentPath + CleanDir
  else
    NewPath := CurrentPath + ';' + CleanDir;
  RegWriteExpandStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', NewPath);
end;

procedure RemoveDirFromUserPath(const Dir: string);
var
  CurrentPath, CleanDir, UpperDir, Entry, OutPath: string;
  P: Integer;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', CurrentPath) then
    Exit;
  CleanDir := RemoveBackslashUnlessRoot(Dir);
  UpperDir := UpperCase(CleanDir);
  OutPath := '';
  while CurrentPath <> '' do
  begin
    P := Pos(';', CurrentPath);
    if P > 0 then
    begin
      Entry := Copy(CurrentPath, 1, P - 1);
      Delete(CurrentPath, 1, P);
    end
    else
    begin
      Entry := CurrentPath;
      CurrentPath := '';
    end;
    if (Entry <> '') and (UpperCase(RemoveBackslashUnlessRoot(Entry)) <> UpperDir) then
    begin
      if OutPath = '' then
        OutPath := Entry
      else
        OutPath := OutPath + ';' + Entry;
    end;
  end;
  RegWriteExpandStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', OutPath);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  DaemonExe: string;
  ResultCode: Integer;
  Attempts: Integer;
begin
  Result := '';
  DaemonExe := ExpandConstant('{app}\{#MyAppExeName}');
  if FileExists(DaemonExe) then
  begin
    Exec(DaemonExe, '--quit', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  end;
  { Wait up to 5 seconds for daemon singleton mutex to clear before file replacement. }
  Attempts := 0;
  while CheckForMutexes('Local\MagicDownDaemonSingleton') and (Attempts < 50) do
  begin
    Sleep(100);
    Attempts := Attempts + 1;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
  begin
    AddDirToUserPath(ExpandConstant('{app}'));
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: string;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    RemoveDirFromUserPath(ExpandConstant('{app}'));
    DataDir := ExpandConstant('{localappdata}\MagicDown');
    if (not UninstallSilent) and DirExists(DataDir) then
    begin
      if MsgBox(
        'Do you also want to remove Magic Down download history, settings, and sidecar tools in ' + DataDir + '?',
        mbConfirmation,
        MB_YESNO or MB_DEFBUTTON2
      ) = IDYES then
      begin
        DelTree(DataDir, True, True, True);
      end;
    end;
  end;
end;
