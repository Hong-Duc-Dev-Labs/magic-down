//go:build windows

package engine

import (
	"bytes"
	"context"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"sync/atomic"
	"syscall"
	"testing"
	"time"
	"unsafe"
)

var (
	kernel32DLL              = syscall.NewLazyDLL("kernel32.dll")
	procGetCompressedFileSize = kernel32DLL.NewProc("GetCompressedFileSizeW")
)

func getFileAttributes(path string) (uint32, error) {
	p, err := syscall.UTF16PtrFromString(path)
	if err != nil {
		return 0, err
	}
	return syscall.GetFileAttributes(p)
}

func getCompressedFileSize(path string) (uint64, error) {
	p, err := syscall.UTF16PtrFromString(path)
	if err != nil {
		return 0, err
	}
	var high uint32
	low, _, callErr := procGetCompressedFileSize.Call(
		uintptr(unsafe.Pointer(p)),
		uintptr(unsafe.Pointer(&high)),
	)
	if low == 0xFFFFFFFF && callErr != syscall.Errno(0) {
		return 0, callErr
	}
	return (uint64(high) << 32) | uint64(low), nil
}

func TestSetFileSparseOnNTFS(t *testing.T) {
	dir := t.TempDir()
	partPath := filepath.Join(dir, "big.bin.magicpart")

	f, err := os.OpenFile(partPath, os.O_CREATE|os.O_RDWR, 0666)
	if err != nil {
		t.Fatalf("open part file: %v", err)
	}
	defer f.Close()

	if err := setFileSparse(f, true); err != nil {
		t.Skipf("filesystem at %s does not support NTFS sparse files: %v", dir, err)
	}

	const totalSize int64 = 64 * 1024 * 1024 // 64 MiB
	if err := f.Truncate(totalSize); err != nil {
		t.Fatalf("truncate: %v", err)
	}

	// Write 4 KiB near the end of the file; on a sparse NTFS file the 60 MiB
	// gap before it must remain unallocated (not zero-filled on disk).
	const writeOffset int64 = 60 * 1024 * 1024
	chunk := bytes.Repeat([]byte{0xAB}, 4096)
	if _, err := f.WriteAt(chunk, writeOffset); err != nil {
		t.Fatalf("WriteAt: %v", err)
	}
	if err := f.Sync(); err != nil {
		t.Fatalf("Sync: %v", err)
	}

	attrs, err := getFileAttributes(partPath)
	if err != nil {
		t.Fatalf("GetFileAttributes: %v", err)
	}
	if attrs&fileAttributeSparseFile == 0 {
		t.Fatalf("expected FILE_ATTRIBUTE_SPARSE_FILE (0x%x) to be set, got attrs=0x%x", fileAttributeSparseFile, attrs)
	}

	allocated, err := getCompressedFileSize(partPath)
	if err != nil {
		t.Fatalf("GetCompressedFileSizeW: %v", err)
	}
	if allocated >= 4*1024*1024 {
		t.Fatalf("expected sparse allocation << 64 MiB, got %d bytes on disk", allocated)
	}

	got := make([]byte, len(chunk))
	if _, err := f.ReadAt(got, writeOffset); err != nil {
		t.Fatalf("ReadAt: %v", err)
	}
	if !bytes.Equal(got, chunk) {
		t.Fatalf("data read back at offset %d did not match written chunk", writeOffset)
	}
}

func TestRangedDownloadMarksPartSparseAndFinalizes(t *testing.T) {
	payload, expectedHash := generateTestPayload(512 * 1024)

	var pausedOnce atomic.Bool
	releaseCh := make(chan struct{})

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Accept-Ranges", "bytes")
		w.Header().Set("ETag", `"sparse-v1"`)
		if r.Method == http.MethodHead {
			w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
			w.WriteHeader(http.StatusOK)
			return
		}
		if pausedOnce.Load() {
			servePayloadRange(w, r, payload)
			return
		}
		// Hold the second half briefly so the test can pause while .magicpart exists.
		select {
		case <-releaseCh:
		case <-r.Context().Done():
			return
		}
		servePayloadRange(w, r, payload)
	}))
	defer server.Close()

	dir := t.TempDir()
	// Quick check whether TempDir supports sparse files.
	probeFile, err := os.Create(filepath.Join(dir, ".sparse-check"))
	if err != nil {
		t.Fatalf("create probe file: %v", err)
	}
	sparseSupported := setFileSparse(probeFile, true) == nil
	_ = probeFile.Close()
	_ = os.Remove(probeFile.Name())

	savePath := filepath.Join(dir, "sparse-test.bin")
	task := &Task{
		ID:          "sparse-task-1",
		URL:         server.URL + "/sparse-test.bin",
		SavePath:    savePath,
		PartPath:    savePath + ".magicpart",
		NumSegments: 4,
		Status:      StatusQueued,
	}

	if err := task.Probe(context.Background(), server.Client(), dir); err != nil {
		t.Fatalf("Probe failed: %v", err)
	}

	pauseCtx, cancelPause := context.WithCancel(context.Background())
	startDone := make(chan error, 1)
	go func() {
		startDone <- task.Start(pauseCtx, server.Client(), nil)
	}()

	// Wait for .magicpart to be created and truncated.
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if fi, statErr := os.Stat(task.PartPath); statErr == nil && fi.Size() == int64(len(payload)) {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}

	if sparseSupported {
		attrs, err := getFileAttributes(task.PartPath)
		if err != nil {
			t.Fatalf("GetFileAttributes(%s): %v", task.PartPath, err)
		}
		if attrs&fileAttributeSparseFile == 0 {
			t.Fatalf("expected .magicpart to have FILE_ATTRIBUTE_SPARSE_FILE set, got attrs=0x%x", attrs)
		}
	}

	// Pause, then resume and let download finish.
	cancelPause()
	<-startDone

	pausedOnce.Store(true)
	close(releaseCh)
	task.SetStatus(StatusQueued)
	if err := task.Start(context.Background(), server.Client(), nil); err != nil {
		t.Fatalf("resumed Start failed: %v", err)
	}

	if task.GetStatus() != StatusCompleted {
		t.Fatalf("status = %s, want Completed", task.GetStatus())
	}
	hash, err := computeFileSHA256(savePath)
	if err != nil {
		t.Fatalf("hash final file: %v", err)
	}
	if hash != expectedHash {
		t.Fatalf("final hash mismatch: got %s, want %s", hash, expectedHash)
	}
	if sparseSupported {
		attrs, err := getFileAttributes(savePath)
		if err != nil {
			t.Fatalf("GetFileAttributes(final): %v", err)
		}
		if attrs&fileAttributeSparseFile != 0 {
			t.Fatalf("expected sparse attribute to be cleared after full write, got attrs=0x%x", attrs)
		}
	}
}
