; Custom NSIS template for `dx bundle --package-types nsis`.
; Based on Dioxus CLI's built-in NSIS template, with user-visible names
; hard-coded to "Void Browser" instead of {{product_name}} (which Dioxus
; derives from the binary name browser.exe -> "Browser"). Internal file
; names (browser.exe, installer file name) are unchanged.
!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "x64.nsh"

; Basic installer attributes
Name "Void Browser"
OutFile "{{output_path}}"
Unicode true
{{#if install_mode_per_machine}}
InstallDir "$PROGRAMFILES\Void Browser"
{{else}}
InstallDir "$LOCALAPPDATA\Programs\Void Browser"
{{/if}}

; Request appropriate privileges
{{#if install_mode_per_machine}}
RequestExecutionLevel admin
{{else if install_mode_both}}
RequestExecutionLevel admin
{{else}}
RequestExecutionLevel user
{{/if}}

; Version information
VIProductVersion "{{version}}.0"
VIAddVersionKey "ProductName" "Void Browser"
VIAddVersionKey "FileVersion" "{{version}}"
VIAddVersionKey "ProductVersion" "{{version}}"
VIAddVersionKey "FileDescription" "{{short_description}}"
{{#if publisher}}
VIAddVersionKey "CompanyName" "{{publisher}}"
{{/if}}
{{#if copyright}}
VIAddVersionKey "LegalCopyright" "{{copyright}}"
{{/if}}

; MUI settings
!define MUI_ABORTWARNING
{{#if installer_icon}}
!define MUI_ICON "{{installer_icon}}"
{{/if}}
{{#if header_image}}
!define MUI_HEADERIMAGE
!define MUI_HEADERIMAGE_BITMAP "{{header_image}}"
{{/if}}
{{#if sidebar_image}}
!define MUI_WELCOMEFINISHPAGE_BITMAP "{{sidebar_image}}"
{{/if}}

; Pages
{{#if license}}
!insertmacro MUI_PAGE_LICENSE "{{license}}"
{{/if}}
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

; Uninstaller pages
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

; Language
!insertmacro MUI_LANGUAGE "English"
{{#each additional_languages}}
!insertmacro MUI_LANGUAGE "{{this}}"
{{/each}}

; Installer section
Section "Install"
    SetOutPath $INSTDIR

    ; Install main binary
    File "{{main_binary_path}}"

    ; Install resources
    {{#each staged_files}}
    SetOutPath "$INSTDIR{{#if this.target_dir}}\{{this.target_dir}}{{/if}}"
    File "{{this.source}}"
    {{/each}}

    SetOutPath $INSTDIR

    ; Ship the logo (assets/icon.ico, via installer_icon in Dioxus.toml)
    ; as its own file so shortcut icons come straight from it, not from
    ; browser.exe,0 — Windows serves the exe-path icon stale from its
    ; icon cache, which kept showing the old logo on shortcuts even
    ; after the exe itself got the new one. A distinct icon path
    ; (VoidBrowser.ico) has no stale cache entry.
    {{#if installer_icon}}
    File /oname=VoidBrowser.ico "{{installer_icon}}"
    {{/if}}

    ; Create uninstaller
    WriteUninstaller "$INSTDIR\uninstall.exe"

    ; Create Start Menu shortcuts, icon = shipped VoidBrowser.ico
    ; (new logo from assets); exe icon 0 is only the fallback when no
    ; installer_icon is configured.
    CreateDirectory "$SMPROGRAMS\{{start_menu_folder}}"
    {{#if installer_icon}}
    CreateShortcut "$SMPROGRAMS\{{start_menu_folder}}\Void Browser.lnk" "$INSTDIR\{{main_binary_name}}" "" "$INSTDIR\VoidBrowser.ico" 0
    {{else}}
    CreateShortcut "$SMPROGRAMS\{{start_menu_folder}}\Void Browser.lnk" "$INSTDIR\{{main_binary_name}}" "" "$INSTDIR\{{main_binary_name}}" 0
    {{/if}}
    CreateShortcut "$SMPROGRAMS\{{start_menu_folder}}\Uninstall Void Browser.lnk" "$INSTDIR\uninstall.exe"

    ; Create Desktop shortcut (same VoidBrowser.ico icon).
    {{#if installer_icon}}
    CreateShortcut "$DESKTOP\Void Browser.lnk" "$INSTDIR\{{main_binary_name}}" "" "$INSTDIR\VoidBrowser.ico" 0
    {{else}}
    CreateShortcut "$DESKTOP\Void Browser.lnk" "$INSTDIR\{{main_binary_name}}" "" "$INSTDIR\{{main_binary_name}}" 0
    {{/if}}

    ; Write registry keys for Add/Remove Programs
    WriteRegStr SHCTX "Software\Microsoft\Windows\CurrentVersion\Uninstall\{{bundle_id}}" \
        "DisplayName" "Void Browser"
    WriteRegStr SHCTX "Software\Microsoft\Windows\CurrentVersion\Uninstall\{{bundle_id}}" \
        "UninstallString" '"$INSTDIR\uninstall.exe"'
    WriteRegStr SHCTX "Software\Microsoft\Windows\CurrentVersion\Uninstall\{{bundle_id}}" \
        "DisplayVersion" "{{version}}"
    {{#if publisher}}
    WriteRegStr SHCTX "Software\Microsoft\Windows\CurrentVersion\Uninstall\{{bundle_id}}" \
        "Publisher" "{{publisher}}"
    {{/if}}
    WriteRegStr SHCTX "Software\Microsoft\Windows\CurrentVersion\Uninstall\{{bundle_id}}" \
        "InstallLocation" "$INSTDIR"

    ; Get installed size
    ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
    IntFmt $0 "0x%08X" $0
    WriteRegDWORD SHCTX "Software\Microsoft\Windows\CurrentVersion\Uninstall\{{bundle_id}}" \
        "EstimatedSize" "$0"

    ; WebView2 Runtime is intentionally NOT bundled (it made the
    ; installer ~240 MB): it is preinstalled on Windows 11 / current
    ; Windows 10, and the browser itself checks for it at startup
    ; (webview2_runtime_present in app.rs) and offers the official
    ; download page when it is missing.

SectionEnd

{{#if installer_hooks}}
!include "{{installer_hooks}}"
{{/if}}

; Uninstaller section
Section "Uninstall"
    ; Remove files
    RMDir /r "$INSTDIR"

    ; Remove Start Menu items
    RMDir /r "$SMPROGRAMS\{{start_menu_folder}}"

    ; Remove Desktop shortcut
    Delete "$DESKTOP\Void Browser.lnk"

    ; Remove registry keys
    DeleteRegKey SHCTX "Software\Microsoft\Windows\CurrentVersion\Uninstall\{{bundle_id}}"
SectionEnd
