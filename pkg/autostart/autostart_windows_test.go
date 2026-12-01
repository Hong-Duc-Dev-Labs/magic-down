//go:build windows

package autostart

import (
	"fmt"
	"os"
	"syscall"
	"testing"
	"unsafe"
)

var procRegDeleteTreeW = advapi32.NewProc("RegDeleteTreeW")

func setRegistryBinaryForTest(t *testing.T, subKey, name string, data []byte) {
	t.Helper()
	subKeyPtr, err := syscall.UTF16PtrFromString(subKey)
	if err != nil {
		t.Fatalf("UTF16PtrFromString(subKey): %v", err)
	}
	var hKey uintptr
	r1, _, _ := procRegCreateKeyExW.Call(
		hkeyCurrentUser,
		uintptr(unsafe.Pointer(subKeyPtr)),
		0, 0, 0,
		keySetValue,
		0,
		uintptr(unsafe.Pointer(&hKey)),
		0,
	)
	if r1 != 0 {
		t.Fatalf("RegCreateKeyExW(%q): %v", subKey, syscall.Errno(r1))
	}
	defer procRegCloseKey.Call(hKey)

	valNamePtr, err := syscall.UTF16PtrFromString(name)
	if err != nil {
		t.Fatalf("UTF16PtrFromString(name): %v", err)
	}
	var dataPtr uintptr
	if len(data) > 0 {
		dataPtr = uintptr(unsafe.Pointer(&data[0]))
	}
	r1, _, _ = procRegSetValueExW.Call(
		hKey,
		uintptr(unsafe.Pointer(valNamePtr)),
		0,
		regBinary,
		dataPtr,
		uintptr(len(data)),
	)
	if r1 != 0 {
		t.Fatalf("RegSetValueExW(%q): %v", name, syscall.Errno(r1))
	}
}

func deleteRegistryTreeForTest(subKey string) {
	subKeyPtr, err := syscall.UTF16PtrFromString(subKey)
	if err != nil {
		return
	}
	_, _, _ = procRegDeleteTreeW.Call(hkeyCurrentUser, uintptr(unsafe.Pointer(subKeyPtr)))
}

func TestWindowsRunStoreLiveRegistryAndStartupApproved(t *testing.T) {
	rootKey := fmt.Sprintf(`Software\MagicDownAutostartTest_%d`, os.Getpid())
	runKey := rootKey + `\Run`
	approvedKey := rootKey + `\StartupApproved`
	t.Cleanup(func() { deleteRegistryTreeForTest(rootKey) })

	store := &windowsRunStore{
		subKey:         runKey,
		approvedSubKey: approvedKey,
	}
	exe, err := os.Executable()
	if err != nil {
		t.Fatalf("os.Executable(): %v", err)
	}
	mgr := NewManager("MagicDownTest", store, func() (string, error) { return exe, nil })
	mgr.statPath = os.Stat

	// Initially absent.
	if enabled, err := mgr.IsEnabled(); err != nil || enabled {
		t.Fatalf("initial IsEnabled() = (%v, %v), want (false, nil)", enabled, err)
	}

	// Enable writes Run key and reports enabled.
	if err := mgr.Enable(); err != nil {
		t.Fatalf("Enable() failed: %v", err)
	}
	if enabled, err := mgr.IsEnabled(); err != nil || !enabled {
		t.Fatalf("after Enable() IsEnabled() = (%v, %v), want (true, nil)", enabled, err)
	}

	// Simulate Windows Task Manager disabling the startup entry.
	setRegistryBinaryForTest(t, approvedKey, "MagicDownTest", []byte{0x03, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8})
	if enabled, err := mgr.IsEnabled(); err != nil || enabled {
		t.Fatalf("with StartupApproved=0x03 IsEnabled() = (%v, %v), want (false, nil)", enabled, err)
	}

	// Re-enabling must clear StartupApproved so IsEnabled becomes true again.
	if err := mgr.Enable(); err != nil {
		t.Fatalf("re-Enable() failed: %v", err)
	}
	if enabled, err := mgr.IsEnabled(); err != nil || !enabled {
		t.Fatalf("after re-Enable() IsEnabled() = (%v, %v), want (true, nil)", enabled, err)
	}

	// Simulate Windows Task Manager explicitly approving (0x02).
	setRegistryBinaryForTest(t, approvedKey, "MagicDownTest", []byte{0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0})
	if enabled, err := mgr.IsEnabled(); err != nil || !enabled {
		t.Fatalf("with StartupApproved=0x02 IsEnabled() = (%v, %v), want (true, nil)", enabled, err)
	}

	// Disable removes both Run and StartupApproved entries.
	if err := mgr.Disable(); err != nil {
		t.Fatalf("Disable() failed: %v", err)
	}
	if enabled, err := mgr.IsEnabled(); err != nil || enabled {
		t.Fatalf("after Disable() IsEnabled() = (%v, %v), want (false, nil)", enabled, err)
	}
}
