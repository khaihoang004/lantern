; Inno Setup 6 installer script for Lantern Stream (Windows x86_64)
#ifndef MyAppVersion
  #define MyAppVersion "0.3.1"
#endif

#define MyAppName "Lantern Stream"
#define MyAppPublisher "Lantern Stream"
#define MyAppURL "https://github.com/khaihoang004/lantern"
#define MyAppExeName "lantern-app.exe"

[Setup]
AppId={{8F5E3C2B-4D7A-4A1E-9B6C-2E7F1A8D5C30}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}
AppUpdatesURL={#MyAppURL}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=..\..\release-out
OutputBaseFilename=Lantern-Stream-{#MyAppVersion}-windows-x86_64-setup
SetupIconFile=lantern.ico
UninstallDisplayIcon={app}\lantern.ico
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64
ArchitecturesInstallIn64BitMode=x64
CloseApplications=force

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "..\..\dist\*"; DestDir: "{app}"; Excludes: "*.bat"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "lantern.ico"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\lantern.ico"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\lantern.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
procedure StopRunningLantern();
var
  ResultCode: Integer;
begin
  Exec('taskkill.exe', '/F /IM lantern-app.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill.exe', '/F /IM lantern-host.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningLantern();
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  StopRunningLantern();
  Result := True;
end;
