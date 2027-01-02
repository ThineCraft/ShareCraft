; The test of the uninstaller's file parts (uninstall-parts.nsh). Changes nothing outside ROOT,
; which must be an empty folder on NTFS (junctions); needs no administrator.
;
;   makensis /INPUTCHARSET UTF8 [/DOUTFILE=<exe>] tests\uninstall-parts.nsi
;   <exe> /ROOT="H:\some\empty\folder"
;       exit 0: every check passed
;       exit 1: no /ROOT, or it is not an empty folder
;       exit 3: a check failed; "result.txt" in ROOT says which
;
; RemoveTree must never go into a junction (NSIS's own RMDir /r does): a junction inside the
; tree, and one given as the tree itself, are left, and the file they lead to is kept.

Unicode true
!include LogicLib.nsh
!include FileFunc.nsh
!include "${__FILEDIR__}\..\uninstall-parts.nsh"

!ifndef OUTFILE
  !define OUTFILE "uninstall-parts-test.exe"
!endif

Name "Uninstall parts test"
OutFile "${OUTFILE}"
RequestExecutionLevel user
SilentInstall silent

!insertmacro UNINSTALL_PARTS ""

Var Root
Var Wrong

; Checks that ProgramFile gives EXPECTED (case and all) for COMMAND.
!macro ExpectProgram COMMAND EXPECTED
  Push `${COMMAND}`
  Call ProgramFile
  Pop $0
  ${IfNot} $0 S== `${EXPECTED}`
    StrCpy $Wrong `$Wrong ProgramFile(${COMMAND}) gave [$0];`
  ${EndIf}
!macroend

; Checks that PATH is there (1) or not (0).
!macro ExpectThere PATH THERE
  StrCpy $0 0
  ${If} ${FileExists} "${PATH}"
    StrCpy $0 1
  ${EndIf}
  ${If} $0 <> ${THERE}
    StrCpy $Wrong "$Wrong ${PATH} there: $0, expected ${THERE};"
  ${EndIf}
!macroend

; Checks that IsLink gives EXPECTED for PATH.
!macro ExpectLink PATH EXPECTED
  Push "${PATH}"
  Call IsLink
  Pop $0
  ${If} $0 <> ${EXPECTED}
    StrCpy $Wrong "$Wrong IsLink(${PATH}) gave $0;"
  ${EndIf}
!macroend

!macro Junction LINK TARGET
  nsExec::Exec `"$SYSDIR\cmd.exe" /c mklink /J "${LINK}" "${TARGET}"`
  Pop $0
  ${If} $0 <> 0
    StrCpy $Wrong "$Wrong mklink /J ${LINK} ended with $0;"
  ${EndIf}
!macroend

!macro WriteFile PATH
  FileOpen $0 "${PATH}" w
  FileWrite $0 "x"
  FileClose $0
!macroend

Section
  StrCpy $Wrong ""
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/ROOT=" $Root
  ${If} ${Errors}
  ${OrIfNot} ${FileExists} "$Root\*.*"
    SetErrorLevel 1
    Return
  ${EndIf}
  Push $Root
  Call ListLeft
  ${If} $Left != ""
    SetErrorLevel 1
    Return
  ${EndIf}

  !insertmacro ExpectProgram `"C:\Program Files\ShareCraft\sharecraft-server.exe" --settings "x" service` "sharecraft-server.exe"
  !insertmacro ExpectProgram `C:\SC\SHARECRAFT-SERVER.EXE scanner-service` "SHARECRAFT-SERVER.EXE"
  !insertmacro ExpectProgram `"C:\Program Files\ShareCraft\pgsql\bin\pg_ctl.exe" runservice -N "ShareCraftPostgreSQL" -D "C:\ProgramData\ShareCraft\db" -w` "pg_ctl.exe"
  !insertmacro ExpectProgram `"C:\Other\other.exe" sharecraft-server.exe` "other.exe"
  !insertmacro ExpectProgram `notepad.exe` "notepad.exe"
  !insertmacro ExpectProgram `C:\x/y.exe -a` "y.exe"
  !insertmacro ExpectProgram `` ""
  !insertmacro ExpectProgram `  sharecraft-server.exe x` "sharecraft-server.exe"
  !insertmacro ExpectProgram `"" x` ""

  ; What a junction leads to, which must be kept.
  CreateDirectory "$Root\target"
  !insertmacro WriteFile "$Root\target\keep.txt"
  ; A tree with files, a subfolder, and a junction inside.
  CreateDirectory "$Root\tree\sub\deeper"
  !insertmacro WriteFile "$Root\tree\a.txt"
  !insertmacro WriteFile "$Root\tree\sub\b.txt"
  !insertmacro WriteFile "$Root\tree\sub\deeper\c.txt"
  !insertmacro Junction "$Root\tree\sub\link" "$Root\target"
  ; A junction given as the tree.
  !insertmacro Junction "$Root\toplink" "$Root\target"
  ; A tree with no link.
  CreateDirectory "$Root\plain\inner"
  !insertmacro WriteFile "$Root\plain\inner\d.txt"

  !insertmacro ExpectLink "$Root\tree\sub\link" 1
  !insertmacro ExpectLink "$Root\toplink" 1
  !insertmacro ExpectLink "$Root\tree" 0
  !insertmacro ExpectLink "$Root\tree\a.txt" 0
  !insertmacro ExpectLink "$Root\missing" 0

  Push "$Root\tree"
  Call RemoveTree
  !insertmacro ExpectThere "$Root\target\keep.txt" 1
  !insertmacro ExpectThere "$Root\tree\a.txt" 0
  !insertmacro ExpectThere "$Root\tree\sub\b.txt" 0
  !insertmacro ExpectThere "$Root\tree\sub\deeper" 0
  !insertmacro ExpectThere "$Root\tree\sub\link" 1
  Push "$Root\tree"
  Call ListLeft
  ${IfNot} $Left S== "$Root\tree\sub"
    StrCpy $Wrong "$Wrong ListLeft(tree) gave [$Left];"
  ${EndIf}

  Push "$Root\toplink"
  Call RemoveTree
  !insertmacro ExpectThere "$Root\toplink" 1
  !insertmacro ExpectThere "$Root\target\keep.txt" 1

  Push "$Root\plain"
  Call RemoveTree
  !insertmacro ExpectThere "$Root\plain" 0

  ; A folder that is not there is no error.
  Push "$Root\missing"
  Call RemoveTree
  !insertmacro ExpectThere "$Root\target\keep.txt" 1

  ${If} $Wrong == ""
    SetErrorLevel 0
  ${Else}
    SetErrorLevel 3
  ${EndIf}
  FileOpen $0 "$Root\result.txt" w
  FileWriteUTF16LE $0 "wrong=[$Wrong]$\r$\n"
  FileClose $0
SectionEnd
