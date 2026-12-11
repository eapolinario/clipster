; Tauri NSIS installer hooks for Clipster.
;
; On uninstall, offer to also delete the per-user data directory
; (%APPDATA%\clipster), which holds the clipboard-history database, saved
; full-resolution images, extracted OCR text, semantic-search embeddings, and
; the downloaded ~600 MB CLIP model. The default is to KEEP the data so a future
; reinstall restores everything; silent uninstalls keep it too.
;
; Updates must always keep the data, with no prompt. The installer never runs
; the old uninstaller over an existing installation: /UPDATE skips it, and
; windows\installer.nsi skips it for a manual install too. It stops
; clipster.exe and overwrites it in place. As a safeguard, an uninstaller that
; gets /UPDATE also skips the prompt below. For a real uninstall, "No" (keep
; the data) is the default button.
;
; Note: Clipster stores its data under the *current user's* roaming AppData
; regardless of install scope, so we force the user shell context before
; resolving $APPDATA. This is correct for the default per-user (currentUser)
; install. A machine-wide uninstall runs in the uninstalling account's context,
; so it can only clean that account's data.

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    SetShellVarContext current
    MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 \
      "Also delete your Clipster data?$\n$\nThis permanently removes your clipboard history, saved images, extracted text, and the downloaded search model from:$\n$APPDATA\clipster$\n$\nChoose No to keep it for a future reinstall." \
      /SD IDNO IDNO clipster_keep_appdata
    RMDir /r "$APPDATA\clipster"
    clipster_keep_appdata:
  ${EndIf}
!macroend
