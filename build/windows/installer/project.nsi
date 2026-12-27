Unicode true

####
## Please note: Template replacements don't work in this file. They are provided with default defines like
## mentioned underneath.
## If the keyword is not defined, "wails_tools.nsh" will populate them with the values from ProjectInfo.
## If they are defined here, "wails_tools.nsh" will not touch them. This allows to use this project.nsi manually
## from outside of Wails for debugging and development of the installer.
##
## For development first make a wails nsis build to populate the "wails_tools.nsh":
## > wails build --target windows/amd64 --nsis
## Then you can call makensis on this file with specifying the path to your binary:
## For a AMD64 only installer:
## > makensis -DARG_WAILS_AMD64_BINARY=..\..\bin\app.exe
## For a ARM64 only installer:
## > makensis -DARG_WAILS_ARM64_BINARY=..\..\bin\app.exe
## For a installer with both architectures:
## > makensis -DARG_WAILS_AMD64_BINARY=..\..\bin\app-amd64.exe -DARG_WAILS_ARM64_BINARY=..\..\bin\app-arm64.exe
####
## The following information is taken from the ProjectInfo file, but they can be overwritten here.
####
## !define INFO_PROJECTNAME    "MyProject" # Default "{{.Name}}"
## !define INFO_COMPANYNAME    "MyCompany" # Default "{{.Info.CompanyName}}"
## !define INFO_PRODUCTNAME    "MyProduct" # Default "{{.Info.ProductName}}"
## !define INFO_PRODUCTVERSION "1.0.0"     # Default "{{.Info.ProductVersion}}"
## !define INFO_COPYRIGHT      "Copyright" # Default "{{.Info.Copyright}}"
###
## !define PRODUCT_EXECUTABLE  "Application.exe"      # Default "${INFO_PROJECTNAME}.exe"
## !define UNINST_KEY_NAME     "UninstKeyInRegistry"  # Default "${INFO_COMPANYNAME}${INFO_PRODUCTNAME}"
####
## !define REQUEST_EXECUTION_LEVEL "admin"            # Default "admin"  see also https://nsis.sourceforge.io/Docs/Chapter4.html
####
## Include the wails tools
####
!include "wails_tools.nsh"

# The version information for this two must consist of 4 parts
VIProductVersion "${INFO_PRODUCTVERSION}.0"
VIFileVersion    "${INFO_PRODUCTVERSION}.0"

VIAddVersionKey "CompanyName"     "${INFO_COMPANYNAME}"
VIAddVersionKey "FileDescription" "${INFO_PRODUCTNAME} Installer"
VIAddVersionKey "ProductVersion"  "${INFO_PRODUCTVERSION}"
VIAddVersionKey "FileVersion"     "${INFO_PRODUCTVERSION}"
VIAddVersionKey "LegalCopyright"  "${INFO_COPYRIGHT}"
VIAddVersionKey "ProductName"     "${INFO_PRODUCTNAME}"

# Enable HiDPI support. https://nsis.sourceforge.io/Reference/ManifestDPIAware
ManifestDPIAware true

!include "MUI.nsh"

!define MUI_ICON "..\icon.ico"
!define MUI_UNICON "..\icon.ico"
# !define MUI_WELCOMEFINISHPAGE_BITMAP "resources\leftimage.bmp" #Include this to add a bitmap on the left side of the Welcome Page. Must be a size of 164x314
!define MUI_FINISHPAGE_NOAUTOCLOSE # Wait on the INSTFILES page so the user can take a look into the details of the installation steps
!define MUI_ABORTWARNING # This will warn the user if they exit from the installer.

!insertmacro MUI_PAGE_WELCOME # Welcome to the installer page.
# !insertmacro MUI_PAGE_LICENSE "resources\eula.txt" # Adds a EULA page to the installer
!insertmacro MUI_PAGE_DIRECTORY # In which folder install page.
!insertmacro MUI_PAGE_INSTFILES # Installing page.
!insertmacro MUI_PAGE_FINISH # Finished installation page.

!insertmacro MUI_UNPAGE_INSTFILES # Uinstalling page

!insertmacro MUI_LANGUAGE "English" # Set the Language of the installer

## The following two statements can be used to sign the installer and the uninstaller. The path to the binaries are provided in %1
#!uninstfinalize 'signtool --file "%1"'
#!finalize 'signtool --file "%1"'

Name "${INFO_PRODUCTNAME}"
OutFile "..\..\..\bin\${INFO_PROJECTNAME}-${ARCH}-installer.exe" # Name of the installer's file.
InstallDir "$PROGRAMFILES64\${INFO_COMPANYNAME}" # Flatten: avoid the doubled "ClawdPanel\Claude Panel" nesting from defaulting to COMPANY\PRODUCT.
ShowInstDetails show # This will always show the installation details.

# Sets or removes Claude Code's status line, which captures the live usage.
# The script runs from the installer's own temporary folder and PowerShell by its
# full path, so nothing in the install folder or the PATH takes their place.
# It runs as the installing user, so $env:USERPROFILE is that user's folder.
!macro configureStatusline MODE
    InitPluginsDir
    File "/oname=$PLUGINSDIR\configure-statusline.ps1" "configure-statusline.ps1"
    nsExec::ExecToLog '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File "$PLUGINSDIR\configure-statusline.ps1" ${MODE}'
!macroend

Function .onInit
   !insertmacro wails.checkArchitecture

   # An update goes to the folder of the installed version, unless /D= names one.
   # Not by InstallDirRegKey: that reads the 32-bit registry view, and the
   # uninstall key is in the 64-bit one.
   # A /D= that names the default folder looks the same as none. The app's own
   # update adds /THISFOLDER, so a copy that runs there is the one updated.
   ${GetParameters} $0
   ClearErrors
   ${GetOptions} $0 "/THISFOLDER" $1
   ${If} ${Errors}
   ${AndIf} $INSTDIR == "$PROGRAMFILES64\${INFO_COMPANYNAME}"
      ReadRegStr $0 HKLM64 "${UNINST_KEY}" "DisplayIcon" # The program's full path.
      ${If} $0 != ""
      ${AndIf} ${FileExists} "$0"
         ${GetParent} "$0" $INSTDIR
      ${EndIf}
   ${EndIf}
FunctionEnd

Section
    !insertmacro wails.setShellContext

    ; !insertmacro wails.webview2runtime

    SetOutPath $INSTDIR

    # Windows or a virus scanner can hold the old program for a moment after the
    # app has ended. By default a silent File then skips it and the installer still
    # ends with 0, so an update that changed nothing looks like a good one.
    SetOverwrite try
    SetFileAttributes "$INSTDIR\${PRODUCT_EXECUTABLE}" NORMAL # "try" does not write a read-only file.
    StrCpy $1 0
    ${Do}
        ClearErrors
        !insertmacro wails.files
        ${IfNot} ${Errors}
            ${ExitDo}
        ${EndIf}
        IntOp $1 $1 + 1
        ${If} $1 < 20
            Sleep 500
        ${Else}
            MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$INSTDIR\${PRODUCT_EXECUTABLE} cannot be written. Close ${INFO_PRODUCTNAME} and try again." /SD IDCANCEL IDRETRY retry
            SetErrorLevel 2
            Abort "$INSTDIR\${PRODUCT_EXECUTABLE} cannot be written."
            retry:
        ${EndIf}
    ${Loop}
    SetOverwrite on

    # Older versions kept the status line script beside the program.
    Delete "$INSTDIR\configure-statusline.ps1"

    CreateShortcut "$SMPROGRAMS\${INFO_PRODUCTNAME}.lnk" "$INSTDIR\${PRODUCT_EXECUTABLE}"
    CreateShortCut "$DESKTOP\${INFO_PRODUCTNAME}.lnk" "$INSTDIR\${PRODUCT_EXECUTABLE}"

    !insertmacro wails.associateFiles
    !insertmacro wails.associateCustomProtocols

    !insertmacro configureStatusline install

    !insertmacro wails.writeUninstaller
SectionEnd

Section "uninstall"
    !insertmacro wails.setShellContext

    # Windows cannot delete a program that runs. Asked to close, the app gives its
    # strip of the screen back and takes its tray icon away. What still runs after
    # that is ended.
    nsExec::Exec /TIMEOUT=10000 '"$SYSDIR\taskkill.exe" /IM "${PRODUCT_EXECUTABLE}"'
    Pop $0
    ${If} $0 == 0
        Sleep 3000
    ${EndIf}
    nsExec::Exec /TIMEOUT=10000 '"$SYSDIR\taskkill.exe" /F /IM "${PRODUCT_EXECUTABLE}"'
    Pop $0

    # First of all, so that a program that cannot be deleted keeps its uninstaller
    # and its place in the list of installed apps.
    # Only what the installer put there goes: the user may have chosen a folder that
    # holds other files.
    SetFileAttributes "$INSTDIR\${PRODUCT_EXECUTABLE}" NORMAL
    StrCpy $1 0
    ${Do}
        ClearErrors
        Delete "$INSTDIR\${PRODUCT_EXECUTABLE}"
        ${IfNot} ${Errors}
            ${ExitDo}
        ${EndIf}
        IntOp $1 $1 + 1
        ${If} $1 < 20
            Sleep 500
        ${Else}
            MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$INSTDIR\${PRODUCT_EXECUTABLE} cannot be deleted. Close ${INFO_PRODUCTNAME} and try again." /SD IDCANCEL IDRETRY retry
            SetErrorLevel 2
            Abort "$INSTDIR\${PRODUCT_EXECUTABLE} cannot be deleted."
            retry:
        ${EndIf}
    ${Loop}

    !insertmacro configureStatusline uninstall

    # "Start on login" in the tray menu writes this value; it would point to a missing file.
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "ClawdPanel"

    RMDir /r "$AppData\${PRODUCT_EXECUTABLE}" # Remove the WebView2 DataPath

    Delete "$SMPROGRAMS\${INFO_PRODUCTNAME}.lnk"
    Delete "$DESKTOP\${INFO_PRODUCTNAME}.lnk"

    !insertmacro wails.unassociateFiles
    !insertmacro wails.unassociateCustomProtocols

    # RMDir without /r removes the folder only when it is empty.
    !insertmacro wails.deleteUninstaller
    RMDir "$INSTDIR"
SectionEnd
