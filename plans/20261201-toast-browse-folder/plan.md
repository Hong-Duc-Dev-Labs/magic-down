# Plan: Add Browse Folder Button to Download Toast & Save Directory Inputs

**Date:** 2026-12-01  
**Branch:** `hongducdev/feat-toast-browse-folder`  
**Scope:** Native Windows folder picker (`pkg/gui`), bottom-right toast popup (`pkg/gui/toast_popup.go`), main window save-dir modals (`pkg/gui/app.go`, `pkg/gui/batch_modal.go`), `cmd/magicdown/main.go`, `pkg/i18n/i18n.go`.

## 1. Objectives
1. **Native Folder Picker (`pkg/gui/folder_picker.go`, `pkg/gui/folder_picker_windows.go`, `pkg/gui/folder_picker_other.go`):**
   - Implement `pickFolderDialog(initialDir, title string) (string, error)` using Windows `IFileOpenDialog` (`FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST`).
   - Walk up `initialDir` to the nearest existing ancestor directory (`resolveInitialPickerDir`) so nonexistent auto-categorized subfolders open cleanly at their parent directory.
   - Ensure strict COM/Win32 thread safety: `runtime.LockOSThread()`, `CoInitializeEx(0, COINIT_APARTMENTTHREADED|COINIT_DISABLE_OLE1DDE)`, conditional `defer CoUninitialize()`, `Release()` on all COM interfaces, and `CoTaskMemFree` on `IShellItem::GetDisplayName` strings.
   - Return `("", nil)` when the user cancels (`HRESULT_FROM_WIN32(ERROR_CANCELLED)` = `0x800704C7`), keeping existing state untouched.
2. **Topmost Toast Z-Order & Non-Blocking Async Flow (`pkg/gui/toast_popup.go`, `cmd/magicdown/main.go`):**
   - Add optional `alwaysOnTopController` (`SetAlwaysOnTop(bool)`) implemented by `mygoToastWindow`.
   - When Browse is clicked in `renderIncomingToast`, guard with `toastBrowseBusy`, drop `SetAlwaysOnTop(false)` before spawning the picker goroutine, run `pickFolderFn` off the UI thread, and marshal back via `dispatchToastAction` to restore `SetAlwaysOnTop(true)` and update `st.saveDir` (and mark `st.customSaveDir = true` so subsequent filename edits do not clobber the user-selected folder).
   - Sync the same clean `startMainBrowseFolder` helper in `renderAddModal`, `renderSettingsDownloadsTab`, `renderBatchModal`, and `renderOnboardingModal`.
3. **UI & i18n (`pkg/i18n/i18n.go`, `pkg/gui/components.go`):**
   - Add `add.browse` (`"Browse"` / `"Chọn..."`) and `add.browse_title` (`"Select Save Directory"` / `"Chọn thư mục lưu"`).
   - Render a reusable `saveDirInputRow` helper combining `ui.TextInput(...).Grow(1)` + `toolbarButton(c, pal, iconFolder, i18n.T("add.browse"), busy, false)` so layout fits cleanly in the 460 DIP toast without clipping.
4. **Verification & Review:**
   - Add unit tests in `pkg/gui/toast_popup_test.go` covering folder selection, cancel preservation, picker error handling, topmost toggle/restore, concurrency guard, and custom saveDir preservation on filename edit.
   - Run `go test ./...`, `go vet ./...`, and `go build ./...`, review COM/z-order/race safety, and commit on the feature branch.
