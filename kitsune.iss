#define MyAppName "Kitsune"
#define MyAppVersion "0.1.0"
#define MyAppPublisher "Kitsune contributors"
#define MyAppExeName "kitsune-gui.exe"

[Setup]
AppId={{7D59C5A0-6B1E-4D7B-9E5A-6B3C9E10F2A4}}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={localappdata}\Programs\Kitsune
DefaultGroupName={#MyAppName}
PrivilegesRequired=lowest
OutputDir=dist
OutputBaseFilename=Kitsune-Setup-{#MyAppVersion}
SetupIconFile=resources\icon.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

[Files]
Source: "target\release\kitsune.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "target\release\kitsune-gui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "resources\blood-tools\windows-x64\*.exe"; DestDir: "{app}\resources\blood-tools\windows-x64"; Flags: ignoreversion
Source: "blood-tools.lock.json"; DestDir: "{app}\resources\blood-tools\windows-x64"; Flags: ignoreversion
Source: "resources\blood-tools\LICENSE"; DestDir: "{app}\resources\blood-tools"; Flags: ignoreversion
Source: "README.md"; DestDir: "{app}"; Flags: ignoreversion isreadme
Source: "LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "resources\icon.ico"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\Kitsune"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"
Name: "{userdesktop}\Kitsune"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Tasks]
Name: "desktopicon"; Description: "Crear acceso directo en el escritorio"; GroupDescription: "Accesos directos:"

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "Iniciar Kitsune"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; Limpieza segura al desinstalar: solo artefactos/cachés regenerables del
; directorio global `%USERPROFILE%\.kitsune` (o KITSUNE_HOME).
; Las preferencias y sesiones del usuario (preferences.json, sessions.json)
; se conservan deliberadamente para no borrar datos del usuario. Tampoco se
; toca el workspace por defecto `%USERPROFILE%\Kitsune`.
Type: filesandordirs; Name: "{%USERPROFILE}\.kitsune\artifacts"
Type: filesandordirs; Name: "{%USERPROFILE}\.kitsune\workspace"
Type: files; Name: "{%USERPROFILE}\.kitsune\models_cache.json"
