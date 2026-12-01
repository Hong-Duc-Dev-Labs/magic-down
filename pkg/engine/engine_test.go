package engine

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

// generateTestPayload generates deterministic dummy data of size n.
func generateTestPayload(size int) ([]byte, string) {
	data := make([]byte, size)
	for i := 0; i < size; i++ {
		data[i] = byte((i * 31) % 256)
	}
	hash := sha256.Sum256(data)
	return data, hex.EncodeToString(hash[:])
}

// computeFileSHA256 returns the hex-encoded SHA256 of a local file.
func computeFileSHA256(path string) (string, error) {
	content, err := os.ReadFile(path)
	if err != nil {
		return "", err
	}
	hash := sha256.Sum256(content)
	return hex.EncodeToString(hash[:]), nil
}

// TestMultiSegmentRangedDownload tests downloading a multi-megabyte file across 8 segments.
func TestMultiSegmentRangedDownload(t *testing.T) {
	dataSize := 1024 * 1024 * 3 // 3 MB
	payload, expectedHash := generateTestPayload(dataSize)

	// Local HTTP server supporting Range requests
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Accept-Ranges", "bytes")
		w.Header().Set("Content-Type", "application/octet-stream")

		rangeHeader := r.Header.Get("Range")
		if rangeHeader == "" {
			w.Header().Set("Content-Length", strconv.Itoa(dataSize))
			if r.Method == http.MethodHead {
				w.WriteHeader(http.StatusOK)
				return
			}
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(payload)
			return
		}

		// Parse Range: bytes=start-end
		if !strings.HasPrefix(rangeHeader, "bytes=") {
			http.Error(w, "invalid range", http.StatusRequestedRangeNotSatisfiable)
			return
		}
		rangeSpec := strings.TrimPrefix(rangeHeader, "bytes=")
		parts := strings.Split(rangeSpec, "-")
		if len(parts) != 2 {
			http.Error(w, "invalid range", http.StatusRequestedRangeNotSatisfiable)
			return
		}

		start, _ := strconv.Atoi(parts[0])
		end := dataSize - 1
		if parts[1] != "" {
			end, _ = strconv.Atoi(parts[1])
		}
		if start < 0 || end >= dataSize || start > end {
			http.Error(w, "range out of bounds", http.StatusRequestedRangeNotSatisfiable)
			return
		}

		w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", start, end, dataSize))
		w.Header().Set("Content-Length", strconv.Itoa(end-start+1))
		w.WriteHeader(http.StatusPartialContent)
		_, _ = w.Write(payload[start : end+1])
	}))
	defer server.Close()

	tempDir := t.TempDir()
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: 3,
		DefaultSegments:        8,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
	})
	if err != nil {
		t.Fatalf("failed to init engine: %v", err)
	}
	defer eng.Close()

	task, err := eng.AddTask(AddTaskRequest{
		URL:         server.URL + "/testfile.bin",
		Filename:    "testfile.bin",
		NumSegments: 8,
		AutoStart:   true,
	})
	if err != nil {
		t.Fatalf("failed to add task: %v", err)
	}

	// Wait for completion
	deadline := time.Now().Add(10 * time.Second)
	var latest *Task
	for time.Now().Before(deadline) {
		latest, _ = eng.GetTask(task.ID)
		if latest.Status == StatusCompleted {
			break
		}
		if latest.Status == StatusFailed {
			t.Fatalf("task failed: %s", latest.ErrorMessage)
		}
		time.Sleep(50 * time.Millisecond)
	}

	if latest == nil || latest.Status != StatusCompleted {
		t.Fatalf("task did not complete in time, status: %v", latest)
	}

	// Verify file on disk and hash
	savedFile := filepath.Join(tempDir, "testfile.bin")
	actualHash, err := computeFileSHA256(savedFile)
	if err != nil {
		t.Fatalf("failed to read downloaded file: %v", err)
	}
	if actualHash != expectedHash {
		t.Fatalf("hash mismatch! expected %s, got %s", expectedHash, actualHash)
	}

	// Verify segments count
	if len(latest.Segments) != 8 {
		t.Errorf("expected 8 segments, got %d", len(latest.Segments))
	}
	for i, s := range latest.Segments {
		if s.Status != "done" {
			t.Errorf("segment %d status is %s, expected done", i, s.Status)
		}
	}
}

// TestNonRangedServerFallback tests that single-stream download works when range is unsupported.
func TestNonRangedServerFallback(t *testing.T) {
	dataSize := 1024 * 512 // 512 KB
	payload, expectedHash := generateTestPayload(dataSize)

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// Server intentionally does NOT support ranges, always sends 200 OK
		w.Header().Set("Accept-Ranges", "none")
		w.Header().Set("Content-Length", strconv.Itoa(dataSize))
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write(payload)
	}))
	defer server.Close()

	tempDir := t.TempDir()
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: 3,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
	})
	if err != nil {
		t.Fatalf("failed to init engine: %v", err)
	}
	defer eng.Close()

	task, err := eng.AddTask(AddTaskRequest{
		URL:       server.URL + "/stream.bin",
		Filename:  "stream.bin",
		AutoStart: true,
	})
	if err != nil {
		t.Fatalf("failed to add task: %v", err)
	}

	deadline := time.Now().Add(10 * time.Second)
	var latest *Task
	for time.Now().Before(deadline) {
		latest, _ = eng.GetTask(task.ID)
		if latest.Status == StatusCompleted {
			break
		}
		if latest.Status == StatusFailed {
			t.Fatalf("task failed: %s", latest.ErrorMessage)
		}
		time.Sleep(50 * time.Millisecond)
	}

	if latest == nil || latest.Status != StatusCompleted {
		t.Fatalf("task did not complete in time, status: %v", latest)
	}

	savedFile := filepath.Join(tempDir, "stream.bin")
	actualHash, err := computeFileSHA256(savedFile)
	if err != nil {
		t.Fatalf("failed to read downloaded file: %v", err)
	}
	if actualHash != expectedHash {
		t.Fatalf("hash mismatch! expected %s, got %s", expectedHash, actualHash)
	}
}

// TestPauseResumePersistence verifies that pausing preserves downloaded bytes and resuming completes with identical checksum.
func TestPauseResumePersistence(t *testing.T) {
	dataSize := 1024 * 1024 * 4 // 4 MB
	payload, expectedHash := generateTestPayload(dataSize)

	var pausedOnce int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Accept-Ranges", "bytes")
		rangeHeader := r.Header.Get("Range")
		if rangeHeader == "" {
			w.Header().Set("Content-Length", strconv.Itoa(dataSize))
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(payload)
			return
		}

		rangeSpec := strings.TrimPrefix(rangeHeader, "bytes=")
		parts := strings.Split(rangeSpec, "-")
		start, _ := strconv.Atoi(parts[0])
		end := dataSize - 1
		if parts[1] != "" {
			end, _ = strconv.Atoi(parts[1])
		}

		w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", start, end, dataSize))
		w.Header().Set("Content-Length", strconv.Itoa(end-start+1))
		w.WriteHeader(http.StatusPartialContent)

		// Throttled writer to allow pausing midway
		chunkSize := 16 * 1024
		for curr := start; curr <= end; curr += chunkSize {
			next := curr + chunkSize
			if next > end+1 {
				next = end + 1
			}
			_, _ = w.Write(payload[curr:next])
			if f, ok := w.(http.Flusher); ok {
				f.Flush()
			}
			time.Sleep(10 * time.Millisecond)
		}
	}))
	defer server.Close()

	tempDir := t.TempDir()
	stateFile := filepath.Join(tempDir, "state.json")
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          stateFile,
	})
	if err != nil {
		t.Fatalf("failed to init engine: %v", err)
	}

	task, err := eng.AddTask(AddTaskRequest{
		URL:         server.URL + "/resumable.dat",
		Filename:    "resumable.dat",
		NumSegments: 4,
		AutoStart:   true,
	})
	if err != nil {
		t.Fatalf("failed to add task: %v", err)
	}

	// Wait until some bytes are downloaded, then pause
	time.Sleep(150 * time.Millisecond)
	_ = eng.PauseTask(task.ID)
	atomic.StoreInt32(&pausedOnce, 1)

	// Wait for pause to settle
	time.Sleep(200 * time.Millisecond)
	pausedSnap, _ := eng.GetTask(task.ID)
	downloadedAtPause := pausedSnap.DownloadedBytes
	if downloadedAtPause <= 0 || downloadedAtPause >= int64(dataSize) {
		t.Logf("downloaded bytes at pause: %d (expected 0 < bytes < %d)", downloadedAtPause, dataSize)
	}

	// Close engine and reload from state file (simulating app restart)
	eng.Close()
	time.Sleep(100 * time.Millisecond)

	eng2, err := NewEngine(Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          stateFile,
	})
	if err != nil {
		t.Fatalf("failed to reload engine: %v", err)
	}
	defer eng2.Close()

	reloadedTask, err := eng2.GetTask(task.ID)
	if err != nil {
		t.Fatalf("task not found after reload: %v", err)
	}
	if reloadedTask.Status != StatusPaused {
		t.Errorf("expected reloaded task status Paused, got %s", reloadedTask.Status)
	}

	// Resume download
	if err := eng2.ResumeTask(reloadedTask.ID); err != nil {
		t.Fatalf("failed to resume task: %v", err)
	}

	// Wait for full completion
	deadline := time.Now().Add(15 * time.Second)
	var finalSnap *Task
	for time.Now().Before(deadline) {
		finalSnap, _ = eng2.GetTask(reloadedTask.ID)
		if finalSnap.Status == StatusCompleted {
			break
		}
		time.Sleep(50 * time.Millisecond)
	}

	if finalSnap == nil || finalSnap.Status != StatusCompleted {
		t.Fatalf("resumed task failed to complete, status: %v", finalSnap)
	}

	// Verify SHA256 checksum
	savedFile := filepath.Join(tempDir, "resumable.dat")
	actualHash, err := computeFileSHA256(savedFile)
	if err != nil {
		t.Fatalf("failed to read resumed file: %v", err)
	}
	if actualHash != expectedHash {
		t.Fatalf("checksum mismatch after resume! expected %s, got %s", expectedHash, actualHash)
	}
}

// TestQueueConcurrencyLimits verifies that MaxConcurrentDownloads is strictly respected.
func TestQueueConcurrencyLimits(t *testing.T) {
	dataSize := 1024 * 100 // 100 KB
	payload, _ := generateTestPayload(dataSize)

	var activeRequests int32
	var maxObservedConcurrent int32
	var mu sync.Mutex

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		current := atomic.AddInt32(&activeRequests, 1)
		mu.Lock()
		if current > maxObservedConcurrent {
			maxObservedConcurrent = current
		}
		mu.Unlock()

		time.Sleep(80 * time.Millisecond)
		w.Header().Set("Content-Length", strconv.Itoa(dataSize))
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write(payload)

		atomic.AddInt32(&activeRequests, -1)
	}))
	defer server.Close()

	tempDir := t.TempDir()
	maxConcurrent := 2
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: maxConcurrent,
		DefaultSegments:        1,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
	})
	if err != nil {
		t.Fatalf("failed to init engine: %v", err)
	}
	defer eng.Close()

	// Enqueue 5 downloads
	taskCount := 5
	tasks := make([]*Task, taskCount)
	for i := 0; i < taskCount; i++ {
		tName := fmt.Sprintf("queue_file_%d.bin", i)
		tObj, err := eng.AddTask(AddTaskRequest{
			URL:       server.URL + "/" + tName,
			Filename:  tName,
			AutoStart: true,
		})
		if err != nil {
			t.Fatalf("failed to add task %d: %v", i, err)
		}
		tasks[i] = tObj
	}

	// Wait for all to finish
	deadline := time.Now().Add(15 * time.Second)
	allCompleted := false
	for time.Now().Before(deadline) {
		completedCount := 0
		for _, tk := range tasks {
			snap, err := eng.GetTask(tk.ID)
			if err == nil && snap.Status == StatusCompleted {
				completedCount++
			}
		}
		if completedCount == taskCount {
			allCompleted = true
			break
		}
		time.Sleep(50 * time.Millisecond)
	}

	if !allCompleted {
		t.Fatalf("not all tasks completed within timeout")
	}

	mu.Lock()
	observed := maxObservedConcurrent
	mu.Unlock()

	if observed > int32(maxConcurrent) {
		t.Fatalf("concurrency limit breached! max allowed: %d, observed: %d", maxConcurrent, observed)
	}
}

// TestRefreshTaskAddressResumesExpiredLink serves 403 on URL A after ~50% is
// downloaded, refreshes to URL B with the same payload, resumes to 100%, and
// verifies exact SHA-256.
func TestRefreshTaskAddressResumesExpiredLink(t *testing.T) {
	const dataSize = 1024 * 1024 * 2 // 2 MiB
	payload, expectedHash := generateTestPayload(dataSize)
	serveRange := func(w http.ResponseWriter, r *http.Request, expireSecondHalf bool) {
		w.Header().Set("Accept-Ranges", "bytes")
		w.Header().Set("Content-Type", "application/octet-stream")
		rangeHeader := r.Header.Get("Range")
		if rangeHeader == "" {
			w.Header().Set("Content-Length", strconv.Itoa(dataSize))
			if r.Method == http.MethodHead {
				w.WriteHeader(http.StatusOK)
				return
			}
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(payload)
			return
		}
		rangeSpec := strings.TrimPrefix(rangeHeader, "bytes=")
		parts := strings.Split(rangeSpec, "-")
		start, _ := strconv.Atoi(parts[0])
		end := dataSize - 1
		if parts[1] != "" {
			end, _ = strconv.Atoi(parts[1])
		}
		if expireSecondHalf && start >= dataSize/2 {
			http.Error(w, "link expired", http.StatusForbidden)
			return
		}
		w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", start, end, dataSize))
		w.Header().Set("Content-Length", strconv.Itoa(end-start+1))
		w.WriteHeader(http.StatusPartialContent)
		_, _ = w.Write(payload[start : end+1])
	}

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/expired.bin":
			serveRange(w, r, true)
		case "/refreshed.bin":
			if r.Header.Get("X-Refresh-Token") != "fresh-123" {
				http.Error(w, "missing token", http.StatusForbidden)
				return
			}
			serveRange(w, r, false)
		default:
			http.NotFound(w, r)
		}
	}))
	defer server.Close()

	tempDir := t.TempDir()
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		MaxRetries:             1,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
	})
	if err != nil {
		t.Fatalf("failed to init engine: %v", err)
	}
	defer eng.Close()

	task, err := eng.AddTask(AddTaskRequest{
		URL:         server.URL + "/expired.bin",
		Filename:    "video.bin",
		NumSegments: 4,
		AutoStart:   true,
	})
	if err != nil {
		t.Fatalf("AddTask failed: %v", err)
	}

	// Wait for task to fail after link expires at ~50%.
	deadline := time.Now().Add(10 * time.Second)
	var failedSnap *Task
	for time.Now().Before(deadline) {
		failedSnap, _ = eng.GetTask(task.ID)
		if failedSnap.Status == StatusFailed {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if failedSnap == nil || failedSnap.Status != StatusFailed {
		t.Fatalf("expected task to fail after 403 expiration, got %v", failedSnap)
	}
	if failedSnap.DownloadedBytes <= 0 {
		t.Fatalf("expected partial progress before failure, got %d bytes", failedSnap.DownloadedBytes)
	}

	// Refresh to URL B with fresh header token.
	err = eng.RefreshTaskAddress(task.ID, RefreshAddressRequest{
		URL:     server.URL + "/refreshed.bin",
		Headers: map[string]string{"X-Refresh-Token": "fresh-123"},
	})
	if err != nil {
		t.Fatalf("RefreshTaskAddress failed: %v", err)
	}

	// Wait for completion.
	deadline = time.Now().Add(10 * time.Second)
	var doneSnap *Task
	for time.Now().Before(deadline) {
		doneSnap, _ = eng.GetTask(task.ID)
		if doneSnap.Status == StatusCompleted {
			break
		}
		if doneSnap.Status == StatusFailed {
			t.Fatalf("task failed after refresh: %s", doneSnap.ErrorMessage)
		}
		time.Sleep(25 * time.Millisecond)
	}
	if doneSnap == nil || doneSnap.Status != StatusCompleted {
		t.Fatalf("task did not complete after refresh: %v", doneSnap)
	}
	if doneSnap.URL != server.URL+"/refreshed.bin" {
		t.Errorf("expected updated URL, got %q", doneSnap.URL)
	}

	actualHash, err := computeFileSHA256(doneSnap.SavePath)
	if err != nil {
		t.Fatalf("failed to hash refreshed file: %v", err)
	}
	if actualHash != expectedHash {
		t.Fatalf("SHA-256 mismatch after refresh: want %s, got %s", expectedHash, actualHash)
	}
}

// TestRefreshTaskAddressRejectsSizeMismatch verifies that refreshing with a URL
// serving a different Content-Length fails safely without modifying .magicpart.
func TestRefreshTaskAddressRejectsSizeMismatch(t *testing.T) {
	wrongPayload, _ := generateTestPayload(512 * 1024)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Accept-Ranges", "bytes")
		w.Header().Set("Content-Length", strconv.Itoa(len(wrongPayload)))
		if r.Method == http.MethodHead {
			w.WriteHeader(http.StatusOK)
			return
		}
		w.Header().Set("Content-Range", fmt.Sprintf("bytes 0-0/%d", len(wrongPayload)))
		w.WriteHeader(http.StatusPartialContent)
		_, _ = w.Write(wrongPayload[:1])
	}))
	defer server.Close()

	tempDir := t.TempDir()
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
	})
	if err != nil {
		t.Fatalf("failed to init engine: %v", err)
	}
	defer eng.Close()

	task, err := eng.AddTask(AddTaskRequest{
		URL:         "https://example.com/original.bin",
		Filename:    "original.bin",
		TotalBytes:  1024 * 1024, // 1 MiB expected
		StartPaused: true,
	})
	if err != nil {
		t.Fatalf("AddTask failed: %v", err)
	}

	sentinel := []byte("partial-data-must-stay-intact")
	if err := os.WriteFile(task.PartPath, sentinel, 0644); err != nil {
		t.Fatalf("failed to write .magicpart: %v", err)
	}

	err = eng.RefreshTaskAddress(task.ID, RefreshAddressRequest{
		URL: server.URL + "/wrong-size.bin",
	})
	if err == nil || !strings.Contains(err.Error(), "size mismatch") {
		t.Fatalf("expected size mismatch error, got: %v", err)
	}

	// Verify task URL and .magicpart were not modified.
	snap, _ := eng.GetTask(task.ID)
	if snap.URL != "https://example.com/original.bin" {
		t.Errorf("task URL should remain unchanged, got %q", snap.URL)
	}
	if snap.Status != StatusPaused {
		t.Errorf("task status should remain Paused, got %s", snap.Status)
	}
	partBytes, err := os.ReadFile(task.PartPath)
	if err != nil || string(partBytes) != string(sentinel) {
		t.Fatalf(".magicpart was unexpectedly modified: err=%v content=%q", err, string(partBytes))
	}
}

// TestDuplicateDetectionAndAtomicDeduplication verifies FindDuplicate matching
// (exact URL, ephemeral query params, and SavePath) plus concurrent arrival
// atomicity under e.mu.Lock().
func TestDuplicateDetectionAndAtomicDeduplication(t *testing.T) {
	tempDir := t.TempDir()
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
	})
	if err != nil {
		t.Fatalf("failed to init engine: %v", err)
	}
	defer eng.Close()

	first, dup, err := eng.AddTaskOrFindDuplicate(AddTaskRequest{
		URL:         "https://cdn.example.com/files/archive.zip?token=abc123&expires=111",
		Filename:    "archive.zip",
		SaveDir:     tempDir,
		StartPaused: true,
	})
	if err != nil || dup != nil || first == nil {
		t.Fatalf("expected first task to be added cleanly, got task=%v dup=%v err=%v", first, dup, err)
	}

	// 1. Exact URL match
	if got := eng.FindDuplicate("https://cdn.example.com/files/archive.zip?token=abc123&expires=111", ""); got == nil || got.ID != first.ID {
		t.Fatalf("expected exact URL duplicate match, got %v", got)
	}

	// 2. Ephemeral query params ignored when host + path + filename match
	if got := eng.FindDuplicate("https://cdn.example.com/files/archive.zip?token=xyz999&expires=222", ""); got == nil || got.ID != first.ID {
		t.Fatalf("expected ephemeral-param URL duplicate match, got %v", got)
	}

	// 3. Same SavePath match even with different URL
	if got := eng.FindDuplicate("https://mirror.example.org/other.bin", first.SavePath); got == nil || got.ID != first.ID {
		t.Fatalf("expected SavePath duplicate match, got %v", got)
	}

	// 4. Non-ephemeral query param difference should NOT match
	if got := eng.FindDuplicate("https://cdn.example.com/files/archive.zip?version=2", ""); got != nil {
		t.Fatalf("expected non-ephemeral query diff not to match, got %v", got)
	}

	// 5. Concurrent AddTaskOrFindDuplicate arrivals for the same URL: exactly 1 succeeds.
	const workers = 12
	var addedCount atomic.Int32
	var dupCount atomic.Int32
	var wg sync.WaitGroup
	for i := 0; i < workers; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			tAdded, tDup, addErr := eng.AddTaskOrFindDuplicate(AddTaskRequest{
				URL:         "https://cdn.example.com/files/concurrent.iso?sig=1",
				Filename:    "concurrent.iso",
				SaveDir:     tempDir,
				StartPaused: true,
			})
			if addErr != nil {
				t.Errorf("unexpected error: %v", addErr)
				return
			}
			if tAdded != nil {
				addedCount.Add(1)
			}
			if tDup != nil {
				dupCount.Add(1)
			}
		}()
	}
	wg.Wait()

	if addedCount.Load() != 1 || dupCount.Load() != workers-1 {
		t.Fatalf("expected exactly 1 added and %d duplicates, got added=%d dup=%d", workers-1, addedCount.Load(), dupCount.Load())
	}
}

// TestConcurrentSaveStateStress exercises Engine.saveState() concurrently from
// many goroutines to verify saveMu + atomic temp-file rename prevent collisions.
func TestConcurrentSaveStateStress(t *testing.T) {
	tempDir := t.TempDir()
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
	})
	if err != nil {
		t.Fatalf("failed to init engine: %v", err)
	}
	defer eng.Close()

	_, _ = eng.AddTask(AddTaskRequest{
		URL:         "https://example.com/stress.bin",
		Filename:    "stress.bin",
		StartPaused: true,
	})

	var wg sync.WaitGroup
	for i := 0; i < 20; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for j := 0; j < 10; j++ {
				if err := eng.saveState(); err != nil {
					t.Errorf("concurrent saveState failed: %v", err)
					return
				}
			}
		}()
	}
	wg.Wait()
}

// TestGetTasksNewestFirstAndPersistenceReload verifies GetTasks returns tasks
// newest-first (including equal-timestamp tie-breaking and reload from state.json).
func TestGetTasksNewestFirstAndPersistenceReload(t *testing.T) {
	tempDir := t.TempDir()
	stateFile := filepath.Join(tempDir, "state.json")
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          stateFile,
	})
	if err != nil {
		t.Fatalf("failed to init engine: %v", err)
	}

	t1, err := eng.AddTask(AddTaskRequest{URL: "https://example.com/1.bin", Filename: "1.bin", StartPaused: true})
	if err != nil {
		t.Fatalf("add t1: %v", err)
	}
	t2, err := eng.AddTask(AddTaskRequest{URL: "https://example.com/2.bin", Filename: "2.bin", StartPaused: true})
	if err != nil {
		t.Fatalf("add t2: %v", err)
	}
	t3, err := eng.AddTask(AddTaskRequest{URL: "https://example.com/3.bin", Filename: "3.bin", StartPaused: true})
	if err != nil {
		t.Fatalf("add t3: %v", err)
	}

	got := eng.GetTasks()
	if len(got) != 3 || got[0].ID != t3.ID || got[1].ID != t2.ID || got[2].ID != t1.ID {
		t.Fatalf("expected newest-first order [%s %s %s], got [%s %s %s]",
			t3.ID, t2.ID, t1.ID, got[0].ID, got[1].ID, got[2].ID)
	}
	eng.Close()

	// Reload from persisted state with out-of-order CreatedAt and a zero-time legacy entry.
	now := time.Now()
	persisted := []*Task{
		{ID: "old", URL: "https://example.com/old.bin", Filename: "old.bin", Status: StatusCompleted, CreatedAt: now.Add(-10 * time.Minute)},
		{ID: "legacy", URL: "https://example.com/legacy.bin", Filename: "legacy.bin", Status: StatusCompleted},
		{ID: "newest", URL: "https://example.com/newest.bin", Filename: "newest.bin", Status: StatusPaused, CreatedAt: now.Add(-1 * time.Minute)},
		{ID: "mid", URL: "https://example.com/mid.bin", Filename: "mid.bin", Status: StatusCompleted, CreatedAt: now.Add(-5 * time.Minute)},
	}
	raw, err := json.MarshalIndent(persisted, "", "  ")
	if err != nil {
		t.Fatalf("marshal persisted: %v", err)
	}
	if err := os.WriteFile(stateFile, raw, 0644); err != nil {
		t.Fatalf("write state file: %v", err)
	}

	eng2, err := NewEngine(Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          stateFile,
	})
	if err != nil {
		t.Fatalf("failed to reload engine: %v", err)
	}
	defer eng2.Close()

	reloaded := eng2.GetTasks()
	wantIDs := []string{"newest", "mid", "old", "legacy"}
	if len(reloaded) != len(wantIDs) {
		t.Fatalf("expected %d reloaded tasks, got %d", len(wantIDs), len(reloaded))
	}
	for i, want := range wantIDs {
		if reloaded[i].ID != want {
			t.Fatalf("reloaded[%d]: expected %q, got %q", i, want, reloaded[i].ID)
		}
	}
}

// TestQueueRemainsFIFOWithNewestFirstDisplay verifies processQueue executes
// queued downloads in FIFO order while GetTasks displays newest-first.
func TestQueueRemainsFIFOWithNewestFirstDisplay(t *testing.T) {
	var orderMu sync.Mutex
	var downloadOrder []string
	firstStarted := make(chan struct{})
	releaseFirst := make(chan struct{})
	var firstOnce sync.Once

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodHead {
			w.Header().Set("Content-Length", "4")
			w.WriteHeader(http.StatusOK)
			return
		}
		orderMu.Lock()
		downloadOrder = append(downloadOrder, r.URL.Path)
		orderMu.Unlock()
		if r.URL.Path == "/first.bin" {
			firstOnce.Do(func() { close(firstStarted) })
			<-releaseFirst
		}
		w.Header().Set("Content-Length", "4")
		_, _ = w.Write([]byte("data"))
	}))
	defer srv.Close()

	tempDir := t.TempDir()
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: 1,
		DefaultSegments:        1,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
	})
	if err != nil {
		t.Fatalf("failed to init engine: %v", err)
	}
	defer eng.Close()

	// Add 3 paused tasks, then queue them all at once via ResumeAll so slot 1
	// runs /first.bin, and /second.bin must be picked before /third.bin (FIFO).
	t1, err := eng.AddTask(AddTaskRequest{URL: srv.URL + "/first.bin", Filename: "first.bin", StartPaused: true})
	if err != nil {
		t.Fatalf("add first: %v", err)
	}
	t2, err := eng.AddTask(AddTaskRequest{URL: srv.URL + "/second.bin", Filename: "second.bin", StartPaused: true})
	if err != nil {
		t.Fatalf("add second: %v", err)
	}
	t3, err := eng.AddTask(AddTaskRequest{URL: srv.URL + "/third.bin", Filename: "third.bin", StartPaused: true})
	if err != nil {
		t.Fatalf("add third: %v", err)
	}

	// Display order is newest-first.
	displayed := eng.GetTasks()
	if displayed[0].ID != t3.ID || displayed[1].ID != t2.ID || displayed[2].ID != t1.ID {
		t.Fatalf("expected display order [t3 t2 t1], got [%s %s %s]", displayed[0].ID, displayed[1].ID, displayed[2].ID)
	}

	eng.ResumeAll()
	select {
	case <-firstStarted:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for first.bin to start")
	}
	close(releaseFirst)

	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		if eng.IsIdle() {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}

	orderMu.Lock()
	defer orderMu.Unlock()
	if len(downloadOrder) != 3 || downloadOrder[0] != "/first.bin" || downloadOrder[1] != "/second.bin" || downloadOrder[2] != "/third.bin" {
		t.Fatalf("expected FIFO execution [/first.bin /second.bin /third.bin], got %v", downloadOrder)
	}
}

// TestFindDuplicatePrefersNewestMatchingTask verifies FindDuplicate matches the
// newest task when multiple non-cancelled copies share the same normalized URL,
// staying consistent with GetTasks() newest-first ordering.
func TestFindDuplicatePrefersNewestMatchingTask(t *testing.T) {
	tempDir := t.TempDir()
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
	})
	if err != nil {
		t.Fatalf("NewEngine failed: %v", err)
	}
	defer eng.Close()

	older, err := eng.AddTask(AddTaskRequest{
		URL:         "https://cdn.example.com/files/report.pdf?token=copy",
		Filename:    "report.pdf",
		SaveDir:     tempDir,
		StartPaused: true,
	})
	if err != nil {
		t.Fatalf("add older: %v", err)
	}
	newer, err := eng.AddTask(AddTaskRequest{
		URL:         "https://cdn.example.com/files/report.pdf?token=overwrite",
		Filename:    "report.pdf",
		SaveDir:     tempDir,
		StartPaused: true,
	})
	if err != nil {
		t.Fatalf("add newer: %v", err)
	}

	got := eng.FindDuplicate(newer.URL, newer.SavePath)
	if got == nil || got.ID != newer.ID || got.ID == older.ID {
		t.Fatalf("expected FindDuplicate to return newest matching task %q, got %+v", newer.ID, got)
	}

	// An exact save-path match on an older task must win over a stripped-URL match on a newer copy.
	byExactPath := eng.FindDuplicate("https://cdn.example.com/files/report.pdf?token=fresh", older.SavePath)
	if byExactPath == nil || byExactPath.ID != older.ID {
		t.Fatalf("expected exact SavePath match %q to beat stripped-URL copy %q, got %+v", older.ID, newer.ID, byExactPath)
	}

	// When only stripped-URL matches exist, prefer the newest matching task.
	byStripped := eng.FindDuplicate("https://cdn.example.com/files/report.pdf?token=brandnew", "")
	if byStripped == nil || byStripped.ID != newer.ID {
		t.Fatalf("expected stripped-URL fallback to pick newest task %q, got %+v", newer.ID, byStripped)
	}
}
