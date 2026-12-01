package engine

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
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

func TestIfRangeValueRFC9110(t *testing.T) {
	tests := []struct {
		name         string
		etag         string
		lastModified string
		want         string
	}{
		{
			name:         "prefers strong ETag over Last-Modified",
			etag:         `"abc-123"`,
			lastModified: "Wed, 21 Oct 2026 07:28:00 GMT",
			want:         `"abc-123"`,
		},
		{
			name: "strong ETag only",
			etag: `"v1"`,
			want: `"v1"`,
		},
		{
			name:         "skips weak ETag W/ and falls back to Last-Modified",
			etag:         `W/"abc-123"`,
			lastModified: "Wed, 21 Oct 2026 07:28:00 GMT",
			want:         "Wed, 21 Oct 2026 07:28:00 GMT",
		},
		{
			name:         "skips lowercase weak ETag w/ and returns empty if no Last-Modified",
			etag:         `w/"abc-123"`,
			lastModified: "",
			want:         "",
		},
		{
			name:         "falls back to Last-Modified when ETag is absent",
			etag:         "",
			lastModified: "Wed, 21 Oct 2026 07:28:00 GMT",
			want:         "Wed, 21 Oct 2026 07:28:00 GMT",
		},
		{
			name:         "ignores unquoted malformed ETag and falls back to Last-Modified",
			etag:         "unquoted-etag",
			lastModified: "Wed, 21 Oct 2026 07:28:00 GMT",
			want:         "Wed, 21 Oct 2026 07:28:00 GMT",
		},
		{
			name:         "both empty",
			etag:         "",
			lastModified: "",
			want:         "",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got := ifRangeValue(tc.etag, tc.lastModified)
			if got != tc.want {
				t.Fatalf("ifRangeValue(%q, %q) = %q, want %q", tc.etag, tc.lastModified, got, tc.want)
			}
		})
	}
}

func TestETagAndLastModifiedPersistence(t *testing.T) {
	const (
		wantETag    = `"persist-etag-42"`
		wantLastMod = "Wed, 21 Oct 2026 07:28:00 GMT"
	)
	payload, _ := generateTestPayload(256 * 1024)

	releaseCh := make(chan struct{})
	defer close(releaseCh)

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Accept-Ranges", "bytes")
		w.Header().Set("ETag", wantETag)
		w.Header().Set("Last-Modified", wantLastMod)
		if r.Method == http.MethodHead {
			w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
			w.WriteHeader(http.StatusOK)
			return
		}
		select {
		case <-releaseCh:
		case <-r.Context().Done():
			return
		}
		servePayloadRange(w, r, payload)
	}))
	defer server.Close()

	dir := t.TempDir()
	statePath := filepath.Join(dir, "state.json")
	cfg := DefaultConfig(dir, statePath)
	cfg.DefaultSegments = 4

	eng, err := NewEngine(cfg)
	if err != nil {
		t.Fatalf("NewEngine: %v", err)
	}
	task, err := eng.AddTask(AddTaskRequest{
		URL:      server.URL + "/archive.bin",
		Filename: "archive.bin",
	})
	if err != nil {
		t.Fatalf("AddTask: %v", err)
	}
	if err := eng.StartTask(task.ID); err != nil {
		t.Fatalf("StartTask: %v", err)
	}

	waitForStatus(t, eng, task.ID, StatusDownloading, 5*time.Second)

	if err := eng.PauseTask(task.ID); err != nil {
		t.Fatalf("PauseTask: %v", err)
	}
	waitForStatus(t, eng, task.ID, StatusPaused, 5*time.Second)

	if err := eng.saveState(); err != nil {
		t.Fatalf("saveState: %v", err)
	}
	eng.Close()

	reloaded, err := NewEngine(cfg)
	if err != nil {
		t.Fatalf("NewEngine reload: %v", err)
	}
	defer reloaded.Close()

	gotTask, err := reloaded.GetTask(task.ID)
	if err != nil {
		t.Fatalf("reloaded task %s not found: %v", task.ID, err)
	}
	if gotTask.ETag != wantETag {
		t.Fatalf("reloaded ETag = %q, want %q", gotTask.ETag, wantETag)
	}
	if gotTask.LastModified != wantLastMod {
		t.Fatalf("reloaded LastModified = %q, want %q", gotTask.LastModified, wantLastMod)
	}
}

func TestRangedSegmentsSendIfRangeHeader(t *testing.T) {
	cases := []struct {
		name        string
		etag        string
		lastMod     string
		wantIfRange string
	}{
		{
			name:        "strong ETag",
			etag:        `"strong-1"`,
			lastMod:     "Wed, 21 Oct 2026 07:28:00 GMT",
			wantIfRange: `"strong-1"`,
		},
		{
			name:        "weak ETag falls back to Last-Modified",
			etag:        `W/"weak-1"`,
			lastMod:     "Wed, 21 Oct 2026 07:28:00 GMT",
			wantIfRange: "Wed, 21 Oct 2026 07:28:00 GMT",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			payload, expectedHash := generateTestPayload(256 * 1024)

			var mu sync.Mutex
			var seenIfRanges []string

			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.Header().Set("Accept-Ranges", "bytes")
				w.Header().Set("ETag", tc.etag)
				w.Header().Set("Last-Modified", tc.lastMod)
				if r.Method == http.MethodHead {
					w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
					w.WriteHeader(http.StatusOK)
					return
				}
				mu.Lock()
				seenIfRanges = append(seenIfRanges, r.Header.Get("If-Range"))
				mu.Unlock()
				servePayloadRange(w, r, payload)
			}))
			defer server.Close()

			dir := t.TempDir()
			savePath := filepath.Join(dir, "file.bin")
			task := &Task{
				ID:          "ifrange-hdr",
				URL:         server.URL + "/file.bin",
				SavePath:    savePath,
				PartPath:    savePath + ".magicpart",
				NumSegments: 4,
				Status:      StatusQueued,
			}

			if err := task.Probe(context.Background(), server.Client(), dir); err != nil {
				t.Fatalf("Probe: %v", err)
			}
			if err := task.Start(context.Background(), server.Client(), nil); err != nil {
				t.Fatalf("Start: %v", err)
			}

			mu.Lock()
			got := append([]string(nil), seenIfRanges...)
			mu.Unlock()
			if len(got) == 0 {
				t.Fatal("expected at least one ranged GET request")
			}
			for i, h := range got {
				if h != tc.wantIfRange {
					t.Fatalf("request %d If-Range = %q, want %q", i, h, tc.wantIfRange)
				}
			}

			hash, err := computeFileSHA256(savePath)
			if err != nil {
				t.Fatalf("hash: %v", err)
			}
			if hash != expectedHash {
				t.Fatalf("hash mismatch: got %s, want %s", hash, expectedHash)
			}
		})
	}
}

func TestResumeHandlesServerFileChange200OK(t *testing.T) {
	payloadV1, _ := generateTestPayload(256 * 1024)
	// Build a distinct v2 payload with a different size and byte pattern.
	payloadV2 := make([]byte, 320*1024)
	for i := range payloadV2 {
		payloadV2[i] = byte((i*31 + 17) % 251)
	}
	v2Hash := sha256Hex(payloadV2)

	var (
		mu              sync.Mutex
		version         = 1
		seenResumeIfRng []string
		seg0Done        = make(chan struct{})
		seg0Once        sync.Once
	)

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		curVer := version
		mu.Unlock()

		var data []byte
		var etag string
		if curVer == 1 {
			data = payloadV1
			etag = `"v1"`
		} else {
			data = payloadV2
			etag = `"v2"`
		}

		w.Header().Set("Accept-Ranges", "bytes")
		w.Header().Set("ETag", etag)
		if r.Method == http.MethodHead {
			w.Header().Set("Content-Length", strconv.Itoa(len(data)))
			w.WriteHeader(http.StatusOK)
			return
		}

		ifRange := r.Header.Get("If-Range")
		if curVer == 2 {
			mu.Lock()
			seenResumeIfRng = append(seenResumeIfRng, ifRange)
			mu.Unlock()
		}

		// RFC 9110: if If-Range does not match current ETag, return full 200 OK.
		if ifRange != "" && ifRange != etag {
			w.Header().Set("Content-Length", strconv.Itoa(len(data)))
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(data)
			return
		}

		// In v1, let segment 0 complete quickly and hold other segments so we pause mid-download.
		if curVer == 1 {
			rng := r.Header.Get("Range")
			if strings.HasPrefix(rng, "bytes=0-") {
				servePayloadRange(w, r, data)
				seg0Once.Do(func() { close(seg0Done) })
				return
			}
			<-r.Context().Done()
			return
		}

		servePayloadRange(w, r, data)
	}))
	defer server.Close()

	dir := t.TempDir()
	savePath := filepath.Join(dir, "changed.bin")
	task := &Task{
		ID:          "resume-change-200",
		URL:         server.URL + "/changed.bin",
		SavePath:    savePath,
		PartPath:    savePath + ".magicpart",
		NumSegments: 4,
		Status:      StatusQueued,
	}

	if err := task.Probe(context.Background(), server.Client(), dir); err != nil {
		t.Fatalf("Probe v1: %v", err)
	}
	if task.ETag != `"v1"` {
		t.Fatalf("initial ETag = %q, want %q", task.ETag, `"v1"`)
	}

	// Start v1 and pause once segment 0 has written bytes to .magicpart.
	pauseCtx, cancelPause := context.WithCancel(context.Background())
	doneV1 := make(chan error, 1)
	go func() {
		doneV1 <- task.Start(pauseCtx, server.Client(), nil)
	}()

	select {
	case <-seg0Done:
	case <-time.After(5 * time.Second):
		cancelPause()
		t.Fatal("timed out waiting for segment 0 to finish")
	}
	// Give segment 0 a brief moment to record downloaded bytes before pausing.
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) && task.GetDownloadedBytes() == 0 {
		time.Sleep(5 * time.Millisecond)
	}
	cancelPause()
	<-doneV1

	if task.GetDownloadedBytes() == 0 {
		t.Fatal("expected partial progress before pause")
	}

	// Server replaces the file with v2 while task is paused.
	mu.Lock()
	version = 2
	mu.Unlock()

	// Resume without re-probing manually: Start must detect 200 OK on If-Range
	// mismatch, wipe stale .magicpart, re-probe v2, and download v2 cleanly.
	task.SetStatus(StatusQueued)
	if err := task.Start(context.Background(), server.Client(), nil); err != nil {
		t.Fatalf("resumed Start failed: %v", err)
	}
	if task.GetStatus() != StatusCompleted {
		t.Fatalf("status = %s, want Completed", task.GetStatus())
	}

	gotHash, err := computeFileSHA256(savePath)
	if err != nil {
		t.Fatalf("hash final file: %v", err)
	}
	if gotHash != v2Hash {
		t.Fatalf("final file corrupted! got SHA-256 %s, want v2 %s", gotHash, v2Hash)
	}

	snap := task.Clone()
	if snap.ETag != `"v2"` {
		t.Fatalf("final ETag = %q, want %q", snap.ETag, `"v2"`)
	}
	if snap.TotalBytes != int64(len(payloadV2)) {
		t.Fatalf("final TotalBytes = %d, want %d", snap.TotalBytes, len(payloadV2))
	}

	mu.Lock()
	sawOldIfRange := false
	for _, h := range seenResumeIfRng {
		if h == `"v1"` {
			sawOldIfRange = true
			break
		}
	}
	mu.Unlock()
	if !sawOldIfRange {
		t.Fatalf("expected resume requests to send If-Range %q, saw %v", `"v1"`, seenResumeIfRng)
	}
}

func TestResumeHandlesNonCompliantServerETagMismatchOn206(t *testing.T) {
	payloadV1, _ := generateTestPayload(256 * 1024)
	payloadV2 := make([]byte, 256*1024)
	for i := range payloadV2 {
		payloadV2[i] = byte((i*13 + 7) % 251)
	}
	v2Hash := sha256Hex(payloadV2)

	var (
		version  atomic.Int32
		seg0Done = make(chan struct{})
		seg0Once sync.Once
	)
	version.Store(1)

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		curVer := version.Load()
		data := payloadV1
		etag := `"v1"`
		if curVer == 2 {
			data = payloadV2
			etag = `"v2"`
		}
		w.Header().Set("Accept-Ranges", "bytes")
		w.Header().Set("ETag", etag)
		if r.Method == http.MethodHead {
			w.Header().Set("Content-Length", strconv.Itoa(len(data)))
			w.WriteHeader(http.StatusOK)
			return
		}
		if curVer == 1 {
			if strings.HasPrefix(r.Header.Get("Range"), "bytes=0-") {
				servePayloadRange(w, r, data)
				seg0Once.Do(func() { close(seg0Done) })
				return
			}
			<-r.Context().Done()
			return
		}
		// Non-compliant server: ignores If-Range and still returns 206 with new ETag.
		servePayloadRange(w, r, data)
	}))
	defer server.Close()

	dir := t.TempDir()
	savePath := filepath.Join(dir, "noncompliant.bin")
	task := &Task{
		ID:          "resume-change-206",
		URL:         server.URL + "/noncompliant.bin",
		SavePath:    savePath,
		PartPath:    savePath + ".magicpart",
		NumSegments: 4,
		Status:      StatusQueued,
	}

	if err := task.Probe(context.Background(), server.Client(), dir); err != nil {
		t.Fatalf("Probe: %v", err)
	}

	pauseCtx, cancelPause := context.WithCancel(context.Background())
	doneV1 := make(chan error, 1)
	go func() {
		doneV1 <- task.Start(pauseCtx, server.Client(), nil)
	}()

	select {
	case <-seg0Done:
	case <-time.After(5 * time.Second):
		cancelPause()
		t.Fatal("timed out waiting for segment 0")
	}
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) && task.GetDownloadedBytes() == 0 {
		time.Sleep(5 * time.Millisecond)
	}
	cancelPause()
	<-doneV1

	version.Store(2)
	task.SetStatus(StatusQueued)
	if err := task.Start(context.Background(), server.Client(), nil); err != nil {
		t.Fatalf("resumed Start failed: %v", err)
	}

	gotHash, err := computeFileSHA256(savePath)
	if err != nil {
		t.Fatalf("hash: %v", err)
	}
	if gotHash != v2Hash {
		t.Fatalf("final file corrupted! got %s, want %s", gotHash, v2Hash)
	}
}

func TestProbeResetsStaleProgressOnRemoteChange(t *testing.T) {
	payloadV2 := make([]byte, 300*1024)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Accept-Ranges", "bytes")
		w.Header().Set("ETag", `"v2"`)
		w.Header().Set("Content-Length", strconv.Itoa(len(payloadV2)))
		w.WriteHeader(http.StatusOK)
	}))
	defer server.Close()

	dir := t.TempDir()
	savePath := filepath.Join(dir, "stale.bin")
	partPath := savePath + ".magicpart"
	if err := os.WriteFile(partPath, []byte("stale-partial-data"), 0666); err != nil {
		t.Fatalf("write stale part: %v", err)
	}

	task := &Task{
		ID:              "probe-reset",
		URL:             server.URL + "/stale.bin",
		SavePath:        savePath,
		PartPath:        partPath,
		TotalBytes:      200 * 1024,
		DownloadedBytes: 50 * 1024,
		SupportsRanges:  true,
		ETag:            `"v1"`,
		NumSegments:     4,
		Segments: []*Segment{
			{Index: 0, Start: 0, End: 100*1024 - 1, Downloaded: 50 * 1024, Status: "idle"},
			{Index: 1, Start: 100 * 1024, End: 200*1024 - 1, Downloaded: 0, Status: "idle"},
		},
	}

	if err := task.Probe(context.Background(), server.Client(), dir); err != nil {
		t.Fatalf("Probe: %v", err)
	}

	if _, err := os.Stat(partPath); !os.IsNotExist(err) {
		t.Fatalf("expected stale .magicpart to be removed, stat err = %v", err)
	}
	if task.GetDownloadedBytes() != 0 {
		t.Fatalf("DownloadedBytes = %d, want 0", task.GetDownloadedBytes())
	}
	if task.ETag != `"v2"` {
		t.Fatalf("ETag = %q, want %q", task.ETag, `"v2"`)
	}
	if task.TotalBytes != int64(len(payloadV2)) {
		t.Fatalf("TotalBytes = %d, want %d", task.TotalBytes, len(payloadV2))
	}
	if len(task.Segments) == 0 || task.Segments[len(task.Segments)-1].getEnd() != int64(len(payloadV2)-1) {
		t.Fatalf("segments were not re-partitioned for new total size %d", len(payloadV2))
	}
}

func TestRepeatedRemoteChangeFailsWithoutLooping(t *testing.T) {
	payload, _ := generateTestPayload(128 * 1024)
	var counter atomic.Int32

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		n := counter.Add(1)
		w.Header().Set("Accept-Ranges", "bytes")
		w.Header().Set("ETag", fmt.Sprintf(`"mutating-%d"`, n))
		if r.Method == http.MethodHead {
			w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
			w.WriteHeader(http.StatusOK)
			return
		}
		// Always treat If-Range as mismatched and return 200 OK.
		w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write(payload)
	}))
	defer server.Close()

	dir := t.TempDir()
	savePath := filepath.Join(dir, "mutating.bin")
	task := &Task{
		ID:          "mutating-task",
		URL:         server.URL + "/mutating.bin",
		SavePath:    savePath,
		PartPath:    savePath + ".magicpart",
		NumSegments: 2,
		Status:      StatusQueued,
	}

	if err := task.Probe(context.Background(), server.Client(), dir); err != nil {
		t.Fatalf("Probe: %v", err)
	}
	err := task.Start(context.Background(), server.Client(), nil)
	if !errors.Is(err, ErrRemoteFileChanged) {
		t.Fatalf("expected ErrRemoteFileChanged, got %v", err)
	}
	if task.GetStatus() != StatusFailed {
		t.Fatalf("status = %s, want Failed", task.GetStatus())
	}
}

func sha256Hex(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}
