//go:build windows

package gui

import (
	"fmt"
	"runtime"
	"syscall"
	"unicode/utf16"
	"unsafe"
)

type winGUID struct {
	Data1 uint32
	Data2 uint16
	Data3 uint16
	Data4 [8]byte
}

var (
	procCoCreateInstance            = ole32DLL.NewProc("CoCreateInstance")
	procCoTaskMemFree               = ole32DLL.NewProc("CoTaskMemFree")
	procSHCreateItemFromParsingName = shell32DLL.NewProc("SHCreateItemFromParsingName")

	clsidFileOpenDialog = winGUID{0xdc1c5a9c, 0xe88a, 0x4dde, [8]byte{0xa5, 0xa1, 0x60, 0xf8, 0x2a, 0x20, 0xae, 0xf7}}
	iidIFileOpenDialog  = winGUID{0xd57c7288, 0xd4ad, 0x4768, [8]byte{0xbe, 0x02, 0x9d, 0x96, 0x95, 0x32, 0xd9, 0x60}}
	iidIShellItem       = winGUID{0x43826d1e, 0xe718, 0x42ee, [8]byte{0xbc, 0x55, 0xa1, 0xe2, 0x61, 0xc3, 0x7b, 0xfe}}
)

const (
	comRelease       = 2
	fdShow           = 3
	fdSetOptions     = 9
	fdGetOptions     = 10
	fdSetFolder      = 12
	fdSetTitle       = 17
	fdGetResult      = 20
	siGetDisplayName = 5

	clsctxInprocServer = 0x1
	fosPickFolders     = 0x00000020
	fosForceFileSystem = 0x00000040
	fosPathMustExist   = 0x00000800
	sigdnFileSysPath   = 0x80058000
	hrErrorCancelled   = 0x800704c7
)

func nativePtr(addr uintptr) unsafe.Pointer {
	return *(*unsafe.Pointer)(unsafe.Pointer(&addr))
}

//go:uintptrescapes
func comCall(obj uintptr, methodIdx int, args ...uintptr) uintptr {
	vtbl := *(*uintptr)(nativePtr(obj))
	fn := *(*uintptr)(unsafe.Add(nativePtr(vtbl), methodIdx*int(unsafe.Sizeof(uintptr(0)))))
	var callArgs [8]uintptr
	callArgs[0] = obj
	n := copy(callArgs[1:], args)
	r, _, _ := syscall.SyscallN(fn, callArgs[:n+1]...)
	return r
}

func utf16PtrToString(p uintptr) string {
	if p == 0 {
		return ""
	}
	const maxUTF16Path = 32768
	n := 0
	for n < maxUTF16Path && *(*uint16)(unsafe.Add(nativePtr(p), n*2)) != 0 {
		n++
	}
	return string(utf16.Decode(unsafe.Slice((*uint16)(nativePtr(p)), n)))
}

// pickFolderDialog opens the Windows IFileOpenDialog folder picker on a
// dedicated STA-locked OS thread and returns the selected path, or "" if canceled.
func pickFolderDialog(initialDir, title string) (string, error) {
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()

	hrInit, _, _ := procCoInitializeEx.Call(0, coinitApartmentThreaded|coinitDisableOle1DDE)
	if hrInit == 0 || hrInit == 1 {
		defer procCoUninitialize.Call()
	} else if uint32(hrInit) != rpcEChangedMode {
		return "", fmt.Errorf("CoInitializeEx failed: 0x%08x", uint32(hrInit))
	}

	var dlg uintptr
	hr, _, _ := procCoCreateInstance.Call(
		uintptr(unsafe.Pointer(&clsidFileOpenDialog)),
		0,
		clsctxInprocServer,
		uintptr(unsafe.Pointer(&iidIFileOpenDialog)),
		uintptr(unsafe.Pointer(&dlg)),
	)
	if int32(hr) < 0 || dlg == 0 {
		return "", fmt.Errorf("CoCreateInstance(IFileOpenDialog) failed: 0x%08x", uint32(hr))
	}
	defer comCall(dlg, comRelease)

	var opts uint32
	comCall(dlg, fdGetOptions, uintptr(unsafe.Pointer(&opts)))
	opts |= fosPickFolders | fosForceFileSystem | fosPathMustExist
	if hrSet := comCall(dlg, fdSetOptions, uintptr(opts)); int32(hrSet) < 0 {
		return "", fmt.Errorf("IFileOpenDialog::SetOptions failed: 0x%08x", uint32(hrSet))
	}

	if title != "" {
		if titlePtr, err := syscall.UTF16PtrFromString(title); err == nil {
			comCall(dlg, fdSetTitle, uintptr(unsafe.Pointer(titlePtr)))
			runtime.KeepAlive(titlePtr)
		}
	}

	if startDir := resolveInitialPickerDir(initialDir); startDir != "" {
		if dirPtr, err := syscall.UTF16PtrFromString(startDir); err == nil {
			var folderItem uintptr
			r, _, _ := procSHCreateItemFromParsingName.Call(
				uintptr(unsafe.Pointer(dirPtr)),
				0,
				uintptr(unsafe.Pointer(&iidIShellItem)),
				uintptr(unsafe.Pointer(&folderItem)),
			)
			runtime.KeepAlive(dirPtr)
			if int32(r) >= 0 && folderItem != 0 {
				comCall(dlg, fdSetFolder, folderItem)
				comCall(folderItem, comRelease)
			}
		}
	}

	// Ensure the picker can take foreground focus even when launched from a
	// non-activating toast popup.
	_, _, _ = procAllowSetForegroundWindow.Call(asfwAny)

	hrShow := comCall(dlg, fdShow, 0)
	if uint32(hrShow) == hrErrorCancelled {
		return "", nil
	}
	if int32(hrShow) < 0 {
		return "", fmt.Errorf("IFileOpenDialog::Show failed: 0x%08x", uint32(hrShow))
	}

	var resultItem uintptr
	if hrRes := comCall(dlg, fdGetResult, uintptr(unsafe.Pointer(&resultItem))); int32(hrRes) < 0 || resultItem == 0 {
		return "", fmt.Errorf("IFileOpenDialog::GetResult failed: 0x%08x", uint32(hrRes))
	}
	defer comCall(resultItem, comRelease)

	var pathPtr uintptr
	if hrName := comCall(resultItem, siGetDisplayName, sigdnFileSysPath, uintptr(unsafe.Pointer(&pathPtr))); int32(hrName) < 0 || pathPtr == 0 {
		return "", fmt.Errorf("IShellItem::GetDisplayName failed: 0x%08x", uint32(hrName))
	}
	defer procCoTaskMemFree.Call(pathPtr)

	return utf16PtrToString(pathPtr), nil
}
