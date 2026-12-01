package gui

import (
	"net/url"
	"path/filepath"
	"strings"
	"time"

	"github.com/egoist/mygo/ui"

	"magicdown/pkg/engine"
	"magicdown/pkg/i18n"
	"magicdown/pkg/ipc"
)

// DefaultClipboardExtensions lists direct file extensions intercepted when the
// opt-in Clipboard Monitor is enabled in Settings.
var DefaultClipboardExtensions = []string{
	".zip", ".rar", ".7z", ".tar", ".gz", ".bz2", ".xz",
	".exe", ".msi", ".iso", ".dmg", ".apk",
	".mp4", ".mkv", ".webm", ".mp3", ".flac",
	".pdf",
}

// IsMonitorableDownloadURL reports whether raw is a single-line direct HTTP/HTTPS
// URL whose path extension matches one of exts.
func IsMonitorableDownloadURL(raw string, exts []string) bool {
	s := strings.TrimSpace(raw)
	if s == "" || strings.ContainsAny(s, "\r\n \t") {
		return false
	}
	lower := strings.ToLower(s)
	if !strings.HasPrefix(lower, "http://") && !strings.HasPrefix(lower, "https://") {
		return false
	}
	u, err := url.ParseRequestURI(s)
	if err != nil || u.Host == "" {
		return false
	}
	ext := strings.ToLower(filepath.Ext(u.Path))
	if ext == "" {
		return false
	}
	if len(exts) == 0 {
		exts = DefaultClipboardExtensions
	}
	for _, allowed := range exts {
		norm := strings.ToLower(strings.TrimSpace(allowed))
		if norm == "" {
			continue
		}
		if !strings.HasPrefix(norm, ".") {
			norm = "." + norm
		}
		if ext == norm {
			return true
		}
	}
	return false
}

// syncClipboardMonitor ensures the background clipboard watcher goroutine runs
// ONLY when opt-in MonitorClipboard is enabled in config. When disabled, zero
// goroutines or tickers run. When enabled, it works both while visible and
// while hidden in the System Tray, gating clipboard reads behind the lock-free
// Windows GetClipboardSequenceNumber counter.
func (a *App) syncClipboardMonitor() {
	enabled := a.engine != nil && a.engine.Config().MonitorClipboard
	if !enabled {
		a.stopClipboardMonitor()
		return
	}

	a.clipMu.Lock()
	if a.clipStop != nil {
		a.clipMu.Unlock()
		return
	}
	stopCh := make(chan struct{})
	doneCh := make(chan struct{})
	a.clipStop = stopCh
	a.clipDone = doneCh
	a.clipSeqInitialized = false
	interval := a.clipPollInterval
	if interval <= 0 {
		interval = 750 * time.Millisecond
	}
	a.clipMu.Unlock()

	go func() {
		defer close(doneCh)
		// Seed initial sequence number so enabling Clipboard Monitor never
		// triggers on stale clipboard contents copied earlier.
		a.checkClipboardOnce()
		ticker := time.NewTicker(interval)
		defer ticker.Stop()
		for {
			select {
			case <-stopCh:
				return
			case <-ticker.C:
				a.checkClipboardOnce()
			}
		}
	}()
}

func (a *App) stopClipboardMonitor() {
	a.clipMu.Lock()
	stopCh := a.clipStop
	doneCh := a.clipDone
	a.clipStop = nil
	a.clipDone = nil
	a.clipSeqInitialized = false
	a.clipMu.Unlock()

	if stopCh != nil {
		close(stopCh)
	}
	if doneCh != nil {
		<-doneCh
	}
}

func (a *App) isClipboardMonitorRunning() bool {
	a.clipMu.Lock()
	running := a.clipStop != nil
	a.clipMu.Unlock()
	return running
}

func (a *App) checkClipboardOnce() {
	if a.engine == nil || !a.engine.Config().MonitorClipboard {
		return
	}
	seqFn := a.clipSeqFn
	readFn := a.clipReadFn
	if seqFn == nil || readFn == nil {
		return
	}
	seq, ok := seqFn()
	if !ok {
		return
	}

	a.clipMu.Lock()
	if !a.clipSeqInitialized {
		a.clipLastSeq = seq
		a.clipSeqInitialized = true
		a.clipMu.Unlock()
		return
	}
	if seq == a.clipLastSeq {
		a.clipMu.Unlock()
		return
	}
	a.clipLastSeq = seq
	a.clipMu.Unlock()

	raw, err := readFn()
	if err != nil {
		return
	}
	clip := strings.TrimSpace(raw)
	if clip == "" {
		return
	}

	a.clipMu.Lock()
	if clip == a.clipLastText {
		a.clipMu.Unlock()
		return
	}
	a.clipLastText = clip
	a.clipMu.Unlock()

	if !IsMonitorableDownloadURL(clip, DefaultClipboardExtensions) {
		return
	}
	if a.engine.FindDuplicate(clip, "") != nil {
		return
	}
	a.EnqueueIncomingDownload(ipc.AddDownloadRequest{
		URL:       clip,
		AutoStart: true,
	})
}

// --- Batch URL Pattern Import Modal ---

func (a *App) openBatchModal() {
	cfg := a.engine.Config()
	a.cancelDeleteTask()
	a.cancelDuplicateModal()
	a.closeRefreshModal()
	a.closeTaskDetails()
	a.showAddModal = false
	a.showSettingsModal = false
	a.showOnboardingModal = false
	a.batchInputText = ""
	a.batchSaveDir = cfg.DownloadDir
	a.batchError = ""
	a.showBatchModal = true
}

func (a *App) closeBatchModal() {
	a.showBatchModal = false
	a.batchError = ""
}

func (a *App) submitBatchImport(autoStart bool) {
	urls, _, err := engine.ExpandBatchURLs(a.batchInputText)
	if err != nil {
		a.batchError = err.Error()
		return
	}
	if len(urls) == 0 {
		a.batchError = i18n.T("batch.err_empty")
		return
	}
	saveDir := strings.TrimSpace(a.batchSaveDir)
	reqs := make([]engine.AddTaskRequest, 0, len(urls))
	for _, u := range urls {
		reqs = append(reqs, engine.AddTaskRequest{
			URL:         u,
			SaveDir:     saveDir,
			AutoStart:   autoStart,
			StartPaused: !autoStart,
		})
	}
	added, err := a.engine.AddTasksBatch(reqs)
	if err != nil {
		a.batchError = err.Error()
		return
	}
	a.cancelPowerCountdown()
	a.closeBatchModal()
	a.statusMessage = i18n.Tf("msg.batch_added", len(added))
}

func (a *App) renderBatchModal(c *ui.Context, pal Palette) {
	if !a.showBatchModal {
		return
	}
	previewURLs, _, previewErr := engine.ExpandBatchURLs(a.batchInputText)

	ui.Modal(c, &a.showBatchModal, func() {
		ui.Column(c).Width(560).Gap(14).Children(func() {
			ui.Row(c).AlignItems(ui.Center).Justify(ui.SpaceBetween).Children(func() {
				ui.Row(c).Gap(10).AlignItems(ui.Center).Children(func() {
					ui.Row(c).Width(32).Height(32).Radius(8).Background(pal.AccentSoft).Center().Shrink(0).Children(func() {
						ui.Icon(c, iconDownload).Width(16).Height(16).TextColor(pal.Accent)
					})
					ui.Column(c).Gap(1).Children(func() {
						ui.Text(c, i18n.T("batch.title")).FontSize(16).FontWeight(700).TextColor(pal.TextPrimary)
						ui.Text(c, i18n.T("batch.subtitle")).FontSize(12).TextColor(pal.TextMuted)
					})
				})
				if rowIconButton(c, pal, iconClose, false) {
					a.closeBatchModal()
				}
			})

			ui.Divider(c)

			ui.Column(c).Gap(6).Children(func() {
				ui.Row(c).AlignItems(ui.Center).Justify(ui.SpaceBetween).Children(func() {
					ui.Text(c, i18n.T("batch.urls_label")).FontSize(12).FontWeight(600).TextColor(pal.TextSecondary)
					if toolbarButton(c, pal, iconClipboard, i18n.T("add.paste"), false, false) {
						if clip := strings.TrimSpace(c.ReadClipboard()); clip != "" {
							a.batchInputText = clip
							a.batchError = ""
						}
					}
				})
				ui.TextInput(c, &a.batchInputText).
					Placeholder(i18n.T("batch.urls_placeholder")).
					Background(pal.InputBg).
					Border(1, pal.Border).
					Radius(7)
				ui.Text(c, i18n.T("batch.wildcard_hint")).FontSize(10).TextColor(pal.TextMuted)
			})

			// Live Preview Summary
			if strings.TrimSpace(a.batchInputText) != "" {
				if previewErr != nil {
					ui.Row(c).Padding(8, 10).Radius(6).Background(pal.DangerSoft).Gap(6).AlignItems(ui.Center).Children(func() {
						ui.Icon(c, iconAlert).Width(14).Height(14).TextColor(pal.Danger).Shrink(0)
						ui.Text(c, previewErr.Error()).FontSize(11).TextColor(pal.Danger)
					})
				} else if len(previewURLs) > 0 {
					ui.Column(c).Padding(8, 10).Radius(7).Background(pal.InputBg).Border(1, pal.Border).Gap(4).Children(func() {
						ui.Text(c, i18n.Tf("batch.preview_count", len(previewURLs))).FontSize(11).FontWeight(600).FontFeatures("tnum").TextColor(pal.Accent)
						limit := len(previewURLs)
						if limit > 4 {
							limit = 4
						}
						for i := 0; i < limit; i++ {
							ui.Text(c, previewURLs[i]).FontSize(10).TextColor(pal.TextSecondary).SingleLine().Ellipsis("...")
						}
						if len(previewURLs) > 4 {
							ui.Text(c, i18n.Tf("batch.preview_more", len(previewURLs)-4)).FontSize(10).TextColor(pal.TextMuted)
						}
					})
				}
			}

			// Save Dir
			ui.Column(c).Gap(6).Children(func() {
				ui.Text(c, i18n.T("add.savedir_label")).FontSize(12).FontWeight(600).TextColor(pal.TextSecondary)
				if saveDirInputRow(c, pal, &a.batchSaveDir, a.mainBrowseBusy.Load()) {
					a.startMainBrowseFolder(a.batchSaveDir, func(dir string) {
						a.batchSaveDir = dir
						a.batchError = ""
					})
				}
			})

			if a.batchError != "" {
				ui.Row(c).Padding(8, 10).Radius(6).Background(pal.DangerSoft).Gap(6).AlignItems(ui.Center).Children(func() {
					ui.Icon(c, iconAlert).Width(14).Height(14).TextColor(pal.Danger).Shrink(0)
					ui.Text(c, a.batchError).FontSize(12).TextColor(pal.Danger)
				})
			}

			ui.Divider(c)

			ui.Row(c).Gap(8).AlignItems(ui.Center).Children(func() {
				ui.Spacer(c)
				if toolbarButton(c, pal, nil, i18n.T("add.cancel"), false, false) {
					a.closeBatchModal()
				}
				if toolbarButton(c, pal, iconClock, i18n.T("add.download_later"), false, false) {
					a.submitBatchImport(false)
				}
				if primaryCTA(c, pal, iconDownload, i18n.T("batch.start_btn")) {
					a.submitBatchImport(true)
				}
			})
		})
	})
}
