; Notify Explorer only about this installation. Never rewrite user pins or
; clear the global icon cache. SHCNE_UPDATEITEM with PATHW | FLUSHNOWAIT.
!macro NSIS_HOOK_POSTINSTALL
  System::Call 'shell32::SHChangeNotify(i 0x00002000, i 0x2005, w "$INSTDIR\voxminutes.exe", p 0)'
  ${If} ${FileExists} "$DESKTOP\VoxMinutes.lnk"
    System::Call 'shell32::SHChangeNotify(i 0x00002000, i 0x2005, w "$DESKTOP\VoxMinutes.lnk", p 0)'
  ${EndIf}
  ${If} ${FileExists} "$SMPROGRAMS\VoxMinutes.lnk"
    System::Call 'shell32::SHChangeNotify(i 0x00002000, i 0x2005, w "$SMPROGRAMS\VoxMinutes.lnk", p 0)'
  ${EndIf}
!macroend
