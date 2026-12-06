; xshell's NSIS installer hooks (`bundle.windows.nsis.installerHooks`), slice 5 amendment 13.
;
; The Tauri template refuses a downgrade only in silent mode (`/S`, section EarlyChecks)
; and on its interactive reinstall page. The updater runs the installer passively with
; `/P /UPDATE`, where the template skips that page and goes straight to the install: a
; stale or replayed update could then install an older version over a newer one. This
; hook refuses it in every mode, before anything is copied: the version this installer
; carries must not be older than the one registered for this user (`DisplayVersion`).
; An equal version (a repair) is allowed.

!macro NSIS_HOOK_PREINSTALL
  ReadRegStr $R9 SHCTX "${UNINSTKEY}" "DisplayVersion"
  ${If} $R9 != ""
    nsis_tauri_utils::SemverCompare "${VERSION}" $R9
    Pop $R9
    ${If} $R9 = -1
      DetailPrint "A newer version of ${PRODUCTNAME} is installed. This installer does not downgrade it."
      SetErrorLevel 3
      Abort "A newer version of ${PRODUCTNAME} is installed. This installer does not downgrade it."
    ${EndIf}
  ${EndIf}
!macroend
