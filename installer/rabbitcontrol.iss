#ifndef MyAppVersion
  #define MyAppVersion "0.1.1"
#endif
#ifndef MyAppNumericVersion
  #define MyAppNumericVersion "0.1.1"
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
VersionInfoVersion={#MyAppNumericVersion}
VersionInfoTextVersion={#MyAppVersion}
VersionInfoProductVersion={#MyAppNumericVersion}
VersionInfoProductTextVersion={#MyAppVersion}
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
Name: "installservice"; Description: "Install background service (supports lock screen, UAC, and elevated windows)"; GroupDescription: "Background Service:"

[Dirs]
Name: "{app}\Update"; Permissions: users-modify

[Files]
Source: "{#MyStageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\RabbitControl"; Filename: "{app}\rabbitcontrol.exe"
Name: "{group}\{cm:UninstallProgram,RabbitControl}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\RabbitControl"; Filename: "{app}\rabbitcontrol.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\rabbitcontrol.exe"; Description: "{cm:LaunchProgram,RabbitControl}"; Flags: nowait postinstall skipifsilent runasoriginaluser
; 仅在自动更新静默安装传入特定参数时自动拉起新版应用（以原登录普通用户身份启动）
Filename: "{app}\rabbitcontrol.exe"; Flags: nowait postinstall runasoriginaluser; Check: IsAutoUpdate

[UninstallRun]
Filename: "{sys}\net.exe"; Parameters: "stop RabbitControlDaemon"; Flags: runhidden waituntilterminated; RunOnceId: "StopDaemon"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /T /IM rabbitcontrol-win.exe /IM rc-host-agent.exe /IM rabbitcontrol.exe /IM rc-daemon.exe /IM rc-cli.exe /IM rcctl.exe"; Flags: runhidden waituntilterminated; RunOnceId: "KillRunningProcesses"
Filename: "{app}\rc-daemon.exe"; Parameters: "teardown --purge"; Flags: runhidden waituntilterminated; RunOnceId: "TeardownDaemon"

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

function IsRemoteUpdate(): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), '/RC_REMOTE_UPDATE') = 0 then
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

procedure KillProcessNoTree(const ImageName: String);
var
  ResultCode: Integer;
begin
  // 远程升级由 rc-daemon.exe 拉起安装程序时绝不使用 /T，避免进程树误杀安装程序自身。
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM ' + ImageName, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function IsServiceOptedOut(): Boolean;
var
  OptOut: Cardinal;
begin
  Result := False;
  if RegQueryDWordValue(HKLM, 'SOFTWARE\RabbitControl', 'ServiceOptOut', OptOut) then
  begin
    if OptOut = 1 then
      Result := True;
  end;
end;

function IsDaemonRunning(): Boolean;
var
  ResultCode: Integer;
begin
  Result := Exec(
    ExpandConstant('{sys}\cmd.exe'),
    '/C sc.exe query RabbitControlDaemon | findstr /I "RUNNING"',
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  ) and (ResultCode = 0);
end;

function IsDaemonStoppedOrAbsent(): Boolean;
var
  ResultCode: Integer;
begin
  if Exec(
    ExpandConstant('{sys}\sc.exe'),
    'query RabbitControlDaemon',
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  ) and (ResultCode = 1060) then
  begin
    Result := True;
    Exit;
  end;
  Result := Exec(
    ExpandConstant('{sys}\cmd.exe'),
    '/C sc.exe query RabbitControlDaemon | findstr /I "STOPPED"',
    '',
    SW_HIDE,
    ewWaitUntilTerminated,
    ResultCode
  ) and (ResultCode = 0);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
  Retry: Integer;
begin
  Result := '';
  DaemonWasRunning := IsDaemonRunning();

  // 同步停止后台服务并轮询等待进入 STOPPED（最长 10 秒）
  if not IsDaemonStoppedOrAbsent() then
  begin
    Exec(ExpandConstant('{sys}\net.exe'), 'stop RabbitControlDaemon', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    for Retry := 1 to 20 do
    begin
      if IsDaemonStoppedOrAbsent() then
        Break;
      Sleep(500);
    end;
    // 若 10 秒仍未停稳、即将强杀，先清空 SCM 失败自动重启策略，避免 5 秒后被 SCM 复活锁住目标文件
    if not IsDaemonStoppedOrAbsent() then
    begin
      Exec(
        ExpandConstant('{sys}\sc.exe'),
        'failure RabbitControlDaemon reset= 0 actions= ""',
        '',
        SW_HIDE,
        ewWaitUntilTerminated,
        ResultCode
      );
    end;
  end;

  KillProcess('rabbitcontrol-win.exe');
  KillProcess('rc-host-agent.exe');
  KillProcess('rabbitcontrol.exe');
  KillProcessNoTree('rc-daemon.exe');
  KillProcess('rc-cli.exe');
  KillProcess('rcctl.exe');

  // 轮询确认主进程、后台代理、守护/辅助器、诊断工具及 Agent CLI 均已退出，释放全部句柄后再覆盖安装
  for Retry := 1 to 15 do
  begin
    if (not IsProcessRunning('rabbitcontrol-win.exe')) and
       (not IsProcessRunning('rc-host-agent.exe')) and
       (not IsProcessRunning('rabbitcontrol.exe')) and
       (not IsProcessRunning('rc-daemon.exe')) and
       (not IsProcessRunning('rc-cli.exe')) and
       (not IsProcessRunning('rcctl.exe')) then
      Break;
    Sleep(200);
  end;
  Sleep(300);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ResultCode: Integer;
  ShouldSetupService: Boolean;
begin
  if CurStep = ssPostInstall then
  begin
    if IsAutoUpdate() or IsRemoteUpdate() then
      ShouldSetupService := DaemonWasRunning or (not IsServiceOptedOut())
    else
      ShouldSetupService := WizardIsTaskSelected('installservice');

    if ShouldSetupService then
    begin
      Exec(
        ExpandConstant('{app}\rc-daemon.exe'),
        'setup',
        '',
        SW_HIDE,
        ewWaitUntilTerminated,
        ResultCode
      );
    end;
  end;
end;
