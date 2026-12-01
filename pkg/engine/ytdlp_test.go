package engine

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func TestValidateYouTubeURL(t *testing.T) {
	tests := []struct {
		raw       string
		wantURL   string
		wantID    string
		wantError bool
	}{
		{"https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s", "https://www.youtube.com/watch?v=dQw4w9WgXcQ", "dQw4w9WgXcQ", false},
		{"https://youtu.be/dQw4w9WgXcQ?si=abc", "https://www.youtube.com/watch?v=dQw4w9WgXcQ", "dQw4w9WgXcQ", false},
		{"https://m.youtube.com/shorts/abcDEF12345", "https://www.youtube.com/shorts/abcDEF12345", "abcDEF12345", false},
		{"https://music.youtube.com/watch?v=jNQXAC9IVRw", "https://www.youtube.com/watch?v=jNQXAC9IVRw", "jNQXAC9IVRw", false},
		{"https://www.youtube.com/live/LiveID_1234", "https://www.youtube.com/watch?v=LiveID_1234", "LiveID_1234", false},
		{"https://evil.example.com/watch?v=dQw4w9WgXcQ", "", "", true},
		{"file:///etc/passwd", "", "", true},
		{"--exec=calc.exe", "", "", true},
		{"https://www.youtube.com/", "", "", true},
	}

	for _, tc := range tests {
		gotURL, gotID, err := ValidateYouTubeURL(tc.raw)
		if tc.wantError {
			if err == nil {
				t.Errorf("ValidateYouTubeURL(%q) expected error, got (%q, %q)", tc.raw, gotURL, gotID)
			}
			continue
		}
		if err != nil {
			t.Errorf("ValidateYouTubeURL(%q) unexpected error: %v", tc.raw, err)
			continue
		}
		if gotURL != tc.wantURL || gotID != tc.wantID {
			t.Errorf("ValidateYouTubeURL(%q) = (%q, %q), want (%q, %q)", tc.raw, gotURL, gotID, tc.wantURL, tc.wantID)
		}
	}
}

func TestValidateYTDLPFormat(t *testing.T) {
	valid := []string{
		"",
		"bestaudio/best",
		"bestvideo[height<=1080][ext=mp4]+bestaudio[ext=m4a]/bestvideo[height<=1080]+bestaudio/best[height<=1080]",
	}
	for _, v := range valid {
		if _, err := ValidateYTDLPFormat(v); err != nil {
			t.Errorf("ValidateYTDLPFormat(%q) unexpected error: %v", v, err)
		}
	}

	invalid := []string{
		"-f best",
		"best; rm -rf /",
		"best & calc",
		"best $(whoami)",
		"best video",
	}
	for _, v := range invalid {
		if _, err := ValidateYTDLPFormat(v); err == nil {
			t.Errorf("ValidateYTDLPFormat(%q) expected error, got nil", v)
		}
	}
}

func TestParseYTDLPInfoJSONAndResolveCache(t *testing.T) {
	ClearYouTubeResolveCache()
	origLocator := ytdlpLocator
	origRunner := ytdlpJSONRunner
	t.Cleanup(func() {
		ytdlpLocator = origLocator
		ytdlpJSONRunner = origRunner
		ClearYouTubeResolveCache()
	})

	sampleJSON := []byte(`{
		"id": "aqz-KE-bpKQ",
		"title": "Big Buck Bunny 60fps 4K",
		"thumbnail": "https://i.ytimg.com/vi/aqz-KE-bpKQ/maxresdefault.jpg",
		"duration": 634.5,
		"is_live": false,
		"formats": [
			{"format_id":"251","ext":"webm","vcodec":"none","acodec":"opus","abr":160,"filesize":12000000},
			{"format_id":"140","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","abr":128,"filesize":10000000},
			{"format_id":"315","ext":"webm","width":3840,"height":2160,"fps":60,"vcodec":"vp9","acodec":"none","tbr":18000,"filesize":500000000},
			{"format_id":"137","ext":"mp4","width":1920,"height":1080,"fps":30,"vcodec":"avc1.640028","acodec":"none","tbr":4000,"filesize":100000000},
			{"format_id":"299","ext":"mp4","width":1920,"height":1080,"fps":60,"vcodec":"avc1.64002a","acodec":"none","tbr":5500,"filesize":140000000},
			{"format_id":"18","ext":"mp4","width":640,"height":360,"fps":30,"vcodec":"avc1.42001E","acodec":"mp4a.40.2","tbr":600,"filesize":20000000},
			{"format_id":"sb0","ext":"mhtml","width":160,"height":90,"vcodec":"none","acodec":"none"}
		]
	}`)

	var calls atomic.Int32
	ytdlpLocator = func() (string, error) { return "mock-yt-dlp", nil }
	ytdlpJSONRunner = func(ctx context.Context, path string, args []string) ([]byte, error) {
		calls.Add(1)
		if path != "mock-yt-dlp" {
			t.Errorf("unexpected binary path: %s", path)
		}
		if len(args) < 2 || args[len(args)-2] != "--" {
			t.Errorf("expected '--' separator before URL in args: %v", args)
		}
		return sampleJSON, nil
	}

	res1, err := ResolveYouTube(context.Background(), "https://www.youtube.com/watch?v=aqz-KE-bpKQ")
	if err != nil {
		t.Fatalf("ResolveYouTube failed: %v", err)
	}
	if res1.VideoID != "aqz-KE-bpKQ" || res1.Title != "Big Buck Bunny 60fps 4K" {
		t.Fatalf("unexpected metadata: %+v", res1)
	}
	if len(res1.Variants) != 3 {
		t.Fatalf("expected 3 deduplicated heights (2160p60, 1080p60, 360p), got %d: %+v", len(res1.Variants), res1.Variants)
	}
	if res1.Variants[0].Quality != "2160p60" || res1.Variants[1].Quality != "1080p60" || res1.Variants[2].Quality != "360p" {
		t.Errorf("unexpected quality order: %q, %q, %q", res1.Variants[0].Quality, res1.Variants[1].Quality, res1.Variants[2].Quality)
	}
	if res1.Variants[1].Size != 152000000 { // 140MB video + 12MB best audio
		t.Errorf("expected muxed size 152000000, got %d", res1.Variants[1].Size)
	}
	if len(res1.MP3Variants) != 3 {
		t.Fatalf("expected 3 MP3 variants, got %d", len(res1.MP3Variants))
	}

	// Second call should hit cache without invoking yt-dlp again.
	res2, err := ResolveYouTube(context.Background(), "https://youtu.be/aqz-KE-bpKQ")
	if err != nil {
		t.Fatalf("second ResolveYouTube failed: %v", err)
	}
	if calls.Load() != 1 {
		t.Errorf("expected 1 yt-dlp call due to cache, got %d", calls.Load())
	}
	if res2.VideoID != res1.VideoID {
		t.Errorf("cached videoId mismatch")
	}

	// Missing yt-dlp returns sentinel error.
	ClearYouTubeResolveCache()
	ytdlpLocator = func() (string, error) { return "", ErrYTDLPNotFound }
	_, err = ResolveYouTube(context.Background(), "https://www.youtube.com/watch?v=aqz-KE-bpKQ")
	if !IsYTDLPMissingError(err) {
		t.Errorf("expected IsYTDLPMissingError(err) == true, got %v", err)
	}
}

func TestParseYTDLPProgressLine(t *testing.T) {
	ev, ok := parseYTDLPProgressLine("MAGICDOWN_PROGRESS:5242880|10485760|NA|1048576.5|5")
	if !ok {
		t.Fatal("expected progress line to parse")
	}
	if ev.Downloaded != 5242880 || ev.Total != 10485760 || ev.Speed != 1048576 || ev.ETA != 5 || ev.Muxing {
		t.Errorf("unexpected progress event: %+v", ev)
	}

	evMux, ok := parseYTDLPProgressLine(`[Merger] Merging formats into "output.mp4"`)
	if !ok || !evMux.Muxing {
		t.Errorf("expected Merger line to set Muxing=true, got %+v (ok=%v)", evMux, ok)
	}
}

func TestTaskRunYTDLPDownloadAndCancel(t *testing.T) {
	origYtdlp := ytdlpLocator
	origFFmpeg := ffmpegLocator
	origDownload := ytdlpDownloadRunner
	t.Cleanup(func() {
		ytdlpLocator = origYtdlp
		ffmpegLocator = origFFmpeg
		ytdlpDownloadRunner = origDownload
	})

	ytdlpLocator = func() (string, error) { return "mock-yt-dlp", nil }
	ffmpegLocator = func() (string, error) { return filepath.Join(t.TempDir(), "ffmpeg.exe"), nil }

	tmpDir := t.TempDir()
	savePath := filepath.Join(tmpDir, "demo.mp4")

	ytdlpDownloadRunner = func(ctx context.Context, path string, args []string, onLine func(string)) error {
		onLine("MAGICDOWN_PROGRESS:1024|2048|NA|512|2")
		onLine("[Merger] Merging formats into output.mp4")
		// Locate -o template and write a mock output file
		for i := 0; i < len(args)-1; i++ {
			if args[i] == "-o" {
				outFile := strings.ReplaceAll(args[i+1], "%(ext)s", "mp4")
				return os.WriteFile(outFile, []byte("mock-mp4-content-12345"), 0644)
			}
		}
		return nil
	}

	task := &Task{
		ID:          "yt-test-1",
		URL:         "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
		Filename:    "demo.mp4",
		SavePath:    savePath,
		PartPath:    savePath + ".magicpart",
		YTDLPFormat: "bestvideo[height<=1080]+bestaudio/best",
		Status:      StatusQueued,
	}

	var sawMuxing atomic.Bool
	if err := task.Start(context.Background(), nil, func(up *Task) {
		if up.GetStatus() == StatusMuxing {
			sawMuxing.Store(true)
		}
	}); err != nil {
		t.Fatalf("task.Start failed: %v", err)
	}
	if task.GetStatus() != StatusCompleted {
		t.Fatalf("expected StatusCompleted, got %s (err=%s)", task.GetStatus(), task.ErrorMessage)
	}
	if !sawMuxing.Load() {
		t.Errorf("expected StatusMuxing callback during merger phase")
	}
	data, err := os.ReadFile(savePath)
	if err != nil || string(data) != "mock-mp4-content-12345" {
		t.Fatalf("expected finalized output file, got err=%v data=%q", err, string(data))
	}
	if _, err := os.Stat(task.PartPath + ".ytdlp_tmp"); !os.IsNotExist(err) {
		t.Errorf("expected temporary yt-dlp directory to be cleaned up")
	}

	// Verify cancellation cleans up temp dir and preserves StatusCancelled
	ctx, cancel := context.WithCancel(context.Background())
	ytdlpDownloadRunner = func(runCtx context.Context, path string, args []string, onLine func(string)) error {
		cancel()
		<-runCtx.Done()
		return runCtx.Err()
	}
	cancelSave := filepath.Join(tmpDir, "cancelled.mp4")
	cancelTask := &Task{
		ID:          "yt-test-cancel",
		URL:         "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
		Filename:    "cancelled.mp4",
		SavePath:    cancelSave,
		PartPath:    cancelSave + ".magicpart",
		YTDLPFormat: "bestvideo[height<=720]+bestaudio/best",
		Status:      StatusQueued,
	}
	_ = cancelTask.Start(ctx, nil, nil)
	if cancelTask.GetStatus() != StatusCancelled {
		t.Errorf("expected StatusCancelled, got %s", cancelTask.GetStatus())
	}
	if _, err := os.Stat(cancelTask.PartPath + ".ytdlp_tmp"); !os.IsNotExist(err) {
		t.Errorf("expected cancelled temp directory to be cleaned up")
	}
	_ = time.Now()
}

func TestMultiSiteDetectionAndNativeParserPreservation(t *testing.T) {
	ytdlpSites := []string{
		"https://www.youtube.com/watch?v=dQw4w9WgXcQ",
		"https://www.tiktok.com/@creator/video/7312345678901234567",
		"https://www.instagram.com/reel/C1234567890/",
		"https://www.twitch.tv/videos/2100000000",
		"https://vimeo.com/76979871",
		"https://www.dailymotion.com/video/x8abcde",
		"https://soundcloud.com/artist/track-name",
	}
	for _, u := range ytdlpSites {
		if !IsLikelyYTDLPSiteURL(u) {
			t.Errorf("expected IsLikelyYTDLPSiteURL(%q) = true", u)
		}
		if IsNativeParserHost(u) {
			t.Errorf("expected IsNativeParserHost(%q) = false", u)
		}
		if _, _, err := ValidateYTDLPURL(u); err != nil {
			t.Errorf("ValidateYTDLPURL(%q) unexpected error: %v", u, err)
		}
	}

	// Native-parser sites must NOT be hijacked by yt-dlp auto-detection
	nativeSites := []string{
		"https://www.bilibili.com/video/BV1xx411c7mD",
		"https://weibo.com/tv/show/1034:4900000000000000",
		"https://www.douyin.com/video/7200000000000000000",
		"https://x.com/user/status/1234567890123456789",
		"https://twitter.com/user/status/1234567890123456789",
		"https://www.facebook.com/watch/?v=1234567890",
	}
	for _, u := range nativeSites {
		if !IsNativeParserHost(u) {
			t.Errorf("expected IsNativeParserHost(%q) = true", u)
		}
		if IsLikelyYTDLPSiteURL(u) {
			t.Errorf("expected IsLikelyYTDLPSiteURL(%q) = false to preserve native parser", u)
		}
	}

	// Direct files must NOT be classified as yt-dlp pages
	directFiles := []string{
		"https://vimeo.com/download/clip.mp4",
		"https://cdn.tiktok.com/assets/video.mp4",
		"https://example.com/archive.zip",
	}
	for _, u := range directFiles {
		if IsLikelyYTDLPSiteURL(u) {
			t.Errorf("expected direct file %q not to be classified as yt-dlp page", u)
		}
	}
}

func TestValidateSubtitleLangs(t *testing.T) {
	for _, okVal := range []string{"", "vi,en", "en-US,vi", "zh-Hans,en", "all"} {
		if _, err := ValidateSubtitleLangs(okVal); err != nil {
			t.Errorf("ValidateSubtitleLangs(%q) unexpected error: %v", okVal, err)
		}
	}
	for _, badVal := range []string{"--exec", "vi; rm -rf /", "vi en", "en$(whoami)"} {
		if _, err := ValidateSubtitleLangs(badVal); err == nil {
			t.Errorf("ValidateSubtitleLangs(%q) expected error, got nil", badVal)
		}
	}
}

func TestResolveMedia_MultiSiteAndPlaylistCap(t *testing.T) {
	ClearYouTubeResolveCache()
	origLocator := ytdlpLocator
	origRunner := ytdlpJSONRunner
	t.Cleanup(func() {
		ytdlpLocator = origLocator
		ytdlpJSONRunner = origRunner
		ClearYouTubeResolveCache()
	})
	ytdlpLocator = func() (string, error) { return "mock-yt-dlp", nil }

	// 1. Multi-site single video (Vimeo) with subtitles
	vimeoJSON := []byte(`{
		"id": "76979871",
		"title": "The New Vimeo Player",
		"extractor": "vimeo",
		"extractor_key": "Vimeo",
		"duration": 62,
		"thumbnail": "https://i.vimeocdn.com/video/123.jpg",
		"subtitles": {"en": [{"ext": "vtt"}], "vi": [{"ext": "srt"}]},
		"automatic_captions": {"ja": [{"ext": "vtt"}]},
		"formats": [
			{"format_id":"hls-1080","ext":"mp4","width":1920,"height":1080,"fps":30,"vcodec":"avc1","acodec":"mp4a","tbr":4500,"filesize":35000000},
			{"format_id":"hls-720","ext":"mp4","width":1280,"height":720,"fps":30,"vcodec":"avc1","acodec":"mp4a","tbr":2200,"filesize":18000000}
		]
	}`)
	var seenArgs []string
	ytdlpJSONRunner = func(ctx context.Context, path string, args []string) ([]byte, error) {
		seenArgs = append([]string(nil), args...)
		return vimeoJSON, nil
	}

	res, err := ResolveMedia(context.Background(), "https://vimeo.com/76979871")
	if err != nil {
		t.Fatalf("ResolveMedia(vimeo) failed: %v", err)
	}
	if res.IsPlaylist {
		t.Fatalf("expected single video, got playlist")
	}
	if res.Extractor != "Vimeo" || res.Title != "The New Vimeo Player" {
		t.Fatalf("unexpected vimeo metadata: %+v", res)
	}
	if !res.HasSubtitles || len(res.SubtitleLangs) != 3 {
		t.Fatalf("expected 3 subtitle langs (en, ja, vi), got has=%v langs=%v", res.HasSubtitles, res.SubtitleLangs)
	}
	if len(res.Variants) != 2 || res.Variants[0].Source != "vimeo" {
		t.Fatalf("unexpected vimeo variants: %+v", res.Variants)
	}
	if !strings.Contains(strings.Join(seenArgs, " "), "--flat-playlist") {
		t.Errorf("expected --flat-playlist in ResolveMedia args: %v", seenArgs)
	}

	// 2. Playlist with > MaxPlaylistEntries (65 items) -> truncated safely to 50
	entries := make([]map[string]any, 0, 65)
	for i := 1; i <= 65; i++ {
		entries = append(entries, map[string]any{
			"id":       fmt.Sprintf("vid%08d", i),
			"title":    fmt.Sprintf("Track %d", i),
			"duration": 180 + i,
		})
	}
	playlistPayload, _ := json.Marshal(map[string]any{
		"_type":         "playlist",
		"id":            "PL123456",
		"title":         "Chill Coding Mix",
		"extractor":     "youtube:tab",
		"extractor_key": "YoutubeTab",
		"entries":       entries,
	})
	ytdlpJSONRunner = func(ctx context.Context, path string, args []string) ([]byte, error) {
		return playlistPayload, nil
	}

	plRes, err := ResolveMedia(context.Background(), "https://www.youtube.com/playlist?list=PL123456")
	if err != nil {
		t.Fatalf("ResolveMedia(playlist) failed: %v", err)
	}
	if !plRes.IsPlaylist || !plRes.Truncated || plRes.TotalEntries != 65 || len(plRes.Entries) != MaxPlaylistEntries {
		t.Fatalf("unexpected playlist result: isPlaylist=%v truncated=%v total=%d len=%d",
			plRes.IsPlaylist, plRes.Truncated, plRes.TotalEntries, len(plRes.Entries))
	}
	if plRes.Entries[0].URL != "https://www.youtube.com/watch?v=vid00000001" {
		t.Errorf("expected YouTube entry URL to be synthesized from ID, got %q", plRes.Entries[0].URL)
	}
}

func TestRunYTDLPDownload_MultiSiteWithSubtitles(t *testing.T) {
	origLocator := ytdlpLocator
	origRunner := ytdlpDownloadRunner
	origFFmpeg := ffmpegLocator
	t.Cleanup(func() {
		ytdlpLocator = origLocator
		ytdlpDownloadRunner = origRunner
		ffmpegLocator = origFFmpeg
	})

	tmpDir := t.TempDir()
	managedBinDir := filepath.Join(tmpDir, "MagicDown", "bin")
	if err := os.MkdirAll(managedBinDir, 0755); err != nil {
		t.Fatalf("mkdir managed bin: %v", err)
	}
	managedFFmpeg := filepath.Join(managedBinDir, ffmpegBinaryName())
	if err := os.WriteFile(managedFFmpeg, []byte("mock-ffmpeg-bin"), 0644); err != nil {
		t.Fatalf("write mock managed ffmpeg: %v", err)
	}
	t.Setenv("LOCALAPPDATA", tmpDir)
	t.Setenv("XDG_DATA_HOME", tmpDir)
	ytdlpLocator = func() (string, error) { return "mock-yt-dlp", nil }
	ffmpegLocator = findFFmpegDefault

	var capturedArgs []string
	ytdlpDownloadRunner = func(ctx context.Context, path string, args []string, onLine func(string)) error {
		capturedArgs = append([]string(nil), args...)
		outIdx := -1
		for i, a := range args {
			if a == "-o" && i+1 < len(args) {
				outIdx = i + 1
				break
			}
		}
		if outIdx < 0 {
			t.Fatalf("missing -o in args: %v", args)
		}
		tmpDir := filepath.Dir(args[outIdx])
		if err := os.WriteFile(filepath.Join(tmpDir, "output.mp4"), []byte("tiktok-video-bytes"), 0644); err != nil {
			return err
		}
		if err := os.WriteFile(filepath.Join(tmpDir, "output.vi.srt"), []byte("1\n00:00:00,000 --> 00:00:02,000\nXin chao\n"), 0644); err != nil {
			return err
		}
		return nil
	}

	savePath := filepath.Join(tmpDir, "tiktok_clip.mp4")
	task := &Task{
		ID:                "ytdlp-sub-1",
		URL:               "https://www.tiktok.com/@creator/video/7312345678901234567",
		Filename:          "tiktok_clip.mp4",
		SavePath:          savePath,
		PartPath:          savePath + ".magicpart",
		YTDLPFormat:       DefaultYTDLPFormat,
		DownloadSubtitles: true,
		SubtitleLangs:     "vi,en",
		Status:            StatusQueued,
	}

	if err := task.Start(context.Background(), nil, nil); err != nil {
		t.Fatalf("task.Start failed: %v", err)
	}
	if task.GetStatus() != StatusCompleted {
		t.Fatalf("expected StatusCompleted, got %s (err=%s)", task.GetStatus(), task.ErrorMessage)
	}

	joined := strings.Join(capturedArgs, " ")
	for _, want := range []string{"--write-subs", "--write-auto-subs", "--sub-langs vi,en", "--sub-format srt/vtt/best"} {
		if !strings.Contains(joined, want) {
			t.Errorf("expected %q in yt-dlp args, got: %s", want, joined)
		}
	}
	foundFFmpegLoc := false
	for i := 0; i < len(capturedArgs)-1; i++ {
		if capturedArgs[i] == "--ffmpeg-location" {
			foundFFmpegLoc = true
			if capturedArgs[i+1] != managedBinDir {
				t.Errorf("expected --ffmpeg-location %q, got %q", managedBinDir, capturedArgs[i+1])
			}
			break
		}
	}
	if !foundFFmpegLoc {
		t.Errorf("expected --ffmpeg-location in yt-dlp args, got: %v", capturedArgs)
	}

	// Verify both video and sidecar subtitle were moved alongside savePath
	if _, err := os.Stat(savePath); err != nil {
		t.Fatalf("expected video output at %s: %v", savePath, err)
	}
	subPath := filepath.Join(tmpDir, "tiktok_clip.vi.srt")
	subBytes, err := os.ReadFile(subPath)
	if err != nil || !strings.Contains(string(subBytes), "Xin chao") {
		t.Fatalf("expected sidecar subtitle at %s, err=%v content=%q", subPath, err, string(subBytes))
	}
}
