package engine

import (
	"archive/zip"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func buildTestZip(t *testing.T, entries map[string][]byte) []byte {
	t.Helper()
	var buf bytes.Buffer
	zw := zip.NewWriter(&buf)
	for name, data := range entries {
		w, err := zw.Create(name)
		if err != nil {
			t.Fatalf("zip create %q: %v", name, err)
		}
		if _, err := w.Write(data); err != nil {
			t.Fatalf("zip write %q: %v", name, err)
		}
	}
	if err := zw.Close(); err != nil {
		t.Fatalf("zip close: %v", err)
	}
	return buf.Bytes()
}

func TestParseFFmpegVersionOutput(t *testing.T) {
	cases := []struct {
		in   string
		want string
	}{
		{
			in:   "ffmpeg version 9.1-essentials_build-www.gyan.dev Copyright (c) 2000-2026 the FFmpeg developers\nbuilt with gcc 14.2.0",
			want: "9.1-essentials_build-www.gyan.dev",
		},
		{
			in:   "ffmpeg version 7.1.1 Copyright (c) 2000-2024 the FFmpeg developers",
			want: "7.1.1",
		},
		{
			in:   "  ",
			want: "",
		},
	}
	for _, tc := range cases {
		if got := parseFFmpegVersionOutput(tc.in); got != tc.want {
			t.Errorf("parseFFmpegVersionOutput(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestCheckFFmpegStatusAndManagedPriority(t *testing.T) {
	origLocator := ffmpegLocator
	origVersion := ffmpegVersionRunner
	t.Cleanup(func() {
		ffmpegLocator = origLocator
		ffmpegVersionRunner = origVersion
	})

	localAppData := t.TempDir()
	t.Setenv("LOCALAPPDATA", localAppData)

	// Put a decoy ffmpeg binary on PATH to verify managed bin takes priority over PATH.
	pathDir := t.TempDir()
	pathBin := filepath.Join(pathDir, ffmpegBinaryName())
	if err := os.WriteFile(pathBin, []byte("path-ffmpeg"), 0755); err != nil {
		t.Fatalf("write PATH decoy ffmpeg: %v", err)
	}
	t.Setenv("PATH", pathDir+string(os.PathListSeparator)+os.Getenv("PATH"))

	managedPath, err := ManagedFFmpegPath()
	if err != nil {
		t.Fatalf("ManagedFFmpegPath failed: %v", err)
	}
	if err := os.MkdirAll(filepath.Dir(managedPath), 0755); err != nil {
		t.Fatalf("mkdir managed bin: %v", err)
	}
	if err := os.WriteFile(managedPath, []byte("managed-ffmpeg"), 0755); err != nil {
		t.Fatalf("write managed ffmpeg: %v", err)
	}

	ffmpegLocator = findFFmpegDefault
	ffmpegVersionRunner = func(ctx context.Context, path string) (string, error) {
		return "9.1-essentials_build", nil
	}

	st := CheckFFmpegStatus(context.Background())
	if !st.Installed {
		t.Fatalf("expected Installed=true, got %+v", st)
	}
	if !st.Managed {
		t.Fatalf("expected Managed=true (managed bin must beat PATH), got %+v", st)
	}
	if !strings.EqualFold(filepath.Clean(st.Path), filepath.Clean(managedPath)) {
		t.Fatalf("expected managed path %q, got %q", managedPath, st.Path)
	}
	if st.Version != "9.1-essentials_build" {
		t.Fatalf("expected Version 9.1-essentials_build, got %q", st.Version)
	}

	// External (unmanaged) ffmpeg path
	ffmpegLocator = func() (string, error) { return pathBin, nil }
	extSt := CheckFFmpegStatus(context.Background())
	if !extSt.Installed || extSt.Managed {
		t.Fatalf("expected Installed=true Managed=false for external binary, got %+v", extSt)
	}

	// Missing ffmpeg
	ffmpegLocator = func() (string, error) { return "", ErrFFmpegNotFound }
	missingSt := CheckFFmpegStatus(context.Background())
	if missingSt.Installed || missingSt.Path != "" || missingSt.Version != "" {
		t.Fatalf("expected Installed=false when missing, got %+v", missingSt)
	}
}

func TestInstallFFmpegSuccessAndAtomicReplace(t *testing.T) {
	origVersion := ffmpegVersionRunner
	t.Cleanup(func() { ffmpegVersionRunner = origVersion })
	ffmpegVersionRunner = func(ctx context.Context, path string) (string, error) {
		return "9.1-essentials_build", nil
	}

	binPayload := []byte("mock-official-ffmpeg-static-binary-v9.1")
	archiveBytes := buildTestZip(t, map[string][]byte{
		"ffmpeg-9.1-essentials_build/README.txt":                      []byte("readme"),
		"ffmpeg-9.1-essentials_build/bin/" + ffmpegBinaryName():       binPayload,
		"ffmpeg-9.1-essentials_build/bin/ffprobe.exe":                 []byte("unused-ffprobe"),
	})
	sum := sha256.Sum256(archiveBytes)
	hexSum := hex.EncodeToString(sum[:])

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/ffmpeg-release-essentials.zip":
			w.Header().Set("Content-Length", fmt.Sprintf("%d", len(archiveBytes)))
			_, _ = w.Write(archiveBytes)
		case "/ffmpeg-release-essentials.zip.sha256":
			fmt.Fprintf(w, "%s\n", hexSum)
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	localAppData := t.TempDir()
	t.Setenv("LOCALAPPDATA", localAppData)
	destDir, err := ManagedFFmpegDir()
	if err != nil {
		t.Fatalf("ManagedFFmpegDir: %v", err)
	}

	// Pre-create an older binary to verify atomic replacement works cleanly.
	if err := os.MkdirAll(destDir, 0755); err != nil {
		t.Fatalf("mkdir destDir: %v", err)
	}
	destPath := filepath.Join(destDir, ffmpegBinaryName())
	if err := os.WriteFile(destPath, []byte("older-ffmpeg"), 0755); err != nil {
		t.Fatalf("seed old binary: %v", err)
	}

	var (
		mu     sync.Mutex
		stages []string
	)
	st, err := installFFmpegWithConfig(context.Background(), ffmpegInstallConfig{
		archiveURL:   srv.URL + "/ffmpeg-release-essentials.zip",
		checksumsURL: srv.URL + "/ffmpeg-release-essentials.zip.sha256",
		assetName:    "ffmpeg-release-essentials.zip",
		destDir:      destDir,
		httpClient:   srv.Client(),
	}, func(downloaded, total int64, stage string) {
		mu.Lock()
		if len(stages) == 0 || stages[len(stages)-1] != stage {
			stages = append(stages, stage)
		}
		mu.Unlock()
	})
	if err != nil {
		t.Fatalf("installFFmpegWithConfig failed: %v", err)
	}
	if !st.Installed || !st.Managed || st.Version != "9.1-essentials_build" || st.Path != destPath {
		t.Fatalf("unexpected status: %+v", st)
	}

	gotBytes, err := os.ReadFile(destPath)
	if err != nil || string(gotBytes) != string(binPayload) {
		t.Fatalf("installed binary mismatch: err=%v got=%q", err, string(gotBytes))
	}

	assertNoTempFiles(t, destDir)

	mu.Lock()
	gotStages := strings.Join(stages, "->")
	mu.Unlock()
	wantStages := strings.Join([]string{
		FFmpegStageDownloading,
		FFmpegStageVerifying,
		FFmpegStageExtracting,
		FFmpegStageInstalling,
	}, "->")
	if gotStages != wantStages {
		t.Errorf("progress stages = %q, want %q", gotStages, wantStages)
	}
}

func TestInstallFFmpegMultiEntryChecksumManifest(t *testing.T) {
	origVersion := ffmpegVersionRunner
	t.Cleanup(func() { ffmpegVersionRunner = origVersion })
	ffmpegVersionRunner = func(ctx context.Context, path string) (string, error) {
		return "N-118234", nil
	}

	binPayload := []byte("btbn-ffmpeg-binary")
	archiveBytes := buildTestZip(t, map[string][]byte{
		"ffmpeg-master-latest-win64-gpl/bin/" + ffmpegBinaryName(): binPayload,
	})
	sum := sha256.Sum256(archiveBytes)
	hexSum := hex.EncodeToString(sum[:])

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/ffmpeg-master-latest-win64-gpl.zip":
			_, _ = w.Write(archiveBytes)
		case "/checksums.sha256":
			fmt.Fprintf(w, "%s  ffmpeg-master-latest-linux64-gpl.tar.xz\n", strings.Repeat("0", 64))
			fmt.Fprintf(w, "%s  ffmpeg-master-latest-win64-gpl.zip\n", hexSum)
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	destDir := t.TempDir()
	st, err := installFFmpegWithConfig(context.Background(), ffmpegInstallConfig{
		archiveURL:   srv.URL + "/ffmpeg-master-latest-win64-gpl.zip",
		checksumsURL: srv.URL + "/checksums.sha256",
		assetName:    "ffmpeg-master-latest-win64-gpl.zip",
		destDir:      destDir,
		httpClient:   srv.Client(),
	}, nil)
	if err != nil {
		t.Fatalf("installFFmpegWithConfig with manifest failed: %v", err)
	}
	if !st.Installed || st.Version != "N-118234" {
		t.Fatalf("unexpected status: %+v", st)
	}
	assertNoTempFiles(t, destDir)

	// Requesting an asset not listed in the multi-entry manifest must fail.
	_, err = installFFmpegWithConfig(context.Background(), ffmpegInstallConfig{
		archiveURL:   srv.URL + "/ffmpeg-master-latest-win64-gpl.zip",
		checksumsURL: srv.URL + "/checksums.sha256",
		assetName:    "missing-asset.zip",
		destDir:      t.TempDir(),
		httpClient:   srv.Client(),
	}, nil)
	if err == nil || !strings.Contains(err.Error(), "does not contain an entry") {
		t.Fatalf("expected missing manifest entry error, got %v", err)
	}
}

func TestInstallFFmpegChecksumMismatchRejected(t *testing.T) {
	archiveBytes := buildTestZip(t, map[string][]byte{
		"ffmpeg/bin/" + ffmpegBinaryName(): []byte("tampered-binary"),
	})
	wrongHash := strings.Repeat("b", 64)

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/ffmpeg.zip":
			_, _ = w.Write(archiveBytes)
		case "/ffmpeg.zip.sha256":
			fmt.Fprintf(w, "%s\n", wrongHash)
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	destDir := t.TempDir()
	_, err := installFFmpegWithConfig(context.Background(), ffmpegInstallConfig{
		archiveURL:   srv.URL + "/ffmpeg.zip",
		checksumsURL: srv.URL + "/ffmpeg.zip.sha256",
		assetName:    "ffmpeg.zip",
		destDir:      destDir,
		httpClient:   srv.Client(),
	}, nil)
	if err == nil || !strings.Contains(err.Error(), "SHA-256") {
		t.Fatalf("expected SHA-256 mismatch error, got %v", err)
	}

	destPath := filepath.Join(destDir, ffmpegBinaryName())
	if _, statErr := os.Stat(destPath); !os.IsNotExist(statErr) {
		t.Errorf("expected target binary not to be created on checksum mismatch, statErr=%v", statErr)
	}
	assertNoTempFiles(t, destDir)
}

func TestInstallFFmpegZipSlipRejected(t *testing.T) {
	maliciousCases := []struct {
		name    string
		entries map[string][]byte
	}{
		{
			name: "dotdot traversal",
			entries: map[string][]byte{
				"../../evil.exe":                   []byte("pwned"),
				"ffmpeg/bin/" + ffmpegBinaryName(): []byte("legit"),
			},
		},
		{
			name: "absolute unix path",
			entries: map[string][]byte{
				"/tmp/evil.exe":                    []byte("pwned"),
				"ffmpeg/bin/" + ffmpegBinaryName(): []byte("legit"),
			},
		},
		{
			name: "windows drive prefix",
			entries: map[string][]byte{
				`C:\Windows\evil.exe`:              []byte("pwned"),
				"ffmpeg/bin/" + ffmpegBinaryName(): []byte("legit"),
			},
		},
	}

	for _, tc := range maliciousCases {
		t.Run(tc.name, func(t *testing.T) {
			archiveBytes := buildTestZip(t, tc.entries)
			sum := sha256.Sum256(archiveBytes)
			hexSum := hex.EncodeToString(sum[:])

			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				switch r.URL.Path {
				case "/ffmpeg.zip":
					_, _ = w.Write(archiveBytes)
				case "/ffmpeg.zip.sha256":
					fmt.Fprintf(w, "%s\n", hexSum)
				default:
					http.NotFound(w, r)
				}
			}))
			defer srv.Close()

			parentDir := t.TempDir()
			destDir := filepath.Join(parentDir, "nested", "bin")
			_, err := installFFmpegWithConfig(context.Background(), ffmpegInstallConfig{
				archiveURL:   srv.URL + "/ffmpeg.zip",
				checksumsURL: srv.URL + "/ffmpeg.zip.sha256",
				assetName:    "ffmpeg.zip",
				destDir:      destDir,
				httpClient:   srv.Client(),
			}, nil)
			if err == nil || !strings.Contains(strings.ToLower(err.Error()), "zip slip") {
				t.Fatalf("expected zip slip error, got %v", err)
			}

			if _, statErr := os.Stat(filepath.Join(parentDir, "evil.exe")); !os.IsNotExist(statErr) {
				t.Errorf("zip slip wrote file outside destDir!")
			}
			if _, statErr := os.Stat(filepath.Join(destDir, ffmpegBinaryName())); !os.IsNotExist(statErr) {
				t.Errorf("expected no ffmpeg binary installed from malicious archive")
			}
			assertNoTempFiles(t, destDir)
		})
	}
}

func TestInstallFFmpegCancelContextCleansUpTempFile(t *testing.T) {
	started := make(chan struct{})
	release := make(chan struct{})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/ffmpeg.zip" {
			w.Header().Set("Content-Length", "1048576")
			_, _ = w.Write([]byte("partial-zip-chunk"))
			if f, ok := w.(http.Flusher); ok {
				f.Flush()
			}
			close(started)
			<-release
			return
		}
		http.NotFound(w, r)
	}))
	defer func() {
		close(release)
		srv.Close()
	}()

	ctx, cancel := context.WithCancel(context.Background())
	go func() {
		<-started
		cancel()
	}()

	destDir := t.TempDir()
	_, err := installFFmpegWithConfig(ctx, ffmpegInstallConfig{
		archiveURL:   srv.URL + "/ffmpeg.zip",
		checksumsURL: srv.URL + "/ffmpeg.zip.sha256",
		assetName:    "ffmpeg.zip",
		destDir:      destDir,
		httpClient:   srv.Client(),
	}, nil)
	if err == nil {
		t.Fatal("expected cancellation error, got nil")
	}
	if !errors.Is(err, context.Canceled) && !strings.Contains(err.Error(), "context canceled") {
		t.Errorf("expected context.Canceled error, got %v", err)
	}

	destPath := filepath.Join(destDir, ffmpegBinaryName())
	if _, statErr := os.Stat(destPath); !os.IsNotExist(statErr) {
		t.Errorf("expected no installed binary after cancel, statErr=%v", statErr)
	}
	assertNoTempFiles(t, destDir)
}

func TestInstallFFmpegRejectsConcurrentCalls(t *testing.T) {
	origVersion := ffmpegVersionRunner
	t.Cleanup(func() { ffmpegVersionRunner = origVersion })
	ffmpegVersionRunner = func(ctx context.Context, path string) (string, error) {
		return "9.1", nil
	}

	archiveBytes := buildTestZip(t, map[string][]byte{
		"ffmpeg/bin/" + ffmpegBinaryName(): []byte("concurrent-ffmpeg"),
	})
	sum := sha256.Sum256(archiveBytes)
	hexSum := hex.EncodeToString(sum[:])

	inHandler := make(chan struct{})
	unblock := make(chan struct{})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/ffmpeg.zip":
			close(inHandler)
			<-unblock
			_, _ = w.Write(archiveBytes)
		case "/ffmpeg.zip.sha256":
			fmt.Fprintf(w, "%s\n", hexSum)
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	cfg := ffmpegInstallConfig{
		archiveURL:   srv.URL + "/ffmpeg.zip",
		checksumsURL: srv.URL + "/ffmpeg.zip.sha256",
		assetName:    "ffmpeg.zip",
		destDir:      t.TempDir(),
		httpClient:   srv.Client(),
	}

	firstDone := make(chan error, 1)
	go func() {
		_, err := installFFmpegWithConfig(context.Background(), cfg, nil)
		firstDone <- err
	}()

	select {
	case <-inHandler:
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for first ffmpeg install to start")
	}

	_, err := installFFmpegWithConfig(context.Background(), cfg, nil)
	if !errors.Is(err, ErrFFmpegInstallInProgress) {
		t.Fatalf("expected ErrFFmpegInstallInProgress for concurrent call, got %v", err)
	}

	close(unblock)
	if firstErr := <-firstDone; firstErr != nil {
		t.Fatalf("first install failed: %v", firstErr)
	}
}
