; ClipZero installer (Inno Setup 6). Built by scripts\release.ps1:
;   ISCC.exe /DVersion=0.9.0 installer\clipzero.iss
; Per-user install (no admin prompt) into %LOCALAPPDATA%\Programs\ClipZero.
; Silent mode (/SILENT) is used by ClipZero's own updater.

#ifndef Version
  #error Pass the version: ISCC /DVersion=x.y.z
#endif
#define AppGuid "C6BDA2C1-874E-4016-982A-2DEB7093FB9E"
; Must match update::APP_ID in src/update.rs.
#define AppUserModelID "ClipZero.ClipZero"
; Must match CLASS in src/app.rs; 0x0111 = WM_COMMAND, 16 = ID_EXIT.
#define AppWindowClass "ClipZero.Background"

[Setup]
; "{{" is Inno's escape for a literal "{".
AppId={{{#AppGuid}}
AppName=ClipZero
AppVersion={#Version}
AppVerName=ClipZero {#Version}
AppPublisher=ClipZero
AppPublisherURL=https://clipzero.app
AppSupportURL=https://clipzero.app
AppUpdatesURL=https://clipzero.app
DefaultDirName={autopf}\ClipZero
DisableDirPage=auto
DisableProgramGroupPage=yes
DisableReadyPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Windows 10 2004 (Windows Graphics Capture with window capture).
MinVersion=10.0.19041
OutputDir=..\dist
OutputBaseFilename=ClipZero-Setup-{#Version}
SetupIconFile=..\assets\clipzero.ico
UninstallDisplayIcon={app}\clipzero.exe
UninstallDisplayName=ClipZero
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
; ClipZero is closed by the [Code] below; this only catches other processes holding files.
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "startup"; Description: "Start ClipZero when Windows starts (it waits in the tray and records games)"; Check: not IsUpgrade
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[Files]
Source: "..\target\release\clipzero.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\THIRD_PARTY_LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\ClipZero"; Filename: "{app}\clipzero.exe"; AppUserModelID: "{#AppUserModelID}"
Name: "{autodesktop}\ClipZero"; Filename: "{app}\clipzero.exe"; Tasks: desktopicon

[Registry]
; The same value ClipZero's own "Launch on Windows startup" setting writes (src/autostart.rs).
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "ClipZero"; ValueData: """{app}\clipzero.exe"" --background"; Tasks: startup

[Run]
Filename: "{app}\clipzero.exe"; Description: "Start ClipZero"; Flags: nowait postinstall skipifsilent
; After an update started from ClipZero, start it again.
Filename: "{app}\clipzero.exe"; Flags: nowait; Check: WizardSilent

[Code]
function IsUpgrade: Boolean;
begin
  Result := RegKeyExists(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{' + '{#AppGuid}' + '}_is1');
end;

{ Asks a running ClipZero to exit the way the tray menu's Exit does, so a clip being
  saved is finished first. }
procedure CloseClipZero;
var
  Wnd: HWND;
  Waited: Integer;
begin
  Wnd := FindWindowByClassName('{#AppWindowClass}');
  if Wnd = 0 then Exit;
  PostMessage(Wnd, $0111, 16, 0);
  Waited := 0;
  while (FindWindowByClassName('{#AppWindowClass}') <> 0) and (Waited < 15000) do
  begin
    Sleep(250);
    Waited := Waited + 250;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  CloseClipZero;
  Result := '';
end;

function InitializeUninstall: Boolean;
begin
  CloseClipZero;
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  ResultCode: Integer;
begin
  { Before the files go: clipzero.exe is still there to remove its secrets. }
  if CurUninstallStep = usUninstall then
  begin
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'ClipZero');
    if not UninstallSilent and
       (MsgBox('Also delete ClipZero''s settings, cloud sign-ins, upload queue, compressed copies and log?' + #13#10#13#10 +
               'Your clips are not deleted either way.', mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES) then
    begin
      { S3 keys and Google sign-ins live in Windows Credential Manager. }
      Exec(ExpandConstant('{app}\clipzero.exe'), '--forget', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
      DelTree(ExpandConstant('{userappdata}\ClipZero'), True, True, True);
      DelTree(ExpandConstant('{localappdata}\ClipZero'), True, True, True);
    end;
  end;
end;
