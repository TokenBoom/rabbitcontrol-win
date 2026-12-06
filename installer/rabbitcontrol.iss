#ifndef MyAppVersion
  #define MyAppVersion "0.1.1"
#endif
#ifndef MyStageDir
  #define MyStageDir "..\dist\rabbitcontrol-win-v0.1.1"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\dist"
#endif
#ifndef MyOutputBaseFilename
  #define MyOutputBaseFilename "rabbitcontrol-win-v0.1.1-setup"
#endif

[Setup]
AppId={{8D6E4A7C-9F3B-4E21-B1C4-7A2E8F5C3D19}
AppName=RabbitControl
AppVersion={#MyAppVersion}
AppVerName=RabbitControl {#MyAppVersion}
AppPublisher=TokenBoom
AppPublisherURL=https://github.com/TokenBoom/rabbitcontrol-win
AppSupportURL=https://github.com/TokenBoom/rabbitcontrol-win/issues
AppUpdatesURL=https://github.com/TokenBoom/rabbitcontrol-win/releases
DefaultDirName={autopf}\RabbitControl
DefaultGroupName=RabbitControl
AllowNoIcons=yes
ArchitecturesAllowed=x64
ArchitecturesInstallIn64BitMode=x64
PrivilegesRequired=admin
SetupIconFile=..\crates\rc-ui\app.ico
UninstallDisplayIcon={app}\rabbitcontrol.exe
UninstallDisplayName=RabbitControl
OutputDir={#MyOutputDir}
OutputBaseFilename={#MyOutputBaseFilename}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Dirs]
Name: "{app}\Update"; Permissions: users-modify

[Files]
Source: "{#MyStageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\RabbitControl"; Filename: "{app}\rabbitcontrol.exe"
Name: "{group}\{cm:UninstallProgram,RabbitControl}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\RabbitControl"; Filename: "{app}\rabbitcontrol.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\rabbitcontrol.exe"; Description: "{cm:LaunchProgram,RabbitControl}"; Flags: nowait postinstall skipifsilent
; 仅在自动更新静默安装传入特定参数时自动拉起新版应用
Filename: "{app}\rabbitcontrol.exe"; Flags: nowait postinstall; Check: IsAutoUpdate

[UninstallRun]
Filename: "{app}\rc-daemon.exe"; Parameters: "teardown"; Flags: runhidden waituntilterminated; RunOnceId: "TeardownDaemon"
Filename: "taskkill.exe"; Parameters: "/F /IM rc-host-agent.exe /IM rabbitcontrol-win.exe"; Flags: runhidden waituntilterminated; RunOnceId: "KillRunningProcesses"

[UninstallDelete]
Type: filesandordirs; Name: "{app}\Update"

[Code]
function IsAutoUpdate(): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), '/RC_AUTOUPDATE') = 0 then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
  DaemonPath: String;
begin
  Result := '';
  // 覆盖升级前先停掉已有后台服务与用户态进程，避免可执行文件被占用导致写入失败
  DaemonPath := ExpandConstant('{app}\rc-daemon.exe');
  if FileExists(DaemonPath) then
    Exec(DaemonPath, 'stop', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill.exe', '/F /IM rc-host-agent.exe /IM rabbitcontrol-win.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;
