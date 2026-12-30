; The test of the installer's option reading (options.nsh). Installs nothing.
;
;   makensis /INPUTCHARSET UTF8 [/DOUTFILE=<exe>] tests\options.nsi
;   <exe> /PUBLIC="https://share.example.com/sharecraft" /PROXIES="10.0.0.0/8, 192.168.1.0/24,::1"
;       exit 0: both values arrived whole through GetOptions, were not taken as cut, and pass
;       the checks
;   <exe> /PUBLIC=https://share.example.com/sharecraft /PROXIES=10.0.0.0/8
;       exit 1: both were cut at their "/" by GetOptions, and ReadOption saw it
; Other exit codes: 2 the values differ from these, 3 a value check gave the wrong answer on
; the fixed cases below. "result.txt" beside the exe says what was read.

Unicode true
!include LogicLib.nsh
!include FileFunc.nsh
!include "${__FILEDIR__}\..\options.nsh"

!ifndef OUTFILE
  !define OUTFILE "options-test.exe"
!endif

!define PUBLIC_WHOLE "https://share.example.com/sharecraft"
!define PROXIES_WHOLE "10.0.0.0/8, 192.168.1.0/24,::1"

Name "Options test"
OutFile "${OUTFILE}"
RequestExecutionLevel user
SilentInstall silent

Var Public
Var Proxies
Var Wrong

; Checks that FUNCTION gives EXPECTED for VALUE; a wrong answer is added to $Wrong.
!macro Expect FUNCTION VALUE EXPECTED
  Push `${VALUE}`
  Call ${FUNCTION}
  Pop $0
  ${If} $0 <> ${EXPECTED}
    StrCpy $Wrong `$Wrong${FUNCTION}(${VALUE}) gave $0; `
  ${EndIf}
!macroend

!macro Expect2 FUNCTION FIRST SECOND EXPECTED
  Push `${FIRST}`
  Push `${SECOND}`
  Call ${FUNCTION}
  Pop $0
  ${If} $0 <> ${EXPECTED}
    StrCpy $Wrong `$Wrong${FUNCTION}(${FIRST}, ${SECOND}) gave $0; `
  ${EndIf}
!macroend

Section
  StrCpy $Wrong ""
  !insertmacro Expect IsWebAddress "https://share.example.com" 1
  !insertmacro Expect IsWebAddress "http://127.0.0.1:8787/" 1
  !insertmacro Expect IsWebAddress "https:" 0
  !insertmacro Expect IsWebAddress "https://" 0
  !insertmacro Expect IsWebAddress "share.example.com" 0
  !insertmacro Expect IsProxyList "127.0.0.1,::1" 1
  !insertmacro Expect IsProxyList "10.0.0.0/8, 192.168.1.0/24" 1
  !insertmacro Expect IsProxyList "fd00::/8" 1
  !insertmacro Expect IsProxyList "10.0.0.0" 1
  !insertmacro Expect IsProxyList "10.0.0.256" 0
  !insertmacro Expect IsProxyList "10.0.0" 0
  !insertmacro Expect IsProxyList "10.0.0.1/33" 0
  !insertmacro Expect IsProxyList "10.0.0.010" 0
  !insertmacro Expect IsProxyList "10.0.0.1," 0
  !insertmacro Expect IsProxyList "proxy.example.com" 0
  !insertmacro Expect IsProxyList "" 0
  !insertmacro Expect IsEmail "admin@example.com" 1
  !insertmacro Expect IsEmail "admin" 0
  !insertmacro Expect IsEmail "@example.com" 0

  !insertmacro Expect IsHttpsAddress "https://share.example.com" 1
  !insertmacro Expect IsHttpsAddress "HTTPS://share.example.com" 1
  !insertmacro Expect IsHttpsAddress "http://share.example.com" 0
  !insertmacro Expect IsHttpsAddress "https://" 0
  !insertmacro Expect HasQuote `a"b` 1
  !insertmacro Expect HasQuote `C:\a b\x.pem` 0
  !insertmacro Expect HasQuote "" 0
  !insertmacro Expect IsExistingFile "$EXEPATH" 1
  !insertmacro Expect IsExistingFile "$EXEDIR" 0
  !insertmacro Expect IsExistingFile "$EXEDIR\not-there.pem" 0
  !insertmacro Expect IsExistingFile "" 0
  !insertmacro Expect IsReadableFile "$EXEPATH" 1
  !insertmacro Expect IsReadableFile "$EXEDIR" 0
  !insertmacro Expect IsReadableFile "$EXEDIR\not-there.pem" 0
  !insertmacro Expect IsReadableFile "" 0

  !insertmacro Expect2 ListHasName "gridcraft,wordcraft" "wordcraft" 1
  !insertmacro Expect2 ListHasName "gridcraft, pdfcraft" "pdfcraft" 1
  !insertmacro Expect2 ListHasName "gridcraft" "wordcraft" 0
  !insertmacro Expect2 ListHasName "" "wordcraft" 0
  ; A list kept short enough to show: a line that would go over the limit sets the flag and
  ; is left out.
  StrCpy $1 ""
  StrCpy $2 0
  !insertmacro AppendCapped $1 "Finance" $2 20
  !insertmacro AppendCapped $1 "Staff" $2 20
  ${If} $1 != "Finance$\r$\nStaff$\r$\n"
  ${OrIf} $2 <> 0
    StrCpy $Wrong "$WrongAppendCapped short list; "
  ${EndIf}
  !insertmacro AppendCapped $1 "A library with a long name" $2 20
  ${If} $1 != "Finance$\r$\nStaff$\r$\n"
  ${OrIf} $2 <> 1
    StrCpy $Wrong "$WrongAppendCapped long list; "
  ${EndIf}
  ${GetParameters} $R0
  StrCpy $OptionsCut ""
  !insertmacro ReadOption PUBLIC $Public ""
  !insertmacro ReadOption PROXIES $Proxies ""

  ${If} $Wrong != ""
    SetErrorLevel 3
  ${ElseIf} $OptionsCut == "/PUBLIC /PROXIES "
    SetErrorLevel 1
  ${ElseIf} $OptionsCut == ""
  ${AndIf} $Public S== "${PUBLIC_WHOLE}"
  ${AndIf} $Proxies S== "${PROXIES_WHOLE}"
    Push $Public
    Call IsWebAddress
    Pop $0
    Push $Proxies
    Call IsProxyList
    Pop $1
    ${If} $0 = 1
    ${AndIf} $1 = 1
      SetErrorLevel 0
    ${Else}
      StrCpy $Wrong "the whole values did not pass the checks"
      SetErrorLevel 3
    ${EndIf}
  ${Else}
    SetErrorLevel 2
  ${EndIf}
  FileOpen $0 "$EXEDIR\result.txt" w
  FileWriteUTF16LE $0 "PUBLIC=[$Public]$\r$\nPROXIES=[$Proxies]$\r$\ncut=[$OptionsCut]$\r$\nwrong=[$Wrong]$\r$\n"
  FileClose $0
SectionEnd
