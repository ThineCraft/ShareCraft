; The Windows installer of ShareCraft (design 4.4, installers plan 2).
;
; Built by `cargo xtask installer`, which stages the program folder and runs
;   makensis /INPUTCHARSET UTF8 /DVERSION=<version> /DVERSION_NUMBER=<a.b.c.0> /DSTAGE=<folder>
;            /DOUTFILE=<exe> [/DTEST_BUILD] sharecraft.nsi
;
; The script only asks, copies files, writes the Apps & features entry and runs the server's
; own commands (ruling Q1): `sharecraft-server install-windows <action>` does the system work
; and `sharecraft-server setup` the settings, the database and the first administrator.
; Every one of them runs from the installed $INSTDIR\sharecraft-server.exe, because the
; firewall rules and the services are tied to that program.
;
; Options (also what the pages, installer-pages.nsh, fill in):
;   /DATABASE=own|existing (own)   /ADDRESS=local|proxy|https (local)   /PUBLIC=<url>
;   /PROXIES=<list> (127.0.0.1,::1)   /TLS=acme|files (acme)   /EMAIL=<acme email>
;   /CERT=<file>   /KEY=<file>   /LIVEEDITORS=<list>   /SETUP=later
;   /BRINGOVER=<old ShareCraft state folder>   /BRINGOVERUSER=<account>
; A value with a "/" in it goes in quotes (/PUBLIC="https://share.example.com"): without them
; it is cut at the "/", and the installer refuses it (options.nsh). /SETUP=later copies the
; program and prepares the state folder only; running the installer again finishes it.
;
; Exit codes (ruling Q9): 0 done, 2 failed or refused, 3 a newer ShareCraft is installed. The
; uninstaller (uninstall.exe [/S], below): 0 done, 2 failed or refused.
; Passwords reach setup only on its standard input (ExecWithInput, ruling Q2); a silent install
; carries none (D576). Nothing secret is shown in the details or written anywhere.

Unicode true
ManifestDPIAware true
SetCompressor /SOLID lzma
RequestExecutionLevel admin
AllowSkipFiles off

!ifndef VERSION
  !error "VERSION is not defined; build with cargo xtask installer"
!endif
!ifndef VERSION_NUMBER
  !error "VERSION_NUMBER is not defined; build with cargo xtask installer"
!endif
!ifndef STAGE
  !error "STAGE is not defined; build with cargo xtask installer"
!endif
!ifndef OUTFILE
  !error "OUTFILE is not defined; build with cargo xtask installer"
!endif

!include MUI2.nsh
!include LogicLib.nsh
!include FileFunc.nsh
!include WordFunc.nsh
!include x64.nsh
!include "${__FILEDIR__}\exec-with-input.nsh"
!include "${__FILEDIR__}\options.nsh"
!include "${__FILEDIR__}\uninstall-parts.nsh"

!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\ShareCraft"
!define SERVER_EXE "sharecraft-server.exe"
!define SETTINGS_FILE "sharecraft.env"
; Where install-windows tls-files puts the copies of the certificate and key (ruling S12b).
!define TLS_FOLDER "tls"
!define TLS_CERT_FILE "certificate.pem"
!define TLS_KEY_FILE "key.pem"
; What bring-over prints before each library that has no share login (bring_over::WITHOUT_LOGIN).
!define WITHOUT_LOGIN "file-share library without a share login: "
; Where the old Start-menu entry is put when bringing over, beside the startup shortcut (Q10).
!define START_MENU_OFF "ShareCraft-startmenu.lnk.off"

!ifdef TEST_BUILD
  Name "ShareCraft ${VERSION} (test build, no editors)"
!else
  Name "ShareCraft ${VERSION}"
!endif
OutFile "${OUTFILE}"
; Fixed (ruling Q8); .onInit sets it again so /D= changes nothing.
InstallDir "$PROGRAMFILES64\ShareCraft"
ShowInstDetails show
ShowUninstDetails show
BrandingText "ShareCraft ${VERSION}"

VIProductVersion "${VERSION_NUMBER}"
VIAddVersionKey "ProductName" "ShareCraft"
VIAddVersionKey "CompanyName" "ThineCraft"
VIAddVersionKey "FileDescription" "ShareCraft ${VERSION} Setup"
VIAddVersionKey "FileVersion" "${VERSION_NUMBER}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "ThineCraft; MIT or Apache-2.0"

; The answers: the options, or what the pages fill in.
Var Database          ; own | existing
Var Address           ; local | proxy | https
Var Public            ; https://...
Var Proxies           ; trusted proxy list
Var Tls               ; acme | files
Var AcmeEmail
Var Cert
Var Key
Var LiveEditors
Var SetupLater        ; 1 with /SETUP=later
Var BringOver         ; the old state folder, or empty
Var BringOverUser     ; an account to check bringing over against, or empty
Var DbHost            ; existing database (pages only)
Var DbPort
Var DbName
Var DbUser
Var DbTls             ; 1 to require TLS
Var DbPassword        ; emptied after use
Var AdminEmail        ; the first administrator (pages only)
Var AdminName
Var AdminPassword     ; emptied after use

; Worked out here.
Var StateDir          ; C:\ProgramData\ShareCraft
Var Upgrade           ; 1 when a ShareCraft installed by this installer is there with its settings
Var InstalledVersion  ; its DisplayVersion
Var Exe               ; $INSTDIR\sharecraft-server.exe
Var Output            ; the file each step's output goes to
Var StepName          ; what the running step is called in messages
Var Command           ; its command line
Var Input             ; its standard input (passwords); emptied after use
Var LastLine          ; the last line it printed
Var UpgradeStage      ; 0, or in an upgrade 1 services held, 2 old program removed, 3 registered
Var BroughtOver       ; 1 once bringing over has finished
; The libraries bringing over found without a share login, one a line, for the Welcome and
; finish pages; NoLoginMore is 1 when the list was cut short (NSIS strings hold 1023 characters).
Var NoLoginLibraries
Var NoLoginMore
Var LoginCheckFailed  ; bring-over's line when it could not look for share logins
Var ErrorText         ; what the last command printed from "sharecraft-server: " on
Var ToolExe           ; BringOverCommand: the program, and the folder of its pgsql
Var ToolProgram

; The most characters of library names kept, so that a page's text around them still fits.
!define LIBRARIES_LIMIT 600
!define LOGIN_CHECK_FAILED "could not check the file-share libraries for share logins: "
; What the server prints its errors after (main.rs).
!define ERROR_PREFIX "sharecraft-server: "

!macro ForgetLibraries
  StrCpy $NoLoginLibraries ""
  StrCpy $NoLoginMore 0
  StrCpy $LoginCheckFailed ""
!macroend

!define MUI_ABORTWARNING
; The questions and the finish page (installer-pages.nsh). Not shown by a silent install.
Page custom WelcomeCreate WelcomeLeave
Page custom DatabaseCreate DatabaseLeave
Page custom ExistingCreate ExistingLeave
Page custom AddressCreate AddressLeave
Page custom AdminCreate AdminLeave
!insertmacro MUI_PAGE_INSTFILES
Page custom FinishCreate FinishLeave
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

!insertmacro EXEC_WITH_INPUT_FUNCTION ""

; ---------------------------------------------------------------------------------------------
; Start

; Refuses with `message` and exit code `code`, before anything is changed.
!macro Refuse code message
  MessageBox MB_ICONSTOP|MB_OK "${message}" /SD IDOK
  SetErrorLevel ${code}
  Quit
!macroend

; Refuses option NAME, whose value REASON. A value with a "/" that is not in quotes is cut
; there by GetOptions, so the message asks for quotes.
!macro RefuseOption NAME REASON
  !insertmacro Refuse 2 "/${NAME} ${REASON}. If the value has a $\"/$\", put the value in quotes, for example /PUBLIC=$\"https://share.example.com$\". Nothing was changed."
!macroend

Function .onInit
  SetShellVarContext all
  SetRegView 64
  ${IfNot} ${RunningX64}
    !insertmacro Refuse 2 "ShareCraft needs 64-bit Windows."
  ${EndIf}
  UserInfo::GetAccountType
  Pop $0
  ${If} $0 != "Admin"
    !insertmacro Refuse 2 "Installing ShareCraft needs administrator rights. Run the installer as an administrator."
  ${EndIf}
  StrCpy $INSTDIR "$PROGRAMFILES64\ShareCraft"
  ; $APPDATA in the all-users context is C:\ProgramData (NSIS has no $COMMONAPPDATA).
  StrCpy $StateDir "$APPDATA\ShareCraft"
  StrCpy $Exe "$INSTDIR\${SERVER_EXE}"
  Call ReadOptions
  Call CheckInstalled
  Call CheckSilentAnswers
  InitPluginsDir
  StrCpy $Output "$PLUGINSDIR\output.txt"
  Call StartPages
FunctionEnd

; The options into their variables, each checked.
Function ReadOptions
  Push $R0
  Push $R1
  Push $R8
  Push $R9
  StrCpy $OptionsCut ""
  ${GetParameters} $R0
  !insertmacro ReadOption DATABASE $Database "own"
  !insertmacro ReadOption ADDRESS $Address "local"
  !insertmacro ReadOption PUBLIC $Public ""
  !insertmacro ReadOption PROXIES $Proxies "127.0.0.1,::1"
  !insertmacro ReadOption TLS $Tls "acme"
  !insertmacro ReadOption EMAIL $AcmeEmail ""
  !insertmacro ReadOption CERT $Cert ""
  !insertmacro ReadOption KEY $Key ""
  !insertmacro ReadOption LIVEEDITORS $LiveEditors ""
  !insertmacro ReadOption SETUP $SetupLater ""
  !insertmacro ReadOption BRINGOVER $BringOver ""
  !insertmacro ReadOption BRINGOVERUSER $BringOverUser ""
  ; Every value is checked before anything changes (ruling S10).
  ${If} $OptionsCut != ""
    !insertmacro Refuse 2 "The value of $OptionsCut was cut at a $\"/$\": put the value in quotes, for example /PUBLIC=$\"https://share.example.com$\". Nothing was changed."
  ${EndIf}
  ${If} $Public != ""
    Push $Public
    Call IsWebAddress
    Pop $R1
    ${If} $R1 <> 1
      !insertmacro RefuseOption PUBLIC "is not http:// or https:// followed by a host"
    ${EndIf}
  ${EndIf}
  Push $Proxies
  Call IsProxyList
  Pop $R1
  ${If} $R1 <> 1
    !insertmacro RefuseOption PROXIES "must list IP addresses or ranges (address/bits), joined by commas"
  ${EndIf}
  ; The installer copies the certificate and key into $StateDir\tls (ruling S12b), so it
  ; must be able to read them; they come as a pair.
  ${If} $Cert != ""
    Push $Cert
    Call IsReadableFile
    Pop $R1
    ${If} $R1 <> 1
      !insertmacro RefuseOption CERT "is not a file that exists and the installer can read"
    ${EndIf}
  ${EndIf}
  ${If} $Key != ""
    Push $Key
    Call IsReadableFile
    Pop $R1
    ${If} $R1 <> 1
      !insertmacro RefuseOption KEY "is not a file that exists and the installer can read"
    ${EndIf}
  ${EndIf}
  ${If} $Cert != ""
  ${OrIf} $Key != ""
    ${If} $Cert == ""
    ${OrIf} $Key == ""
      !insertmacro Refuse 2 "/CERT= and /KEY= go together: give both or neither. Nothing was changed."
    ${EndIf}
  ${EndIf}
  ${If} $AcmeEmail != ""
    Push $AcmeEmail
    Call IsEmail
    Pop $R1
    ${If} $R1 <> 1
      !insertmacro RefuseOption EMAIL "is not an email address"
    ${EndIf}
  ${EndIf}
  Pop $R9
  Pop $R8
  Pop $R1
  Pop $R0
  ; NSIS compares without case; each value is set again in the case setup takes.
  ${If} $Database == "own"
    StrCpy $Database "own"
  ${ElseIf} $Database == "existing"
    StrCpy $Database "existing"
  ${Else}
    !insertmacro Refuse 2 "/DATABASE=$Database is not own or existing. Nothing was changed."
  ${EndIf}
  ${If} $Address == "local"
    StrCpy $Address "local"
  ${ElseIf} $Address == "proxy"
    StrCpy $Address "proxy"
  ${ElseIf} $Address == "https"
    StrCpy $Address "https"
  ${Else}
    !insertmacro Refuse 2 "/ADDRESS=$Address is not local, proxy or https. Nothing was changed."
  ${EndIf}
  ${If} $Tls == "acme"
    StrCpy $Tls "acme"
  ${ElseIf} $Tls == "files"
    StrCpy $Tls "files"
  ${Else}
    !insertmacro Refuse 2 "/TLS=$Tls is not acme or files. Nothing was changed."
  ${EndIf}
  ${If} $SetupLater == "later"
    StrCpy $SetupLater 1
  ${ElseIf} $SetupLater == ""
    StrCpy $SetupLater 0
  ${Else}
    !insertmacro Refuse 2 "/SETUP=$SetupLater is not later. Nothing was changed."
  ${EndIf}
  ; The answers only the pages give.
  StrCpy $DbHost ""
  StrCpy $DbPort "5432"
  StrCpy $DbName ""
  StrCpy $DbUser ""
  StrCpy $DbTls 0
  StrCpy $DbPassword ""
  StrCpy $AdminEmail ""
  StrCpy $AdminName ""
  StrCpy $AdminPassword ""
  !insertmacro ForgetLibraries
  StrCpy $ErrorText ""
  StrCpy $UpgradeStage 0
  StrCpy $BroughtOver 0
FunctionEnd

; A newer ShareCraft refuses (exit 3); one this installer put there, with its settings, is
; upgraded. An equal VersionNumber installs over (ruling Q9).
Function CheckInstalled
  StrCpy $Upgrade 0
  ReadRegStr $0 HKLM "${UNINSTALL_KEY}" "VersionNumber"
  ReadRegStr $InstalledVersion HKLM "${UNINSTALL_KEY}" "DisplayVersion"
  ${If} $0 == ""
    Return
  ${EndIf}
  ${VersionCompare} $0 "${VERSION_NUMBER}" $1
  ${If} $1 == 1
    !insertmacro Refuse 3 "ShareCraft $InstalledVersion is installed, which is newer than ${VERSION} in this installer. Nothing was changed."
  ${EndIf}
  ; A first install that failed or was left with /SETUP=later has no settings file yet: it is
  ; installed again as a first install, which finishes it.
  ${If} ${FileExists} "$StateDir\${SETTINGS_FILE}"
  ${AndIf} ${FileExists} "$Exe"
    StrCpy $Upgrade 1
  ${EndIf}
FunctionEnd

; A silent first install must be able to run setup without passwords (ruling Q7, D576).
Function CheckSilentAnswers
  ${IfNot} ${Silent}
  ${OrIf} $Upgrade = 1
  ${OrIf} $SetupLater = 1
  ${OrIf} $BringOver != ""
    Return
  ${EndIf}
  ${If} ${FileExists} "$StateDir\${SETTINGS_FILE}"
    Return
  ${EndIf}
  ${If} $Database == "existing"
    !insertmacro Refuse 2 "A silent install with /DATABASE=existing needs /SETUP=later: it cannot take the database password. Nothing was changed."
  ${EndIf}
  Call AddressAnswerMissing
  Pop $0
  ${If} $0 == "public"
    !insertmacro Refuse 2 "/ADDRESS=$Address needs /PUBLIC=https://... Nothing was changed."
  ${ElseIf} $0 == "files"
    !insertmacro Refuse 2 "/TLS=files needs /CERT= and /KEY=. Nothing was changed."
  ${EndIf}
FunctionEnd

; What the address answers lack, for the silent options and the Address page alike: "public"
; (an address for proxy or https), "files" (certificate and key for /TLS=files) or "".
Function AddressAnswerMissing
  ${If} $Address != "local"
  ${AndIf} $Public == ""
    Push "public"
    Return
  ${EndIf}
  ${If} $Address == "https"
  ${AndIf} $Tls == "files"
    ${If} $Cert == ""
    ${OrIf} $Key == ""
      Push "files"
      Return
    ${EndIf}
  ${EndIf}
  Push ""
FunctionEnd

; ---------------------------------------------------------------------------------------------
; Running the server's commands

; Fails the install: the message names the step, what it said last, what state ShareCraft is
; left in, and the logs; the exit code is 2. Nothing is deleted from the state folder.
;
; An upgrade that fails before the old program is removed ($UpgradeStage 1) puts the services'
; start types back and starts the old ShareCraft again: its program is still whole. One that
; fails after that ($UpgradeStage 2) leaves the services stopped and disabled, and says so.
Function Fail
  DetailPrint "$StepName failed."
  StrCpy $1 "installed"
  ${If} $Upgrade = 1
    StrCpy $1 "upgraded"
  ${EndIf}
  StrCpy $2 ""
  ${If} $UpgradeStage = 1
    ; Put back first, so a failure while putting back does not come here again.
    StrCpy $UpgradeStage 0
    StrCpy $3 $LastLine
    Call StartOldServices
    Pop $2
    StrCpy $LastLine $3
  ${ElseIf} $UpgradeStage = 2
    StrCpy $2 "The ShareCraft services are stopped and disabled. Run this installer again to finish the upgrade."
  ${ElseIf} $BroughtOver = 1
    StrCpy $2 "The old ShareCraft was brought over: it is stopped and its Start-menu entry was moved. Run this installer again to finish installing ShareCraft."
  ${EndIf}
  ${If} $2 != ""
    DetailPrint "$2"
    StrCpy $2 "$2$\r$\n$\r$\n"
  ${EndIf}
  MessageBox MB_ICONSTOP|MB_OK "ShareCraft could not be $1: $StepName failed.$\r$\n$\r$\n$LastLine$\r$\n$\r$\n$2The details are in the log files in $StateDir\logs. Nothing was deleted from $StateDir." /SD IDOK
  SetErrorLevel 2
  Abort "$StepName failed. The details are in the log files in $StateDir\logs."
FunctionEnd

; After an upgrade failed before the old program was removed: the services that are there are
; set back to start automatically, as register and pg_ctl register made them, and the old
; program starts them. Leaves on the stack what to tell the administrator.
!macro StartAutomatically NAME
  nsExec::Exec `"$SYSDIR\sc.exe" query ${NAME}`
  Pop $0
  ${If} $0 = 0
    nsExec::Exec `"$SYSDIR\sc.exe" config ${NAME} start= auto`
    Pop $0
  ${EndIf}
!macroend

Function StartOldServices
  DetailPrint "Starting the old ShareCraft again..."
  !insertmacro StartAutomatically ShareCraft
  !insertmacro StartAutomatically ShareCraftScanner
  !insertmacro StartAutomatically ShareCraftPostgreSQL
  Delete "$Output"
  StrCpy $Input ""
  !insertmacro ExecWithInput `"$Exe" install-windows start` "$Input" "$Output"
  Pop $0
  Call ShowOutput
  ${If} $0 = 0
    Push "The old ShareCraft $InstalledVersion was started again; nothing was changed."
  ${Else}
    Push "The old ShareCraft $InstalledVersion could not be started again ($LastLine). Run this installer again, or start the ShareCraft services in Services."
  ${EndIf}
FunctionEnd

; Runs $Command with $Input on its standard input, shows what it printed, and fails the
; install unless it exits with 0. $Input is emptied.
Function RunStep
  DetailPrint "$StepName..."
  Delete "$Output"
  !insertmacro ExecWithInput "$Command" "$Input" "$Output"
  StrCpy $Input ""
  Pop $0
  Call ShowOutput
  ${If} $0 <> 0
    ${If} $0 = -1
      StrCpy $LastLine "The program $Exe could not be started."
    ${EndIf}
    Call Fail
  ${EndIf}
FunctionEnd

; Shows each line of $Output (UTF-8) in the details, keeps the last in $LastLine and adds the
; libraries bringing over names to $NoLoginLibraries. Inserted for the installer ("") and the
; uninstaller ("un.").
!macro SHOW_OUTPUT_FUNCTION PREFIX
Function ${PREFIX}ShowOutput
  Push $0
  Push $1
  Push $2
  Push $3
  Push $4
  Push $5
  Push $6
  Push $7
  Push $8
  Push $9
  StrCpy $LastLine ""
  StrCpy $ErrorText ""
  StrCpy $1 "$Output"
  ; GENERIC_READ, shared, OPEN_EXISTING.
  System::Call 'kernel32::CreateFileW(w r1, i 0x80000000, i 7, p 0, i 3, i 0x80, p 0) p .r0'
  ${If} $0 = -1
  ${OrIf} $0 = 0
    Goto show_done
  ${EndIf}
  System::Call 'kernel32::GetFileSize(p r0, p 0) i .r1'
  ${If} $1 < 0
  ${OrIf} $1 > 1048576
    StrCpy $1 1048576
  ${EndIf}
  IntOp $2 $1 + 1
  System::Alloc $2
  Pop $2
  System::Call 'kernel32::ReadFile(p r0, p r2, i r1, *i .r3, p 0)'
  System::Call 'kernel32::CloseHandle(p r0)'
  IntOp $0 ${NSIS_MAX_STRLEN} * 2
  System::Alloc $0
  Pop $4
  StrCpy $5 $2            ; the start of the line
  IntOp $6 $2 + $3        ; the end of what was read
  ${DoWhile} $5 U< $6
    IntOp $7 $6 - $5
    System::Call 'msvcrt::memchr(p r5, i 10, i r7) p .r8 ?c'
    ${If} $8 = 0
      StrCpy $8 $6
    ${EndIf}
    IntOp $7 $8 - $5      ; the line's length in bytes
    ${If} $7 > 0
      IntOp $9 $8 - 1
      System::Call '*$9(&i1 .r9)'
      IntOp $9 $9 & 0xFF
      ${If} $9 = 13
        IntOp $7 $7 - 1
      ${EndIf}
    ${EndIf}
    IntOp $9 ${NSIS_MAX_STRLEN} - 1
    ${If} $7 > $9
      StrCpy $7 $9
    ${EndIf}
    StrCpy $9 0
    ${If} $7 > 0
      System::Call 'kernel32::MultiByteToWideChar(i 65001, i 0, p r5, i r7, p r4, i ${NSIS_MAX_STRLEN}) i .r9'
    ${EndIf}
    IntOp $9 $9 * 2
    IntOp $9 $4 + $9
    System::Call '*$9(&i2 0)'
    System::Call '*$4(&w${NSIS_MAX_STRLEN} .r9)'
    ${If} $9 != ""
      DetailPrint "  $9"
      StrCpy $LastLine $9
      StrLen $1 "${WITHOUT_LOGIN}"
      StrCpy $0 $9 $1
      ${If} $0 == "${WITHOUT_LOGIN}"
        StrCpy $0 $9 "" $1
        !insertmacro AppendCapped $NoLoginLibraries $0 $NoLoginMore ${LIBRARIES_LIMIT}
      ${EndIf}
      StrLen $1 "${LOGIN_CHECK_FAILED}"
      StrCpy $0 $9 $1
      ${If} $0 == "${LOGIN_CHECK_FAILED}"
        StrCpy $LoginCheckFailed $9 ${LIBRARIES_LIMIT}
      ${EndIf}
      ; An error message and the lines that follow it, for a page to show.
      ${If} $ErrorText != ""
        StrCpy $ErrorText "$ErrorText$\r$\n$9" ${LIBRARIES_LIMIT}
      ${Else}
        StrLen $1 "${ERROR_PREFIX}"
        StrCpy $0 $9 $1
        ${If} $0 == "${ERROR_PREFIX}"
          StrCpy $ErrorText $9 ${LIBRARIES_LIMIT} $1
        ${EndIf}
      ${EndIf}
    ${EndIf}
    IntOp $5 $8 + 1
  ${Loop}
  System::Free $4
  System::Free $2
  show_done:
  Pop $9
  Pop $8
  Pop $7
  Pop $6
  Pop $5
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Pop $0
FunctionEnd
!macroend
!insertmacro SHOW_OUTPUT_FUNCTION ""

; Adds `"value"` to $Command, quoted as Windows programs read their command line. A value with
; a double quote is refused: no path, address or list ShareCraft takes holds one.
Function AddArgument
  Exch $0
  Push $1
  Push $2
  Push $3
  StrLen $1 $0
  StrCpy $2 0
  ${While} $2 < $1
    StrCpy $3 $0 1 $2
    ${If} $3 == '"'
      StrCpy $LastLine "An answer holds a double quote ($\"), which cannot be passed on."
      Call Fail
    ${EndIf}
    IntOp $2 $2 + 1
  ${EndWhile}
  ; Backslashes before the closing quote are doubled, so they stay backslashes.
  StrCpy $2 $1
  ${While} $2 > 0
    IntOp $2 $2 - 1
    StrCpy $3 $0 1 $2
    ${If} $3 != "\"
      ${Break}
    ${EndIf}
    StrCpy $0 "$0\"
  ${EndWhile}
  StrCpy $Command `$Command "$0"`
  Pop $3
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

!macro Argument VALUE
  Push `${VALUE}`
  Call AddArgument
!macroend

; The pages: their functions come before CopyProgram, so the files they extract are at the start
; of the compressed data.
!include "${__FILEDIR__}\installer-pages.nsh"

; Runs `install-windows ACTION ARGUMENTS` as the step NAME.
!macro InstallWindows NAME ACTION ARGUMENTS
  StrCpy $StepName "${NAME}"
  StrCpy $Command `"$Exe" install-windows ${ACTION} ${ARGUMENTS}`
  StrCpy $Input ""
  Call RunStep
!macroend

; ---------------------------------------------------------------------------------------------
; The steps

; Copies the program, writes the uninstaller and the Apps & features entry. The entry is
; written as soon as there is something to uninstall, so a failed install can be removed.
Function CopyProgram
  DetailPrint "Copying the program to $INSTDIR..."
  SetOutPath "$INSTDIR"
  ; "try": a file that cannot be written sets the error flag instead of asking, so it fails
  ; the install through Fail like every other step.
  SetOverwrite try
  ClearErrors
  File /r "${STAGE}\*.*"
  ${If} ${Errors}
    StrCpy $StepName "Copying the program to $INSTDIR"
    StrCpy $LastLine "Some of its files could not be written; another program may be using them."
    Call Fail
  ${EndIf}
  ClearErrors
  WriteUninstaller "$INSTDIR\uninstall.exe"
  ${If} ${Errors}
    StrCpy $StepName "Writing $INSTDIR\uninstall.exe"
    StrCpy $LastLine "The uninstaller could not be written."
    Call Fail
  ${EndIf}
  WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayName" "ShareCraft"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "VersionNumber" "${VERSION_NUMBER}"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "Publisher" "ThineCraft"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKLM "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKLM "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINSTALL_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegDWORD HKLM "${UNINSTALL_KEY}" "EstimatedSize" $0
FunctionEnd

; The existing database's options, added to $Command: for setup and for the page that checks
; them.
Function AddDatabaseArguments
  StrCpy $Command "$Command --db-host"
  !insertmacro Argument $DbHost
  StrCpy $Command "$Command --db-port"
  !insertmacro Argument $DbPort
  StrCpy $Command "$Command --db-name"
  !insertmacro Argument $DbName
  StrCpy $Command "$Command --db-user"
  !insertmacro Argument $DbUser
  ${If} $DbTls = 1
    StrCpy $Command "$Command --db-tls"
  ${EndIf}
FunctionEnd

; The address, HTTPS and live-editor options, added to $Command: for setup and for the page
; that checks them.
Function AddAddressArguments
  ${If} $Address == "local"
    StrCpy $Command "$Command --public-address local"
  ${Else}
    StrCpy $Command "$Command --public-address"
    !insertmacro Argument $Public
  ${EndIf}
  ${If} $Address == "proxy"
    StrCpy $Command "$Command --https off --proxies"
    !insertmacro Argument $Proxies
  ${ElseIf} $Address == "https"
    StrCpy $Command "$Command --https $Tls"
    ${If} $Tls == "acme"
      ${If} $AcmeEmail != ""
        StrCpy $Command "$Command --acme-email"
        !insertmacro Argument $AcmeEmail
      ${EndIf}
    ${Else}
      StrCpy $Command "$Command --tls-cert"
      !insertmacro Argument $Cert
      StrCpy $Command "$Command --tls-key"
      !insertmacro Argument $Key
    ${EndIf}
  ${EndIf}
  ${If} $LiveEditors != ""
    StrCpy $Command "$Command --live-editors"
    !insertmacro Argument $LiveEditors
  ${EndIf}
FunctionEnd

; The command that brings the zip install in $BringOver over, run from $ToolExe with its
; programs in $ToolProgram.
Function BringOverCommand
  StrCpy $Command `"$ToolExe" install-windows bring-over --from`
  !insertmacro Argument $BringOver
  ${If} $BringOverUser != ""
    StrCpy $Command "$Command --user"
    !insertmacro Argument $BringOverUser
  ${EndIf}
  StrCpy $Command `$Command --program "$ToolProgram" --state "$StateDir"`
FunctionEnd

; `setup` for a first install, with the answers as options and the passwords on its standard
; input. The scanner gets the first free port (Q4); later runs keep it.
Function RunSetup
  StrCpy $StepName "Setting up ShareCraft"
  StrCpy $Command `"$Exe" setup --settings "$StateDir\${SETTINGS_FILE}" --database $Database`
  StrCpy $Input ""
  ${If} $Database == "existing"
    Call AddDatabaseArguments
    StrCpy $Input "$DbPassword$\n"
  ${EndIf}
  Call AddAddressArguments
  ; A silent install takes no password (D576): its administrator is made with add-user later.
  ${If} ${Silent}
  ${OrIf} $AdminEmail == ""
    StrCpy $Command "$Command --no-admin"
  ${Else}
    StrCpy $Command "$Command --admin-email"
    !insertmacro Argument $AdminEmail
    ${If} $AdminName != ""
      StrCpy $Command "$Command --admin-name"
      !insertmacro Argument $AdminName
    ${EndIf}
    ; setup reads the database password first, so with an existing database its line comes
    ; first even when it is empty.
    ${If} $Database == "existing"
      StrCpy $Input "$DbPassword$\n$AdminPassword"
    ${Else}
      StrCpy $Input $AdminPassword
    ${EndIf}
  ${EndIf}
  StrCpy $Command "$Command --scanner-port auto"
  StrCpy $DbPassword ""
  StrCpy $AdminPassword ""
  Call RunStep
FunctionEnd

; Copies the certificate and key in $Cert and $Key into $StateDir\tls, which only SYSTEM,
; Administrators and ShareCraft's service may read, and points the settings at the copies when
; the settings are there (ruling S12b): the service cannot read a key kept somewhere private,
; and one it could read elsewhere under ProgramData every user could read. Runs $ToolExe,
; which refuses before anything changes if a file cannot be read. Afterwards $Cert and $Key
; name the copies, for setup.
Function CopyTlsFiles
  StrCpy $StepName "Copying the certificate and key into $StateDir\${TLS_FOLDER}"
  StrCpy $Command `"$ToolExe" install-windows tls-files --cert`
  !insertmacro Argument $Cert
  StrCpy $Command "$Command --key"
  !insertmacro Argument $Key
  StrCpy $Command `$Command --state "$StateDir"`
  StrCpy $Input ""
  Call RunStep
  StrCpy $Cert "$StateDir\${TLS_FOLDER}\${TLS_CERT_FILE}"
  StrCpy $Key "$StateDir\${TLS_FOLDER}\${TLS_KEY_FILE}"
FunctionEnd

; CopyTlsFiles when the options gave a certificate and key, for settings that are there already
; (brought over, kept from an earlier install, or upgraded): a renewal.
Function CopyGivenTlsFiles
  ${If} $Cert != ""
  ${AndIf} $Key != ""
    Call CopyTlsFiles
  ${EndIf}
FunctionEnd

; Brings the zip install in $BringOver over (between prepare and prepare --final, which it
; relies on), then turns off its Start-menu entry.
Function RunBringOver
  StrCpy $StepName "Bringing over the ShareCraft in $BringOver"
  StrCpy $ToolExe $Exe
  StrCpy $ToolProgram $INSTDIR
  Call BringOverCommand
  StrCpy $Input ""
  ; The page's check listed the libraries already; the finish page shows what this run says.
  !insertmacro ForgetLibraries
  Call RunStep
  StrCpy $BroughtOver 1
  Call TurnOffOldStartMenu
FunctionEnd

; The zip's Start-menu entry would start the old ShareCraft, which would fight the services for
; its ports. It is moved beside the startup shortcut, as ruling Q10 does with that one, so it
; can be put back by hand. Bringing over runs only as the old install's own account, so its
; Start menu is the current user's.
Function TurnOffOldStartMenu
  SetShellVarContext current
  StrCpy $0 "$SMPROGRAMS\ShareCraft\ShareCraft.lnk"
  SetShellVarContext all
  StrCpy $1 "$BringOver\${START_MENU_OFF}"
  ${IfNot} ${FileExists} "$0"
    DetailPrint "The old Start-menu entry $0 is not there."
  ${ElseIf} ${FileExists} "$1"
    DetailPrint "The old Start-menu entry $0 is left: $1 is there already. Delete one of them."
  ${Else}
    ClearErrors
    Rename "$0" "$1"
    ${If} ${Errors}
      DetailPrint "The old Start-menu entry $0 could not be moved; delete it, as it starts the old ShareCraft."
    ${Else}
      DetailPrint "Moved the old Start-menu entry $0 to $1."
    ${EndIf}
  ${EndIf}
FunctionEnd

; prepare --final, register, firewall and start: the services of the settings in $StateDir.
Function FinishServices
  !insertmacro InstallWindows "Closing the database folder to the installer" prepare `--state "$StateDir" --final`
  !insertmacro InstallWindows "Registering the services" register `--program "$INSTDIR" --state "$StateDir"`
  Call PutBackStartTypes
  ${If} $UpgradeStage = 2
    ; The services start automatically again.
    StrCpy $UpgradeStage 3
  ${EndIf}
  !insertmacro InstallWindows "Setting the firewall rules" firewall `--state "$StateDir"`
  !insertmacro InstallWindows "Starting ShareCraft" start ""
FunctionEnd

; A first install, or one whose settings are not there yet.
Function FirstInstall
  Call CopyProgram
  ; The installed program runs the steps (the pages ran the extracted copy).
  StrCpy $ToolExe $Exe
  StrCpy $ToolProgram $INSTDIR
  !insertmacro InstallWindows "Preparing $StateDir" prepare `--state "$StateDir"`
  ${If} $BringOver != ""
    Call RunBringOver
    Call CopyGivenTlsFiles
  ${ElseIf} ${FileExists} "$StateDir\${SETTINGS_FILE}"
    ; Installed again after an uninstall that kept the data (Review focus 2): the settings,
    ; the database and the administrator are used as they are.
    DetailPrint "Using the ShareCraft settings and database already in $StateDir."
    Call CopyGivenTlsFiles
    StrCpy $StepName "Checking the existing ShareCraft settings"
    StrCpy $Command `"$Exe" setup --settings "$StateDir\${SETTINGS_FILE}"`
    StrCpy $Input ""
    Call RunStep
  ${ElseIf} $SetupLater = 1
    DetailPrint "Setting up is left for later (/SETUP=later)."
  ${Else}
    ${If} $Address == "https"
    ${AndIf} $Tls == "files"
      Call CopyTlsFiles
    ${EndIf}
    Call RunSetup
  ${EndIf}
  ${If} ${FileExists} "$StateDir\${SETTINGS_FILE}"
    Call FinishServices
  ${Else}
    ; /SETUP=later (ruling Q7 as amended by S10): no services, nothing started. Run again with
    ; no settings file, the installer is a first install, which finishes it.
    !insertmacro InstallWindows "Closing the database folder to the installer" prepare `--state "$StateDir" --final`
    DetailPrint "Run this installer again to finish setting up ShareCraft."
  ${EndIf}
FunctionEnd

; Keeps Windows from starting the services while the program is replaced: a service that
; failed is restarted 10 to 60 s later by its failure actions (Q11), even after it was stopped.
; A disabled service cannot be started, by Windows or anyone. register sets ShareCraft and the
; scanner back to automatic; PutBackStartTypes does PostgreSQL, which register leaves alone.
!macro HoldService NAME
  nsExec::Exec `"$SYSDIR\sc.exe" config ${NAME} start= disabled`
  Pop $0
  ${If} $0 = 0
    DetailPrint "Service ${NAME} is disabled until the new program is in place."
  ${EndIf}
!macroend

Function HoldServices
  !insertmacro HoldService ShareCraft
  !insertmacro HoldService ShareCraftScanner
  !insertmacro HoldService ShareCraftPostgreSQL
FunctionEnd

; PostgreSQL's service back to automatic start, as pg_ctl register -S auto made it.
Function PutBackStartTypes
  nsExec::Exec `"$SYSDIR\sc.exe" query ShareCraftPostgreSQL`
  Pop $0
  ${If} $0 = 0
    nsExec::Exec `"$SYSDIR\sc.exe" config ShareCraftPostgreSQL start= auto`
    Pop $0
    ${If} $0 <> 0
      StrCpy $StepName "Setting ShareCraftPostgreSQL to start automatically"
      StrCpy $LastLine "sc.exe config ended with $0."
      Call Fail
    ${EndIf}
  ${EndIf}
FunctionEnd

!insertmacro REMOVE_TREE_PARTS ""

; Refuses (Fail) when a link stands where the program folder NAME should be: what it leads to is
; not ShareCraft's to replace.
!macro RefuseLinkedFolder NAME
  Push "$INSTDIR\${NAME}"
  Call IsLink
  Pop $0
  ${If} $0 = 1
    StrCpy $StepName "Removing the old program"
    StrCpy $LastLine "$INSTDIR\${NAME} is a link to another folder, not the folder ShareCraft put there; it was left alone. Remove the link, then run this installer again."
    Call Fail
  ${EndIf}
!macroend

; Removes the old program's exe and folders, never going into a link (RemoveTree: NSIS's own
; RMDir /r follows junctions). A service Windows started again in the meantime holds its files,
; so it is stopped again, at most twice.
Function RemoveOldProgram
  !insertmacro RefuseLinkedFolder "web"
  !insertmacro RefuseLinkedFolder "editors"
  !insertmacro RefuseLinkedFolder "pgsql"
  StrCpy $R5 0
  ${Do}
    ClearErrors
    Delete "$INSTDIR\${SERVER_EXE}"
    Push "$INSTDIR\web"
    Call RemoveTree
    Push "$INSTDIR\editors"
    Call RemoveTree
    Push "$INSTDIR\pgsql"
    Call RemoveTree
    ${IfNot} ${FileExists} "$INSTDIR\${SERVER_EXE}"
    ${AndIfNot} ${FileExists} "$INSTDIR\pgsql\*.*"
    ${AndIfNot} ${FileExists} "$INSTDIR\web\*.*"
    ${AndIfNot} ${FileExists} "$INSTDIR\editors\*.*"
      Return
    ${EndIf}
    IntOp $R5 $R5 + 1
    ${If} $R5 > 2
    ${OrIfNot} ${FileExists} "$INSTDIR\${SERVER_EXE}"
      StrCpy $StepName "Removing the old program"
      StrCpy $LastLine "Some of its files in $INSTDIR are in use."
      Call Fail
    ${EndIf}
    Sleep 2000
    !insertmacro InstallWindows "Stopping ShareCraft again" stop ""
  ${Loop}
FunctionEnd

; An upgrade: no questions; the services are stopped, the program replaced and the services
; registered and started again. The settings and the database are not touched.
Function Upgrade
  DetailPrint "Upgrading ShareCraft $InstalledVersion to ${VERSION}."
  ${If} $BringOver != ""
    DetailPrint "/BRINGOVER is ignored: ShareCraft is installed already."
  ${EndIf}
  ${If} $Cert != ""
  ${AndIf} $Key != ""
    ; New certificate files, copied before anything else changes, by the new program: one
    ; that cannot be read, or settings that do not use certificate files, stop the upgrade
    ; with ShareCraft as it was (ruling S12b). The old services read the settings only when
    ; they start, and the copies are where they can read them.
    Call ExtractCheckTools
    Call CopyTlsFiles
  ${EndIf}
  ; Until the old program is removed, a failure starts the old ShareCraft again (Fail).
  StrCpy $UpgradeStage 1
  Call HoldServices
  !insertmacro InstallWindows "Stopping ShareCraft" stop ""
  StrCpy $UpgradeStage 2
  Call RemoveOldProgram
  Call CopyProgram
  Call FinishServices
FunctionEnd

Section "-ShareCraft"
  SetShellVarContext all
  SetRegView 64
  ${If} $Upgrade = 1
    Call Upgrade
  ${Else}
    Call FirstInstall
  ${EndIf}
  ; The passwords the pages took are not kept past the install.
  StrCpy $DbPassword ""
  StrCpy $AdminPassword ""
  DetailPrint "ShareCraft ${VERSION} is installed."
SectionEnd

; ---------------------------------------------------------------------------------------------
; Uninstall (D566), from Apps & features or uninstall.exe [/S]
;
; install-windows unregister (from $INSTDIR, as the firewall rules are tied to that program)
; stops the services and removes them, the event source and the firewall rules; a service that
; does not stop ends the uninstall before anything is removed (exit 2). When the program is not
; there (an upgrade that failed half way), the uninstaller does the same through the service
; manager itself. Then only what the installer put in $INSTDIR is removed, the folder only if
; that leaves it empty, and the Apps & features entry. The data in C:\ProgramData\ShareCraft is
; deleted only when the administrator says Yes to the question; a silent uninstall never deletes
; it. A test build also takes /DELETEDATA=yes, so CI can try the Yes path; a release build has
; no such option. Nothing is ever deleted through a junction or link: such a folder is left, and
; what it leads to is never touched. The folders of a brought-over zip install are not touched.

!insertmacro EXEC_WITH_INPUT_FUNCTION "un."
!insertmacro SHOW_OUTPUT_FUNCTION "un."

!define EVENT_SOURCE_KEY "SYSTEM\CurrentControlSet\Services\EventLog\Application\ShareCraft"
!define DATA_QUESTION "Also delete the database and all ShareCraft files? This removes C:\ProgramData\ShareCraft (the database, documents, settings and logs) and cannot be undone."

Var DeleteData        ; 1 to delete $StateDir
Var UninstallNote     ; what Fail adds: what state the uninstall leaves ShareCraft in

Function un.onInit
  SetShellVarContext all
  SetRegView 64
  ${IfNot} ${RunningX64}
    !insertmacro Refuse 2 "ShareCraft needs 64-bit Windows."
  ${EndIf}
  UserInfo::GetAccountType
  Pop $0
  ${If} $0 != "Admin"
    !insertmacro Refuse 2 "Uninstalling ShareCraft needs administrator rights. Run the uninstaller as an administrator."
  ${EndIf}
  ; The installer puts ShareCraft only here (ruling Q8): an uninstaller anywhere else is not one
  ; it put there, and removes nothing.
  StrCpy $2 $INSTDIR
  System::Call 'kernel32::GetLongPathNameW(w r2, w .r1, i ${NSIS_MAX_STRLEN}) i .r0'
  ${If} $0 = 0
    StrCpy $1 $INSTDIR
  ${EndIf}
  ${If} $1 != "$PROGRAMFILES64\ShareCraft"
    !insertmacro Refuse 2 "This uninstaller is in $INSTDIR, but ShareCraft is installed in $PROGRAMFILES64\ShareCraft. Run the uninstaller there, or from Apps & features. Nothing was changed."
  ${EndIf}
  StrCpy $INSTDIR "$PROGRAMFILES64\ShareCraft"
  StrCpy $StateDir "$APPDATA\ShareCraft"
  StrCpy $Exe "$INSTDIR\${SERVER_EXE}"
  StrCpy $DeleteData 0
  StrCpy $UninstallNote ""
  StrCpy $NoLoginLibraries ""
!ifdef TEST_BUILD
  ; CI only (task 11): the Yes path without the question.
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/DELETEDATA=" $R1
  ${IfNot} ${Errors}
    ${If} $R1 == "yes"
      StrCpy $DeleteData 1
    ${Else}
      !insertmacro Refuse 2 "/DELETEDATA=$R1 is not yes. Nothing was changed."
    ${EndIf}
  ${EndIf}
!endif
  InitPluginsDir
  StrCpy $Output "$PLUGINSDIR\output.txt"
FunctionEnd

; Ends the uninstall: names the step, what it said last and what is left; exit code 2.
Function un.Fail
  DetailPrint "$StepName failed."
  MessageBox MB_ICONSTOP|MB_OK "ShareCraft could not be uninstalled: $StepName failed.$\r$\n$\r$\n$LastLine$\r$\n$\r$\n$UninstallNote" /SD IDOK
  DetailPrint "$UninstallNote"
  SetErrorLevel 2
  Abort "$StepName failed."
FunctionEnd

!insertmacro UNINSTALL_PARTS "un."

; Stops the service NAME if it is there and runs PROGRAM (a file name), waiting up to 60 s, as
; install-windows unregister does. Stack in: NAME, then PROGRAM (top). Out: 0 not there,
; 1 another program's (left alone), 2 stopped, 3 still running ($LastLine says so),
; 4 Windows refused ($LastLine says why).
Function un.StopService
  Exch $1           ; the program
  Exch
  Exch $0           ; the service
  Push $2
  Push $3
  Push $4
  Push $5
  Push $6
  Push $7
  StrCpy $2 0       ; the result
  ; SC_MANAGER_CONNECT
  System::Call 'advapi32::OpenSCManagerW(p 0, p 0, i 1) p .r3 ?e'
  Pop $5
  ${If} $3 = 0
    StrCpy $2 4
    StrCpy $LastLine "The service manager could not be opened (Windows error $5)."
    Goto stop_done
  ${EndIf}
  ; SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS | SERVICE_STOP
  System::Call 'advapi32::OpenServiceW(p r3, w r0, i 0x25) p .r4 ?e'
  Pop $5
  ${If} $4 = 0
    ${If} $5 = 1060   ; ERROR_SERVICE_DOES_NOT_EXIST
      DetailPrint "Service $0 is not installed."
    ${Else}
      StrCpy $2 4
      StrCpy $LastLine "Service $0 could not be opened (Windows error $5)."
    ${EndIf}
    Goto stop_close
  ${EndIf}
  ReadRegStr $6 HKLM "SYSTEM\CurrentControlSet\Services\$0" "ImagePath"
  Push $6
  Call un.ProgramFile
  Pop $6
  ${If} $6 != $1
    StrCpy $2 1
    DetailPrint "Service $0 does not run $1; it is left alone."
    Goto stop_close
  ${EndIf}
  ; SERVICE_STATUS: seven DWORDs, the state second.
  System::Alloc 28
  Pop $7
  StrCpy $5 0       ; half-seconds waited
  ${Do}
    System::Call 'advapi32::QueryServiceStatus(p r4, p r7) i .r6'
    ${If} $6 = 0
      StrCpy $2 4
      StrCpy $LastLine "Service $0 could not be asked how it is."
      ${Break}
    ${EndIf}
    System::Call '*$7(i, i .r6)'
    ${If} $6 = 1      ; SERVICE_STOPPED
      StrCpy $2 2
      DetailPrint "Service $0 is stopped."
      ${Break}
    ${EndIf}
    ; Running or paused takes Stop; starting or stopping is waited for and asked again.
    ${If} $6 = 4
    ${OrIf} $6 = 7
      ; $1 (the program) is no longer needed, and is put back at the end.
      System::Call 'advapi32::ControlService(p r4, i 1, p r7) i .r6 ?e'
      Pop $1
      ; Refused, unless it stopped meanwhile (1062, ERROR_SERVICE_NOT_ACTIVE) or is between
      ; states (1061, ERROR_SERVICE_CANNOT_ACCEPT_CTRL), which are asked again.
      ${If} $6 = 0
      ${AndIf} $1 <> 1062
      ${AndIf} $1 <> 1061
        StrCpy $2 4
        StrCpy $LastLine "Service $0 could not be stopped (Windows error $1), so nothing was removed."
        ${Break}
      ${EndIf}
    ${EndIf}
    ${If} $5 >= 120
      StrCpy $2 3
      StrCpy $LastLine "Service $0 had not stopped after 60 s, so nothing was removed: stop service $0 in Services, or restart Windows, and try again."
      ${Break}
    ${EndIf}
    Sleep 500
    IntOp $5 $5 + 1
  ${Loop}
  System::Free $7
  stop_close:
  ${If} $4 <> 0
    System::Call 'advapi32::CloseServiceHandle(p r4)'
  ${EndIf}
  System::Call 'advapi32::CloseServiceHandle(p r3)'
  stop_done:
  Pop $7
  Pop $6
  Pop $5
  Pop $4
  Pop $3
  StrCpy $0 $2
  Pop $2
  Pop $1
  Exch $0
FunctionEnd

; Removes the service on the stack, stopped before; one already gone or marked is no error.
Function un.DeleteService
  Exch $0
  Push $1
  Push $2
  Push $3
  Push $4
  System::Call 'advapi32::OpenSCManagerW(p 0, p 0, i 1) p .r1'
  ; DELETE
  System::Call 'advapi32::OpenServiceW(p r1, w r0, i 0x10000) p .r2 ?e'
  Pop $3
  ${If} $2 <> 0
    ; Judged by what DeleteService returns: Windows leaves the last error as it was on success.
    System::Call 'advapi32::DeleteService(p r2) i .r4 ?e'
    Pop $3
    System::Call 'advapi32::CloseServiceHandle(p r2)'
    ${If} $4 <> 0
    ${OrIf} $3 = 1072   ; ERROR_SERVICE_MARKED_FOR_DELETE
      DetailPrint "Removed service $0."
    ${Else}
      StrCpy $LastLine "Service $0 could not be removed (Windows error $3)."
      StrCpy $UninstallNote "Nothing was removed from $INSTDIR or $StateDir, and ShareCraft is still in Apps & features: uninstall again once that is fixed."
      System::Call 'advapi32::CloseServiceHandle(p r1)'
      Call un.Fail
    ${EndIf}
  ${ElseIf} $3 <> 1060
    StrCpy $LastLine "Service $0 could not be opened to remove it (Windows error $3)."
    StrCpy $UninstallNote "Nothing was removed from $INSTDIR or $StateDir, and ShareCraft is still in Apps & features: uninstall again once that is fixed."
    System::Call 'advapi32::CloseServiceHandle(p r1)'
    Call un.Fail
  ${EndIf}
  System::Call 'advapi32::CloseServiceHandle(p r1)'
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

; Runs `install-windows unregister` from the installed program.
Function un.Unregister
  StrCpy $StepName "Stopping and removing the ShareCraft services"
  StrCpy $UninstallNote "Nothing was removed from $INSTDIR or $StateDir, and ShareCraft is still in Apps & features: uninstall again once that is fixed."
  DetailPrint "$StepName..."
  Delete "$Output"
  StrCpy $Input ""
  !insertmacro ExecWithInputUn `"$Exe" install-windows unregister` "$Input" "$Output"
  Pop $0
  Call un.ShowOutput
  ${If} $0 <> 0
    ${If} $0 = -1
      StrCpy $LastLine "The program $Exe could not be started."
    ${EndIf}
    Call un.Fail
  ${EndIf}
FunctionEnd

; What install-windows unregister does, when its program is not there any more (an upgrade that
; failed after removing the old program): the services stopped, all of them before any is
; removed, then removed, the event source and the firewall rules of that program.
!macro StopForUninstall NAME PROGRAM RESULT
  Push "${NAME}"
  Push "${PROGRAM}"
  Call un.StopService
  Pop ${RESULT}
  ${If} ${RESULT} >= 3
    Call un.Fail
  ${EndIf}
!macroend

Function un.UnregisterWithoutProgram
  StrCpy $StepName "Stopping and removing the ShareCraft services"
  StrCpy $UninstallNote "Nothing was removed from $INSTDIR or $StateDir, and ShareCraft is still in Apps & features: uninstall again once that is fixed."
  DetailPrint "$Exe is not there: the services are removed through the service manager."
  !insertmacro StopForUninstall ShareCraft ${SERVER_EXE} $R1
  !insertmacro StopForUninstall ShareCraftScanner ${SERVER_EXE} $R2
  !insertmacro StopForUninstall ShareCraftPostgreSQL pg_ctl.exe $R3
  ${If} $R1 = 2
    Push ShareCraft
    Call un.DeleteService
  ${EndIf}
  ${If} $R2 = 2
    Push ShareCraftScanner
    Call un.DeleteService
  ${EndIf}
  ${If} $R3 = 2
    Push ShareCraftPostgreSQL
    Call un.DeleteService
  ${EndIf}
  ; The event source of the name of another program's service is that program's.
  ${If} $R1 <> 1
    DeleteRegKey HKLM "${EVENT_SOURCE_KEY}"
    DetailPrint "Removed the event source ShareCraft, if it was there."
  ${EndIf}
  ; Rules are removed by their name and this program's path, so other programs' stay.
  nsExec::Exec `"$SYSDIR\netsh.exe" advfirewall firewall delete rule name="ShareCraft HTTPS" program="$Exe"`
  Pop $0
  nsExec::Exec `"$SYSDIR\netsh.exe" advfirewall firewall delete rule name="ShareCraft proxy" program="$Exe"`
  Pop $0
  DetailPrint "Removed the firewall rules for $Exe, if there were any."
FunctionEnd

; Adds `NAME` to $Left if it is still in $INSTDIR.
!macro NoteLeft NAME
  ${If} ${FileExists} "$INSTDIR\${NAME}"
    ${If} $Left == ""
      StrCpy $Left "$INSTDIR\${NAME}"
    ${Else}
      StrCpy $Left "$Left, $INSTDIR\${NAME}"
    ${EndIf}
  ${EndIf}
!macroend

; Removes only what the installer put in $INSTDIR. If some of it cannot be removed, the uninstall
; ends there (exit 2), keeping uninstall.exe and the Apps & features entry to try again.
Function un.RemoveProgram
  DetailPrint "Removing the program from $INSTDIR..."
  Delete "$INSTDIR\${SERVER_EXE}"
  Push "$INSTDIR\web"
  Call un.RemoveTree
  Push "$INSTDIR\editors"
  Call un.RemoveTree
  Push "$INSTDIR\pgsql"
  Call un.RemoveTree
  Delete "$INSTDIR\LICENCES.html"
  Delete "$INSTDIR\VERSION"
  StrCpy $Left ""
  !insertmacro NoteLeft "${SERVER_EXE}"
  !insertmacro NoteLeft "web"
  !insertmacro NoteLeft "editors"
  !insertmacro NoteLeft "pgsql"
  !insertmacro NoteLeft "LICENCES.html"
  !insertmacro NoteLeft "VERSION"
  ${If} $Left != ""
    StrCpy $StepName "Removing the program from $INSTDIR"
    StrCpy $LastLine "These could not be removed, perhaps because a program is using them: $Left."
    StrCpy $UninstallNote "The ShareCraft services are removed. ShareCraft is still in Apps & features: close what uses those files and uninstall again. Nothing was deleted from $StateDir."
    Call un.Fail
  ${EndIf}
  Delete "$INSTDIR\uninstall.exe"
  ; Not /r: what anyone else put there stays.
  RMDir "$INSTDIR"
FunctionEnd

; Appends LINE to the day's install log in $StateDir\logs, as install-windows does, if that is a
; real folder.
Function un.Log
  Exch $0
  Push $1
  Push $2
  Push $3
  Push $4
  Push $5
  Push $6
  Push $7
  Push $8
  ${If} ${FileExists} "$StateDir\logs\*.*"
    Push "$StateDir"
    Call un.IsLink
    Pop $1
    Push "$StateDir\logs"
    Call un.IsLink
    Pop $2
    ${If} $1 = 0
    ${AndIf} $2 = 0
      ; Local time, as install-windows writes the install log's days and times.
      ${GetTime} "" "L" $1 $2 $3 $4 $5 $6 $7
      ClearErrors
      FileOpen $8 "$StateDir\logs\install-$3-$2-$1.log" a
      ${IfNot} ${Errors}
        FileSeek $8 0 END
        FileWrite $8 "$3-$2-$1 $5:$6:$7 uninstall: $0$\r$\n"
        FileClose $8
      ${EndIf}
    ${EndIf}
  ${EndIf}
  Pop $8
  Pop $7
  Pop $6
  Pop $5
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

Section "Uninstall"
  SetShellVarContext all
  SetRegView 64
  DetailPrint "Uninstalling ShareCraft from $INSTDIR."
  ${If} ${FileExists} "$Exe"
    Call un.Unregister
  ${Else}
    Call un.UnregisterWithoutProgram
  ${EndIf}
  Call un.RemoveProgram
  DeleteRegKey HKLM "${UNINSTALL_KEY}"
  DetailPrint "Removed ShareCraft from Apps & features."
  StrCpy $R9 "ShareCraft was uninstalled."
  ${If} ${FileExists} "$INSTDIR\*.*"
    Push "$INSTDIR"
    Call un.ListLeft
    StrCpy $0 "The folder $INSTDIR was kept, because it holds files ShareCraft did not put there: $Left."
    DetailPrint "$0"
    StrCpy $R9 "$R9$\r$\n$\r$\n$0"
  ${EndIf}

  ; The data: only on Yes (the default is No), never in a silent uninstall (D566). A state
  ; folder that is not there (nothing was ever set up) has nothing to ask about.
  ${If} ${FileExists} "$StateDir\*.*"
    ${If} $DeleteData = 0
    ${AndIfNot} ${Silent}
      MessageBox MB_YESNO|MB_DEFBUTTON2|MB_ICONQUESTION "${DATA_QUESTION}" /SD IDNO IDNO data_kept
      StrCpy $DeleteData 1
      data_kept:
    ${EndIf}
    ${If} $DeleteData = 1
      DetailPrint "Deleting $StateDir..."
      Push "$StateDir"
      Call un.RemoveTree
      ${If} ${FileExists} "$StateDir\*.*"
        Push "$StateDir"
        Call un.ListLeft
        StrCpy $0 "These could not be deleted from $StateDir: $Left."
      ${Else}
        StrCpy $0 "$StateDir was deleted: the database, documents, settings and logs."
      ${EndIf}
    ${Else}
      StrCpy $0 "The database, documents, settings and logs were kept in $StateDir. Installing ShareCraft again will use them."
      Push "$0"
      Call un.Log
    ${EndIf}
    DetailPrint "$0"
    StrCpy $R9 "$R9$\r$\n$\r$\n$0"
  ${EndIf}
  MessageBox MB_ICONINFORMATION|MB_OK "$R9" /SD IDOK
  SetErrorLevel 0
SectionEnd
