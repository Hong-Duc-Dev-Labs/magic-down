package gui

import (
	"path/filepath"
	"strconv"
	"strings"

	"github.com/egoist/mygo/ui"

	"magicdown/pkg/engine"
	"magicdown/pkg/i18n"
	"magicdown/pkg/ipc"
)

const (
	// ToastMargin is the spacing in DIPs between the toast popup and the
	// bottom-right edges of the active display's work area (above the taskbar).
	ToastMargin = 16

	// ToastDefaultWidth and ToastDefaultHeight are the initial hidden panel
	// dimensions in DIPs before a specific toast mode sizes and places it.
	ToastDefaultWidth  = 520
	ToastDefaultHeight = 200

	toastDuplicateWidth  = 520
	toastDuplicateHeight = 200

	toastIncomingWidth         = 460
	toastIncomingBaseHeight    = 286
	toastIncomingMetaExtra     = 40
	toastIncomingErrorExtra    = 42
	toastMaxDisplayNameRunes   = 64
	toastFallbackWorkAreaW     = 1280
	toastFallbackWorkAreaH     = 720
)

// ToastRect represents a screen rectangle in device-independent pixels (DIPs).
type ToastRect struct {
	X      int
	Y      int
	Width  int
	Height int
}

// ToastWindowController abstracts the native bottom-right toast popup window
// so positioning, non-activating display, and hiding remain testable.
type ToastWindowController interface {
	SetBounds(r ToastRect)
	ShowInactive()
	Hide()
	IsVisible() bool
	Invalidate()
}

type alwaysOnTopController interface {
	SetAlwaysOnTop(v bool)
}

type toastKind int

const (
	toastKindNone toastKind = iota
	toastKindDuplicate
	toastKindIncoming
)

type toastIncomingState struct {
	url            string
	audioURL       string
	referrer       string
	cookies        string
	headers        map[string]string
	convertFormat  string
	targetFormat   string
	outputFormat      string
	audioBitrate      string
	ytdlpFormat       string
	downloadSubtitles bool
	subtitleLangs     string
	estimatedSize     int64
	plan           *engine.DownloadPlan
	filename       string
	category       string
	saveDir        string
	customSaveDir  bool
	segments       int
	lastAutoTarget string
	errMsg         string
}

// computeBottomRightBounds places a width x height popup at the bottom-right
// corner of workArea (in DIPs), inset by margin. When workArea is smaller than
// the requested popup (for example on a small display at high DPI scaling), the
// popup is clamped cleanly inside workArea so it never clips off-screen or
// under the Windows taskbar.
func computeBottomRightBounds(workArea ToastRect, width, height, margin int) ToastRect {
	if workArea.Width <= 0 || workArea.Height <= 0 {
		workArea = ToastRect{
			X:      0,
			Y:      0,
			Width:  toastFallbackWorkAreaW,
			Height: toastFallbackWorkAreaH,
		}
	}
	if margin < 0 {
		margin = 0
	}
	if width < 1 {
		width = ToastDefaultWidth
	}
	if height < 1 {
		height = ToastDefaultHeight
	}

	maxW := workArea.Width - 2*margin
	if maxW <= 0 {
		maxW = workArea.Width
	}
	if width > maxW {
		width = maxW
	}

	maxH := workArea.Height - 2*margin
	if maxH <= 0 {
		maxH = workArea.Height
	}
	if height > maxH {
		height = maxH
	}

	x := workArea.X + workArea.Width - width - margin
	y := workArea.Y + workArea.Height - height - margin

	if x < workArea.X {
		x = workArea.X
	}
	if y < workArea.Y {
		y = workArea.Y
	}
	if x+width > workArea.X+workArea.Width {
		x = workArea.X + workArea.Width - width
	}
	if y+height > workArea.Y+workArea.Height {
		y = workArea.Y + workArea.Height - height
	}

	return ToastRect{
		X:      x,
		Y:      y,
		Width:  width,
		Height: height,
	}
}

func truncateToastName(s string, maxRunes int) string {
	s = strings.TrimSpace(s)
	if maxRunes <= 3 {
		return s
	}
	runes := []rune(s)
	if len(runes) <= maxRunes {
		return s
	}
	return string(runes[:maxRunes-1]) + "…"
}

// SetToastWindowController attaches the bottom-right toast popup window.
func (a *App) SetToastWindowController(ctrl ToastWindowController) {
	a.toastWinMu.Lock()
	a.toastCtrl = ctrl
	a.toastWinMu.Unlock()
}

func (a *App) toastController() ToastWindowController {
	a.toastWinMu.RLock()
	ctrl := a.toastCtrl
	a.toastWinMu.RUnlock()
	return ctrl
}

// SetToastWorkAreaProvider registers a callback returning the active display's
// work area in DIPs (excluding the taskbar).
func (a *App) SetToastWorkAreaProvider(fn func() ToastRect) {
	a.toastWinMu.Lock()
	a.toastWorkAreaFn = fn
	a.toastWinMu.Unlock()
}

func (a *App) toastWorkArea() ToastRect {
	a.toastWinMu.RLock()
	fn := a.toastWorkAreaFn
	a.toastWinMu.RUnlock()
	if fn != nil {
		if r := fn(); r.Width > 0 && r.Height > 0 {
			return r
		}
	}
	return ToastRect{
		X:      0,
		Y:      0,
		Width:  toastFallbackWorkAreaW,
		Height: toastFallbackWorkAreaH,
	}
}

func (a *App) dispatchToastAction(fn func(ToastWindowController)) {
	ctrl := a.toastController()
	if ctrl == nil {
		return
	}
	if dispatcher, ok := ctrl.(uiThreadDispatcher); ok {
		dispatcher.Update(func() {
			fn(ctrl)
		})
		return
	}
	fn(ctrl)
}

func (a *App) invalidateToast() {
	a.dispatchToastAction(func(ctrl ToastWindowController) {
		if a.toastKind != toastKindNone {
			ctrl.Invalidate()
		}
	})
}

func (a *App) toastDesiredSize() (int, int) {
	switch a.toastKind {
	case toastKindDuplicate:
		return toastDuplicateWidth, toastDuplicateHeight
	case toastKindIncoming:
		h := toastIncomingBaseHeight
		if a.toastIncoming != nil {
			if a.toastIncoming.estimatedSize > 0 || a.toastIncoming.audioURL != "" {
				h += toastIncomingMetaExtra
			}
			if a.toastIncoming.errMsg != "" {
				h += toastIncomingErrorExtra
			}
		}
		return toastIncomingWidth, h
	default:
		return ToastDefaultWidth, ToastDefaultHeight
	}
}

func (a *App) positionAndShowToastOnUIThread(ctrl ToastWindowController) {
	if ctrl == nil || a.toastKind == toastKindNone {
		return
	}
	w, h := a.toastDesiredSize()
	bounds := computeBottomRightBounds(a.toastWorkArea(), w, h, ToastMargin)
	ctrl.SetBounds(bounds)
	ctrl.ShowInactive()
	ctrl.Invalidate()
}

// showNextToastOnUIThread pops the next queued incoming download into the
// bottom-right toast popup when no toast is currently active. Must run on the
// UI thread (e.g. inside dispatchToastAction or ToastView).
func (a *App) showNextToastOnUIThread(ctrl ToastWindowController) {
	if a.toastKind != toastKindNone {
		if ctrl != nil {
			ctrl.Invalidate()
		}
		return
	}
	a.pendingMu.Lock()
	if len(a.pendingIncoming) == 0 {
		a.pendingMu.Unlock()
		if ctrl != nil {
			ctrl.Hide()
		}
		return
	}
	req := a.pendingIncoming[0]
	a.pendingIncoming = a.pendingIncoming[1:]
	a.pendingMu.Unlock()

	if a.isRefreshingAddress() {
		a.handleCapturedRefreshRequest(req)
		if ctrl != nil {
			ctrl.Hide()
		}
		return
	}

	a.openIncomingToastOnUIThread(req, ctrl)
}

func (a *App) resolveIncomingRequest(req ipc.AddDownloadRequest) (rawURL, audioURL, filename, cat, saveDir string, segs int, estimatedSize int64, parsedPlan *engine.DownloadPlan, candidateSavePath string) {
	cfg := a.engine.Config()
	rawURL = strings.TrimSpace(req.URL)
	audioURL = strings.TrimSpace(req.AudioURL)
	estimatedSize = req.TotalBytes
	if len(req.Plan) > 0 {
		if parsed, err := engine.ParseDownloadPlan(req.Plan, req.URL); err == nil {
			parsedPlan = parsed
			if estimatedSize <= 0 {
				estimatedSize = parsed.KnownSize()
			}
		}
	}

	filename = strings.TrimSpace(req.Filename)
	if filename == "" {
		filename = engine.ExtractFilename(rawURL, nil)
		if audioURL != "" {
			filename = engine.ReplaceExtension(filename, "mp4")
		}
	}

	cat = req.Category
	if cat == "" {
		if audioURL != "" {
			cat = engine.CategoryVideo
		} else {
			cat = engine.CategoryForFilename(filename, rawURL)
		}
	}
	saveDir = strings.TrimSpace(req.SaveDir)
	if saveDir == "" {
		saveDir = engine.ResolveSaveDir(cfg.DownloadDir, cat, cfg.AutoCategorize)
	}
	segs = req.NumSegments
	if segs != 4 && segs != 8 && segs != 16 && segs != 32 {
		segs = cfg.DefaultSegments
		if segs != 4 && segs != 8 && segs != 16 && segs != 32 {
			segs = engine.DefaultSegmentConnections
		}
	}
	if filename != "" {
		candidateSavePath = filepath.Join(saveDir, engine.SanitizeFilename(filename))
	}
	return
}

func (a *App) openIncomingToastOnUIThread(req ipc.AddDownloadRequest, ctrl ToastWindowController) {
	rawURL, audioURL, filename, cat, saveDir, segs, estimatedSize, parsedPlan, candidateSavePath := a.resolveIncomingRequest(req)

	if dup := a.engine.FindDuplicate(rawURL, candidateSavePath); dup != nil {
		autoStart := req.AutoStart || !req.StartPaused
		reqCopy := engine.AddTaskRequest{
			URL:           rawURL,
			AudioURL:      audioURL,
			Category:      cat,
			Filename:      filename,
			SaveDir:       saveDir,
			NumSegments:   segs,
			TotalBytes:    estimatedSize,
			Referrer:      req.Referrer,
			Cookies:       req.Cookies,
			Headers:       req.Headers,
			ConvertFormat: req.ConvertFormat,
			TargetFormat:  req.TargetFormat,
			OutputFormat:      req.OutputFormat,
			AudioBitrate:      req.AudioBitrate,
			YTDLPFormat:       req.YTDLPFormat,
			DownloadSubtitles: req.DownloadSubtitles,
			SubtitleLangs:     req.SubtitleLangs,
			Plan:              parsedPlan,
			AutoStart:         autoStart,
			StartPaused:       !autoStart,
		}
		a.toastKind = toastKindDuplicate
		a.toastDupTask = dup
		a.toastDupReq = &reqCopy
		a.toastIncoming = nil
		a.positionAndShowToastOnUIThread(ctrl)
		return
	}

	a.toastKind = toastKindIncoming
	a.toastDupTask = nil
	a.toastDupReq = nil
	a.toastIncoming = &toastIncomingState{
		url:               rawURL,
		audioURL:          audioURL,
		referrer:          req.Referrer,
		cookies:           req.Cookies,
		headers:           req.Headers,
		convertFormat:     req.ConvertFormat,
		targetFormat:      req.TargetFormat,
		outputFormat:      req.OutputFormat,
		audioBitrate:      req.AudioBitrate,
		ytdlpFormat:       req.YTDLPFormat,
		downloadSubtitles: req.DownloadSubtitles,
		subtitleLangs:     req.SubtitleLangs,
		estimatedSize:     estimatedSize,
		plan:           parsedPlan,
		filename:       filename,
		category:       cat,
		saveDir:        saveDir,
		segments:       segs,
		lastAutoTarget: filename + "|" + rawURL,
	}
	a.positionAndShowToastOnUIThread(ctrl)
}

// DismissToast closes the currently displayed bottom-right toast popup and
// advances to the next queued incoming download if one is waiting.
func (a *App) DismissToast() {
	a.toastKind = toastKindNone
	a.toastDupTask = nil
	a.toastDupReq = nil
	a.toastIncoming = nil
	a.showNextToastOnUIThread(a.toastController())
}

func (a *App) resolveToastDuplicateFocusOrOpen() {
	dup := a.toastDupTask
	a.DismissToast()
	if dup == nil {
		return
	}
	a.filterStatus = "All"
	a.filterCategory = CatAll
	a.searchQuery = ""
	a.selectedTaskID = dup.ID
	name := dup.Filename
	if name == "" {
		name = extractHost(dup.URL)
	}
	if dup.Status == engine.StatusCompleted && dup.SavePath != "" {
		a.revealTaskInFileManager(dup)
		a.statusMessage = i18n.Tf("msg.opened_folder", name)
		a.invalidateUI()
		return
	}
	a.statusMessage = i18n.Tf("msg.dup_focused", name)
	// User explicitly chose "Focus Existing Task" on an active/incomplete download.
	a.BringToForeground()
}

func (a *App) resolveToastDuplicateDownloadCopy() {
	req := a.toastDupReq
	if req == nil {
		a.DismissToast()
		return
	}
	task, err := a.engine.AddTask(*req)
	if err != nil {
		a.statusMessage = err.Error()
		a.DismissToast()
		a.invalidateUI()
		return
	}
	a.cancelPowerCountdown()
	a.selectedTaskID = task.ID
	a.statusMessage = i18n.Tf("msg.added_download", task.Filename)
	a.DismissToast()
	a.invalidateUI()
}

func (a *App) resolveToastDuplicateOverwrite() {
	dup := a.toastDupTask
	req := a.toastDupReq
	if req == nil {
		a.DismissToast()
		return
	}
	if dup != nil {
		_ = a.engine.DeleteTask(dup.ID, true)
	}
	task, err := a.engine.AddTask(*req)
	if err != nil {
		a.statusMessage = err.Error()
		a.DismissToast()
		a.invalidateUI()
		return
	}
	a.cancelPowerCountdown()
	a.selectedTaskID = task.ID
	name := task.Filename
	if name == "" {
		name = task.URL
	}
	a.statusMessage = i18n.Tf("msg.dup_overwritten", name)
	a.DismissToast()
	a.invalidateUI()
}

func (a *App) submitToastIncomingDownload(autoStart bool) {
	st := a.toastIncoming
	if st == nil {
		a.DismissToast()
		return
	}
	rawURL := strings.TrimSpace(st.url)
	if rawURL == "" || (!strings.HasPrefix(rawURL, "http://") && !strings.HasPrefix(rawURL, "https://")) {
		st.errMsg = i18n.T("add.err_invalid_url")
		a.positionAndShowToastOnUIThread(a.toastController())
		return
	}
	segs := st.segments
	if segs < 1 || segs > engine.MaxSegmentConnections {
		segs = a.engine.Config().DefaultSegments
	}
	addReq := engine.AddTaskRequest{
		URL:               rawURL,
		AudioURL:          strings.TrimSpace(st.audioURL),
		Category:          st.category,
		Filename:          strings.TrimSpace(st.filename),
		SaveDir:           strings.TrimSpace(st.saveDir),
		NumSegments:       segs,
		TotalBytes:        st.estimatedSize,
		Referrer:          st.referrer,
		Cookies:           st.cookies,
		Headers:           st.headers,
		ConvertFormat:     st.convertFormat,
		TargetFormat:      st.targetFormat,
		OutputFormat:      st.outputFormat,
		AudioBitrate:      st.audioBitrate,
		YTDLPFormat:       st.ytdlpFormat,
		DownloadSubtitles: st.downloadSubtitles,
		SubtitleLangs:     st.subtitleLangs,
		Plan:              st.plan,
		AutoStart:         autoStart,
		StartPaused:       !autoStart,
	}

	task, dup, err := a.engine.AddTaskOrFindDuplicate(addReq)
	if err != nil {
		st.errMsg = err.Error()
		a.positionAndShowToastOnUIThread(a.toastController())
		return
	}
	if dup != nil {
		reqCopy := addReq
		a.toastKind = toastKindDuplicate
		a.toastDupTask = dup
		a.toastDupReq = &reqCopy
		a.toastIncoming = nil
		a.positionAndShowToastOnUIThread(a.toastController())
		return
	}

	a.cancelPowerCountdown()
	a.selectedTaskID = task.ID
	a.statusMessage = i18n.Tf("msg.added_download", task.Filename)
	a.DismissToast()
	a.invalidateUI()
}

func (a *App) setToastAlwaysOnTop(v bool) {
	if topCtrl, ok := a.toastController().(alwaysOnTopController); ok {
		topCtrl.SetAlwaysOnTop(v)
	}
}

func (a *App) startToastBrowseFolder() {
	if a.pickFolderFn == nil {
		return
	}
	st := a.toastIncoming
	if a.toastKind != toastKindIncoming || st == nil {
		return
	}
	if !a.toastBrowseBusy.CompareAndSwap(false, true) {
		return
	}

	picker := a.pickFolderFn
	initialDir := st.saveDir
	title := i18n.T("add.browse_title")

	// Temporarily drop HWND_TOPMOST on the toast so Windows' native folder
	// picker dialog is never obscured behind the bottom-right popup.
	a.setToastAlwaysOnTop(false)

	go func() {
		defer a.toastBrowseBusy.Store(false)
		chosen, err := picker(initialDir, title)
		a.toastBrowseBusy.Store(false)

		a.dispatchToastAction(func(ctrl ToastWindowController) {
			if topCtrl, ok := ctrl.(alwaysOnTopController); ok {
				topCtrl.SetAlwaysOnTop(true)
			}
			if a.toastKind != toastKindIncoming || a.toastIncoming != st {
				return
			}
			if err != nil {
				st.errMsg = err.Error()
				a.positionAndShowToastOnUIThread(ctrl)
				return
			}
			if trimmed := strings.TrimSpace(chosen); trimmed != "" {
				st.saveDir = trimmed
				st.customSaveDir = true
				st.errMsg = ""
			}
			a.positionAndShowToastOnUIThread(ctrl)
		})
	}()
}

func (a *App) pendingIncomingCount() int {
	a.pendingMu.Lock()
	n := len(a.pendingIncoming)
	a.pendingMu.Unlock()
	return n
}

// ToastView renders the standalone bottom-right notification popup window.
func (a *App) ToastView(c *ui.Context) {
	if a.toastKind == toastKindNone {
		return
	}

	pal := a.palette()
	c.SetTheme(pal.UITheme)

	if c.Shortcut(0, ui.KeyEscape) {
		a.DismissToast()
		return
	}

	switch a.toastKind {
	case toastKindDuplicate:
		a.renderDuplicateToast(c, pal)
	case toastKindIncoming:
		a.renderIncomingToast(c, pal)
	}
}

func (a *App) renderDuplicateToast(c *ui.Context, pal Palette) {
	dup := a.toastDupTask
	if dup == nil {
		a.DismissToast()
		return
	}
	name := dup.Filename
	if name == "" {
		name = extractHost(dup.URL)
	}
	displayName := truncateToastName(name, toastMaxDisplayNameRunes)
	statusLabel := i18n.T("status." + string(dup.Status))
	focusLabel := i18n.T("dup.focus_task")
	if dup.Status == engine.StatusCompleted {
		focusLabel = i18n.T("dup.open_existing")
	}
	queued := a.pendingIncomingCount()

	ui.Column(c).
		Fill().
		Background(pal.Card).
		Border(1, pal.BorderStrong).
		Radius(12).
		Padding(16).
		Gap(12).
		TextColor(pal.TextPrimary).
		Children(func() {
			ui.Row(c).AlignItems(ui.Center).Justify(ui.SpaceBetween).Children(func() {
				ui.Row(c).Gap(10).AlignItems(ui.Center).Children(func() {
					ui.Row(c).Width(32).Height(32).Radius(8).Background(pal.WarningSoft).Center().Shrink(0).Children(func() {
						ui.Icon(c, iconAlert).Width(16).Height(16).TextColor(pal.Warning)
					})
					ui.Text(c, i18n.T("dup.title")).FontSize(15).FontWeight(700).TextColor(pal.TextPrimary).SingleLine()
					if queued > 0 {
						ui.Box(c).Padding(2, 6).Radius(999).Background(pal.InputBg).Border(1, pal.Border).Children(func() {
							ui.Text(c, "+"+strconv.Itoa(queued)).FontSize(11).FontWeight(600).TextColor(pal.TextMuted).SingleLine()
						})
					}
				})
				if rowIconButton(c, pal, iconClose, false) {
					a.DismissToast()
				}
			})

			ui.Text(c, i18n.Tf("dup.body", displayName, statusLabel)).
				FontSize(12).
				TextColor(pal.TextSecondary)

			ui.Spacer(c)
			ui.Divider(c)

			ui.Row(c).Gap(8).AlignItems(ui.Center).Children(func() {
				if toolbarButton(c, pal, nil, i18n.T("dup.cancel"), false, false) {
					a.DismissToast()
				}
				ui.Spacer(c)
				if toolbarButton(c, pal, iconTrash, i18n.T("dup.overwrite"), false, true) {
					a.resolveToastDuplicateOverwrite()
				}
				if toolbarButton(c, pal, iconDownload, i18n.T("dup.download_copy"), false, false) {
					a.resolveToastDuplicateDownloadCopy()
				}
				if primaryCTA(c, pal, iconFolder, focusLabel) {
					a.resolveToastDuplicateFocusOrOpen()
				}
			})
		})
}

func (a *App) renderIncomingToast(c *ui.Context, pal Palette) {
	st := a.toastIncoming
	if st == nil {
		a.DismissToast()
		return
	}
	if c.Shortcut(0, ui.KeyEnter) {
		a.submitToastIncomingDownload(true)
		return
	}

	autoTarget := strings.TrimSpace(st.filename) + "|" + strings.TrimSpace(st.url)
	if autoTarget != st.lastAutoTarget {
		st.lastAutoTarget = autoTarget
		cfg := a.engine.Config()
		detectedCat := engine.CategoryForFilename(strings.TrimSpace(st.filename), strings.TrimSpace(st.url))
		if st.audioURL != "" {
			detectedCat = engine.CategoryVideo
		}
		st.category = detectedCat
		if !st.customSaveDir {
			st.saveDir = engine.ResolveSaveDir(cfg.DownloadDir, detectedCat, cfg.AutoCategorize)
		}
	}

	queued := a.pendingIncomingCount()
	host := extractHost(st.url)

	ui.Column(c).
		Fill().
		Background(pal.Card).
		Border(1, pal.BorderStrong).
		Radius(12).
		Padding(16).
		Gap(10).
		TextColor(pal.TextPrimary).
		Children(func() {
			ui.Row(c).AlignItems(ui.Center).Justify(ui.SpaceBetween).Children(func() {
				ui.Row(c).Gap(10).AlignItems(ui.Center).Children(func() {
					ui.Row(c).Width(32).Height(32).Radius(8).Background(pal.AccentSoft).Center().Shrink(0).Children(func() {
						ui.Icon(c, iconDownload).Width(16).Height(16).TextColor(pal.Accent)
					})
					ui.Column(c).Gap(1).Children(func() {
						ui.Row(c).Gap(6).AlignItems(ui.Center).Children(func() {
							ui.Text(c, i18n.T("add.title_info")).FontSize(14).FontWeight(700).TextColor(pal.TextPrimary).SingleLine()
							if queued > 0 {
								ui.Box(c).Padding(1, 6).Radius(999).Background(pal.InputBg).Border(1, pal.Border).Children(func() {
									ui.Text(c, "+"+strconv.Itoa(queued)).FontSize(10).FontWeight(600).TextColor(pal.TextMuted).SingleLine()
								})
							}
						})
						if host != "" {
							ui.Text(c, truncateToastName(host, 44)).FontSize(11).TextColor(pal.TextMuted).SingleLine()
						}
					})
				})
				if rowIconButton(c, pal, iconClose, false) {
					a.DismissToast()
				}
			})

			if st.estimatedSize > 0 || st.audioURL != "" {
				ui.Row(c).Padding(6, 10).Radius(7).Background(pal.InputBg).Border(1, pal.Border).Gap(8).AlignItems(ui.Center).Justify(ui.SpaceBetween).Children(func() {
					sizeLabel := i18n.T("add.estimated_unknown")
					if st.estimatedSize > 0 {
						sizeLabel = i18n.Tf("add.estimated_size", FormatBytes(st.estimatedSize))
					}
					ui.Text(c, sizeLabel).FontSize(11).FontWeight(600).TextColor(pal.TextSecondary).SingleLine()
					if st.audioURL != "" {
						ui.Box(c).Padding(2, 7).Radius(999).Background(pal.PurpleSoft).Children(func() {
							ui.Text(c, i18n.T("add.auto_mux_badge")).FontSize(10).FontWeight(600).TextColor(pal.Purple).SingleLine()
						})
					}
				})
			}

			ui.Column(c).Gap(4).Children(func() {
				ui.Text(c, i18n.T("add.filename_label")).FontSize(11).FontWeight(600).TextColor(pal.TextSecondary)
				ui.TextInput(c, &st.filename).
					Placeholder(i18n.T("add.filename_placeholder")).
					Background(pal.InputBg).
					Border(1, pal.Border).
					Radius(7)
			})

			ui.Column(c).Gap(4).Children(func() {
				ui.Text(c, i18n.T("add.savedir_label")).FontSize(11).FontWeight(600).TextColor(pal.TextSecondary)
				if saveDirInputRow(c, pal, &st.saveDir, a.toastBrowseBusy.Load()) {
					a.startToastBrowseFolder()
				}
			})

			if st.errMsg != "" {
				ui.Row(c).Padding(6, 10).Radius(6).Background(pal.DangerSoft).Gap(6).AlignItems(ui.Center).Children(func() {
					ui.Icon(c, iconAlert).Width(14).Height(14).TextColor(pal.Danger).Shrink(0)
					ui.Text(c, st.errMsg).FontSize(11).TextColor(pal.Danger)
				})
			}

			ui.Spacer(c)
			ui.Divider(c)

			ui.Row(c).Gap(8).AlignItems(ui.Center).Children(func() {
				if toolbarButton(c, pal, nil, i18n.T("add.cancel"), false, false) {
					a.DismissToast()
				}
				ui.Spacer(c)
				if toolbarButton(c, pal, iconClock, i18n.T("add.download_later"), false, false) {
					a.submitToastIncomingDownload(false)
				}
				if primaryCTA(c, pal, iconDownload, i18n.T("add.start_download")) {
					a.submitToastIncomingDownload(true)
				}
			})
		})
}

