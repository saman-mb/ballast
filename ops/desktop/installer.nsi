Unicode true
Name "Ballast"
OutFile "${OUTPUT}"
Icon "ballast.ico"
UninstallIcon "ballast.ico"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Programs\Ballast"
!define UNINSTALL "Software\Microsoft\Windows\CurrentVersion\Uninstall\dev.ballast.desktop"
!define NOTIFICATIONS "Software\Classes\AppUserModelId\dev.ballast.desktop"
!define RUN "Software\Microsoft\Windows\CurrentVersion\Run"

Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

Section "Ballast Desktop"
    SetRegView 64
    SetOutPath "$INSTDIR"
    File "..\..\desktop\target\release\ballast-desktop.exe"
    File "..\..\engine\target\release\ballast-engine.exe"
    File "..\..\desktop\assets\*.txt"
    File "ballast.ico"
    WriteRegStr HKCU "${NOTIFICATIONS}" "DisplayName" "Ballast"
    WriteRegStr HKCU "${NOTIFICATIONS}" "IconUri" "$INSTDIR\ballast.ico"
    WriteUninstaller "$INSTDIR\Uninstall.exe"
    CreateShortcut "$SMPROGRAMS\Ballast.lnk" "$INSTDIR\ballast-desktop.exe" "" "$INSTDIR\ballast.ico"
    WriteRegStr HKCU "${UNINSTALL}" "DisplayName" "Ballast Desktop"
    WriteRegStr HKCU "${UNINSTALL}" "DisplayVersion" "${VERSION}"
    WriteRegStr HKCU "${UNINSTALL}" "DisplayIcon" "$INSTDIR\ballast.ico"
    WriteRegStr HKCU "${UNINSTALL}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
SectionEnd

Section "Uninstall"
    SetRegView 64
    ReadRegStr $0 HKCU "${RUN}" "dev.ballast.desktop"
    StrCmp $0 '"$INSTDIR\ballast-desktop.exe" --background' ours
    StrCmp $0 '"$INSTDIR\ballast-desktop.exe" --background --resume' ours keep
    ours:
    DeleteRegValue HKCU "${RUN}" "dev.ballast.desktop"
    keep:
    Delete "$SMPROGRAMS\Ballast.lnk"
    DeleteRegKey HKCU "${NOTIFICATIONS}"
    DeleteRegKey HKCU "${UNINSTALL}"
    Delete "$INSTDIR\ballast-desktop.exe"
    Delete "$INSTDIR\ballast-engine.exe"
    Delete "$INSTDIR\Rune-LICENSE.txt"
    Delete "$INSTDIR\Inter-OFL.txt"
    Delete "$INSTDIR\IBMPlexMono-OFL.txt"
    Delete "$INSTDIR\ballast.ico"
    Delete "$INSTDIR\Uninstall.exe"
    RMDir "$INSTDIR"
SectionEnd
