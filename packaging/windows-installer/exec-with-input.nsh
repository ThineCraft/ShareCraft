; ExecWithInput (ruling Q2): runs a command line with text on its standard input, its standard
; output and standard error appended to a file, and leaves its exit code on the stack (-1 when
; it could not be started).
;
;   !insertmacro ExecWithInput "<command line>" $Input "<output file>"
;   Pop $0   ; the exit code
;
; The input is written to the program through an anonymous pipe as UTF-8, so passwords never
; appear on a command line or in a file. Lines are joined with $\n by the caller. The caller
; empties its password variables after the call. Nothing here prints or logs the input.
;
; Only NSIS's own System plugin is used. Every register is restored.
;
; A script that calls it from its uninstaller too also inserts
;   !insertmacro EXEC_WITH_INPUT_FUNCTION "un."
; and uses ExecWithInputUn.

!ifndef EXEC_WITH_INPUT_NSH
!define EXEC_WITH_INPUT_NSH

!include LogicLib.nsh

Var EWI_Exit

!macro EXEC_WITH_INPUT_FUNCTION PREFIX
Function ${PREFIX}ExecWithInputCall
  ; The stack holds the command line, the input and the output file, in that order.
  Exch $0           ; $0 = command line
  Exch
  Exch $1           ; $1 = input
  Exch 2
  Exch $2           ; $2 = output file
  Push $3
  Push $4
  Push $5
  Push $6
  Push $7
  Push $8
  Push $9
  Push $R0
  Push $R1
  Push $R2

  StrCpy $EWI_Exit -1
  ; SECURITY_ATTRIBUTES {nLength, lpSecurityDescriptor, bInheritHandle = TRUE}.
  System::Call '*(&l4, p 0, i 1) p .R0'
  ; The pipe: $3 read end, $4 write end. Only the read end is passed on.
  System::Call 'kernel32::CreatePipe(*p .r3, *p .r4, p R0, i 0) i .r9'
  ${If} $9 = 0
    System::Free $R0
    Goto ewi_done
  ${EndIf}
  ; HANDLE_FLAG_INHERIT cleared on the write end.
  System::Call 'kernel32::SetHandleInformation(p r4, i 1, i 0)'
  ; The output file, opened for appending (FILE_APPEND_DATA), shared, inheritable,
  ; OPEN_ALWAYS.
  System::Call 'kernel32::CreateFileW(w r2, i 0x4, i 3, p R0, i 4, i 0x80, p 0) p .r5'
  System::Free $R0
  ${If} $5 = -1
    System::Call 'kernel32::CloseHandle(p r3)'
    System::Call 'kernel32::CloseHandle(p r4)'
    Goto ewi_done
  ${EndIf}
  ; STARTUPINFOW with STARTF_USESTDHANDLES: standard input from the pipe, output and errors to
  ; the file.
  System::Call '*(&l4, p 0, p 0, p 0, i 0, i 0, i 0, i 0, i 0, i 0, i 0, i 0x100, &i2 0, &i2 0, p 0, p r3, p r5, p r5) p .R0'
  ; PROCESS_INFORMATION.
  System::Call '*(p 0, p 0, i 0, i 0) p .R1'
  ; Handles inherited, CREATE_NO_WINDOW.
  System::Call 'kernel32::CreateProcessW(p 0, w r0, p 0, p 0, i 1, i 0x08000000, p 0, p 0, p R0, p R1) i .r9'
  ; The child has its own copies now.
  System::Call 'kernel32::CloseHandle(p r3)'
  System::Call 'kernel32::CloseHandle(p r5)'
  System::Free $R0
  ${If} $9 = 0
    System::Call 'kernel32::CloseHandle(p r4)'
    System::Free $R1
    Goto ewi_done
  ${EndIf}
  System::Call '*$R1(p .r6, p .r7)'
  System::Free $R1

  ; The input as UTF-8, written, and the buffer wiped and freed.
  System::Call 'kernel32::WideCharToMultiByte(i 65001, i 0, w r1, i -1, p 0, i 0, p 0, p 0) i .r8'
  ${If} $8 > 1
    System::Alloc $8
    Pop $R2
    System::Call 'kernel32::WideCharToMultiByte(i 65001, i 0, w r1, i -1, p R2, i r8, p 0, p 0) i .r9'
    IntOp $9 $8 - 1
    System::Call 'kernel32::WriteFile(p r4, p R2, i r9, *i 0, p 0)'
    System::Call 'kernel32::RtlZeroMemory(p R2, i r8)'
    System::Free $R2
  ${EndIf}
  StrCpy $1 ""
  ; End of input.
  System::Call 'kernel32::CloseHandle(p r4)'

  System::Call 'kernel32::WaitForSingleObject(p r6, i -1)'
  System::Call 'kernel32::GetExitCodeProcess(p r6, *i .r9) i .r8'
  ${If} $8 <> 0
    StrCpy $EWI_Exit $9
  ${EndIf}
  System::Call 'kernel32::CloseHandle(p r6)'
  System::Call 'kernel32::CloseHandle(p r7)'

  ewi_done:
  Pop $R2
  Pop $R1
  Pop $R0
  Pop $9
  Pop $8
  Pop $7
  Pop $6
  Pop $5
  Pop $4
  Pop $3
  Pop $2
  Pop $0
  Pop $1
  Push $EWI_Exit
FunctionEnd
!macroend

!macro ExecWithInput COMMAND INPUT OUTPUT
  Push `${OUTPUT}`
  Push `${INPUT}`
  Push `${COMMAND}`
  Call ExecWithInputCall
!macroend

!macro ExecWithInputUn COMMAND INPUT OUTPUT
  Push `${OUTPUT}`
  Push `${INPUT}`
  Push `${COMMAND}`
  Call un.ExecWithInputCall
!macroend

!endif
