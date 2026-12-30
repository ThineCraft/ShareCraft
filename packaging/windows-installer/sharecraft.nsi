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
; Options (also what the pages of task 10 fill in):
;   /DATABASE=own|existing (own)   /ADDRESS=local|proxy|https (local)   /PUBLIC=<url>
;   /PROXIES=<list> (127.0.0.1,::1)   /TLS=acme|files (acme)   /EMAIL=<acme email>
;   /CERT=<file>   /KEY=<file>   /LIVEEDITORS=<list>   /SETUP=later
;   /BRINGOVER=<old ShareCraft state folder>   /BRINGOVERUSER=<account>
; A value with a "/" in it goes in quotes (/PUBLIC="https://share.example.com"): without them
; it is cut at the "/", and the installer refuses it (options.nsh). /SETUP=later copies the
; program and prepares the state folder only; running the installer again finishes it.
;
; Exit codes (ruling Q9): 0 done, 2 failed or refused, 3 a newer ShareCraft is installed.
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

!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\ShareCraft"
!define SERVER_EXE "sharecraft-server.exe"
!define SETTINGS_FILE "sharecraft.env"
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

; The answers: the options, or what the pages of task 10 fill in.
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
; The libraries bringing over found without a share login, one a line, for the finish page.
Var NoLoginLibraries

!define MUI_ABORTWARNING
; Task 10: the pages (pages.nsh) go here, before the progress page.
!insertmacro MUI_PAGE_INSTFILES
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
  ${If} $Cert != ""
    ${IfNot} ${FileExists} "$Cert"
    ${OrIf} ${FileExists} "$Cert\*.*"
      !insertmacro RefuseOption CERT "is not a file that exists"
    ${EndIf}
  ${EndIf}
  ${If} $Key != ""
    ${IfNot} ${FileExists} "$Key"
    ${OrIf} ${FileExists} "$Key\*.*"
      !insertmacro RefuseOption KEY "is not a file that exists"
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
  StrCpy $NoLoginLibraries ""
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
  ${If} $Address != "local"
  ${AndIf} $Public == ""
    !insertmacro Refuse 2 "/ADDRESS=$Address needs /PUBLIC=https://... Nothing was changed."
  ${EndIf}
  ${If} $Address == "https"
  ${AndIf} $Tls == "files"
    ${If} $Cert == ""
    ${OrIf} $Key == ""
      !insertmacro Refuse 2 "/TLS=files needs /CERT= and /KEY=. Nothing was changed."
    ${EndIf}
  ${EndIf}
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
; libraries bringing over names to $NoLoginLibraries.
Function ShowOutput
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
        StrCpy $NoLoginLibraries "$NoLoginLibraries$0$\r$\n"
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

; `setup` for a first install, with the answers as options and the passwords on its standard
; input. The scanner gets the first free port (Q4); later runs keep it.
Function RunSetup
  StrCpy $StepName "Setting up ShareCraft"
  StrCpy $Command `"$Exe" setup --settings "$StateDir\${SETTINGS_FILE}" --database $Database`
  StrCpy $Input ""
  ${If} $Database == "existing"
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
    StrCpy $Input $DbPassword
  ${EndIf}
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

; Brings the zip install in $BringOver over (between prepare and prepare --final, which it
; relies on), then turns off its Start-menu entry.
Function RunBringOver
  StrCpy $StepName "Bringing over the ShareCraft in $BringOver"
  StrCpy $Command `"$Exe" install-windows bring-over --from`
  !insertmacro Argument $BringOver
  ${If} $BringOverUser != ""
    StrCpy $Command "$Command --user"
    !insertmacro Argument $BringOverUser
  ${EndIf}
  StrCpy $Command `$Command --program "$INSTDIR" --state "$StateDir"`
  StrCpy $Input ""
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
  !insertmacro InstallWindows "Preparing $StateDir" prepare `--state "$StateDir"`
  ${If} $BringOver != ""
    Call RunBringOver
  ${ElseIf} ${FileExists} "$StateDir\${SETTINGS_FILE}"
    ; Installed again after an uninstall that kept the data (Review focus 2): the settings,
    ; the database and the administrator are used as they are.
    DetailPrint "Using the ShareCraft settings and database already in $StateDir."
    StrCpy $StepName "Checking the existing ShareCraft settings"
    StrCpy $Command `"$Exe" setup --settings "$StateDir\${SETTINGS_FILE}"`
    StrCpy $Input ""
    Call RunStep
  ${ElseIf} $SetupLater = 1
    DetailPrint "Setting up is left for later (/SETUP=later)."
  ${Else}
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

; Removes the old program's exe and folders. A service Windows started again in the meantime
; holds its files, so it is stopped again, at most twice.
Function RemoveOldProgram
  StrCpy $R5 0
  ${Do}
    ClearErrors
    Delete "$INSTDIR\${SERVER_EXE}"
    RMDir /r "$INSTDIR\web"
    RMDir /r "$INSTDIR\editors"
    RMDir /r "$INSTDIR\pgsql"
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
  DetailPrint "ShareCraft ${VERSION} is installed."
SectionEnd

; ---------------------------------------------------------------------------------------------
; Uninstall: task 9.

Section "Uninstall"
  DetailPrint "This build cannot uninstall yet."
  SetErrorLevel 2
SectionEnd
