; Removes the per-user Explorer menu the app registers itself. Keep the list
; in step with owned_registry_keys() in explorer_integration.rs (a test checks).
; An update keeps the menu. After a manual "uninstall before installing", the
; app adds it back on its next start.
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    DeleteRegKey HKCU "Software\Classes\*\shell\OffloadKit"
    DeleteRegKey HKCU "Software\Classes\Directory\shell\OffloadKit"
    DeleteRegKey HKCU "Software\Classes\Drive\shell\OffloadKit"
    DeleteRegKey HKCU "Software\Classes\Directory\Background\shell\OffloadKit"
    DeleteRegKey HKCU "Software\Classes\OffloadKit.FileMenu"
    DeleteRegKey HKCU "Software\Classes\OffloadKit.DirectoryMenu"
    DeleteRegKey HKCU "Software\Classes\OffloadKit.BackgroundMenu"
    DeleteRegKey HKCU "Software\Classes\*\shell\OffloadKit.SetSource"
    DeleteRegKey HKCU "Software\Classes\*\shell\OffloadKit.Copy"
    DeleteRegKey HKCU "Software\Classes\Directory\shell\OffloadKit.SetSource"
    DeleteRegKey HKCU "Software\Classes\Directory\shell\OffloadKit.SetDestination"
    DeleteRegKey HKCU "Software\Classes\Directory\shell\OffloadKit.Copy"
    DeleteRegKey HKCU "Software\Classes\Directory\shell\OffloadKit.Paste"
    DeleteRegKey HKCU "Software\Classes\Directory\Background\shell\OffloadKit.SetSource"
    DeleteRegKey HKCU "Software\Classes\Directory\Background\shell\OffloadKit.SetDestination"
    DeleteRegKey HKCU "Software\Classes\Directory\Background\shell\OffloadKit.Paste"
  ${EndIf}
!macroend
