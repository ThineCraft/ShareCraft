; The questions of the installer and its finish page (design 4.4 pages, 4.5 step 1), made with
; nsDialogs. Included by sharecraft.nsi; not used alone. (Not named pages.nsh: Modern UI's own
; Pages.nsh would pick that up from this folder.)
;
; The pages fill the same variables as the options do (/DATABASE and the rest), starting from
; what the options gave, and check them with the same functions. Each page that can be refused
; by the server asks it first (`setup --check-only`, `bring-over --check-only`), with the
; command lines the install itself uses and the program extracted to $PLUGINSDIR\check. A
; silent install shows none of this.
;
; Passwords are typed into password controls, go to the server on its standard input only
; (ExecWithInput) and are never shown, logged or written.

!include nsDialogs.nsh
!include WinMessages.nsh

!define /ifndef EM_SETREADONLY 0x00CF
!define /ifndef EM_SETCUEBANNER 0x1501

; The settings file the checks name: not there, in a folder not there, so that nothing of this
; computer is read or judged.
!define CHECK_SETTINGS "$PLUGINSDIR\none\${SETTINGS_FILE}"

; The page's own state.
Var PageBring         ; 1 to bring over the ShareCraft in $PageFolder
Var PageFolder        ; the zip install offered, or empty
Var PageExisting      ; 1 when the state folder holds settings already

Var UiStatus          ; the label that says "Checking..."
Var UiBring
Var UiFolder
Var UiAccount
Var UiLater
Var UiOwn
Var UiHost
Var UiPort
Var UiName
Var UiUser
Var UiPassword
Var UiPassword2
Var UiDbTls
Var UiLocal
Var UiProxy
Var UiHttps
Var UiPublic
Var UiProxies
Var UiEmail
Var UiAcme
Var UiFiles
Var UiCert
Var UiCertBrowse
Var UiKey
Var UiKeyBrowse
Var UiGrid
Var UiWord
Var UiPdf
Var UiAdminEmail
Var UiOpen
Var OpenAddress       ; what "Open ShareCraft" opens, or empty

; ---------------------------------------------------------------------------------------------
; Shared

; Called once, after the options are read: what the Welcome page starts with.
Function StartPages
  StrCpy $PageExisting 0
  ${If} ${FileExists} "$StateDir\${SETTINGS_FILE}"
    StrCpy $PageExisting 1
  ${EndIf}
  StrCpy $PageBring 0
  StrCpy $PageFolder ""
  ${If} $BringOver != ""
    StrCpy $PageBring 1
    StrCpy $PageFolder $BringOver
  ${ElseIf} $PageExisting = 0
    SetShellVarContext current
    ${If} ${FileExists} "$LOCALAPPDATA\ShareCraft\.env"
      StrCpy $PageFolder "$LOCALAPPDATA\ShareCraft"
      ${If} $SetupLater = 0
        StrCpy $PageBring 1
      ${EndIf}
    ${EndIf}
    SetShellVarContext all
  ${EndIf}
FunctionEnd

; Pushes 1 when the database, address and administrator are not asked for: an upgrade or a
; state folder with settings has them already, bringing over carries them, and setting up later
; asks nothing.
Function QuestionsSkipped
  ${If} $Upgrade = 1
  ${OrIf} $PageExisting = 1
  ${OrIf} $BringOver != ""
  ${OrIf} $SetupLater = 1
    Push 1
  ${Else}
    Push 0
  ${EndIf}
FunctionEnd

!macro SkipWithQuestions
  Call QuestionsSkipped
  Pop $0
  ${If} $0 = 1
    Abort
  ${EndIf}
!macroend

!macro CreateDialog
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}
!macroend

; The label at the foot of a page that says a check is running.
!macro CreateStatus
  ${NSD_CreateLabel} 0 130u 100% 10u ""
  Pop $UiStatus
!macroend

; The navigation buttons (Next 1, Cancel 2, Back 3) on or off.
!macro Buttons STATE
  GetDlgItem $0 $HWNDPARENT 1
  EnableWindow $0 ${STATE}
  GetDlgItem $0 $HWNDPARENT 2
  EnableWindow $0 ${STATE}
  GetDlgItem $0 $HWNDPARENT 3
  EnableWindow $0 ${STATE}
!macroend

; Extracts the server and PostgreSQL's programs for the checks, before anything is installed.
Function ExtractCheckTools
  StrCpy $ToolProgram "$PLUGINSDIR\check"
  StrCpy $ToolExe "$ToolProgram\${SERVER_EXE}"
  ${IfNot} ${FileExists} "$ToolExe"
    SetOutPath "$ToolProgram\pgsql\bin"
    File /r "${STAGE}\pgsql\bin\*.*"
    SetOutPath "$ToolProgram"
    File "${STAGE}\${SERVER_EXE}"
    ; Not left inside $PLUGINSDIR, which could not be removed then.
    SetOutPath "$TEMP"
  ${EndIf}
FunctionEnd

; Runs $Command with $Input on its standard input, the page held while it works. Leaves the
; exit code on the stack; when it is not 0, $ErrorText says why. Nothing is failed or changed.
Function RunCheck
  !insertmacro Buttons 0
  ${NSD_SetText} $UiStatus "Checking..."
  Delete "$Output"
  !insertmacro ExecWithInput "$Command" "$Input" "$Output"
  StrCpy $Input ""
  Pop $R0
  Call ShowOutput
  ${If} $R0 = -1
    StrCpy $ErrorText "The program $ToolExe could not be started."
  ${ElseIf} $ErrorText == ""
    StrCpy $ErrorText $LastLine
  ${EndIf}
  ; A check that failed without a word would leave an empty box (final review T10-3).
  ${If} $R0 <> 0
  ${AndIf} $ErrorText == ""
    StrCpy $ErrorText "The check failed (exit code $R0); see the install log."
  ${EndIf}
  ${NSD_SetText} $UiStatus ""
  !insertmacro Buttons 1
  Push $R0
FunctionEnd

; Stays on the page with MESSAGE. For leave functions only.
!macro PageError MESSAGE
  MessageBox MB_ICONEXCLAMATION|MB_OK "${MESSAGE}" /SD IDOK
  Abort
!macroend

; Stays on the page when VALUE, called WHAT, holds a double quote, which AddArgument cannot
; pass on.
!macro RefuseQuote VALUE WHAT
  Push ${VALUE}
  Call HasQuote
  Pop $R1
  ${If} $R1 = 1
    !insertmacro PageError "${WHAT} cannot hold a double quote."
  ${EndIf}
!macroend

; Stays on the page when VALUE, called WHAT, is empty.
!macro RequireText VALUE WHAT
  ${If} ${VALUE} == ""
    !insertmacro PageError "Enter ${WHAT}."
  ${EndIf}
!macroend

; ---------------------------------------------------------------------------------------------
; 1. Welcome

Function WelcomeCreate
  ${If} $Upgrade = 1
    Abort
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "ShareCraft ${VERSION}" "Set up ShareCraft on this computer."
  !insertmacro CreateDialog
  ${NSD_CreateLabel} 0 0 100% 18u "ShareCraft ${VERSION} will be installed in $INSTDIR."
  Pop $0
  ${If} $PageExisting = 1
    ${NSD_CreateLabel} 0 19u 100% 18u "The existing ShareCraft data in $StateDir will be used."
    Pop $0
  ${EndIf}

  StrCpy $UiBring ""
  StrCpy $UiLater ""
  ; A state folder with settings cannot take a zip install; /BRINGOVER can still be unticked.
  ${If} $PageExisting = 0
  ${OrIf} $PageBring = 1
    ${NSD_CreateCheckbox} 0 38u 100% 10u "Bring over the ShareCraft you already have (keeps everything)"
    Pop $UiBring
    ${NSD_CreateLabel} 10u 50u 290u 10u "$PageFolder"
    Pop $UiFolder
    ${NSD_CreateButton} 10u 62u 140u 14u "Bring over from another folder…"
    Pop $0
    ${NSD_OnClick} $0 WelcomeBrowse
    ${NSD_CreateLabel} 10u 80u 290u 10u "Windows account of that ShareCraft (optional, checked only)"
    Pop $0
    ${NSD_CreateText} 10u 91u 160u 12u "$BringOverUser"
    Pop $UiAccount
    ${If} $PageBring = 1
      ${NSD_Check} $UiBring
    ${EndIf}
    ${If} $PageFolder == ""
      ShowWindow $UiBring ${SW_HIDE}
    ${EndIf}
    ${NSD_OnClick} $UiBring WelcomeBringClicked
  ${EndIf}
  ${If} $PageExisting = 0
    ${NSD_CreateCheckbox} 0 110u 100% 18u "Set up later: copy the program only; run this installer again to finish."
    Pop $UiLater
    ${If} $SetupLater = 1
    ${AndIf} $PageBring = 0
      ${NSD_Check} $UiLater
    ${EndIf}
    ${NSD_OnClick} $UiLater WelcomeLaterClicked
  ${EndIf}
  !insertmacro CreateStatus
  nsDialogs::Show
FunctionEnd

; Bringing over and setting up later exclude each other.
Function WelcomeBringClicked
  Pop $0
  ${NSD_GetState} $UiBring $0
  ${If} $0 = ${BST_CHECKED}
  ${AndIf} $UiLater != ""
    ${NSD_Uncheck} $UiLater
  ${EndIf}
FunctionEnd

Function WelcomeLaterClicked
  Pop $0
  ${NSD_GetState} $UiLater $0
  ${If} $0 = ${BST_CHECKED}
  ${AndIf} $UiBring != ""
    ${NSD_Uncheck} $UiBring
  ${EndIf}
FunctionEnd

Function WelcomeBrowse
  Pop $0
  nsDialogs::SelectFolderDialog "Choose the folder of the ShareCraft to bring over (it holds .env and settings.cmd)" "$PageFolder"
  Pop $0
  ${If} $0 == error
    Return
  ${EndIf}
  StrCpy $PageFolder $0
  ${NSD_SetText} $UiFolder "$PageFolder"
  ShowWindow $UiBring ${SW_SHOW}
  ${NSD_Check} $UiBring
  ${If} $UiLater != ""
    ${NSD_Uncheck} $UiLater
  ${EndIf}
FunctionEnd

Function WelcomeLeave
  ${If} $UiLater != ""
    ${NSD_GetState} $UiLater $0
    ${If} $0 = ${BST_CHECKED}
      StrCpy $SetupLater 1
    ${Else}
      StrCpy $SetupLater 0
    ${EndIf}
  ${EndIf}
  ${If} $UiBring == ""
    Return
  ${EndIf}
  ${NSD_GetText} $UiAccount $BringOverUser
  ${NSD_GetState} $UiBring $0
  StrCpy $PageBring 0
  ${If} $0 = ${BST_CHECKED}
  ${AndIf} $PageFolder != ""
    StrCpy $PageBring 1
  ${EndIf}
  StrCpy $BringOver ""
  !insertmacro ForgetLibraries
  ${If} $PageBring = 0
    Return
  ${EndIf}

  !insertmacro RefuseQuote $PageFolder "The folder"
  !insertmacro RefuseQuote $BringOverUser "The account"
  StrCpy $BringOver $PageFolder
  Call ExtractCheckTools
  Call BringOverCommand
  StrCpy $Command "$Command --check-only"
  StrCpy $Input ""
  Call RunCheck
  Pop $0
  ${If} $0 <> 0
    StrCpy $BringOver ""
    !insertmacro PageError "$ErrorText"
  ${EndIf}

  ; Libraries without a stored share login stop working (D586): the administrator decides.
  ${If} $LoginCheckFailed != ""
    MessageBox MB_YESNO|MB_ICONEXCLAMATION|MB_DEFBUTTON2 "$LoginCheckFailed$\r$\n$\r$\nContinue?" /SD IDNO IDYES welcome_checked
    StrCpy $BringOver ""
    Abort
  ${EndIf}
  welcome_checked:
  ${If} $NoLoginLibraries != ""
    StrCpy $1 $NoLoginLibraries
    ${If} $NoLoginMore = 1
      StrCpy $1 "$1and more — the install log will list them all$\r$\n"
    ${EndIf}
    MessageBox MB_YESNO|MB_ICONEXCLAMATION|MB_DEFBUTTON2 "These file-share libraries have no stored share login:$\r$\n$\r$\n$1$\r$\nThey will stop working until each has a stored share login. Continue?" /SD IDNO IDYES welcome_done
    StrCpy $BringOver ""
    Abort
  ${EndIf}
  welcome_done:
FunctionEnd

; ---------------------------------------------------------------------------------------------
; 2. Database

Function DatabaseCreate
  !insertmacro SkipWithQuestions
  !insertmacro MUI_HEADER_TEXT "Database" "Where ShareCraft keeps its records."
  !insertmacro CreateDialog
  ${NSD_CreateFirstRadioButton} 0 10u 100% 12u "ShareCraft's own PostgreSQL"
  Pop $UiOwn
  ${NSD_CreateAdditionalRadioButton} 0 28u 100% 12u "A PostgreSQL I already have"
  Pop $1
  ${If} $Database == "existing"
    ${NSD_Check} $1
  ${Else}
    ${NSD_Check} $UiOwn
  ${EndIf}
  nsDialogs::Show
FunctionEnd

Function DatabaseLeave
  ${NSD_GetState} $UiOwn $0
  ${If} $0 = ${BST_CHECKED}
    StrCpy $Database "own"
  ${Else}
    StrCpy $Database "existing"
  ${EndIf}
FunctionEnd

; ---------------------------------------------------------------------------------------------
; 3. Existing database

!macro Row Y TEXT CONTROL VALUE HANDLE
  ${NSD_CreateLabel} 0 ${Y} 98u 10u "${TEXT}"
  Pop $0
  ${NSD_Create${CONTROL}} 100u ${Y} 200u 12u "${VALUE}"
  Pop ${HANDLE}
!macroend

Function ExistingCreate
  !insertmacro SkipWithQuestions
  ${If} $Database != "existing"
    Abort
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "Existing database" "An empty database, or ShareCraft's own, with an account that owns it."
  !insertmacro CreateDialog
  !insertmacro Row 2u "Host" Text $DbHost $UiHost
  !insertmacro Row 18u "Port" Text $DbPort $UiPort
  !insertmacro Row 34u "Database" Text $DbName $UiName
  !insertmacro Row 50u "Account" Text $DbUser $UiUser
  !insertmacro Row 66u "Password" Password $DbPassword $UiPassword
  ${NSD_CreateCheckbox} 100u 84u 200u 10u "Require TLS"
  Pop $UiDbTls
  ${If} $DbTls = 1
    ${NSD_Check} $UiDbTls
  ${EndIf}
  !insertmacro CreateStatus
  nsDialogs::Show
FunctionEnd

Function ExistingLeave
  ${NSD_GetText} $UiHost $DbHost
  ${NSD_GetText} $UiPort $DbPort
  ${NSD_GetText} $UiName $DbName
  ${NSD_GetText} $UiUser $DbUser
  ${NSD_GetText} $UiPassword $DbPassword
  ${NSD_GetState} $UiDbTls $0
  ${If} $0 = ${BST_CHECKED}
    StrCpy $DbTls 1
  ${Else}
    StrCpy $DbTls 0
  ${EndIf}
  !insertmacro RequireText $DbHost "the database server (host name or address)"
  !insertmacro RequireText $DbPort "the port"
  !insertmacro RequireText $DbName "the database name"
  !insertmacro RequireText $DbUser "the database account"
  !insertmacro RefuseQuote $DbHost "The host"
  !insertmacro RefuseQuote $DbPort "The port"
  !insertmacro RefuseQuote $DbName "The database name"
  !insertmacro RefuseQuote $DbUser "The account"

  Call ExtractCheckTools
  StrCpy $Command `"$ToolExe" setup --settings "${CHECK_SETTINGS}" --check-only --database existing`
  Call AddDatabaseArguments
  ; The line is there even when the password is empty.
  StrCpy $Input "$DbPassword$\n"
  Call RunCheck
  Pop $0
  ${If} $0 <> 0
    !insertmacro PageError "$ErrorText"
  ${EndIf}
FunctionEnd

; ---------------------------------------------------------------------------------------------
; 4. Address

; Turns on the fields the choices use.
Function AddressEnable
  ${NSD_GetState} $UiProxy $1
  ${NSD_GetState} $UiHttps $2
  ${NSD_GetState} $UiAcme $3
  StrCpy $0 0
  ${If} $1 = ${BST_CHECKED}
  ${OrIf} $2 = ${BST_CHECKED}
    StrCpy $0 1
  ${EndIf}
  EnableWindow $UiPublic $0
  StrCpy $0 0
  ${If} $1 = ${BST_CHECKED}
    StrCpy $0 1
  ${EndIf}
  EnableWindow $UiProxies $0
  StrCpy $0 0
  StrCpy $4 0
  ${If} $2 = ${BST_CHECKED}
    ${If} $3 = ${BST_CHECKED}
      StrCpy $0 1
    ${Else}
      StrCpy $4 1
    ${EndIf}
  ${EndIf}
  EnableWindow $UiEmail $0
  EnableWindow $UiCert $4
  EnableWindow $UiCertBrowse $4
  EnableWindow $UiKey $4
  EnableWindow $UiKeyBrowse $4
  StrCpy $0 0
  ${If} $2 = ${BST_CHECKED}
    StrCpy $0 1
  ${EndIf}
  EnableWindow $UiAcme $0
  EnableWindow $UiFiles $0
FunctionEnd

Function AddressClicked
  Pop $0
  Call AddressEnable
FunctionEnd

; Browses for a PEM file into the text box FIELD.
!macro BrowseFile FIELD
  Pop $0
  nsDialogs::SelectFileDialog open "" "PEM files|*.pem;*.crt;*.cer;*.key|All files|*.*"
  Pop $0
  ${If} $0 != ""
    ${NSD_SetText} ${FIELD} "$0"
  ${EndIf}
!macroend

Function BrowseCert
  !insertmacro BrowseFile $UiCert
FunctionEnd

Function BrowseKey
  !insertmacro BrowseFile $UiKey
FunctionEnd

; A live editor's checkbox, ticked when $LiveEditors names it.
!macro EditorBox X TEXT NAME HANDLE
  ${NSD_CreateCheckbox} ${X} 118u 62u 10u "${TEXT}"
  Pop ${HANDLE}
  Push $LiveEditors
  Push "${NAME}"
  Call ListHasName
  Pop $0
  ${If} $0 = 1
    ${NSD_Check} ${HANDLE}
  ${EndIf}
!macroend

Function AddressCreate
  !insertmacro SkipWithQuestions
  !insertmacro MUI_HEADER_TEXT "Address" "Where people reach ShareCraft."
  !insertmacro CreateDialog
  ${NSD_CreateFirstRadioButton} 0 0 100% 10u "Only on this computer (http://127.0.0.1:8787)"
  Pop $UiLocal
  ${NSD_CreateAdditionalRadioButton} 0 11u 100% 10u "A public address, HTTPS from a proxy or tunnel in front"
  Pop $UiProxy
  ${NSD_CreateAdditionalRadioButton} 0 22u 100% 10u "A public address, HTTPS by ShareCraft itself"
  Pop $UiHttps
  StrCpy $1 $Public
  ${If} $1 == ""
    StrCpy $1 "https://"
  ${EndIf}
  !insertmacro Row 34u "Address" Text $1 $UiPublic
  !insertmacro Row 47u "Proxy addresses" Text $Proxies $UiProxies
  !insertmacro Row 60u "Email for Let's Encrypt" Text $AcmeEmail $UiEmail
  SendMessage $UiEmail ${EM_SETCUEBANNER} 1 "STR:optional"
  ${NSD_CreateFirstRadioButton} 100u 74u 80u 10u "Let's Encrypt"
  Pop $UiAcme
  ${NSD_CreateAdditionalRadioButton} 185u 74u 115u 10u "My own certificate"
  Pop $UiFiles
  ${NSD_CreateLabel} 0 87u 98u 10u "Certificate file"
  Pop $0
  ${NSD_CreateText} 100u 86u 170u 12u "$Cert"
  Pop $UiCert
  ${NSD_CreateButton} 274u 86u 26u 12u "..."
  Pop $UiCertBrowse
  ${NSD_CreateLabel} 0 101u 98u 10u "Key file"
  Pop $0
  ${NSD_CreateText} 100u 100u 170u 12u "$Key"
  Pop $UiKey
  ${NSD_CreateButton} 274u 100u 26u 12u "..."
  Pop $UiKeyBrowse
  ${NSD_CreateLabel} 0 118u 98u 10u "Live editing in (optional)"
  Pop $0
  !insertmacro EditorBox 100u "GridCraft" "gridcraft" $UiGrid
  !insertmacro EditorBox 165u "WordCraft" "wordcraft" $UiWord
  !insertmacro EditorBox 230u "PdfCraft" "pdfcraft" $UiPdf

  ${If} $Address == "proxy"
    ${NSD_Check} $UiProxy
  ${ElseIf} $Address == "https"
    ${NSD_Check} $UiHttps
  ${Else}
    ${NSD_Check} $UiLocal
  ${EndIf}
  ${If} $Tls == "files"
    ${NSD_Check} $UiFiles
  ${Else}
    ${NSD_Check} $UiAcme
  ${EndIf}
  ${NSD_OnClick} $UiLocal AddressClicked
  ${NSD_OnClick} $UiProxy AddressClicked
  ${NSD_OnClick} $UiHttps AddressClicked
  ${NSD_OnClick} $UiAcme AddressClicked
  ${NSD_OnClick} $UiFiles AddressClicked
  ${NSD_OnClick} $UiCertBrowse BrowseCert
  ${NSD_OnClick} $UiKeyBrowse BrowseKey
  Call AddressEnable
  !insertmacro CreateStatus
  nsDialogs::Show
FunctionEnd

; Adds NAME to $LiveEditors when the box HANDLE is ticked.
!macro TakeEditor HANDLE NAME
  ${NSD_GetState} ${HANDLE} $0
  ${If} $0 = ${BST_CHECKED}
    ${If} $LiveEditors != ""
      StrCpy $LiveEditors "$LiveEditors,"
    ${EndIf}
    StrCpy $LiveEditors "$LiveEditors${NAME}"
  ${EndIf}
!macroend

Function AddressLeave
  ${NSD_GetState} $UiProxy $1
  ${NSD_GetState} $UiHttps $2
  ${If} $1 = ${BST_CHECKED}
    StrCpy $Address "proxy"
  ${ElseIf} $2 = ${BST_CHECKED}
    StrCpy $Address "https"
  ${Else}
    StrCpy $Address "local"
  ${EndIf}
  ${NSD_GetState} $UiFiles $0
  ${If} $0 = ${BST_CHECKED}
    StrCpy $Tls "files"
  ${Else}
    StrCpy $Tls "acme"
  ${EndIf}
  ${NSD_GetText} $UiPublic $Public
  ${NSD_GetText} $UiProxies $Proxies
  ${NSD_GetText} $UiEmail $AcmeEmail
  ${NSD_GetText} $UiCert $Cert
  ${NSD_GetText} $UiKey $Key
  StrCpy $LiveEditors ""
  !insertmacro TakeEditor $UiGrid "gridcraft"
  !insertmacro TakeEditor $UiWord "wordcraft"
  !insertmacro TakeEditor $UiPdf "pdfcraft"

  ; The same rules as the silent options.
  Call AddressAnswerMissing
  Pop $0
  ${If} $0 == "public"
    !insertmacro PageError "Enter the public address, for example https://share.example.com."
  ${ElseIf} $0 == "files"
    !insertmacro PageError "Choose the certificate file and the key file."
  ${EndIf}
  ${If} $Address != "local"
    !insertmacro RefuseQuote $Public "The address"
    Push $Public
    Call IsHttpsAddress
    Pop $0
    ${If} $0 <> 1
      !insertmacro PageError "The address must start with https:// followed by a host, for example https://share.example.com."
    ${EndIf}
  ${EndIf}
  ${If} $Address == "proxy"
    !insertmacro RefuseQuote $Proxies "The proxy addresses"
    Push $Proxies
    Call IsProxyList
    Pop $0
    ${If} $0 <> 1
      !insertmacro PageError "The proxy addresses must be IP addresses or ranges (address/bits), joined by commas."
    ${EndIf}
  ${ElseIf} $Address == "https"
  ${AndIf} $Tls == "acme"
    ${If} $AcmeEmail != ""
      !insertmacro RefuseQuote $AcmeEmail "The email address"
      Push $AcmeEmail
      Call IsEmail
      Pop $0
      ${If} $0 <> 1
        !insertmacro PageError "The email address for Let's Encrypt is not an email address; correct it or leave it empty."
      ${EndIf}
    ${EndIf}
  ${ElseIf} $Address == "https"
    !insertmacro RefuseQuote $Cert "The certificate file"
    !insertmacro RefuseQuote $Key "The key file"
    ; The installer copies them into the state folder (ruling S12b): it must be able to read them.
    Push $Cert
    Call IsReadableFile
    Pop $0
    ${If} $0 <> 1
      !insertmacro PageError "The certificate file is not there, or the installer cannot read it: $Cert"
    ${EndIf}
    Push $Key
    Call IsReadableFile
    Pop $0
    ${If} $0 <> 1
      !insertmacro PageError "The key file is not there, or the installer cannot read it: $Key"
    ${EndIf}
  ${EndIf}

  ; And the server's own rules, before anything is installed.
  Call ExtractCheckTools
  StrCpy $Command `"$ToolExe" setup --settings "${CHECK_SETTINGS}" --check-only`
  Call AddAddressArguments
  StrCpy $Input ""
  Call RunCheck
  Pop $0
  ${If} $0 <> 0
    !insertmacro PageError "$ErrorText"
  ${EndIf}
FunctionEnd

; ---------------------------------------------------------------------------------------------
; 5. Administrator

Function AdminCreate
  !insertmacro SkipWithQuestions
  !insertmacro MUI_HEADER_TEXT "Administrator" "The first account, which manages ShareCraft."
  !insertmacro CreateDialog
  !insertmacro Row 2u "Email" Text $AdminEmail $UiAdminEmail
  !insertmacro Row 18u "Password" Password $AdminPassword $UiPassword
  !insertmacro Row 34u "Password again" Password $AdminPassword $UiPassword2
  !insertmacro CreateStatus
  nsDialogs::Show
FunctionEnd

Function AdminLeave
  ${NSD_GetText} $UiAdminEmail $AdminEmail
  ${NSD_GetText} $UiPassword $AdminPassword
  ${NSD_GetText} $UiPassword2 $R2
  ; S== compares with case; == would not.
  StrCpy $R3 0
  ${If} $AdminPassword S== $R2
    StrCpy $R3 1
  ${EndIf}
  StrCpy $R2 ""
  !insertmacro RefuseQuote $AdminEmail "The email address"
  Push $AdminEmail
  Call IsEmail
  Pop $0
  ${If} $0 <> 1
    !insertmacro PageError "Enter the administrator's email address."
  ${EndIf}
  !insertmacro RequireText $AdminPassword "a password"
  ${If} $R3 <> 1
    !insertmacro PageError "The two passwords differ."
  ${EndIf}

  Call ExtractCheckTools
  StrCpy $Command `"$ToolExe" setup --settings "${CHECK_SETTINGS}" --check-only --admin-email`
  !insertmacro Argument $AdminEmail
  StrCpy $Input $AdminPassword
  Call RunCheck
  Pop $0
  ${If} $0 <> 0
    !insertmacro PageError "$ErrorText"
  ${EndIf}
FunctionEnd

; ---------------------------------------------------------------------------------------------
; 6. Finish (after the progress page)

Function FinishCreate
  StrCpy $OpenAddress ""
  StrCpy $1 0
  ${If} ${FileExists} "$StateDir\${SETTINGS_FILE}"
    StrCpy $1 1
  ${EndIf}
  ${If} $1 = 1
    !insertmacro MUI_HEADER_TEXT "ShareCraft ${VERSION} is installed" "The services are running."
  ${Else}
    !insertmacro MUI_HEADER_TEXT "ShareCraft ${VERSION} is not set up yet" "The program is installed; no services are running."
  ${EndIf}
  !insertmacro CreateDialog
  ${NSD_CreateLabel} 0 0 100% 10u ""
  Pop $UiStatus
  ${If} $1 = 1
    ; The address the settings give.
    StrCpy $ToolExe $Exe
    StrCpy $Command `"$Exe" install-windows open-address`
    StrCpy $Input ""
    Call RunCheck
    Pop $0
    ${If} $0 = 0
      Push $LastLine
      Call IsWebAddress
      Pop $0
      Push $LastLine
      Call HasQuote
      Pop $2
      ${If} $0 = 1
      ${AndIf} $2 = 0
        StrCpy $OpenAddress $LastLine
      ${EndIf}
    ${EndIf}
    ${If} $OpenAddress != ""
      ${NSD_SetText} $UiStatus "ShareCraft is at $OpenAddress"
    ${EndIf}
  ${Else}
    ${NSD_SetText} $UiStatus "Run this installer again to finish setting up ShareCraft."
  ${EndIf}

  ${If} $BroughtOver = 1
    ${GetParent} "$BringOver" $2
    ${NSD_CreateLabel} 0 12u 100% 36u "The old folders are still there: $BringOver and $2\Programs\ShareCraft. They can be deleted once the new install is checked."
    Pop $0
  ${EndIf}
  ${If} $NoLoginLibraries != ""
  ${OrIf} $LoginCheckFailed != ""
    ${NSD_CreateLabel} 0 50u 100% 18u "File-share libraries without a stored share login will not work until each has one:"
    Pop $0
    StrCpy $2 $NoLoginLibraries
    ${If} $NoLoginMore = 1
      StrCpy $2 "$2and more — see the install log$\r$\n"
    ${EndIf}
    ${If} $LoginCheckFailed != ""
      StrCpy $2 "$2$LoginCheckFailed"
    ${EndIf}
    ${NSD_CreateMLText} 0 69u 100% 48u ""
    Pop $0
    SendMessage $0 ${EM_SETREADONLY} 1 0
    ${NSD_SetText} $0 "$2"
  ${EndIf}

  StrCpy $UiOpen ""
  ${If} $OpenAddress != ""
    ${NSD_CreateCheckbox} 0 122u 100% 12u "Open ShareCraft"
    Pop $UiOpen
    ${NSD_Check} $UiOpen
  ${EndIf}

  ; Nothing to go back to or cancel: the install is done.
  GetDlgItem $0 $HWNDPARENT 1
  SendMessage $0 ${WM_SETTEXT} 0 "STR:&Finish"
  EnableWindow $0 1
  GetDlgItem $0 $HWNDPARENT 2
  EnableWindow $0 0
  GetDlgItem $0 $HWNDPARENT 3
  EnableWindow $0 0
  nsDialogs::Show
FunctionEnd

Function FinishLeave
  ${If} $UiOpen == ""
    Return
  ${EndIf}
  ${NSD_GetState} $UiOpen $0
  ${If} $0 = ${BST_CHECKED}
    ; Through Explorer, so the browser does not run with the installer's administrator rights.
    Exec '"$WINDIR\explorer.exe" "$OpenAddress"'
  ${EndIf}
FunctionEnd
