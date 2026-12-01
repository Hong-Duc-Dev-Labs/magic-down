package engine

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"
)

func TestHostLimitStore_ThrottleBackoffAndTTL(t *testing.T) {
	now := time.Date(2026, 12, 1, 10, 0, 0, 0, time.UTC)
	store := NewHostLimitStore(DefaultHostLimitTTL)
	store.now = func() time.Time { return now }

	u := "https://cdn.example.com/file1.bin"
	if got := store.EffectiveLimit(u, 16); got != 16 {
		t.Fatalf("expected uncapped 16, got %d", got)
	}
	if _, ok := store.GetLimit(u); ok {
		t.Fatalf("expected no learned limit initially")
	}

	// First 429/503 halves 16 -> 8
	if lim := store.RecordThrottle(u, 16); lim != 8 {
		t.Fatalf("expected backoff to 8, got %d", lim)
	}
	// Same host, different path and explicit default :443 port must share the cap
	if got := store.EffectiveLimit("https://CDN.EXAMPLE.COM:443/file2.bin", 32); got != 8 {
		t.Fatalf("expected shared host cap 8, got %d", got)
	}

	// Second throttle halves 8 -> 4 -> 2 -> 1 -> stays 1
	if lim := store.RecordThrottle(u, 16); lim != 4 {
		t.Fatalf("expected backoff to 4, got %d", lim)
	}
	if lim := store.RecordThrottle(u, 4); lim != 2 {
		t.Fatalf("expected backoff to 2, got %d", lim)
	}
	if lim := store.RecordThrottle(u, 2); lim != 1 {
		t.Fatalf("expected backoff to 1, got %d", lim)
	}
	if lim := store.RecordThrottle(u, 1); lim != 1 {
		t.Fatalf("expected floor at 1, got %d", lim)
	}

	// RecordSuccess must NOT clear an active TTL cap
	store.RecordSuccess(u)
	if got := store.EffectiveLimit(u, 16); got != 1 {
		t.Fatalf("expected cap 1 to persist until TTL expires, got %d", got)
	}

	// Still active at 23h59m
	now = now.Add(23*time.Hour + 59*time.Minute)
	if got := store.EffectiveLimit(u, 16); got != 1 {
		t.Fatalf("expected cap 1 before 24h TTL, got %d", got)
	}

	// Expires at 24h
	now = now.Add(2 * time.Minute)
	if _, ok := store.GetLimit(u); ok {
		t.Fatalf("expected limit to expire after 24h TTL")
	}
	if got := store.EffectiveLimit(u, 32); got != 32 {
		t.Fatalf("expected full 32 connections after TTL expiry, got %d", got)
	}
}

func TestHostLimitStore_ConsecutiveConnectionResets(t *testing.T) {
	store := NewHostLimitStore(DefaultHostLimitTTL)
	u := "https://mirror.example.org/archive.tar.gz"

	// Single reset should not immediately reduce the limit
	if lim, reduced := store.RecordConnectionReset(u, 8); reduced || lim != 8 {
		t.Fatalf("expected no reduction on first reset, got (%d, %v)", lim, reduced)
	}
	// A success resets the streak
	store.RecordSuccess(u)
	if lim, reduced := store.RecordConnectionReset(u, 8); reduced || lim != 8 {
		t.Fatalf("expected streak reset after success, got (%d, %v)", lim, reduced)
	}
	// Second consecutive reset triggers halving 8 -> 4
	if lim, reduced := store.RecordConnectionReset(u, 8); !reduced || lim != 4 {
		t.Fatalf("expected reduction to 4 on second consecutive reset, got (%d, %v)", lim, reduced)
	}
	if got := store.EffectiveLimit(u, 16); got != 4 {
		t.Fatalf("expected effective limit 4, got %d", got)
	}

	// Verify helper detects common reset errors and ignores context cancellation
	if !isConnectionResetError(syscall.ECONNRESET) {
		t.Errorf("expected ECONNRESET to be classified as connection reset")
	}
	if !isConnectionResetError(errors.New("wsarecv: An existing connection was forcibly closed by the remote host")) {
		t.Errorf("expected Windows forcibly closed error to be classified as connection reset")
	}
	if isConnectionResetError(context.Canceled) {
		t.Errorf("context.Canceled must not be classified as connection reset")
	}
}

func TestHostLimitStore_ConcurrencySafe(t *testing.T) {
	store := NewHostLimitStore(DefaultHostLimitTTL)
	var wg sync.WaitGroup
	hosts := []string{
		"https://host-a.example.com/a.bin",
		"https://host-b.example.com/b.bin",
		"https://host-c.example.com/c.bin",
	}
	for i := 0; i < 24; i++ {
		wg.Add(1)
		go func(id int) {
			defer wg.Done()
			for j := 0; j < 100; j++ {
				u := hosts[(id+j)%len(hosts)]
				switch (id + j) % 4 {
				case 0:
					store.RecordThrottle(u, 16)
				case 1:
					store.RecordConnectionReset(u, 16)
				case 2:
					store.RecordSuccess(u)
				default:
					lim := store.EffectiveLimit(u, 32)
					if lim < 1 || lim > MaxSegmentConnections {
						t.Errorf("invalid effective limit: %d", lim)
					}
				}
			}
		}(i)
	}
	wg.Wait()
}

func TestSegmentCoordinator_RespectsHostLimitOnWorkSteal(t *testing.T) {
	store := NewHostLimitStore(DefaultHostLimitTTL)
	u := "https://throttled.example.com/big.iso"
	store.RecordThrottle(u, 4) // cap -> 2

	task := &Task{
		URL:         u,
		NumSegments: 4,
		hostLimits:  store,
		Segments: []*Segment{
			{Index: 0, Start: 0, End: 10*1024*1024 - 1, Status: "downloading"},
			{Index: 1, Start: 10 * 1024 * 1024, End: 20*1024*1024 - 1, Status: "downloading"},
		},
	}

	coord := newSegmentCoordinator(task, 1024*1024, nil)
	// Already 2 segments downloading, which equals host limit 2 -> steal must be denied
	if stolen := coord.stealSegment(); stolen != nil {
		t.Fatalf("expected stealSegment to return nil at host cap 2, got %+v", stolen)
	}

	// Once one finishes (1 downloading < limit 2), stealing is allowed
	task.Segments[1].setStatus("done")
	if stolen := coord.stealSegment(); stolen == nil {
		t.Fatalf("expected stealSegment to succeed when active downloading (1) < cap (2)")
	}
}

func TestEngine_AdaptiveHostLimitOn429AndNewTaskCap(t *testing.T) {
	payload := bytes.Repeat([]byte("MAGICDOWN-HOSTLIMIT-TEST-PAYLOAD!"), 32*1024) // ~1 MiB
	var throttledOnce atomic.Bool
	var maxConcurrent atomic.Int32
	var curConcurrent atomic.Int32

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		cur := curConcurrent.Add(1)
		for {
			prev := maxConcurrent.Load()
			if cur <= prev || maxConcurrent.CompareAndSwap(prev, cur) {
				break
			}
		}
		defer curConcurrent.Add(-1)

		if r.Method == http.MethodHead {
			w.Header().Set("Accept-Ranges", "bytes")
			w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
			w.WriteHeader(http.StatusOK)
			return
		}

		rangeHdr := r.Header.Get("Range")
		if rangeHdr == "" {
			w.Header().Set("Content-Length", strconv.Itoa(len(payload)))
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(payload)
			return
		}

		// Simulate 429 on first ranged download request for file1
		if strings.HasSuffix(r.URL.Path, "/file1.bin") && rangeHdr != "bytes=0-0" && throttledOnce.CompareAndSwap(false, true) {
			w.WriteHeader(http.StatusTooManyRequests)
			return
		}

		var start, end int64
		_, _ = fmt.Sscanf(rangeHdr, "bytes=%d-%d", &start, &end)
		if end >= int64(len(payload)) {
			end = int64(len(payload)) - 1
		}
		chunk := payload[start : end+1]
		w.Header().Set("Accept-Ranges", "bytes")
		w.Header().Set("Content-Range", fmt.Sprintf("bytes %d-%d/%d", start, end, len(payload)))
		w.Header().Set("Content-Length", strconv.Itoa(len(chunk)))
		w.WriteHeader(http.StatusPartialContent)
		_, _ = w.Write(chunk)
	}))
	defer srv.Close()

	dir := t.TempDir()
	eng, err := NewEngine(Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        8,
		MaxRetries:             3,
		DownloadDir:            dir,
		StateFilePath:          filepath.Join(dir, "state.json"),
	})
	if err != nil {
		t.Fatalf("NewEngine failed: %v", err)
	}
	defer eng.Close()

	// Task 1: starts with 8 segments, hits 429 -> learns cap <= 4
	t1, err := eng.AddTask(AddTaskRequest{
		URL:         srv.URL + "/file1.bin",
		NumSegments: 8,
		AutoStart:   true,
	})
	if err != nil {
		t.Fatalf("AddTask 1 failed: %v", err)
	}
	waitForStatus(t, eng, t1.ID, StatusCompleted, 10*time.Second)

	learned, ok := eng.HostLimits().GetLimit(srv.URL + "/file1.bin")
	if !ok || learned >= 8 || learned < 1 {
		t.Fatalf("expected learned host limit < 8 after 429, got (%d, %v)", learned, ok)
	}

	// Task 2 to the same host requests 16 segments -> must be capped to learned limit
	t2, err := eng.AddTask(AddTaskRequest{
		URL:         srv.URL + "/file2.bin",
		NumSegments: 16,
		AutoStart:   true,
	})
	if err != nil {
		t.Fatalf("AddTask 2 failed: %v", err)
	}
	waitForStatus(t, eng, t2.ID, StatusCompleted, 10*time.Second)

	snap2, err := eng.GetTask(t2.ID)
	if err != nil || snap2 == nil {
		t.Fatalf("expected task 2 snapshot: %v", err)
	}
	if snap2.NumSegments > learned {
		t.Fatalf("expected task 2 NumSegments <= learned cap %d, got %d", learned, snap2.NumSegments)
	}
}

func TestClampSegmentConnections_AllowsUpTo32(t *testing.T) {
	if got := ClampSegmentConnections(0); got != DefaultSegmentConnections {
		t.Errorf("ClampSegmentConnections(0) = %d, want %d", got, DefaultSegmentConnections)
	}
	if got := ClampSegmentConnections(16); got != 16 {
		t.Errorf("ClampSegmentConnections(16) = %d, want 16", got)
	}
	if got := ClampSegmentConnections(32); got != 32 {
		t.Errorf("ClampSegmentConnections(32) = %d, want 32", got)
	}
	if got := ClampSegmentConnections(64); got != MaxSegmentConnections {
		t.Errorf("ClampSegmentConnections(64) = %d, want %d", got, MaxSegmentConnections)
	}
}
