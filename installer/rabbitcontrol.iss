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
Filename: "{sys}\net.exe"; Parameters: "stop RabbitControlDaemon"; Flags: runhidden waituntilterminated; RunOnceId: "StopDaemon"
Filename: "{app}\rc-daemon.exe"; Parameters: "teardown"; Flags: runhidden waituntilterminated; RunOnceId: "TeardownDaemon"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /T /IM rabbitcontrol-win.exe /IM rc-host-agent.exe /IM rabbitcontrol.exe /IM rc-daemon.exe /IM rc-cli.exe"; Flags: runhidden waituntilterminated; RunOnceId: "KillRunningProcesses"

[UninstallDelete]
Type: filesandordirs; Name: "{app}\Update"

[Code]
var
  DaemonWasRunning: Boolean;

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

function IsProcessRunning(const ImageName: String): Boolean;
var
  ResultCode: Integer;
begin
  Result := Exec(
    ExpandConstant('{sys}\cmd.exe'),
    '/C tasklist /NH /FI "IMAGENAME eq ' + ImageName + '" | findstr /I "' + ImageName + '"',
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  ) and (ResultCode = 0);
end;

procedure KillProcess(const ImageName: String);
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /T /IM ' + ImageName, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
  Retry: Integer;
begin
  Result := '';
  DaemonWasRunning := False;

  // 停服前记录守护服务是否在跑，安装完成后按需恢复
  if Exec(ExpandConstant('{sys}\cmd.exe'), '/C sc.exe query RabbitControlDaemon | findstr /I "RUNNING"', '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
  begin
    if ResultCode = 0 then
      DaemonWasRunning := True;
  end;

  // 同步停止后台服务并等待彻底退出，防止覆盖前仍被占用或再次拉起代理
  Exec(ExpandConstant('{sys}\net.exe'), 'stop RabbitControlDaemon', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);

  KillProcess('rabbitcontrol-win.exe');
  KillProcess('rc-host-agent.exe');
  KillProcess('rabbitcontrol.exe');
  KillProcess('rc-daemon.exe');

  // 轮询确认主进程与后台进程均已退出，释放 DLL 文件句柄后再进入安装阶段
  for Retry := 1 to 15 do
  begin
    if (not IsProcessRunning('rabbitcontrol-win.exe')) and
       (not IsProcessRunning('rc-host-agent.exe')) and
       (not IsProcessRunning('rc-daemon.exe')) then
      Break;
    Sleep(200);
  end;
  Sleep(300);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ResultCode: Integer;
begin
  if (CurStep = ssPostInstall) and DaemonWasRunning then
  begin
    Exec(ExpandConstant('{sys}\net.exe'), 'start RabbitControlDaemon', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  end;
end;
