; The test of ExecWithInput (Review focus 3): a password-like line with a space, quotes, %, &,
; a non-ASCII letter and an emoji, and a second line, piped to Python, which writes exactly the
; bytes it read to a file. Installs nothing.
;
;   makensis /INPUTCHARSET UTF8 [/DOUTFILE=<exe>] tests\exec-with-input.nsi
;   <exe> [/OUT=<file>]          (default: received.bin beside the exe)
;
; Exit codes: 0 the bytes match the UTF-8 of both lines joined by \n, and Python exited with 0;
; 1 Python could not be started or did not exit with 0; 2 the bytes differ. "<file>.result"
; says which, with Python's exit code and the bytes received in hexadecimal.

Unicode true
!include LogicLib.nsh
!include FileFunc.nsh
!include "${__FILEDIR__}\..\exec-with-input.nsh"

!ifndef OUTFILE
  !define OUTFILE "exec-with-input-test.exe"
!endif

; The UTF-8 of "pä ss "q" %x% &y 🙂", a newline and "second line Zoë".
!define EXPECTED "70c3a4207373202271222025782520267920f09f99820a7365636f6e64206c696e65205a6fc3ab"

Name "ExecWithInput test"
OutFile "${OUTFILE}"
RequestExecutionLevel user
SilentInstall silent
ShowInstDetails nevershow

!insertmacro EXEC_WITH_INPUT_FUNCTION ""

Section
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/OUT=" $R1
  ${If} ${Errors}
  ${OrIf} $R1 == ""
    StrCpy $R1 "$EXEDIR\received.bin"
  ${EndIf}
  Delete "$R1"
  Delete "$R1.out"
  Delete "$R1.result"

  StrCpy $R2 `pä ss "q" %x% &y 🙂$\nsecond line Zoë`
  !insertmacro ExecWithInput `python -c "import sys; open(sys.argv[1],'wb').write(sys.stdin.buffer.read())" "$R1"` $R2 "$R1.out"
  Pop $R3
  StrCpy $R2 ""

  ; The bytes received, in hexadecimal.
  StrCpy $R4 ""
  ClearErrors
  FileOpen $0 "$R1" r
  ${IfNot} ${Errors}
    ${Do}
      ClearErrors
      FileReadByte $0 $1
      ${If} ${Errors}
        ${Break}
      ${EndIf}
      IntFmt $2 "%02x" $1
      StrCpy $R4 "$R4$2"
    ${Loop}
    FileClose $0
  ${EndIf}

  ${If} $R3 <> 0
    StrCpy $R5 "python exited with $R3"
    SetErrorLevel 1
  ${ElseIf} $R4 != "${EXPECTED}"
    StrCpy $R5 "the bytes differ"
    SetErrorLevel 2
  ${Else}
    StrCpy $R5 "ok"
    SetErrorLevel 0
  ${EndIf}
  FileOpen $0 "$R1.result" w
  FileWrite $0 "$R5$\r$\nexit code: $R3$\r$\nreceived: $R4$\r$\nexpected: ${EXPECTED}$\r$\n"
  FileClose $0
SectionEnd
