; NuviraHub setup for Windows.
;
; A wrapper around the installation the program already does by itself
; ("nuvira.exe service install", the same as the app's "Install on this
; computer"): one installation logic to maintain. It copies the program to
; Program Files, installs the service for unattended access, adds the Start menu
; shortcut and the entry in the installed apps (whose uninstall command is the
; program's own).
;
; Server: from the command line (/SERVER=), else from the setup's file name
; (nuvira-setup-host=nuvira.example.com.exe, ",port=N" optional, as for the
; app), else typed in the wizard; empty: the NuviraHub public server.
;
;   nuvira-setup.exe                                  wizard
;   nuvira-setup.exe /S [/SERVER=host[:port]] [/PASSWORD=...] [/KEY=fingerprint]
;                    [/ERRORREPORTS=1 [/ERRORREPORTSPROJECT=1]]
;
; Error reports are off unless the two boxes of the settings page (unchecked)
; or the options say otherwise; the person can change them in the app. Left
; unchecked, the setup does not touch a choice already made (an update).
;
; Built by tools/build-setup.sh: makensis -DPROGRAM=... -DVERSION=... -DOUTFILE=...

Unicode true
ManifestDPIAware true
RequestExecutionLevel admin
SetCompressor /SOLID lzma

!ifndef PROGRAM
  !error "PROGRAM (path of nuvira.exe) is required"
!endif
!ifndef VERSION
  !define VERSION "0.0.1"
!endif
!ifndef OUTFILE
  !define OUTFILE "nuvira-setup.exe"
!endif

Name "NuviraHub"
OutFile "${OUTFILE}"
BrandingText "NuviraHub ${VERSION} · AGPL-3.0"
Icon "..\..\client\app\icons\icon.ico"

VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=0 "ProductName" "NuviraHub"
VIAddVersionKey /LANG=0 "FileDescription" "NuviraHub setup"
VIAddVersionKey /LANG=0 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=0 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=0 "LegalCopyright" "© 2026 Alessandro Blason · AGPL-3.0"

!include "MUI2.nsh"
!include "nsDialogs.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"

!define MUI_ICON "..\..\client\app\icons\icon.ico"
!define MUI_ABORTWARNING

Var Server
; "1" when a service is already installed (its own service.json found): a reinstall.
Var Installed
Var ServerKey
Var Password
Var Password2
Var ServerField
Var PasswordField
Var Password2Field
Var ErrorReports
Var ErrorReportsProject
Var ErrorReportsBox
Var ErrorReportsProjectBox

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "..\..\LICENSE"
Page custom SettingsPage SettingsLeave
!insertmacro MUI_PAGE_INSTFILES
; The app must not run as administrator: started through Explorer, as the person.
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION StartApp
!insertmacro MUI_PAGE_FINISH

; The first one is the fallback; otherwise Windows' language is used.
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Italian"
!insertmacro MUI_LANGUAGE "French"
!insertmacro MUI_LANGUAGE "German"
!insertmacro MUI_LANGUAGE "Spanish"

LangString SettingsTitle ${LANG_ENGLISH} "Server and password"
LangString SettingsTitle ${LANG_ITALIAN} "Server e password"
LangString SettingsTitle ${LANG_FRENCH} "Serveur et mot de passe"
LangString SettingsTitle ${LANG_GERMAN} "Server und Passwort"
LangString SettingsTitle ${LANG_SPANISH} "Servidor y contraseña"

LangString SettingsSubtitle ${LANG_ENGLISH} "This computer will be reachable even when nobody is in front of it."
LangString SettingsSubtitle ${LANG_ITALIAN} "Questo computer sarà raggiungibile anche quando non c'è nessuno davanti."
LangString SettingsSubtitle ${LANG_FRENCH} "Cet ordinateur sera accessible même lorsque personne n'est devant."
LangString SettingsSubtitle ${LANG_GERMAN} "Dieser Computer ist erreichbar, auch wenn niemand davor sitzt."
LangString SettingsSubtitle ${LANG_SPANISH} "Se podrá acceder a este equipo aunque no haya nadie delante."

LangString ServerLabel ${LANG_ENGLISH} "NuviraHub server (leave it empty for the NuviraHub public server):"
LangString ServerLabel ${LANG_ITALIAN} "Server NuviraHub (lascialo vuoto per il server pubblico NuviraHub):"
LangString ServerLabel ${LANG_FRENCH} "Serveur NuviraHub (laisse vide pour le serveur public NuviraHub) :"
LangString ServerLabel ${LANG_GERMAN} "NuviraHub-Server (leer lassen für den öffentlichen NuviraHub-Server):"
LangString ServerLabel ${LANG_SPANISH} "Servidor NuviraHub (déjalo vacío para el servidor público de NuviraHub):"

LangString PasswordLabel ${LANG_ENGLISH} "Permanent password (empty: one is generated and shown at the end):"
LangString PasswordLabel ${LANG_ITALIAN} "Password permanente (vuota: viene generata e mostrata alla fine):"
LangString PasswordLabel ${LANG_FRENCH} "Mot de passe permanent (vide : il est généré et affiché à la fin) :"
LangString PasswordLabel ${LANG_GERMAN} "Dauerhaftes Passwort (leer: wird erzeugt und am Ende angezeigt):"
LangString PasswordLabel ${LANG_SPANISH} "Contraseña permanente (vacía: se genera y se muestra al final):"

LangString PasswordKeptLabel ${LANG_ENGLISH} "Permanent password (empty: the current one is kept):"
LangString PasswordKeptLabel ${LANG_ITALIAN} "Password permanente (vuota: resta quella attuale):"
LangString PasswordKeptLabel ${LANG_FRENCH} "Mot de passe permanent (vide : l'actuel est conservé) :"
LangString PasswordKeptLabel ${LANG_GERMAN} "Dauerhaftes Passwort (leer: das aktuelle bleibt):"
LangString PasswordKeptLabel ${LANG_SPANISH} "Contraseña permanente (vacía: se mantiene la actual):"

LangString Password2Label ${LANG_ENGLISH} "Repeat the password:"
LangString Password2Label ${LANG_ITALIAN} "Ripeti la password:"
LangString Password2Label ${LANG_FRENCH} "Répète le mot de passe :"
LangString Password2Label ${LANG_GERMAN} "Passwort wiederholen:"
LangString Password2Label ${LANG_SPANISH} "Repite la contraseña:"

LangString PasswordMismatch ${LANG_ENGLISH} "The two passwords do not match."
LangString PasswordMismatch ${LANG_ITALIAN} "Le due password non coincidono."
LangString PasswordMismatch ${LANG_FRENCH} "Les deux mots de passe ne correspondent pas."
LangString PasswordMismatch ${LANG_GERMAN} "Die beiden Passwörter stimmen nicht überein."
LangString PasswordMismatch ${LANG_SPANISH} "Las dos contraseñas no coinciden."

LangString PasswordShort ${LANG_ENGLISH} "The permanent password must have at least 8 characters."
LangString PasswordShort ${LANG_ITALIAN} "La password permanente deve avere almeno 8 caratteri."
LangString PasswordShort ${LANG_FRENCH} "Le mot de passe permanent doit comporter au moins 8 caractères."
LangString PasswordShort ${LANG_GERMAN} "Das dauerhafte Passwort muss mindestens 8 Zeichen haben."
LangString PasswordShort ${LANG_SPANISH} "La contraseña permanente debe tener al menos 8 caracteres."

LangString ErrorReportsLabel ${LANG_ENGLISH} "Send error reports when NuviraHub crashes (to your NuviraHub server)"
LangString ErrorReportsLabel ${LANG_ITALIAN} "Invia le segnalazioni di errore quando NuviraHub si blocca (al tuo server NuviraHub)"
LangString ErrorReportsLabel ${LANG_FRENCH} "Envoyer les rapports d'erreur quand NuviraHub plante (à ton serveur NuviraHub)"
LangString ErrorReportsLabel ${LANG_GERMAN} "Fehlerberichte senden, wenn NuviraHub abstürzt (an deinen NuviraHub-Server)"
LangString ErrorReportsLabel ${LANG_SPANISH} "Enviar informes de errores cuando NuviraHub falle (a tu servidor NuviraHub)"

LangString ErrorReportsProjectLabel ${LANG_ENGLISH} "Also send them to the NuviraHub developers, to help improve NuviraHub"
LangString ErrorReportsProjectLabel ${LANG_ITALIAN} "Inviale anche agli sviluppatori di NuviraHub, per aiutare a migliorarlo"
LangString ErrorReportsProjectLabel ${LANG_FRENCH} "Les envoyer aussi aux développeurs de NuviraHub, pour aider à l'améliorer"
LangString ErrorReportsProjectLabel ${LANG_GERMAN} "Auch an die NuviraHub-Entwickler senden, um NuviraHub zu verbessern"
LangString ErrorReportsProjectLabel ${LANG_SPANISH} "Enviarlos también a los desarrolladores de NuviraHub, para ayudar a mejorarlo"

LangString Installing ${LANG_ENGLISH} "Installing NuviraHub and its service (up to a minute)..."
LangString Installing ${LANG_ITALIAN} "Installazione di NuviraHub e del servizio (fino a un minuto)..."
LangString Installing ${LANG_FRENCH} "Installation de NuviraHub et de son service (jusqu'à une minute)..."
LangString Installing ${LANG_GERMAN} "NuviraHub und sein Dienst werden installiert (bis zu einer Minute)..."
LangString Installing ${LANG_SPANISH} "Instalando NuviraHub y su servicio (hasta un minuto)..."

LangString Failed ${LANG_ENGLISH} "The installation failed:"
LangString Failed ${LANG_ITALIAN} "L'installazione non è riuscita:"
LangString Failed ${LANG_FRENCH} "L'installation a échoué :"
LangString Failed ${LANG_GERMAN} "Die Installation ist fehlgeschlagen:"
LangString Failed ${LANG_SPANISH} "La instalación no se completó:"

LangString Done ${LANG_ENGLISH} "NuviraHub is installed. Device ID:"
LangString Done ${LANG_ITALIAN} "NuviraHub è installato. ID del dispositivo:"
LangString Done ${LANG_FRENCH} "NuviraHub est installé. ID de l'appareil :"
LangString Done ${LANG_GERMAN} "NuviraHub ist installiert. Geräte-ID:"
LangString Done ${LANG_SPANISH} "NuviraHub está instalado. ID del dispositivo:"

LangString GeneratedPassword ${LANG_ENGLISH} "Permanent password (write it down: it is shown only now):"
LangString GeneratedPassword ${LANG_ITALIAN} "Password permanente (annotala: viene mostrata solo ora):"
LangString GeneratedPassword ${LANG_FRENCH} "Mot de passe permanent (note-le : il n'est affiché que maintenant) :"
LangString GeneratedPassword ${LANG_GERMAN} "Dauerhaftes Passwort (notier es dir: Es wird nur jetzt angezeigt):"
LangString GeneratedPassword ${LANG_SPANISH} "Contraseña permanente (anótala: solo se muestra ahora):"

; --- server from the file name ------------------------------------------------

; What follows NEEDLE in $R0, up to the end, into $R1 ("" if absent).
!macro After NEEDLE
  Push $R2
  Push $R3
  Push $R4
  StrCpy $R1 ""
  StrLen $R3 `${NEEDLE}`
  StrCpy $R2 0
  ${Do}
    StrCpy $R4 $R0 $R3 $R2
    ${If} $R4 == ""
      ${Break}
    ${EndIf}
    ${If} $R4 == `${NEEDLE}`
      IntOp $R2 $R2 + $R3
      StrCpy $R1 $R0 "" $R2
      ${Break}
    ${EndIf}
    IntOp $R2 $R2 + 1
  ${Loop}
  Pop $R4
  Pop $R3
  Pop $R2
!macroend

; $R1 up to the first STOP character (excluded).
!macro CutAt STOP
  Push $R2
  Push $R3
  Push $R4
  StrCpy $R2 0
  StrCpy $R3 ""
  ${Do}
    StrCpy $R4 $R1 1 $R2
    ${If} $R4 == ""
    ${OrIf} $R4 == `${STOP}`
      ${Break}
    ${EndIf}
    StrCpy $R3 "$R3$R4"
    IntOp $R2 $R2 + 1
  ${Loop}
  StrCpy $R1 $R3
  Pop $R4
  Pop $R3
  Pop $R2
!macroend

; Value of "<name>=" in $R0 (the file name), up to "," or the end, into $R1.
!macro OptionFromName NAME
  !insertmacro After "${NAME}="
  !insertmacro CutAt ","
!macroend

Function ServerFromFileName
  ; Without ".exe" and without the " (1)" a browser adds to a repeated download.
  StrCpy $R0 $EXEFILE -4
  ${GetFileName} $R0 $R0
  Push $R0
  Call TrimCopySuffix
  Pop $R0
  !insertmacro OptionFromName "host"
  ${If} $R1 != ""
    StrCpy $Server $R1
    !insertmacro OptionFromName "port"
    ${If} $R1 != ""
      StrCpy $Server "$Server:$R1"
    ${EndIf}
    !insertmacro OptionFromName "key"
    StrCpy $ServerKey $R1
  ${EndIf}
FunctionEnd

; "name (12)" → "name".
Function TrimCopySuffix
  Exch $0
  Push $1
  Push $2
  StrCpy $1 $0 1 -1
  ${If} $1 == ")"
    StrLen $2 $0
    ${Do}
      IntOp $2 $2 - 1
      ${If} $2 < 2
        ${Break}
      ${EndIf}
      StrCpy $1 $0 2 $2
      ${If} $1 == " ("
        StrCpy $0 $0 $2
        ${Break}
      ${EndIf}
    ${Loop}
  ${EndIf}
  Pop $2
  Pop $1
  Exch $0
FunctionEnd

; $R1 = "1" when the service.json in ProgramData belongs to the administrators or the
; system. Any user can create that folder before the first installation: a file of
; theirs would choose the server this PC is controlled through (the service itself puts
; such a folder aside, but only later). SE_FILE_OBJECT = 1, OWNER = 1;
; WinLocalSystemSid = 22, WinBuiltinAdministratorsSid = 26.
Function InstalledSettingsTrusted
  StrCpy $R1 "0"
  ReadEnvStr $2 PROGRAMDATA
  ${IfNot} ${FileExists} "$2\nuvira\service.json"
    Return
  ${EndIf}
  System::Call 'advapi32::GetNamedSecurityInfoW(w "$2\nuvira\service.json", i 1, i 1, *p .r5, p 0, p 0, p 0, *p .r6) i .r7'
  ${If} $7 != 0
    Return
  ${EndIf}
  System::Call 'advapi32::IsWellKnownSid(p r5, i 22) i .r7'
  ${If} $7 == 0
    System::Call 'advapi32::IsWellKnownSid(p r5, i 26) i .r7'
  ${EndIf}
  System::Call 'kernel32::LocalFree(p r6)'
  ${If} $7 != 0
    StrCpy $R1 "1"
  ${EndIf}
FunctionEnd

; The installed service's server and key ("server": "..." lines of the pretty
; service.json): a reinstall keeps them unless the command line or the file name
; gives others. Before, an empty field meant the public server, so setup.exe moved a
; self-hosted PC to it and dropped its key (PC-LABORATORIO, 2026-12-14).
Function ServerFromInstalled
  ReadEnvStr $2 PROGRAMDATA
  ClearErrors
  FileOpen $2 "$2\nuvira\service.json" r
  ${If} ${Errors}
    Return
  ${EndIf}
  StrCpy $3 ""
  StrCpy $4 ""
  ${Do}
    ClearErrors
    FileRead $2 $R0
    ${If} ${Errors}
      ${Break}
    ${EndIf}
    !insertmacro After `"server": "`
    ${If} $R1 != ""
      !insertmacro CutAt `"`
      StrCpy $3 $R1
    ${EndIf}
    !insertmacro After `"server_key": "`
    ${If} $R1 != ""
      !insertmacro CutAt `"`
      StrCpy $4 $R1
    ${EndIf}
  ${Loop}
  FileClose $2
  StrCpy $Server $3
  ${If} $ServerKey == ""
    StrCpy $ServerKey $4
  ${EndIf}
FunctionEnd

Function .onInit
  ; A reinstall (the password label says the current one is kept), also when the
  ; server comes from the command line or the file name.
  Call InstalledSettingsTrusted
  StrCpy $Installed $R1
  ${GetParameters} $R9
  ClearErrors
  ${GetOptions} $R9 "/SERVER=" $Server
  ${If} ${Errors}
    StrCpy $Server ""
    Call ServerFromFileName
    ${If} $Server == ""
    ${AndIf} $Installed == "1"
      Call ServerFromInstalled
    ${EndIf}
  ${EndIf}
  ClearErrors
  ${GetOptions} $R9 "/KEY=" $R1
  ${IfNot} ${Errors}
    StrCpy $ServerKey $R1
  ${EndIf}
  ClearErrors
  ${GetOptions} $R9 "/PASSWORD=" $Password
  ${If} ${Errors}
    StrCpy $Password ""
  ${EndIf}
  StrCpy $Password2 $Password
  ; Error reports: off unless asked.
  ClearErrors
  ${GetOptions} $R9 "/ERRORREPORTS=" $ErrorReports
  ${If} ${Errors}
  ${OrIf} $ErrorReports != "1"
    StrCpy $ErrorReports "0"
  ${EndIf}
  ClearErrors
  ${GetOptions} $R9 "/ERRORREPORTSPROJECT=" $ErrorReportsProject
  ${If} ${Errors}
  ${OrIf} $ErrorReportsProject != "1"
  ${OrIf} $ErrorReports != "1"
    StrCpy $ErrorReportsProject "0"
  ${EndIf}
FunctionEnd

; --- settings page --------------------------------------------------------------

Function SettingsPage
  !insertmacro MUI_HEADER_TEXT "$(SettingsTitle)" "$(SettingsSubtitle)"
  nsDialogs::Create 1018
  Pop $0
  ${NSD_CreateLabel} 0 0 100% 12u "$(ServerLabel)"
  ${NSD_CreateText} 0 13u 100% 13u $Server
  Pop $ServerField
  ${If} $Installed == "1"
    ${NSD_CreateLabel} 0 38u 100% 12u "$(PasswordKeptLabel)"
  ${Else}
    ${NSD_CreateLabel} 0 38u 100% 12u "$(PasswordLabel)"
  ${EndIf}
  ${NSD_CreatePassword} 0 51u 100% 13u $Password
  Pop $PasswordField
  ${NSD_CreateLabel} 0 72u 100% 12u "$(Password2Label)"
  ${NSD_CreatePassword} 0 85u 100% 13u $Password2
  Pop $Password2Field
  ${NSD_CreateCheckbox} 0 106u 100% 12u "$(ErrorReportsLabel)"
  Pop $ErrorReportsBox
  ${If} $ErrorReports == "1"
    ${NSD_Check} $ErrorReportsBox
  ${EndIf}
  ${NSD_CreateCheckbox} 10u 120u -10u 12u "$(ErrorReportsProjectLabel)"
  Pop $ErrorReportsProjectBox
  ${If} $ErrorReportsProject == "1"
    ${NSD_Check} $ErrorReportsProjectBox
  ${EndIf}
  ; The developers' copy only together with the first box: as in the app, the
  ; second box is usable only while the first is checked.
  ${NSD_OnClick} $ErrorReportsBox ErrorReportsClicked
  Call ErrorReportsSync
  nsDialogs::Show
FunctionEnd

Function ErrorReportsClicked
  Pop $0
  Call ErrorReportsSync
FunctionEnd

Function ErrorReportsSync
  ${NSD_GetState} $ErrorReportsBox $0
  ${If} $0 == ${BST_CHECKED}
    EnableWindow $ErrorReportsProjectBox 1
  ${Else}
    ${NSD_Uncheck} $ErrorReportsProjectBox
    EnableWindow $ErrorReportsProjectBox 0
  ${EndIf}
FunctionEnd

Function SettingsLeave
  ${NSD_GetText} $ServerField $Server
  ${NSD_GetText} $PasswordField $Password
  ${NSD_GetText} $Password2Field $Password2
  ${NSD_GetState} $ErrorReportsBox $0
  ${NSD_GetState} $ErrorReportsProjectBox $1
  StrCpy $ErrorReports "0"
  StrCpy $ErrorReportsProject "0"
  ${If} $0 == ${BST_CHECKED}
    StrCpy $ErrorReports "1"
    ; The developers' copy only together with the first box.
    ${If} $1 == ${BST_CHECKED}
      StrCpy $ErrorReportsProject "1"
    ${EndIf}
  ${EndIf}
  ${If} $Password != $Password2
    MessageBox MB_ICONEXCLAMATION "$(PasswordMismatch)"
    Abort
  ${EndIf}
  StrLen $0 $Password
  ${If} $0 > 0
  ${AndIf} $0 < 8
    MessageBox MB_ICONEXCLAMATION "$(PasswordShort)"
    Abort
  ${EndIf}
FunctionEnd

; --- installation ---------------------------------------------------------------

; Value of the JSON string field "<name>" in $R0 into $R1 ("" if absent). The
; report is written by the program: flat, no escapes in the fields read here.
!macro JsonField NAME
  !insertmacro After `"${NAME}":"`
  !insertmacro CutAt `"`
!macroend

Section "NuviraHub"
  InitPluginsDir
  SetOutPath $PLUGINSDIR
  File "/oname=$PLUGINSDIR\nuvira.exe" "${PROGRAM}"
  DetailPrint "$(Installing)"

  StrCpy $0 'service install --server "$Server" --report "$PLUGINSDIR\report.json"'
  ; Only a "yes" is passed: unchecked keeps the choice made in the app (an update).
  ${If} $ErrorReports == "1"
    StrCpy $0 '$0 --error-reports 1 --error-reports-project $ErrorReportsProject'
  ${EndIf}
  ${If} $ServerKey != ""
    StrCpy $0 '$0 --server-key $ServerKey'
  ${EndIf}
  ; The password goes in a file, not on the command line (readable by other programs).
  ${If} $Password != ""
    FileOpen $1 "$PLUGINSDIR\password.txt" w
    FileWrite $1 $Password
    FileClose $1
    StrCpy $0 '$0 --password-file "$PLUGINSDIR\password.txt"'
  ${EndIf}
  nsExec::ExecToLog '"$PLUGINSDIR\nuvira.exe" $0'
  Pop $1
  Delete "$PLUGINSDIR\password.txt"

  ClearErrors
  FileOpen $2 "$PLUGINSDIR\report.json" r
  ${If} ${Errors}
    StrCpy $R0 ""
  ${Else}
    FileRead $2 $R0
    FileClose $2
  ${EndIf}
  Delete "$PLUGINSDIR\report.json"

  ${If} $1 != 0
  ${OrIf} $R0 == ""
    !insertmacro JsonField "error"
    MessageBox MB_ICONSTOP "$(Failed)$\r$\n$R1" /SD IDOK
    SetErrorLevel 1
    Abort "$(Failed) $R1"
  ${EndIf}
  !insertmacro JsonField "id"
  StrCpy $R6 $R1
  !insertmacro JsonField "password"
  StrCpy $R7 $R1
  DetailPrint "$(Done) $R6"
  ; Generated only on a first installation without a password (otherwise it is kept,
  ; and only its hash exists).
  ${If} $R7 != ""
    MessageBox MB_ICONINFORMATION "$(Done) $R6$\r$\n$\r$\n$(GeneratedPassword)$\r$\n$R7" /SD IDOK
  ${EndIf}
SectionEnd

Function StartApp
  Exec '"$WINDIR\explorer.exe" "$PROGRAMFILES64\nuvira\nuvira.exe"'
FunctionEnd
