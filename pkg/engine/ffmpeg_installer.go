package engine

import (
	"archive/zip"
	"bufio"
	"bytes"
	"context"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync/atomic"
	"time"

	"magicdown/pkg/version"
)

const (
	// Official FFmpeg Windows essentials static build (Gyan.dev, recommended by
	// ffmpeg.org; redirects over HTTPS to GitHub Releases GyanD/codexffmpeg) and
	// its official SHA-256 checksum.
	DefaultFFmpegArchiveURL   = "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip"
	DefaultFFmpegChecksumsURL = "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip.sha256"
	DefaultFFmpegAssetName    = "ffmpeg-release-essentials.zip"

	// Progress stages emitted to FFmpegProgressFunc during InstallFFmpeg.
	FFmpegStageDownloading = "downloading"
	FFmpegStageVerifying   = "verifying"
	FFmpegStageExtracting  = "extracting"
	FFmpegStageInstalling  = "installing"

	maxFFmpegArchiveBytes  int64 = 400 * 1024 * 1024 // 400 MiB safety ceiling for ZIP archive
	maxFFmpegBinaryBytes   int64 = 300 * 1024 * 1024 // 300 MiB safety ceiling for extracted ffmpeg binary
	maxFFmpegChecksumBytes int64 = 2 * 1024 * 1024   // 2 MiB safety ceiling for checksum file
	ffmpegVersionTimeout         = 5 * time.Second
	ffmpegChecksumTimeout        = 30 * time.Second
)

// ErrFFmpegInstallInProgress is returned when a second FFmpeg install/update is
// requested while one is already running.
var ErrFFmpegInstallInProgress = errors.New("ffmpeg installation is already in progress")

// FFmpegStatus describes the detected FFmpeg installation state.
type FFmpegStatus struct {
	Installed bool   `json:"installed"`
	Path      string `json:"path,omitempty"`
	Version   string `json:"version,omitempty"`
	Managed   bool   `json:"managed"`
}

// FFmpegProgressFunc receives real-time download, verification, extraction, and
// installation progress during InstallFFmpeg. total may be <= 0 when
// Content-Length is unknown.
type FFmpegProgressFunc func(downloaded, total int64, stage string)

var (
	ffmpegInstallActive atomic.Bool
	ffmpegVersionRunner = runFFmpegVersionDefault
)

func ffmpegBinaryName() string {
	if runtime.GOOS == "windows" {
		return "ffmpeg.exe"
	}
	return "ffmpeg"
}

// ManagedFFmpegDir returns MagicDown's managed binary directory
// (%LOCALAPPDATA%\MagicDown\bin on Windows, ~/.local/share/magicdown/bin otherwise).
func ManagedFFmpegDir() (string, error) {
	return ManagedYTDLPDir()
}

// ManagedFFmpegPath returns the full path to MagicDown's managed ffmpeg binary.
func ManagedFFmpegPath() (string, error) {
	dir, err := ManagedFFmpegDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(dir, ffmpegBinaryName()), nil
}

func isManagedFFmpegPath(candidate string) bool {
	managed, err := ManagedFFmpegPath()
	if err != nil || managed == "" || candidate == "" {
		return false
	}
	absCand, err1 := filepath.Abs(candidate)
	absManaged, err2 := filepath.Abs(managed)
	if err1 != nil || err2 != nil {
		absCand = filepath.Clean(candidate)
		absManaged = filepath.Clean(managed)
	}
	if runtime.GOOS == "windows" {
		return strings.EqualFold(absCand, absManaged)
	}
	return absCand == absManaged
}

func parseFFmpegVersionOutput(out string) string {
	line := strings.TrimSpace(out)
	if nl := strings.IndexAny(line, "\r\n"); nl >= 0 {
		line = strings.TrimSpace(line[:nl])
	}
	if line == "" {
		return ""
	}
	fields := strings.Fields(line)
	if len(fields) >= 3 && strings.EqualFold(fields[0], "ffmpeg") && strings.EqualFold(fields[1], "version") {
		return fields[2]
	}
	return line
}

func runFFmpegVersionDefault(ctx context.Context, ffmpegPath string) (string, error) {
	vCtx, cancel := context.WithTimeout(ctx, ffmpegVersionTimeout)
	defer cancel()

	cmd := exec.CommandContext(vCtx, ffmpegPath, "-version")
	configureProcessCleanup(cmd)
	var stdout bytes.Buffer
	cmd.Stdout = &stdout
	if err := cmd.Run(); err != nil {
		return "", err
	}
	return parseFFmpegVersionOutput(stdout.String()), nil
}

// CheckFFmpegStatus locates ffmpeg (preferring MagicDown's managed bin
// directory, then app directory, then PATH) and queries `ffmpeg -version` with
// a short timeout.
func CheckFFmpegStatus(ctx context.Context) FFmpegStatus {
	if ctx == nil {
		ctx = context.Background()
	}
	path, err := FindFFmpeg()
	if err != nil || strings.TrimSpace(path) == "" {
		return FFmpegStatus{Installed: false}
	}
	ver, _ := ffmpegVersionRunner(ctx, path)
	return FFmpegStatus{
		Installed: true,
		Path:      path,
		Version:   ver,
		Managed:   isManagedFFmpegPath(path),
	}
}

type ffmpegInstallConfig struct {
	archiveURL   string
	checksumsURL string
	assetName    string
	destDir      string
	httpClient   *http.Client
}

// InstallFFmpeg downloads the official FFmpeg archive into MagicDown's managed
// bin directory, verifies its SHA-256 digest before extracting ffmpeg.exe, and
// atomically replaces the target executable. Uses the Engine's configured HTTP
// client (respecting Proxy settings with no short 30s download timeout).
func (e *Engine) InstallFFmpeg(ctx context.Context, onProgress FFmpegProgressFunc) (FFmpegStatus, error) {
	var client *http.Client
	if e != nil {
		client = e.getHTTPClient()
	}
	return InstallFFmpeg(ctx, client, onProgress)
}

// InstallFFmpeg downloads the official FFmpeg archive using client (or a
// default no-timeout client if nil), verifies SHA-256 before extraction,
// extracts ffmpeg.exe safely (preventing Zip Slip), and installs it atomically
// into ManagedFFmpegDir().
func InstallFFmpeg(ctx context.Context, client *http.Client, onProgress FFmpegProgressFunc) (FFmpegStatus, error) {
	destDir, err := ManagedFFmpegDir()
	if err != nil {
		return FFmpegStatus{}, err
	}
	return installFFmpegWithConfig(ctx, ffmpegInstallConfig{
		archiveURL:   DefaultFFmpegArchiveURL,
		checksumsURL: DefaultFFmpegChecksumsURL,
		assetName:    DefaultFFmpegAssetName,
		destDir:      destDir,
		httpClient:   client,
	}, onProgress)
}

func validateFFmpegDownloadURL(raw string) error {
	u, err := url.Parse(strings.TrimSpace(raw))
	if err != nil || u.Host == "" {
		return fmt.Errorf("invalid ffmpeg download URL: %q", raw)
	}
	scheme := strings.ToLower(u.Scheme)
	if scheme == "https" {
		return nil
	}
	if scheme == "http" {
		host := strings.ToLower(u.Hostname())
		if host == "localhost" {
			return nil
		}
		if ip := net.ParseIP(host); ip != nil && ip.IsLoopback() {
			return nil
		}
	}
	return fmt.Errorf("ffmpeg download URL must use HTTPS: %q", raw)
}

func installFFmpegWithConfig(ctx context.Context, cfg ffmpegInstallConfig, onProgress FFmpegProgressFunc) (FFmpegStatus, error) {
	if ctx == nil {
		ctx = context.Background()
	}
	if !ffmpegInstallActive.CompareAndSwap(false, true) {
		return FFmpegStatus{}, ErrFFmpegInstallInProgress
	}
	defer ffmpegInstallActive.Store(false)

	if err := validateFFmpegDownloadURL(cfg.archiveURL); err != nil {
		return FFmpegStatus{}, err
	}
	if err := validateFFmpegDownloadURL(cfg.checksumsURL); err != nil {
		return FFmpegStatus{}, err
	}
	if strings.TrimSpace(cfg.destDir) == "" {
		return FFmpegStatus{}, errors.New("destination directory cannot be empty")
	}
	assetName := strings.TrimSpace(cfg.assetName)
	if assetName == "" {
		assetName = DefaultFFmpegAssetName
	}

	// Clone HTTP client with Timeout=0 so large (~120 MB) downloads never hit a
	// short 30s client timeout while preserving the Engine's proxy Transport.
	dlClient := &http.Client{
		Timeout: 0,
		CheckRedirect: func(req *http.Request, via []*http.Request) error {
			if len(via) >= 10 {
				return errors.New("stopped after 10 redirects")
			}
			return validateFFmpegDownloadURL(req.URL.String())
		},
	}
	if cfg.httpClient != nil {
		dlClient.Transport = cfg.httpClient.Transport
		if cfg.httpClient.CheckRedirect != nil {
			dlClient.CheckRedirect = cfg.httpClient.CheckRedirect
		}
	}

	if err := os.MkdirAll(cfg.destDir, 0755); err != nil {
		return FFmpegStatus{}, fmt.Errorf("create ffmpeg directory: %w", err)
	}

	archiveFile, err := os.CreateTemp(cfg.destDir, "ffmpeg-archive-*.zip.tmp")
	if err != nil {
		return FFmpegStatus{}, fmt.Errorf("create archive temp file: %w", err)
	}
	archivePath := archiveFile.Name()
	defer func() {
		_ = os.Remove(archivePath)
	}()

	// Stage 1: Download FFmpeg archive while computing SHA-256 on the fly.
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, cfg.archiveURL, nil)
	if err != nil {
		_ = archiveFile.Close()
		return FFmpegStatus{}, fmt.Errorf("build download request: %w", err)
	}
	req.Header.Set("User-Agent", "MagicDown/"+version.NormalizedVersion())

	resp, err := dlClient.Do(req)
	if err != nil {
		_ = archiveFile.Close()
		return FFmpegStatus{}, fmt.Errorf("download ffmpeg: %w", err)
	}
	if resp.StatusCode != http.StatusOK {
		_ = resp.Body.Close()
		_ = archiveFile.Close()
		return FFmpegStatus{}, fmt.Errorf("download ffmpeg returned HTTP %d", resp.StatusCode)
	}

	total := resp.ContentLength
	if total > maxFFmpegArchiveBytes {
		_ = resp.Body.Close()
		_ = archiveFile.Close()
		return FFmpegStatus{}, fmt.Errorf("ffmpeg archive exceeds maximum allowed size (%d bytes)", maxFFmpegArchiveBytes)
	}

	if onProgress != nil {
		onProgress(0, total, FFmpegStageDownloading)
	}

	hasher := sha256.New()
	limited := io.LimitReader(resp.Body, maxFFmpegArchiveBytes+1)
	buf := make([]byte, 32*1024)
	var downloaded int64
	lastReport := time.Now()

	for {
		n, readErr := limited.Read(buf)
		if n > 0 {
			downloaded += int64(n)
			if downloaded > maxFFmpegArchiveBytes {
				_ = resp.Body.Close()
				_ = archiveFile.Close()
				return FFmpegStatus{}, fmt.Errorf("ffmpeg archive exceeds maximum allowed size (%d bytes)", maxFFmpegArchiveBytes)
			}
			if _, wErr := archiveFile.Write(buf[:n]); wErr != nil {
				_ = resp.Body.Close()
				_ = archiveFile.Close()
				return FFmpegStatus{}, fmt.Errorf("write ffmpeg archive temp file: %w", wErr)
			}
			_, _ = hasher.Write(buf[:n])
			if onProgress != nil && time.Since(lastReport) >= 50*time.Millisecond {
				onProgress(downloaded, total, FFmpegStageDownloading)
				lastReport = time.Now()
			}
		}
		if readErr == io.EOF {
			break
		}
		if readErr != nil {
			_ = resp.Body.Close()
			_ = archiveFile.Close()
			return FFmpegStatus{}, fmt.Errorf("read ffmpeg download: %w", readErr)
		}
	}
	_ = resp.Body.Close()

	if downloaded == 0 {
		_ = archiveFile.Close()
		return FFmpegStatus{}, errors.New("downloaded ffmpeg archive is empty")
	}
	if onProgress != nil {
		onProgress(downloaded, total, FFmpegStageDownloading)
	}
	if err := archiveFile.Sync(); err != nil {
		_ = archiveFile.Close()
		return FFmpegStatus{}, fmt.Errorf("sync ffmpeg archive temp file: %w", err)
	}
	if err := archiveFile.Close(); err != nil {
		return FFmpegStatus{}, fmt.Errorf("close ffmpeg archive temp file: %w", err)
	}
	if err := ctx.Err(); err != nil {
		return FFmpegStatus{}, err
	}

	actualHash := hex.EncodeToString(hasher.Sum(nil))

	// Stage 2: Fetch official checksum and verify SHA-256 BEFORE opening/extracting the archive.
	if onProgress != nil {
		onProgress(downloaded, total, FFmpegStageVerifying)
	}
	expectedHash, err := fetchExpectedFFmpegSHA256(ctx, dlClient, cfg.checksumsURL, assetName)
	if err != nil {
		return FFmpegStatus{}, err
	}
	if subtle.ConstantTimeCompare([]byte(strings.ToLower(actualHash)), []byte(strings.ToLower(expectedHash))) != 1 {
		return FFmpegStatus{}, fmt.Errorf("SHA-256 verification failed for %s: expected %s, got %s", assetName, expectedHash, actualHash)
	}
	if err := ctx.Err(); err != nil {
		return FFmpegStatus{}, err
	}

	// Stage 3: Safely extract ffmpeg executable from the verified ZIP archive (anti-Zip Slip).
	if onProgress != nil {
		onProgress(downloaded, total, FFmpegStageExtracting)
	}
	binTmpPath, err := extractFFmpegFromZip(ctx, archivePath, cfg.destDir, ffmpegBinaryName())
	if err != nil {
		return FFmpegStatus{}, err
	}
	committed := false
	defer func() {
		if !committed {
			_ = os.Remove(binTmpPath)
		}
	}()

	// Stage 4: Atomically replace destination binary.
	if onProgress != nil {
		onProgress(downloaded, total, FFmpegStageInstalling)
	}
	if runtime.GOOS != "windows" {
		_ = os.Chmod(binTmpPath, 0755)
	}

	destPath := filepath.Join(cfg.destDir, ffmpegBinaryName())
	if err := os.Rename(binTmpPath, destPath); err != nil {
		return FFmpegStatus{}, fmt.Errorf("install ffmpeg binary: %w", err)
	}
	committed = true

	ver, _ := ffmpegVersionRunner(ctx, destPath)
	return FFmpegStatus{
		Installed: true,
		Path:      destPath,
		Version:   ver,
		Managed:   isManagedFFmpegPath(destPath),
	}, nil
}

func fetchExpectedFFmpegSHA256(ctx context.Context, client *http.Client, checksumsURL, assetName string) (string, error) {
	cCtx, cancel := context.WithTimeout(ctx, ffmpegChecksumTimeout)
	defer cancel()

	req, err := http.NewRequestWithContext(cCtx, http.MethodGet, checksumsURL, nil)
	if err != nil {
		return "", fmt.Errorf("build checksum request: %w", err)
	}
	req.Header.Set("User-Agent", "MagicDown/"+version.NormalizedVersion())

	resp, err := client.Do(req)
	if err != nil {
		return "", fmt.Errorf("fetch ffmpeg checksum: %w", err)
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusOK {
		return "", fmt.Errorf("fetch ffmpeg checksum returned HTTP %d", resp.StatusCode)
	}

	return parseFFmpegChecksum(io.LimitReader(resp.Body, maxFFmpegChecksumBytes), assetName)
}

// parseFFmpegChecksum supports both multi-entry SHA-256 manifests
// (`<64-hex>  <filename>`, as published by BtbN/FFmpeg-Builds) and single-hash
// `.sha256` files (`<64-hex>`, as published by Gyan.dev).
func parseFFmpegChecksum(r io.Reader, assetName string) (string, error) {
	named := make(map[string]string)
	var standalone []string

	scanner := bufio.NewScanner(r)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		fields := strings.Fields(line)
		hash := strings.ToLower(strings.TrimSpace(fields[0]))
		if len(hash) != 64 {
			continue
		}
		if _, err := hex.DecodeString(hash); err != nil {
			continue
		}
		if len(fields) == 1 {
			standalone = append(standalone, hash)
			continue
		}
		name := strings.TrimPrefix(strings.TrimSpace(fields[1]), "*")
		name = filepath.Base(strings.ReplaceAll(name, "\\", "/"))
		named[strings.ToLower(name)] = hash
	}
	if err := scanner.Err(); err != nil {
		return "", fmt.Errorf("read ffmpeg checksum: %w", err)
	}

	if len(named) > 0 {
		target := strings.ToLower(filepath.Base(strings.ReplaceAll(assetName, "\\", "/")))
		expected, ok := named[target]
		if !ok {
			return "", fmt.Errorf("checksum manifest does not contain an entry for %s", assetName)
		}
		return expected, nil
	}
	if len(standalone) == 1 {
		return standalone[0], nil
	}
	return "", fmt.Errorf("no valid SHA-256 checksum found for %s", assetName)
}

func validateZipEntryPath(name string) ([]string, error) {
	if name == "" || strings.ContainsRune(name, '\x00') {
		return nil, fmt.Errorf("zip archive contains invalid entry path %q", name)
	}
	if strings.HasPrefix(name, "/") || strings.HasPrefix(name, "\\") || filepath.IsAbs(name) {
		return nil, fmt.Errorf("zip slip detected: absolute entry path %q", name)
	}
	// Reject Windows drive letters (e.g. C:\foo or C:foo) on all platforms.
	if len(name) >= 2 && name[1] == ':' && ((name[0] >= 'A' && name[0] <= 'Z') || (name[0] >= 'a' && name[0] <= 'z')) {
		return nil, fmt.Errorf("zip slip detected: drive-prefixed entry path %q", name)
	}
	if filepath.VolumeName(name) != "" {
		return nil, fmt.Errorf("zip slip detected: volume-prefixed entry path %q", name)
	}

	normalized := strings.ReplaceAll(name, "\\", "/")
	rawParts := strings.Split(normalized, "/")
	parts := make([]string, 0, len(rawParts))
	for _, part := range rawParts {
		if part == "" || part == "." {
			continue
		}
		if part == ".." {
			return nil, fmt.Errorf("zip slip detected: path traversal in entry %q", name)
		}
		parts = append(parts, part)
	}
	return parts, nil
}

func extractFFmpegFromZip(ctx context.Context, archivePath, destDir, targetBinName string) (string, error) {
	zr, err := zip.OpenReader(archivePath)
	if err != nil {
		return "", fmt.Errorf("open ffmpeg zip archive: %w", err)
	}
	defer zr.Close()

	var (
		bestMatch     *zip.File
		bestInBinDir  bool
	)

	// Validate every entry in the archive first so any Zip Slip / symlink attack
	// causes the entire archive to be rejected immediately.
	for _, f := range zr.File {
		parts, vErr := validateZipEntryPath(f.Name)
		if vErr != nil {
			return "", vErr
		}
		if f.Mode()&os.ModeSymlink != 0 {
			return "", fmt.Errorf("zip archive contains disallowed symlink entry %q", f.Name)
		}
		if f.FileInfo().IsDir() || len(parts) == 0 {
			continue
		}

		base := parts[len(parts)-1]
		matchesName := base == targetBinName
		if runtime.GOOS == "windows" {
			matchesName = strings.EqualFold(base, targetBinName)
		}
		if !matchesName {
			continue
		}

		inBinDir := len(parts) >= 2 && strings.EqualFold(parts[len(parts)-2], "bin")
		if bestMatch == nil || (inBinDir && !bestInBinDir) {
			bestMatch = f
			bestInBinDir = inBinDir
		}
	}

	if bestMatch == nil {
		return "", fmt.Errorf("ffmpeg archive does not contain %s", targetBinName)
	}
	if bestMatch.UncompressedSize64 > uint64(maxFFmpegBinaryBytes) {
		return "", fmt.Errorf("extracted %s exceeds maximum allowed size (%d bytes)", targetBinName, maxFFmpegBinaryBytes)
	}

	rc, err := bestMatch.Open()
	if err != nil {
		return "", fmt.Errorf("open %s inside archive: %w", bestMatch.Name, err)
	}
	defer rc.Close()

	tmpFile, err := os.CreateTemp(destDir, "ffmpeg-*.tmp")
	if err != nil {
		return "", fmt.Errorf("create ffmpeg temp file: %w", err)
	}
	tmpPath := tmpFile.Name()
	success := false
	defer func() {
		if !success {
			_ = os.Remove(tmpPath)
		}
	}()

	limited := io.LimitReader(rc, maxFFmpegBinaryBytes+1)
	buf := make([]byte, 32*1024)
	var written int64
	for {
		if err := ctx.Err(); err != nil {
			_ = tmpFile.Close()
			return "", err
		}
		n, readErr := limited.Read(buf)
		if n > 0 {
			written += int64(n)
			if written > maxFFmpegBinaryBytes {
				_ = tmpFile.Close()
				return "", fmt.Errorf("extracted %s exceeds maximum allowed size (%d bytes)", targetBinName, maxFFmpegBinaryBytes)
			}
			if _, wErr := tmpFile.Write(buf[:n]); wErr != nil {
				_ = tmpFile.Close()
				return "", fmt.Errorf("write extracted ffmpeg binary: %w", wErr)
			}
		}
		if readErr == io.EOF {
			break
		}
		if readErr != nil {
			_ = tmpFile.Close()
			return "", fmt.Errorf("extract %s from archive: %w", targetBinName, readErr)
		}
	}

	if written == 0 {
		_ = tmpFile.Close()
		return "", fmt.Errorf("extracted %s is empty", targetBinName)
	}
	if err := tmpFile.Sync(); err != nil {
		_ = tmpFile.Close()
		return "", fmt.Errorf("sync extracted ffmpeg binary: %w", err)
	}
	if err := tmpFile.Close(); err != nil {
		return "", fmt.Errorf("close extracted ffmpeg binary: %w", err)
	}

	success = true
	return tmpPath, nil
}
