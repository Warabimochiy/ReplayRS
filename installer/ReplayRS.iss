#define MyAppName "ReplayRS"
#ifndef MyAppVersion
  #define MyAppVersion "2.1.1"
#endif
#define MyAppPublisher "ReplayRS"
#define MyAppExeName "ReplayRS.exe"
#ifndef X64ExePath
  #define X64ExePath "..\target\x86_64-pc-windows-gnullvm\release\" + MyAppExeName
#endif
#ifndef X86ExePath
  #define X86ExePath "..\target\i686-pc-windows-gnullvm\release\" + MyAppExeName
#endif

[Setup]
AppId={{B8F3C914-7D2A-4E6B-9A41-5C8D3E1F2A90}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible x86compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=ReplayRS-Setup
SetupIconFile=..\assets\app.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName} {#MyAppVersion}
Compression=lzma2/ultra64
SolidCompression=yes
#if VER >= 0x06060000
WizardStyle=modern dynamic windows11
#else
WizardStyle=modern
#endif
ShowLanguageDialog=auto
CloseApplications=yes
CloseApplicationsFilter=*.exe
RestartApplications=no
MinVersion=10.0.17763
VersionInfoVersion={#MyAppVersion}.0
VersionInfoProductName={#MyAppName}
VersionInfoDescription={#MyAppName} Setup (x64 / x86 Universal)

[Languages]
; List English first so unmatched OS UI languages (e.g., ZH-CN) default to English when ShowLanguageDialog=auto
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "japanese"; MessagesFile: "compiler:Languages\Japanese.isl"
Name: "korean"; MessagesFile: "compiler:Languages\Korean.isl"

[CustomMessages]
japanese.AutoStartTask=Windows 起動時に ReplayRS を自動起動する
japanese.OpenSettingsMenu=ReplayRS 設定を開く
japanese.RemoveSettingsPrompt=ReplayRS の設定ファイル (%APPDATA%\ReplayRS) も削除しますか？%n※保存済みの録画動画ファイルは削除されません。
english.AutoStartTask=Launch ReplayRS automatically when Windows starts
english.OpenSettingsMenu=Open ReplayRS Settings
english.RemoveSettingsPrompt=Also remove ReplayRS settings (%APPDATA%\ReplayRS)?%nSaved video recordings will NOT be deleted.
korean.AutoStartTask=Windows 시작 시 ReplayRS 자동 실행
korean.OpenSettingsMenu=ReplayRS 설정 열기
korean.RemoveSettingsPrompt=ReplayRS 설정 파일(%APPDATA%\ReplayRS)도 삭제하시겠습니까?%n저장된 녹화 동영상 파일은 삭제되지 않습니다.

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "autostart"; Description: "{cm:AutoStartTask}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
; Automatically installs native 64-bit binary on x64 / ARM64 Windows 11, or 32-bit binary on x86 Windows
Source: "{#X64ExePath}"; DestDir: "{app}"; DestName: "{#MyAppExeName}"; Check: IsX64Compatible; Flags: ignoreversion
Source: "{#X86ExePath}"; DestDir: "{app}"; DestName: "{#MyAppExeName}"; Check: not IsX64Compatible; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"
Name: "{group}\{cm:OpenSettingsMenu}"; Filename: "{app}\{#MyAppExeName}"; Parameters: "--settings"; IconFilename: "{app}\{#MyAppExeName}"
Name: "{group}\{cm:UninstallProgram,{#MyAppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
; Clean up legacy AmdReplayRS Run entry only when autostart task is selected
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "AmdReplayRS"; Tasks: autostart; Flags: deletevalue
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "ReplayRS"; ValueData: """{app}\{#MyAppExeName}"""; Tasks: autostart

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  RunVal: String;
  ExpectedVal: String;
  ConfigDir: String;
begin
  if CurUninstallStep = usUninstall then
  begin
    { Remove HKCU Run entry ONLY if it points to this uninstalled instance }
    ExpectedVal := '"' + ExpandConstant('{app}\{#MyAppExeName}') + '"';
    if RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'ReplayRS', RunVal) then
    begin
      if CompareText(RunVal, ExpectedVal) = 0 then
        RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'ReplayRS');
    end;
  end
  else if CurUninstallStep = usPostUninstall then
  begin
    ConfigDir := ExpandConstant('{userappdata}\{#MyAppName}');
    if (not UninstallSilent) and DirExists(ConfigDir) then
    begin
      if MsgBox(CustomMessage('RemoveSettingsPrompt'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
        DelTree(ConfigDir, True, True, True);
    end;
  end;
end;
