//go:build windows

package engine

import (
	"os"
	"runtime"
	"syscall"
)

const (
	// fsctlSetSparse is the Windows FSCTL_SET_SPARSE control code.
	fsctlSetSparse = 0x000900C4

	// fileAttributeSparseFile is FILE_ATTRIBUTE_SPARSE_FILE.
	fileAttributeSparseFile = 0x00000200
)

// setFileSparse toggles the NTFS sparse attribute on f using FSCTL_SET_SPARSE.
// Callers treat errors as non-fatal because non-NTFS filesystems (e.g. FAT32,
// exFAT) do not support sparse files.
func setFileSparse(f *os.File, sparse bool) error {
	if f == nil {
		return nil
	}
	// FILE_SET_SPARSE_BUFFER is a single BOOLEAN byte (1 = set, 0 = clear).
	var flag byte
	if sparse {
		flag = 1
	}
	var bytesReturned uint32
	err := syscall.DeviceIoControl(
		syscall.Handle(f.Fd()),
		fsctlSetSparse,
		&flag,
		1,
		nil,
		0,
		&bytesReturned,
		nil,
	)
	runtime.KeepAlive(f)
	return err
}
