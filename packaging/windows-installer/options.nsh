; Reading and checking the installer's options (/NAME=value).
;
; FileFunc's GetOptions ends a value that is not in quotes at the next "/", so
; /PUBLIC=https://share.example.com reads as "https:" and /PROXIES=10.0.0.0/8 as "10.0.0.0".
; ReadOption therefore also looks at the command line itself: a value that GetOptions cut at a
; "/" adds the option's name to $OptionsCut, and the installer refuses it, asking for quotes.
; The checks below then refuse anything that is not what setup takes.
;
;   ${GetParameters} $R0
;   !insertmacro ReadOption PUBLIC $Public ""     ; $R0 must hold the parameters
;   Push $Public
;   Call IsWebAddress
;   Pop $0                                         ; 1 or 0
;
; ReadOption uses $R1, and the functions use $R8 and $R9, as scratch: callers keep nothing
; there.

!ifndef OPTIONS_NSH
!define OPTIONS_NSH

!include LogicLib.nsh
!include FileFunc.nsh

; The names of the options whose values GetOptions cut, each with its "/" and a space after.
Var OptionsCut

; Reads /NAME=value from the parameters in $R0 into VAR, or DEFAULT when it is not given.
!macro ReadOption NAME VAR DEFAULT
  ClearErrors
  ${GetOptions} $R0 "/${NAME}=" ${VAR}
  ${If} ${Errors}
    StrCpy ${VAR} "${DEFAULT}"
  ${Else}
    Push $R0
    Push "/${NAME}="
    Push ${VAR}
    Call OptionWasCut
    Pop $R1
    ${If} $R1 = 1
      StrCpy $OptionsCut "$OptionsCut/${NAME} "
    ${EndIf}
  ${EndIf}
!macroend

; Stack in: parameters, "/NAME=", the value GetOptions read (top). Out: 1 when the value, as
; written on the command line, is not in quotes and goes on past the value read with a "/".
Function OptionWasCut
  Exch $2           ; the value read
  Exch
  Exch $1           ; "/NAME="
  Exch 2
  Exch $0           ; the parameters
  Push $3
  Push $4
  Push $5
  Push $6
  StrLen $3 $1
  StrLen $4 $0
  StrCpy $5 0
  StrCpy $6 0       ; the result
  ; The first place the option is written, without regard to case, as GetOptions finds it.
  ${While} $5 < $4
    StrCpy $6 $0 $3 $5
    ${If} $6 == $1
      ${Break}
    ${EndIf}
    IntOp $5 $5 + 1
  ${EndWhile}
  StrCpy $6 0
  ${If} $5 < $4
    IntOp $5 $5 + $3
    StrCpy $0 $0 "" $5
    ; Spaces after "=" are skipped, as GetOptions does.
    ${Do}
      StrCpy $4 $0 1
      ${If} $4 != " "
        ${Break}
      ${EndIf}
      StrCpy $0 $0 "" 1
    ${Loop}
    ; A value in quotes is read whole. (LogicLib cannot compare with quote characters.)
    StrCmp $4 '"' cut_checked
    StrCmp $4 "'" cut_checked
    StrCmp $4 '`' cut_checked
    StrLen $3 $2
    StrCpy $4 $0 1 $3
    ${If} $4 == "/"
      StrCpy $6 1
    ${EndIf}
    cut_checked:
  ${EndIf}
  StrCpy $0 $6
  Pop $6
  Pop $5
  Pop $4
  Pop $3
  ; The stack holds the old $0, $2 and $1.
  Exch
  Pop $2
  Exch
  Pop $1
  Exch $0
FunctionEnd

; Stack in: text, the characters allowed (top). Out: 1 when every character of the text is one
; of them (compared without regard to case), 0 otherwise.
Function OnlyChars
  Exch $1           ; allowed
  Exch
  Exch $0           ; text
  Push $2
  Push $3
  Push $4
  Push $5
  Push $6
  StrLen $2 $0
  StrLen $3 $1
  StrCpy $4 0
  ${While} $4 < $2
    StrCpy $5 $0 1 $4
    StrCpy $6 0
    ${While} $6 < $3
      StrCpy $R9 $1 1 $6
      ${If} $R9 == $5
        ${Break}
      ${EndIf}
      IntOp $6 $6 + 1
    ${EndWhile}
    ${If} $6 >= $3
      ${Break}
    ${EndIf}
    IntOp $4 $4 + 1
  ${EndWhile}
  ${If} $4 >= $2
    StrCpy $0 1
  ${Else}
    StrCpy $0 0
  ${EndIf}
  Pop $6
  Pop $5
  Pop $4
  Pop $3
  Pop $2
  ; The stack holds the old $0 and $1.
  Exch
  Pop $1
  Exch $0
FunctionEnd

; Stack in: text, the most it may be (top). Out: 1 when it is a number from 0 to that, written
; without leading zeros, 0 otherwise.
Function IsSmallNumber
  Exch $1
  Exch
  Exch $0
  Push $2
  StrLen $2 $0
  ${If} $2 < 1
  ${OrIf} $2 > 3
    StrCpy $0 0
  ${Else}
    Push $0
    Push "0123456789"
    Call OnlyChars
    Pop $2
    ${If} $2 = 1
      StrCpy $2 $0 1
      ${If} $2 == "0"
        StrLen $2 $0
        ${If} $2 > 1
          StrCpy $2 0
        ${Else}
          StrCpy $2 1
        ${EndIf}
      ${Else}
        StrCpy $2 1
      ${EndIf}
    ${EndIf}
    ${If} $2 = 1
    ${AndIf} $0 <= $1
      StrCpy $0 1
    ${Else}
      StrCpy $0 0
    ${EndIf}
  ${EndIf}
  Pop $2
  Exch
  Pop $1
  Exch $0
FunctionEnd

; Stack in: one trusted-proxy entry. Out: 1 when it is an IPv4 or IPv6 address, or a range of
; them written address/bits, 0 otherwise. Spaces around it are allowed.
Function IsAddressOrRange
  Exch $0
  Push $1
  Push $2
  Push $3
  Push $4
  Push $5
  ; Spaces trimmed.
  ${Do}
    StrCpy $1 $0 1
    ${If} $1 != " "
      ${Break}
    ${EndIf}
    StrCpy $0 $0 "" 1
  ${Loop}
  ${Do}
    StrCpy $1 $0 1 -1
    ${If} $1 != " "
      ${Break}
    ${EndIf}
    StrCpy $0 $0 -1
  ${Loop}
  ; $1 the address, $2 the bits after "/" ("" without), $3 1 when there is a "/".
  StrCpy $3 0
  StrLen $4 $0
  StrCpy $5 0
  ${While} $5 < $4
    StrCpy $1 $0 1 $5
    ${If} $1 == "/"
      StrCpy $3 1
      ${Break}
    ${EndIf}
    IntOp $5 $5 + 1
  ${EndWhile}
  StrCpy $1 $0 $5
  IntOp $5 $5 + 1
  StrCpy $2 $0 "" $5
  StrCpy $0 0
  ${If} $1 == ""
    Goto range_done
  ${EndIf}
  ; An IPv6 address has a ":".
  StrCpy $4 0
  StrLen $5 $1
  ${ForEach} $R8 0 $5 + 1
    StrCpy $R9 $1 1 $R8
    ${If} $R9 == ":"
      StrCpy $4 1
    ${EndIf}
  ${Next}
  ${If} $4 = 1
    ; IPv6: hexadecimal digits, ":" and "." (an IPv4 tail), at most 45 characters.
    ${If} $5 > 45
      Goto range_done
    ${EndIf}
    Push $1
    Push "0123456789abcdef:."
    Call OnlyChars
    Pop $4
    ${If} $4 <> 1
      Goto range_done
    ${EndIf}
    StrCpy $5 128
  ${Else}
    ; IPv4: four numbers of 0 to 255 joined by ".".
    StrCpy $4 0      ; how many numbers
    ${Do}
      StrLen $5 $1
      StrCpy $R8 0
      ${While} $R8 < $5
        StrCpy $R9 $1 1 $R8
        ${If} $R9 == "."
          ${Break}
        ${EndIf}
        IntOp $R8 $R8 + 1
      ${EndWhile}
      StrCpy $R9 $1 $R8
      Push $R9
      Push 255
      Call IsSmallNumber
      Pop $R9
      ${If} $R9 <> 1
        Goto range_done
      ${EndIf}
      IntOp $4 $4 + 1
      ${If} $R8 >= $5
        ${Break}
      ${EndIf}
      IntOp $R8 $R8 + 1
      StrCpy $1 $1 "" $R8
      ${If} $1 == ""
        Goto range_done
      ${EndIf}
    ${Loop}
    ${If} $4 <> 4
      Goto range_done
    ${EndIf}
    StrCpy $5 32
  ${EndIf}
  ${If} $3 = 1
    Push $2
    Push $5
    Call IsSmallNumber
    Pop $4
    ${If} $4 <> 1
      Goto range_done
    ${EndIf}
  ${EndIf}
  StrCpy $0 1
  range_done:
  Pop $5
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Exch $0
FunctionEnd

; Stack in: a trusted-proxy list, entries joined by ",". Out: 1 when every entry is an address
; or a range (IsAddressOrRange), 0 otherwise.
Function IsProxyList
  Exch $0
  Push $1
  Push $2
  Push $3
  StrCpy $3 1
  ${Do}
    StrLen $1 $0
    StrCpy $2 0
    ${While} $2 < $1
      StrCpy $R9 $0 1 $2
      ${If} $R9 == ","
        ${Break}
      ${EndIf}
      IntOp $2 $2 + 1
    ${EndWhile}
    StrCpy $R9 $0 $2
    Push $R9
    Call IsAddressOrRange
    Pop $R9
    ${If} $R9 <> 1
      StrCpy $3 0
      ${Break}
    ${EndIf}
    ${If} $2 >= $1
      ${Break}
    ${EndIf}
    IntOp $2 $2 + 1
    StrCpy $0 $0 "" $2
  ${Loop}
  StrCpy $0 $3
  Pop $3
  Pop $2
  Pop $1
  Exch $0
FunctionEnd

; Stack in: an address. Out: 1 when it is http:// or https:// followed by a host, 0 otherwise.
Function IsWebAddress
  Exch $0
  Push $1
  StrCpy $1 $0 8
  ${If} $1 == "https://"
    StrCpy $0 $0 "" 8
  ${Else}
    StrCpy $1 $0 7
    ${If} $1 == "http://"
      StrCpy $0 $0 "" 7
    ${Else}
      StrCpy $0 "/"
    ${EndIf}
  ${EndIf}
  StrCpy $1 $0 1
  ${If} $1 == ""
  ${OrIf} $1 == "/"
  ${OrIf} $1 == ":"
  ${OrIf} $1 == " "
    StrCpy $0 0
  ${Else}
    StrCpy $0 1
  ${EndIf}
  Pop $1
  Exch $0
FunctionEnd

; Stack in: an email address. Out: 1 when it has an "@" with something before and after it.
Function IsEmail
  Exch $0
  Push $1
  Push $2
  Push $3
  StrLen $1 $0
  StrCpy $2 0
  StrCpy $3 0
  ${While} $2 < $1
    StrCpy $R9 $0 1 $2
    ${If} $R9 == "@"
    ${AndIf} $2 > 0
      IntOp $R9 $1 - 1
      ${If} $2 < $R9
        StrCpy $3 1
      ${EndIf}
    ${EndIf}
    IntOp $2 $2 + 1
  ${EndWhile}
  StrCpy $0 $3
  Pop $3
  Pop $2
  Pop $1
  Exch $0
FunctionEnd

; Stack in: an address. Out: 1 when it is https:// followed by a host, 0 otherwise. The pages
; and setup take no plain http public address.
Function IsHttpsAddress
  Exch $0
  Push $1
  StrCpy $1 $0 8
  ${If} $1 == "https://"
    Push $0
    Call IsWebAddress
    Pop $0
  ${Else}
    StrCpy $0 0
  ${EndIf}
  Pop $1
  Exch $0
FunctionEnd

; Stack in: text. Out: 1 when it holds a double quote, which cannot be passed on a command
; line (AddArgument), 0 otherwise.
Function HasQuote
  Exch $0
  Push $1
  Push $2
  Push $3
  StrLen $1 $0
  StrCpy $2 0
  StrCpy $3 0
  ${While} $2 < $1
    StrCpy $R9 $0 1 $2
    StrCmp $R9 '"' 0 +2
    StrCpy $3 1
    IntOp $2 $2 + 1
  ${EndWhile}
  StrCpy $0 $3
  Pop $3
  Pop $2
  Pop $1
  Exch $0
FunctionEnd

; Stack in: a path. Out: 1 when it is a file that exists, not a folder, 0 otherwise.
Function IsExistingFile
  Exch $0
  ${If} $0 == ""
    StrCpy $0 0
  ${ElseIfNot} ${FileExists} "$0"
  ${OrIf} ${FileExists} "$0\*.*"
    StrCpy $0 0
  ${Else}
    StrCpy $0 1
  ${EndIf}
  Exch $0
FunctionEnd

; Stack in: a path. Out: 1 when it is a file that exists and this process may open for reading
; (ruling S12b: the installer copies it, so it must be able to read it), 0 otherwise.
Function IsReadableFile
  Exch $0
  Push $1
  Push $0
  Call IsExistingFile
  Pop $1
  ${If} $1 = 1
    ClearErrors
    FileOpen $1 "$0" r
    ${If} ${Errors}
      StrCpy $0 0
    ${Else}
      FileClose $1
      StrCpy $0 1
    ${EndIf}
  ${Else}
    StrCpy $0 0
  ${EndIf}
  Pop $1
  Exch $0
FunctionEnd

; Stack in: a list joined by ",", a name (top). Out: 1 when an entry of the list, without the
; spaces around it, is the name, 0 otherwise.
Function ListHasName
  Exch $1           ; the name
  Exch
  Exch $0           ; the list
  Push $2
  Push $3
  Push $4
  StrCpy $4 0       ; the result
  ${Do}
    ; $2: where the first entry ends.
    StrLen $3 $0
    StrCpy $2 0
    ${While} $2 < $3
      StrCpy $R9 $0 1 $2
      ${If} $R9 == ","
        ${Break}
      ${EndIf}
      IntOp $2 $2 + 1
    ${EndWhile}
    StrCpy $R9 $0 $2
    ${Do}
      StrCpy $R8 $R9 1
      ${If} $R8 != " "
        ${Break}
      ${EndIf}
      StrCpy $R9 $R9 "" 1
    ${Loop}
    ${Do}
      StrCpy $R8 $R9 1 -1
      ${If} $R8 != " "
        ${Break}
      ${EndIf}
      StrCpy $R9 $R9 -1
    ${Loop}
    ${If} $R9 == $1
      StrCpy $4 1
      ${Break}
    ${EndIf}
    ${If} $2 >= $3
      ${Break}
    ${EndIf}
    IntOp $2 $2 + 1
    StrCpy $0 $0 "" $2
  ${Loop}
  StrCpy $0 $4
  Pop $4
  Pop $3
  Pop $2
  ; The stack holds the old $0 and $1.
  Exch
  Pop $1
  Exch $0
FunctionEnd

; Adds LINE (and a new line) to the list in the variable LIST while it stays within LIMIT
; characters; a line that would not fit sets the variable MORE to 1 instead, so that a list cut
; short can say so (NSIS strings hold 1023 characters).
!macro AppendCapped LIST LINE MORE LIMIT
  Push $R7
  StrCpy $R7 "${LIST}${LINE}"
  StrLen $R7 $R7
  ${If} ${MORE} = 1
  ${OrIf} $R7 > ${LIMIT}
    StrCpy ${MORE} 1
  ${Else}
    StrCpy ${LIST} "${LIST}${LINE}$\r$\n"
  ${EndIf}
  Pop $R7
!macroend

!endif
