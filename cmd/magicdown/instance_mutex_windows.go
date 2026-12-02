//go:build windows

package main

import (
	"syscall"
	"unsafe"
)

const instanceMutexName = "MagicDownSingleInstanceMutex"

var (
	kernel32        = syscall.NewLazyDLL("kernel32.dll")
	procCreateMutex = kernel32.NewProc("CreateMutexW")
)

// acquireInstanceMutex creates a named Win32 mutex so Inno Setup's AppMutex
// directive can reliably detect a running MagicDown desktop instance, even when
// the window is hidden in the system tray.
func acquireInstanceMutex() func() {
	namePtr, err := syscall.UTF16PtrFromString(instanceMutexName)
	if err != nil {
		return func() {}
	}
	handle, _, _ := procCreateMutex.Call(0, 0, uintptr(unsafe.Pointer(namePtr)))
	if handle == 0 {
		return func() {}
	}
	return func() {
		_ = syscall.CloseHandle(syscall.Handle(handle))
	}
}
