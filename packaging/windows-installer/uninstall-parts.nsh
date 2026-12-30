; The file parts of replacing and removing the program, which change nothing but files: whether
; a path is a link, removing a folder without ever going into a link (NSIS's own RMDir /r
; follows junctions), naming what is left in a folder, and the program file of a service
; command line. sharecraft.nsi inserts REMOVE_TREE_PARTS "" for upgrades and UNINSTALL_PARTS
; "un." (which holds both) for the uninstaller; tests\uninstall-parts.nsi inserts
; UNINSTALL_PARTS "" and tries them.
;
;   !insertmacro REMOVE_TREE_PARTS ""
;   !insertmacro UNINSTALL_PARTS "un."

!ifndef UNINSTALL_PARTS_NSH
!define UNINSTALL_PARTS_NSH

!include LogicLib.nsh

; What a removal left, named for the administrator.
Var Left

!macro REMOVE_TREE_PARTS PREFIX
; Whether the path on the stack is a link (junction or symbolic link): 1 or 0 on the stack.
Function ${PREFIX}IsLink
  Exch $0
  Push $1
  System::Call 'kernel32::GetFileAttributesW(w r0) i .r1'
  StrCpy $0 0
  ${If} $1 <> -1
    IntOp $1 $1 & 0x400    ; FILE_ATTRIBUTE_REPARSE_POINT
    ${If} $1 <> 0
      StrCpy $0 1
    ${EndIf}
  ${EndIf}
  Pop $1
  Exch $0
FunctionEnd

; Removes the folder on the stack and everything in it, never going into a link: a junction or
; symbolic link to a folder is left where it is, so what it leads to is never touched. (NSIS's
; own RMDir /r follows junctions.) What cannot be removed stays.
Function ${PREFIX}RemoveTree
  Exch $0           ; the folder
  Push $1           ; the search
  Push $2           ; a name in it
  Push $3
  Push $4
  Push $0
  Call ${PREFIX}IsLink
  Pop $3
  ${If} $3 = 1
    DetailPrint "Left $0: it is a link to another folder."
    Goto tree_done
  ${EndIf}
  ClearErrors
  FindFirst $1 $2 "$0\*.*"
  ${DoUntil} $2 == ""
    ${If} $2 != "."
    ${AndIf} $2 != ".."
      StrCpy $4 "$0\$2"
      System::Call 'kernel32::GetFileAttributesW(w r4) i .r3'
      ${If} $3 <> -1
        IntOp $3 $3 & 0x410  ; FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT
        ${If} $3 = 0x410
          DetailPrint "Left $4: it is a link to another folder."
        ${ElseIf} $3 = 0x10
          Push $4
          Call ${PREFIX}RemoveTree
        ${Else}
          ; A file, or a link to one: Delete removes the link, not what it leads to.
          Delete $4
        ${EndIf}
      ${EndIf}
    ${EndIf}
    ClearErrors
    FindNext $1 $2
  ${Loop}
  FindClose $1
  RMDir $0
  tree_done:
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Pop $0
FunctionEnd
!macroend

!macro UNINSTALL_PARTS PREFIX
!insertmacro REMOVE_TREE_PARTS "${PREFIX}"

; Sets $Left to what is in the folder on the stack, one level, joined with ", ".
Function ${PREFIX}ListLeft
  Exch $0
  Push $1
  Push $2
  StrCpy $Left ""
  ClearErrors
  FindFirst $1 $2 "$0\*.*"
  ${DoUntil} $2 == ""
    ${If} $2 != "."
    ${AndIf} $2 != ".."
      ${If} $Left == ""
        StrCpy $Left "$0\$2"
      ${Else}
        StrCpy $Left "$Left, $0\$2"
      ${EndIf}
    ${EndIf}
    ClearErrors
    FindNext $1 $2
  ${Loop}
  FindClose $1
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

; The file name of the program a service command line runs: the quoted first part, or up to the
; first space, after its last "\". Stack in: the command line; out: the file name.
Function ${PREFIX}ProgramFile
  Exch $0
  Push $1
  Push $2
  Push $3
  Push $4
  ; Spaces before it are passed over.
  ${Do}
    StrCpy $1 $0 1
    ${If} $1 != " "
      ${Break}
    ${EndIf}
    StrCpy $0 $0 "" 1
  ${Loop}
  ${If} $1 == '"'
    StrCpy $0 $0 "" 1
    StrCpy $3 '"'
  ${Else}
    StrCpy $3 " "
  ${EndIf}
  ; Up to the end of the program.
  StrLen $1 $0
  StrCpy $2 0
  ${While} $2 < $1
    StrCpy $4 $0 1 $2
    ${If} $4 == $3
      ${Break}
    ${EndIf}
    IntOp $2 $2 + 1
  ${EndWhile}
  StrCpy $0 $0 $2
  ; After its last "\" or "/".
  StrLen $2 $0
  ${While} $2 > 0
    IntOp $2 $2 - 1
    StrCpy $4 $0 1 $2
    ${If} $4 == "\"
    ${OrIf} $4 == "/"
      IntOp $2 $2 + 1
      StrCpy $0 $0 "" $2
      ${Break}
    ${EndIf}
  ${EndWhile}
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Exch $0
FunctionEnd
!macroend

!endif
