package gui

import (
	"errors"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/egoist/mygo/ui"

	"magicdown/pkg/engine"
	"magicdown/pkg/i18n"
	"magicdown/pkg/ipc"
)

type mockToastWindowController struct {
	mu           sync.Mutex
	bounds       ToastRect
	setBoundsCnt int
	showInactive int
	hidden       int
	invalidated  int
	visible      bool
}

func (m *mockToastWindowController) SetBounds(r ToastRect) {
	m.mu.Lock()
	m.bounds = r
	m.setBoundsCnt++
	m.mu.Unlock()
}
func (m *mockToastWindowController) ShowInactive() {
	m.mu.Lock()
	m.visible = true
	m.showInactive++
	m.mu.Unlock()
}
func (m *mockToastWindowController) Hide() {
	m.mu.Lock()
	m.visible = false
	m.hidden++
	m.mu.Unlock()
}
func (m *mockToastWindowController) IsVisible() bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.visible
}
func (m *mockToastWindowController) Invalidate() {
	m.mu.Lock()
	m.invalidated++
	m.mu.Unlock()
}

type mockDispatchToastController struct {
	mu             sync.Mutex
	bounds         ToastRect
	updateCalls    atomic.Int32
	showInactive   atomic.Int32
	hidden         atomic.Int32
	invalidated    atomic.Int32
	visible        atomic.Bool
	topmostHistory []bool
	queue          []func()
	updateSignal   chan struct{}
}

func (m *mockDispatchToastController) SetBounds(r ToastRect) {
	m.mu.Lock()
	m.bounds = r
	m.mu.Unlock()
}
func (m *mockDispatchToastController) ShowInactive() {
	m.visible.Store(true)
	m.showInactive.Add(1)
}
func (m *mockDispatchToastController) Hide() {
	m.visible.Store(false)
	m.hidden.Add(1)
}
func (m *mockDispatchToastController) IsVisible() bool { return m.visible.Load() }
func (m *mockDispatchToastController) Invalidate()     { m.invalidated.Add(1) }
func (m *mockDispatchToastController) SetAlwaysOnTop(v bool) {
	m.mu.Lock()
	m.topmostHistory = append(m.topmostHistory, v)
	m.mu.Unlock()
}
func (m *mockDispatchToastController) getTopmostHistory() []bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	out := make([]bool, len(m.topmostHistory))
	copy(out, m.topmostHistory)
	return out
}
func (m *mockDispatchToastController) Update(fn func()) {
	m.updateCalls.Add(1)
	m.mu.Lock()
	m.queue = append(m.queue, fn)
	sig := m.updateSignal
	m.mu.Unlock()
	if sig != nil {
		select {
		case sig <- struct{}{}:
		default:
		}
	}
}
func (m *mockDispatchToastController) drainOnUIThread() {
	for {
		m.mu.Lock()
		if len(m.queue) == 0 {
			m.mu.Unlock()
			return
		}
		items := m.queue
		m.queue = nil
		m.mu.Unlock()
		for _, fn := range items {
			fn()
		}
	}
}

func TestComputeBottomRightBounds(t *testing.T) {
	tests := []struct {
		name     string
		workArea ToastRect
		w, h, m  int
		want     ToastRect
	}{
		{
			name:     "standard 1080p with bottom taskbar",
			workArea: ToastRect{X: 0, Y: 0, Width: 1920, Height: 1040},
			w:        520, h: 200, m: 16,
			want: ToastRect{X: 1384, Y: 824, Width: 520, Height: 200},
		},
		{
			name:     "secondary monitor with positive offset",
			workArea: ToastRect{X: 1920, Y: 40, Width: 1440, Height: 820},
			w:        460, h: 286, m: 16,
			want: ToastRect{X: 2884, Y: 558, Width: 460, Height: 286},
		},
		{
			name:     "left-of-primary monitor with negative X",
			workArea: ToastRect{X: -1280, Y: 0, Width: 1280, Height: 680},
			w:        520, h: 200, m: 16,
			want: ToastRect{X: -536, Y: 464, Width: 520, Height: 200},
		},
		{
			name:     "small high-DPI work area clamps popup inside bounds",
			workArea: ToastRect{X: 0, Y: 0, Width: 480, Height: 240},
			w:        520, h: 300, m: 16,
			want: ToastRect{X: 16, Y: 16, Width: 448, Height: 208},
		},
		{
			name:     "empty work area uses safe fallback",
			workArea: ToastRect{},
			w:        520, h: 200, m: 16,
			want: ToastRect{X: 744, Y: 504, Width: 520, Height: 200},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got := computeBottomRightBounds(tc.workArea, tc.w, tc.h, tc.m)
			if got != tc.want {
				t.Fatalf("computeBottomRightBounds(%+v, %d, %d, %d) = %+v, want %+v",
					tc.workArea, tc.w, tc.h, tc.m, got, tc.want)
			}
		})
	}
}

func TestDuplicateIncomingDownloadShowsToastWithoutWakingMainWindow(t *testing.T) {
	tempDir := t.TempDir()
	eng, err := engine.NewEngine(engine.Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
		OnboardingCompleted:    true,
	})
	if err != nil {
		t.Fatalf("NewEngine failed: %v", err)
	}
	defer eng.Close()

	app := NewApp(eng, nil)
	mainWin := &mockWindowController{hwnd: 0xBEEF, visible: true}
	toastWin := &mockToastWindowController{}
	app.SetWindowController(mainWin)
	app.SetToastWindowController(toastWin)
	app.SetToastWorkAreaProvider(func() ToastRect {
		return ToastRect{X: 0, Y: 0, Width: 1920, Height: 1040}
	})
	var fgCalls int
	app.bringToForegroundFn = func(uintptr) bool {
		fgCalls++
		return true
	}
	var revealedPath string
	app.revealTaskFn = func(task *engine.Task) {
		revealedPath = task.SavePath
	}

	// Seed a genuinely completed download on disk via local test HTTP server.
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/pdf")
		_, _ = w.Write([]byte("pdf-bytes"))
	}))
	defer srv.Close()

	completedTask, err := eng.AddTask(engine.AddTaskRequest{
		URL:       srv.URL + "/files/report.pdf?token=old",
		Filename:  "report.pdf",
		SaveDir:   tempDir,
		AutoStart: true,
	})
	if err != nil {
		t.Fatalf("AddTask failed: %v", err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if fresh, err := eng.GetTask(completedTask.ID); err == nil && fresh.Status == engine.StatusCompleted {
			completedTask = fresh
			break
		}
		time.Sleep(15 * time.Millisecond)
	}
	if completedTask.Status != engine.StatusCompleted {
		t.Fatalf("expected seeded task to complete, got status=%s", completedTask.Status)
	}

	// Hide main window to tray.
	app.HideToTray()
	if !app.IsInTray() || mainWin.visible {
		t.Fatalf("expected main window hidden in tray")
	}

	// Trigger duplicate incoming download from browser extension.
	app.EnqueueIncomingDownload(ipc.AddDownloadRequest{
		URL:         srv.URL + "/files/report.pdf?token=new",
		Filename:    "report.pdf",
		SaveDir:     tempDir,
		StartPaused: true,
	})

	// Main window MUST stay in tray and never be brought to foreground.
	if !app.IsInTray() || mainWin.shown != 0 || mainWin.restored != 0 || mainWin.focused != 0 || fgCalls != 0 {
		t.Fatalf("expected main window to stay hidden, got inTray=%v shown=%d restored=%d focused=%d fg=%d",
			app.IsInTray(), mainWin.shown, mainWin.restored, mainWin.focused, fgCalls)
	}
	if !toastWin.IsVisible() || toastWin.showInactive != 1 || app.toastKind != toastKindDuplicate {
		t.Fatalf("expected duplicate toast shown via ShowInactive, visible=%v showInactive=%d kind=%v",
			toastWin.IsVisible(), toastWin.showInactive, app.toastKind)
	}
	wantBounds := ToastRect{X: 1920 - toastDuplicateWidth - ToastMargin, Y: 1040 - toastDuplicateHeight - ToastMargin, Width: toastDuplicateWidth, Height: toastDuplicateHeight}
	if toastWin.bounds != wantBounds {
		t.Fatalf("toast bounds = %+v, want %+v", toastWin.bounds, wantBounds)
	}

	// Render duplicate toast in Dark/Light and EN/VI modes without error.
	prevLang := i18n.CurrentLang()
	defer i18n.SetLang(prevLang)
	for _, lang := range []i18n.Lang{i18n.LangVI, i18n.LangEN} {
		i18n.SetLang(lang)
		for _, dark := range []bool{true, false} {
			app.darkMode = dark
			tester := ui.NewTester(app.ToastView, toastWin.bounds.Width, toastWin.bounds.Height)
			tester.SetScale(1)
			tester.Frame()
		}
	}

	// Action 1: Open Existing File on completed task -> reveals file, closes toast, does NOT wake main window.
	app.resolveToastDuplicateFocusOrOpen()
	if toastWin.IsVisible() || app.toastKind != toastKindNone {
		t.Fatalf("expected toast hidden after Open Existing File")
	}
	if revealedPath != completedTask.SavePath {
		t.Fatalf("expected revealFileFn(%q), got %q", completedTask.SavePath, revealedPath)
	}
	if !app.IsInTray() || mainWin.shown != 0 {
		t.Fatalf("expected main window to stay in tray after opening existing file")
	}

	// Action 2: Cancel / Dismiss -> closes toast without waking main window.
	app.EnqueueIncomingDownload(ipc.AddDownloadRequest{
		URL:         srv.URL + "/files/report.pdf?token=cancel",
		Filename:    "report.pdf",
		SaveDir:     tempDir,
		StartPaused: true,
	})
	if app.toastKind != toastKindDuplicate {
		t.Fatalf("expected duplicate toast to reopen")
	}
	app.DismissToast()
	if toastWin.IsVisible() || !app.IsInTray() || mainWin.shown != 0 {
		t.Fatalf("expected cancel to hide toast and keep main window in tray")
	}

	// Action 3: Download as Copy -> adds new task, closes toast, does NOT wake main window.
	app.EnqueueIncomingDownload(ipc.AddDownloadRequest{
		URL:         srv.URL + "/files/report.pdf?token=copy",
		Filename:    "report.pdf",
		SaveDir:     tempDir,
		StartPaused: true,
	})
	app.resolveToastDuplicateDownloadCopy()
	if toastWin.IsVisible() || !app.IsInTray() || mainWin.shown != 0 {
		t.Fatalf("expected Download as Copy to hide toast and keep main window in tray")
	}
	if got := len(eng.GetTasks()); got != 2 {
		t.Fatalf("expected 2 tasks after Download as Copy, got %d", got)
	}

	// Action 4: Overwrite / Re-download -> replaces original task, closes toast, does NOT wake main window.
	app.EnqueueIncomingDownload(ipc.AddDownloadRequest{
		URL:         srv.URL + "/files/report.pdf?token=overwrite",
		Filename:    "report.pdf",
		SaveDir:     tempDir,
		StartPaused: true,
	})
	app.resolveToastDuplicateOverwrite()
	if toastWin.IsVisible() || !app.IsInTray() || mainWin.shown != 0 {
		t.Fatalf("expected Overwrite to hide toast and keep main window in tray")
	}
	if _, err := eng.GetTask(completedTask.ID); err == nil {
		t.Fatalf("expected original task %q to be deleted on overwrite", completedTask.ID)
	}

	// Action 5: Focus Existing Task on non-completed task -> explicitly wakes main window.
	remaining := eng.GetTasks()
	if len(remaining) == 0 {
		t.Fatalf("expected at least one remaining task")
	}
	app.EnqueueIncomingDownload(ipc.AddDownloadRequest{
		URL:         remaining[0].URL,
		Filename:    remaining[0].Filename,
		SaveDir:     tempDir,
		StartPaused: true,
	})
	app.resolveToastDuplicateFocusOrOpen()
	if toastWin.IsVisible() {
		t.Fatalf("expected toast hidden after Focus Existing Task")
	}
	if app.IsInTray() || mainWin.shown != 1 || app.selectedTaskID != remaining[0].ID {
		t.Fatalf("expected Focus Existing Task on incomplete task to wake main window and select task")
	}
}

func TestIncomingNewDownloadShowsToastAndAdvancesQueueWithoutWakingMainWindow(t *testing.T) {
	tempDir := t.TempDir()
	eng, err := engine.NewEngine(engine.Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
		OnboardingCompleted:    true,
	})
	if err != nil {
		t.Fatalf("NewEngine failed: %v", err)
	}
	defer eng.Close()

	app := NewApp(eng, nil)
	mainWin := &mockWindowController{visible: true}
	toastWin := &mockToastWindowController{}
	app.SetWindowController(mainWin)
	app.SetToastWindowController(toastWin)
	app.SetToastWorkAreaProvider(func() ToastRect {
		return ToastRect{X: 0, Y: 0, Width: 1920, Height: 1040}
	})
	app.HideToTray()

	// Enqueue two distinct downloads while in tray.
	app.EnqueueIncomingDownload(ipc.AddDownloadRequest{
		URL:        "https://example.com/first.zip",
		Filename:   "first.zip",
		SaveDir:    tempDir,
		TotalBytes: 12 * 1024 * 1024,
	})
	app.EnqueueIncomingDownload(ipc.AddDownloadRequest{
		URL:      "https://example.com/second.zip",
		Filename: "second.zip",
		SaveDir:  tempDir,
	})

	if !app.IsInTray() || mainWin.shown != 0 {
		t.Fatalf("expected main window to stay hidden in tray")
	}
	if app.toastKind != toastKindIncoming || app.toastIncoming == nil || app.toastIncoming.filename != "first.zip" {
		t.Fatalf("expected incoming toast for first.zip, got kind=%v incoming=%+v", app.toastKind, app.toastIncoming)
	}
	if app.pendingIncomingCount() != 1 {
		t.Fatalf("expected 1 queued download waiting, got %d", app.pendingIncomingCount())
	}

	tester := ui.NewTester(app.ToastView, toastWin.bounds.Width, toastWin.bounds.Height)
	tester.SetScale(1)
	tester.Frame()

	// Confirm first download (Download Later) -> adds task and advances toast to second.zip.
	app.submitToastIncomingDownload(false)
	if !toastWin.IsVisible() || app.toastKind != toastKindIncoming || app.toastIncoming == nil || app.toastIncoming.filename != "second.zip" {
		t.Fatalf("expected toast to advance to second.zip, got visible=%v kind=%v incoming=%+v",
			toastWin.IsVisible(), app.toastKind, app.toastIncoming)
	}
	if !app.IsInTray() || mainWin.shown != 0 {
		t.Fatalf("expected main window to remain in tray after confirming toast download")
	}

	// Dismiss second download -> toast hides cleanly.
	app.DismissToast()
	if toastWin.IsVisible() || app.toastKind != toastKindNone {
		t.Fatalf("expected toast hidden after queue drained")
	}
	tasks := eng.GetTasks()
	if len(tasks) != 1 || !strings.Contains(tasks[0].Filename, "first.zip") {
		t.Fatalf("expected only first.zip added, got %+v", tasks)
	}
}

func TestToastIncomingSubmittingDuplicateTransitionsToDuplicateToast(t *testing.T) {
	tempDir := t.TempDir()
	eng, err := engine.NewEngine(engine.Config{
		MaxConcurrentDownloads: 2,
		DefaultSegments:        4,
		DownloadDir:            tempDir,
		StateFilePath:          filepath.Join(tempDir, "state.json"),
		OnboardingCompleted:    true,
	})
	if err != nil {
		t.Fatalf("NewEngine failed: %v", err)
	}
	defer eng.Close()

	orig, err := eng.AddTask(engine.AddTaskRequest{
		URL:         "https://example.com/archive.zip",
		Filename:    "archive.zip",
		SaveDir:     tempDir,
		StartPaused: true,
	})
	if err != nil {
		t.Fatalf("AddTask failed: %v", err)
	}

	app := NewApp(eng, nil)
	mainWin := &mockWindowController{visible: true}
	toastWin := &mockToastWindowController{}
	app.SetWindowController(mainWin)
	app.SetToastWindowController(toastWin)
	app.HideToTray()

	// Start with a non-duplicate URL, then user renames filename to collide with archive.zip.
	app.EnqueueIncomingDownload(ipc.AddDownloadRequest{
		URL:      "https://example.com/other.zip",
		Filename: "other.zip",
		SaveDir:  tempDir,
	})
	if app.toastKind != toastKindIncoming || app.toastIncoming == nil {
		t.Fatalf("expected incoming toast")
	}
	app.toastIncoming.filename = "archive.zip"
	app.toastIncoming.lastAutoTarget = "archive.zip|https://example.com/other.zip"
	app.submitToastIncomingDownload(false)

	if app.toastKind != toastKindDuplicate || app.toastDupTask == nil || app.toastDupTask.ID != orig.ID {
		t.Fatalf("expected transition to duplicate toast for %q, got kind=%v dup=%v", orig.ID, app.toastKind, app.toastDupTask)
	}
	if !app.IsInTray() || mainWin.shown != 0 {
		t.Fatalf("expected main window to stay hidden in tray on duplicate transition")
	}
}

func TestToastDispatchToUIThreadRaceFree(t *testing.T) {
	tempDir := t.TempDir()
	eng, err := engine.NewEngine(engine.DefaultConfig(tempDir, filepath.Join(tempDir, "state.json")))
	if err != nil {
		t.Fatalf("NewEngine failed: %v", err)
	}
	defer eng.Close()

	app := NewApp(eng, nil)
	mainWin := &mockDispatchWindowController{hwnd: 0xCAFE}
	toastWin := &mockDispatchToastController{}
	app.SetWindowController(mainWin)
	app.SetToastWindowController(toastWin)
	app.HideToTray()

	var wg sync.WaitGroup
	wg.Add(2)
	go func() {
		defer wg.Done()
		for i := 0; i < 10; i++ {
			app.EnqueueIncomingDownload(ipc.AddDownloadRequest{
				URL:      "https://example.com/file.zip",
				Filename: "file.zip",
			})
		}
	}()
	go func() {
		defer wg.Done()
		for i := 0; i < 10; i++ {
			app.SetToastWindowController(toastWin)
			app.invalidateToast()
		}
	}()
	wg.Wait()

	if toastWin.showInactive.Load() != 0 || mainWin.shown.Load() != 0 {
		t.Fatalf("expected UI calls deferred to Update(), got toastShow=%d mainShow=%d",
			toastWin.showInactive.Load(), mainWin.shown.Load())
	}
	toastWin.drainOnUIThread()
	if toastWin.showInactive.Load() != 1 || mainWin.shown.Load() != 0 || !app.IsInTray() {
		t.Fatalf("expected toast shown once without waking main window, got toastShow=%d mainShow=%d inTray=%v",
			toastWin.showInactive.Load(), mainWin.shown.Load(), app.IsInTray())
	}
}

func TestToastPopupPreserves32SegmentsAndSubtitles(t *testing.T) {
	tempDir := t.TempDir()
	cfg := engine.DefaultConfig(tempDir, filepath.Join(tempDir, "state.json"))
	cfg.DefaultSegments = 32
	cfg.OnboardingCompleted = true
	eng, err := engine.NewEngine(cfg)
	if err != nil {
		t.Fatalf("NewEngine failed: %v", err)
	}
	defer eng.Close()

	app := NewApp(eng, nil)
	toastWin := &mockToastWindowController{}
	app.SetToastWindowController(toastWin)
	app.SetToastWorkAreaProvider(func() ToastRect {
		return ToastRect{X: 0, Y: 0, Width: 1920, Height: 1040}
	})

	app.openIncomingToastOnUIThread(ipc.AddDownloadRequest{
		URL:               "https://vimeo.com/76979871",
		Filename:          "vimeo_32_subs.mp4",
		YTDLPFormat:       engine.DefaultYTDLPFormat,
		DownloadSubtitles: true,
		SubtitleLangs:     "vi,en",
	}, toastWin)

	if app.toastIncoming == nil || app.toastIncoming.segments != 32 {
		t.Fatalf("expected toastIncoming.segments=32, got %+v", app.toastIncoming)
	}
	app.submitToastIncomingDownload(false)

	tasks := eng.GetTasks()
	if len(tasks) != 1 {
		t.Fatalf("expected 1 task queued, got %d", len(tasks))
	}
	task := tasks[0]
	if task.NumSegments != 32 {
		t.Fatalf("expected task.NumSegments=32, got %d", task.NumSegments)
	}
	if !task.DownloadSubtitles || task.SubtitleLangs != "vi,en" {
		t.Fatalf("expected DownloadSubtitles=true and SubtitleLangs=vi,en, got %v / %q", task.DownloadSubtitles, task.SubtitleLangs)
	}
}

func waitForToastUpdateSignal(t *testing.T, sig <-chan struct{}) {
	t.Helper()
	select {
	case <-sig:
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for toast UI-thread update")
	}
}

func TestToastBrowseFolderUpdatesSaveDirAndRestoresTopmost(t *testing.T) {
	prevLang := i18n.CurrentLang()
	defer i18n.SetLang(prevLang)

	tempDir := t.TempDir()
	cfg := engine.DefaultConfig(tempDir, filepath.Join(tempDir, "state.json"))
	cfg.Language = string(i18n.LangEN)
	eng, err := engine.NewEngine(cfg)
	if err != nil {
		t.Fatalf("NewEngine failed: %v", err)
	}
	defer eng.Close()

	app := NewApp(eng, nil)
	i18n.SetLang(i18n.LangEN)
	updateSig := make(chan struct{}, 4)
	toastWin := &mockDispatchToastController{updateSignal: updateSig}
	toastWin.SetAlwaysOnTop(true)
	app.SetToastWindowController(toastWin)
	app.SetToastWorkAreaProvider(func() ToastRect {
		return ToastRect{X: 0, Y: 0, Width: 1920, Height: 1040}
	})

	pickedDir := filepath.Join(tempDir, "CustomMovies")
	var gotInitialDir, gotTitle string
	var topmostDuringPick []bool
	app.pickFolderFn = func(initialDir, title string) (string, error) {
		gotInitialDir = initialDir
		gotTitle = title
		topmostDuringPick = toastWin.getTopmostHistory()
		return pickedDir, nil
	}

	app.openIncomingToastOnUIThread(ipc.AddDownloadRequest{
		URL:      "https://example.com/movie.mp4",
		Filename: "movie.mp4",
		SaveDir:  tempDir,
	}, toastWin)

	tester := ui.NewTester(app.ToastView, toastWin.bounds.Width, toastWin.bounds.Height)
	tester.SetScale(1)
	tester.Frame()

	if err := tester.Click("Browse"); err != nil {
		t.Fatalf("expected Browse button in EN toast, got error: %v", err)
	}

	waitForToastUpdateSignal(t, updateSig)
	toastWin.drainOnUIThread()

	if gotInitialDir != tempDir {
		t.Fatalf("expected initialDir=%q, got %q", tempDir, gotInitialDir)
	}
	if gotTitle != i18n.T("add.browse_title") {
		t.Fatalf("expected title=%q, got %q", i18n.T("add.browse_title"), gotTitle)
	}
	if len(topmostDuringPick) < 2 || topmostDuringPick[len(topmostDuringPick)-1] != false {
		t.Fatalf("expected topmost=false while picker open, got history %v", topmostDuringPick)
	}
	history := toastWin.getTopmostHistory()
	if len(history) < 3 || !history[len(history)-1] {
		t.Fatalf("expected topmost restored to true after picker, got history %v", history)
	}
	if app.toastIncoming == nil || app.toastIncoming.saveDir != pickedDir || !app.toastIncoming.customSaveDir {
		t.Fatalf("expected saveDir updated to %q with customSaveDir=true, got %+v", pickedDir, app.toastIncoming)
	}

	// Editing filename after picking a custom folder must preserve the picked folder.
	app.toastIncoming.filename = "renamed_movie.mkv"
	tester.Frame()
	if app.toastIncoming.saveDir != pickedDir {
		t.Fatalf("expected custom saveDir %q preserved after filename change, got %q", pickedDir, app.toastIncoming.saveDir)
	}

	// Vietnamese locale renders short Browse label cleanly without error.
	i18n.SetLang(i18n.LangVI)
	tester.Frame()
	if !tester.HasText(i18n.T("add.browse")) {
		t.Fatalf("expected VI browse button text %q in toast", i18n.T("add.browse"))
	}
}

func TestToastBrowseFolderCancelPreservesSaveDir(t *testing.T) {
	tempDir := t.TempDir()
	eng, err := engine.NewEngine(engine.DefaultConfig(tempDir, filepath.Join(tempDir, "state.json")))
	if err != nil {
		t.Fatalf("NewEngine failed: %v", err)
	}
	defer eng.Close()

	app := NewApp(eng, nil)
	updateSig := make(chan struct{}, 4)
	toastWin := &mockDispatchToastController{updateSignal: updateSig}
	toastWin.SetAlwaysOnTop(true)
	app.SetToastWindowController(toastWin)

	app.pickFolderFn = func(initialDir, title string) (string, error) {
		return "", nil // user canceled
	}

	origDir := filepath.Join(tempDir, "Original")
	app.openIncomingToastOnUIThread(ipc.AddDownloadRequest{
		URL:      "https://example.com/archive.zip",
		Filename: "archive.zip",
		SaveDir:  origDir,
	}, toastWin)

	app.startToastBrowseFolder()
	waitForToastUpdateSignal(t, updateSig)
	toastWin.drainOnUIThread()

	if app.toastIncoming == nil || app.toastIncoming.saveDir != origDir {
		t.Fatalf("expected saveDir unchanged (%q), got %+v", origDir, app.toastIncoming)
	}
	if app.toastIncoming.customSaveDir {
		t.Fatalf("expected customSaveDir=false on cancel")
	}
	if app.toastIncoming.errMsg != "" {
		t.Fatalf("expected no errMsg on cancel, got %q", app.toastIncoming.errMsg)
	}
	history := toastWin.getTopmostHistory()
	if len(history) == 0 || !history[len(history)-1] {
		t.Fatalf("expected topmost restored to true after cancel, got %v", history)
	}
}

func TestToastBrowseFolderErrorSetsErrMsgAndPreservesSaveDir(t *testing.T) {
	tempDir := t.TempDir()
	eng, err := engine.NewEngine(engine.DefaultConfig(tempDir, filepath.Join(tempDir, "state.json")))
	if err != nil {
		t.Fatalf("NewEngine failed: %v", err)
	}
	defer eng.Close()

	app := NewApp(eng, nil)
	updateSig := make(chan struct{}, 4)
	toastWin := &mockDispatchToastController{updateSignal: updateSig}
	toastWin.SetAlwaysOnTop(true)
	app.SetToastWindowController(toastWin)

	app.pickFolderFn = func(initialDir, title string) (string, error) {
		return "", errors.New("COM dialog failed")
	}

	origDir := filepath.Join(tempDir, "Original")
	app.openIncomingToastOnUIThread(ipc.AddDownloadRequest{
		URL:      "https://example.com/archive.zip",
		Filename: "archive.zip",
		SaveDir:  origDir,
	}, toastWin)

	app.startToastBrowseFolder()
	waitForToastUpdateSignal(t, updateSig)
	toastWin.drainOnUIThread()

	if app.toastIncoming == nil || app.toastIncoming.saveDir != origDir {
		t.Fatalf("expected saveDir preserved (%q), got %+v", origDir, app.toastIncoming)
	}
	if app.toastIncoming.errMsg != "COM dialog failed" {
		t.Fatalf("expected errMsg='COM dialog failed', got %q", app.toastIncoming.errMsg)
	}
	history := toastWin.getTopmostHistory()
	if len(history) == 0 || !history[len(history)-1] {
		t.Fatalf("expected topmost restored to true on error, got %v", history)
	}
}

func TestToastBrowseFolderConcurrencyGuardAndDismissedToast(t *testing.T) {
	tempDir := t.TempDir()
	eng, err := engine.NewEngine(engine.DefaultConfig(tempDir, filepath.Join(tempDir, "state.json")))
	if err != nil {
		t.Fatalf("NewEngine failed: %v", err)
	}
	defer eng.Close()

	app := NewApp(eng, nil)
	updateSig := make(chan struct{}, 4)
	toastWin := &mockDispatchToastController{updateSignal: updateSig}
	toastWin.SetAlwaysOnTop(true)
	app.SetToastWindowController(toastWin)

	started := make(chan struct{})
	release := make(chan struct{})
	var calls atomic.Int32
	app.pickFolderFn = func(initialDir, title string) (string, error) {
		if calls.Add(1) == 1 {
			close(started)
		}
		<-release
		return filepath.Join(tempDir, "LatePick"), nil
	}

	app.openIncomingToastOnUIThread(ipc.AddDownloadRequest{
		URL:      "https://example.com/file.zip",
		Filename: "file.zip",
		SaveDir:  tempDir,
	}, toastWin)

	app.startToastBrowseFolder()
	select {
	case <-started:
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for picker to start")
	}

	// Second click while picker is open must be ignored.
	app.startToastBrowseFolder()
	if calls.Load() != 1 {
		t.Fatalf("expected concurrent browse click ignored, got %d calls", calls.Load())
	}

	// Dismiss toast while picker is still open.
	app.DismissToast()
	close(release)

	waitForToastUpdateSignal(t, updateSig)
	toastWin.drainOnUIThread()

	if app.toastBrowseBusy.Load() {
		t.Fatalf("expected toastBrowseBusy reset after picker finished")
	}
	if app.toastKind != toastKindNone || app.toastIncoming != nil {
		t.Fatalf("expected dismissed toast to stay closed, got kind=%v incoming=%+v", app.toastKind, app.toastIncoming)
	}
	history := toastWin.getTopmostHistory()
	if len(history) == 0 || !history[len(history)-1] {
		t.Fatalf("expected topmost restored even when toast dismissed mid-pick, got %v", history)
	}
}

func TestResolveInitialPickerDir(t *testing.T) {
	tempDir := t.TempDir()
	existingSub := filepath.Join(tempDir, "Existing")
	if err := os.MkdirAll(existingSub, 0o755); err != nil {
		t.Fatalf("MkdirAll failed: %v", err)
	}

	if got := resolveInitialPickerDir(existingSub); got != existingSub {
		t.Fatalf("expected %q for existing dir, got %q", existingSub, got)
	}

	nonexistentNested := filepath.Join(existingSub, "Videos", "Nested")
	if got := resolveInitialPickerDir(nonexistentNested); got != existingSub {
		t.Fatalf("expected nearest existing parent %q, got %q", existingSub, got)
	}

	if got := resolveInitialPickerDir(""); got == "" {
		t.Fatalf("expected fallback home dir for empty input, got empty string")
	}
}
