//! Window geometry against the live monitor layout: popup placement and main-window bounds
//! persistence. Everything here is pure (rects in, rects out) so it is unit-tested without a
//! window; `platform::monitor_areas` supplies the real monitors.
//!
//! Coordinates follow gpui's Windows model: each monitor's rect is its physical rect divided by
//! that monitor's own scale factor, so a rect is "logical on the monitor it sits on".

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
    pub fn contains_point(&self, (px, py): (f32, f32)) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
    /// Overlapping area with `other` (0 when disjoint).
    pub fn overlap_area(&self, other: &Rect) -> f32 {
        let w = (self.right().min(other.right()) - self.x.max(other.x)).max(0.0);
        let h = (self.bottom().min(other.bottom()) - self.y.max(other.y)).max(0.0);
        w * h
    }
    /// The same rect in `scale` device pixels (logical -> physical, or back when inverted).
    pub fn scaled(&self, scale: f32) -> Rect {
        Rect::new(self.x * scale, self.y * scale, self.w * scale, self.h * scale)
    }
}

/// The last applied placement of a floating popup: the full target rect plus monitor scale.
/// Comparing the whole key (not just height/monitor) re-applies the popup after a taskbar,
/// work-area, monitor or DPI change even when the popup's own size did not change.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopupRectKey {
    pub monitor: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub scale: f32,
}

impl PopupRectKey {
    pub fn new(monitor: usize, rect: Rect, scale: f32) -> Self {
        Self {
            monitor,
            x: rect.x,
            y: rect.y,
            w: rect.w,
            h: rect.h,
            scale,
        }
    }

    /// True when `self` and `other` place the popup at the same rect and scale (within half
    /// a logical pixel / 0.1% DPI).
    pub fn same(&self, other: &Self) -> bool {
        self.monitor == other.monitor
            && (self.x - other.x).abs() < 0.5
            && (self.y - other.y).abs() < 0.5
            && (self.w - other.w).abs() < 0.5
            && (self.h - other.h).abs() < 0.5
            && (self.scale - other.scale).abs() < 0.001
    }
}

/// One connected monitor: full bounds and the work area (bounds minus taskbar/app bars) in
/// that monitor's logical pixels, plus its effective DPI scale (1.0 = 96 dpi, 1.5 = 144 dpi).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorArea {
    /// Index in `EnumDisplayMonitors` order, which is gpui's `DisplayId` on Windows.
    pub index: usize,
    pub bounds: Rect,
    pub work: Rect,
    pub scale: f32,
    pub primary: bool,
}

impl MonitorArea {
    /// Builds the logical monitor from Win32 physical rects and the monitor's DPI. Each
    /// monitor is divided by its *own* scale factor, matching gpui's `WindowsDisplay::bounds`.
    pub fn from_physical(
        index: usize,
        bounds_px: Rect,
        work_px: Rect,
        dpi: u32,
        primary: bool,
    ) -> Self {
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        Self {
            index,
            bounds: bounds_px.scaled(1.0 / scale),
            work: work_px.scaled(1.0 / scale),
            scale,
            primary,
        }
    }
}

/// Gap kept between a corner popup and the work-area edge.
pub const POPUP_MARGIN: f32 = 16.0;

/// Moves a `w x h` rect at `(x, y)` fully inside `work` (top-left wins when it is larger).
pub fn clamp_into(x: f32, y: f32, w: f32, h: f32, work: &Rect) -> (f32, f32) {
    let max_x = (work.right() - w).max(work.x);
    let max_y = (work.bottom() - h).max(work.y);
    (x.clamp(work.x, max_x), y.clamp(work.y, max_y))
}

/// Bottom-right corner of the work area, above the taskbar wherever it is docked.
pub fn bottom_right(w: f32, h: f32, work: &Rect) -> (f32, f32) {
    clamp_into(
        work.right() - w - POPUP_MARGIN,
        work.bottom() - h - POPUP_MARGIN,
        w,
        h,
        work,
    )
}

/// Centered in the work area (clamped, so a card taller than the screen keeps its top visible).
pub fn centered(w: f32, h: f32, work: &Rect) -> (f32, f32) {
    clamp_into(
        work.x + (work.w - w) / 2.0,
        work.y + (work.h - h) / 2.0,
        w,
        h,
        work,
    )
}

/// The monitor that owns `rect`: the one with the largest overlap, else the one containing its
/// center. `None` when the rect is on no connected monitor (e.g. that monitor was unplugged).
pub fn monitor_for_rect<'a>(rect: &Rect, monitors: &'a [MonitorArea]) -> Option<&'a MonitorArea> {
    monitors
        .iter()
        .map(|m| (m, m.bounds.overlap_area(rect)))
        .filter(|(_, area)| *area > 0.0)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(m, _)| m)
        .or_else(|| monitors.iter().find(|m| m.bounds.contains_point(rect.center())))
}

pub fn primary(monitors: &[MonitorArea]) -> Option<&MonitorArea> {
    monitors.iter().find(|m| m.primary).or(monitors.first())
}

/// The rect of a corner popup (B/C): pinned to the work area's bottom-right corner, with a
/// fixed margin on the right and bottom edges, on the monitor that owns the main window
/// (falling back to the primary when there is no main window). The size is capped to the work
/// area so the popup can never exceed it; content taller than the cap scrolls inside the card.
///
/// No remembered screen position is consulted: an absolute anchor saved on an older monitor
/// layout (for example the bottom-right of a 1080p display) would otherwise leave the card
/// floating mid-screen on a larger display.
pub fn corner_popup_rect(
    size: (f32, f32),
    owner: Option<&MonitorArea>,
    monitors: &[MonitorArea],
) -> Option<(usize, Rect)> {
    let monitor = owner.or_else(|| primary(monitors))?;
    let w = size.0.min(monitor.work.w);
    let h = size.1.min(monitor.work.h);
    let (x, y) = bottom_right(w, h, &monitor.work);
    Some((monitor.index, Rect::new(x, y, w, h)))
}

/// The rect of the capture dialog (A): centered on the monitor that owns the main window,
/// capped to that monitor's work area.
pub fn centered_popup_rect(
    size: (f32, f32),
    owner: Option<&MonitorArea>,
    monitors: &[MonitorArea],
) -> Option<(usize, Rect)> {
    let monitor = owner.or_else(|| primary(monitors))?;
    let w = size.0.min(monitor.work.w);
    let h = size.1.min(monitor.work.h);
    let (x, y) = centered(w, h, &monitor.work);
    Some((monitor.index, Rect::new(x, y, w, h)))
}

/// One monitor in Win32 physical pixels: what `GetWindowPlacement` / `SetWindowPlacement`
/// use, so a saved placement can be restored without crossing coordinate systems.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhysicalMonitor {
    /// Index in `EnumDisplayMonitors` order, which is gpui's `DisplayId` on Windows.
    pub index: usize,
    pub bounds: Rect,
    pub work: Rect,
    /// Effective DPI scale of this monitor (1.0 = 96 dpi).
    pub scale: f32,
    pub primary: bool,
}

/// Main window geometry remembered between launches.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SavedWindowBounds {
    /// Restored (non-maximized) rect, in gpui logical pixels — the fallback path when the
    /// physical placement below is missing from a legacy file.
    pub rect: Rect,
    pub maximized: bool,
    /// Win32 physical `rcNormalPosition`. Authoritative: restoring this with
    /// `SetWindowPlacement` never re-multiplies a rect by the wrong monitor's scale.
    #[serde(default)]
    pub physical: Option<Rect>,
}

/// Part of the saved window that must stay on a monitor for the rect to be trusted: enough of
/// the 48 px title bar to grab and move it.
const MIN_VISIBLE_W: f32 = 120.0;
const MIN_VISIBLE_H: f32 = 48.0;

/// Validates remembered bounds against the current monitors. Returns the monitor index and a
/// rect that is shrunk to fit that monitor's work area and clamped inside it, or `None` when
/// the saved rect is no longer usable (monitor gone, rect off-screen) — the caller then centers
/// the default size on the primary display.
pub fn validate_saved_bounds(
    saved: &SavedWindowBounds,
    min_size: (f32, f32),
    monitors: &[MonitorArea],
) -> Option<(usize, Rect)> {
    // Only legacy files lack a physical placement. A rejected physical rect must
    // center on primary even if its scaled logical copy overlaps another monitor.
    if saved.physical.is_some() {
        return None;
    }
    let rect = saved.rect;
    if !(rect.w.is_finite() && rect.h.is_finite() && rect.x.is_finite() && rect.y.is_finite()) {
        return None;
    }
    if rect.w < 1.0 || rect.h < 1.0 {
        return None;
    }
    // Enough title bar to grab it is the gate; among the monitors that show it, the one with
    // the largest overlap owns the window (a rect spanning two monitors belongs to the one
    // showing most of it, not to the first in enumeration order).
    let title_strip = Rect::new(rect.x, rect.y, rect.w, MIN_VISIBLE_H);
    let monitor = monitors
        .iter()
        .filter(|m| title_strip.overlap_area(&m.work) >= MIN_VISIBLE_W * MIN_VISIBLE_H)
        .max_by(|a, b| {
            title_strip
                .overlap_area(&a.work)
                .total_cmp(&title_strip.overlap_area(&b.work))
        })?;
    let work = monitor.work;
    let w = rect.w.max(min_size.0).min(work.w);
    let h = rect.h.max(min_size.1).min(work.h);
    let (x, y) = clamp_into(rect.x, rect.y, w, h, &work);
    Some((monitor.index, Rect::new(x, y, w, h)))
}

/// Validates a Win32 physical window rect against the physical monitor rects.
///
/// The visible-title rule is measured in the *target monitor's* physical pixels (48 logical px
/// of title bar at 150% is 72 physical px), so a window saved on a 150% monitor is judged with
/// the same "can the user still grab it" standard as one saved at 100%. Among the monitors
/// that show that grab area, the one with the largest overlap wins; the rect is then shrunk to
/// the monitor's minimum window size (also in physical px) and clamped into its physical work
/// area. `None` means the rect is stale (monitor removed, off-screen, only grazing an edge).
pub fn validate_physical_bounds(
    rect: Rect,
    min_size: (f32, f32),
    monitors: &[PhysicalMonitor],
) -> Option<(usize, Rect)> {
    if !(rect.w.is_finite() && rect.h.is_finite() && rect.x.is_finite() && rect.y.is_finite()) {
        return None;
    }
    if rect.w < 1.0 || rect.h < 1.0 {
        return None;
    }
    let title_overlap = |m: &PhysicalMonitor| {
        let title = Rect::new(rect.x, rect.y, rect.w, MIN_VISIBLE_H * m.scale);
        title.overlap_area(&m.bounds)
    };
    let monitor = monitors
        .iter()
        .filter(|m| {
            let need_w = MIN_VISIBLE_W * m.scale;
            let need_h = MIN_VISIBLE_H * m.scale;
            title_overlap(m) >= need_w * need_h
        })
        .max_by(|a, b| title_overlap(a).total_cmp(&title_overlap(b)))?;
    // rcNormalPosition for a normal top-level window is in workspace coordinates.
    // A top/left taskbar reduces the size but its offset is applied by Windows.
    let work = Rect::new(
        monitor.bounds.x,
        monitor.bounds.y,
        monitor.work.w,
        monitor.work.h,
    );
    let w = rect.w.max(min_size.0 * monitor.scale).min(work.w);
    let h = rect.h.max(min_size.1 * monitor.scale).min(work.h);
    let (x, y) = clamp_into(rect.x, rect.y, w, h, &work);
    Some((monitor.index, Rect::new(x, y, w, h)))
}

/// `%LOCALAPPDATA%\MagicDown\ui-window.json`: UI-local, never synced through the daemon.
fn bounds_file() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(std::path::PathBuf::from(base).join("MagicDown").join("ui-window.json"))
}

pub fn load_window_bounds() -> Option<SavedWindowBounds> {
    let text = std::fs::read_to_string(bounds_file()?).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save_window_bounds(bounds: &SavedWindowBounds) {
    let Some(path) = bounds_file() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_string_pretty(bounds) {
        // Write-then-rename so a crash mid-write never leaves a truncated file.
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_rect_key_compares_the_whole_rect_and_scale() {
        let base = PopupRectKey::new(0, Rect::new(100.0, 200.0, 400.0, 300.0), 1.0);
        assert!(base.same(&PopupRectKey::new(0, Rect::new(100.2, 199.8, 400.1, 300.2), 1.0)));
        // Taskbar moved (y), work area shrank (h), resolution changed (w), DPI changed (scale),
        // monitor changed: every one of them must trigger a re-apply.
        assert!(!base.same(&PopupRectKey::new(0, Rect::new(100.0, 240.0, 400.0, 300.0), 1.0)));
        assert!(!base.same(&PopupRectKey::new(0, Rect::new(100.0, 200.0, 400.0, 260.0), 1.0)));
        assert!(!base.same(&PopupRectKey::new(0, Rect::new(80.0, 200.0, 420.0, 300.0), 1.0)));
        assert!(!base.same(&PopupRectKey::new(0, Rect::new(100.0, 200.0, 400.0, 300.0), 1.5)));
        assert!(!base.same(&PopupRectKey::new(1, Rect::new(100.0, 200.0, 400.0, 300.0), 1.0)));
    }

    /// 1920x1080 primary with a 48 px bottom taskbar, and a 2560x1440 monitor to its right whose
    /// taskbar is docked on the left.
    fn two_monitors() -> Vec<MonitorArea> {
        vec![
            MonitorArea {
                index: 0,
                bounds: Rect::new(0.0, 0.0, 1920.0, 1080.0),
                work: Rect::new(0.0, 0.0, 1920.0, 1032.0),
                scale: 1.0,
                primary: true,
            },
            MonitorArea {
                index: 1,
                bounds: Rect::new(1920.0, 0.0, 2560.0, 1440.0),
                work: Rect::new(1980.0, 0.0, 2500.0, 1440.0),
                scale: 1.0,
                primary: false,
            },
        ]
    }

    #[test]
    fn corner_popup_opens_on_the_main_windows_monitor_above_the_taskbar() {
        let monitors = two_monitors();
        let owner = monitor_for_rect(&Rect::new(2200.0, 100.0, 1220.0, 760.0), &monitors);
        assert_eq!(owner.map(|m| m.index), Some(1));
        let (index, rect) = corner_popup_rect((520.0, 200.0), owner, &monitors).unwrap();
        assert_eq!(index, 1);
        assert_eq!(rect, Rect::new(4480.0 - 520.0 - POPUP_MARGIN, 1440.0 - 200.0 - POPUP_MARGIN, 520.0, 200.0));
        // Primary: stays above the 48 px taskbar with the fixed margin on both axes.
        let (_, rect) = corner_popup_rect((520.0, 200.0), None, &monitors).unwrap();
        assert_eq!(rect.bottom(), 1032.0 - POPUP_MARGIN);
        assert_eq!(rect.right(), 1920.0 - POPUP_MARGIN);
        assert!(rect.x >= 0.0 && rect.y >= 0.0);
    }

    #[test]
    fn corner_popup_without_a_main_window_uses_the_primary_corner() {
        let monitors = two_monitors();
        // No main window (`owner == None`): primary monitor, bottom-right work-area corner.
        let (index, rect) = corner_popup_rect((520.0, 150.0), None, &monitors).unwrap();
        assert_eq!(index, 0);
        assert_eq!(rect.x, 1920.0 - 520.0 - POPUP_MARGIN);
        assert_eq!(rect.y, 1032.0 - 150.0 - POPUP_MARGIN);
        // No monitors at all (non-Windows) has no corner to return.
        assert_eq!(corner_popup_rect((520.0, 150.0), None, &[]), None);
    }

    #[test]
    fn stale_anchors_on_an_old_monitor_layout_cannot_leave_the_card_mid_screen() {
        // A 2560x1440 work area; the old saved anchor (1360, 891) is the bottom-right corner of
        // a 1920x1080 display, which is mid-screen here. Placement ignores it entirely.
        let monitors = vec![MonitorArea {
            index: 0,
            bounds: Rect::new(0.0, 0.0, 2560.0, 1440.0),
            work: Rect::new(0.0, 0.0, 2560.0, 1392.0),
            scale: 1.0,
            primary: true,
        }];
        let (_, rect) = corner_popup_rect((520.0, 150.0), None, &monitors).unwrap();
        assert_eq!(rect, Rect::new(2560.0 - 520.0 - POPUP_MARGIN, 1392.0 - 150.0 - POPUP_MARGIN, 520.0, 150.0));
        assert!(rect.x > 1360.0 && rect.y > 891.0);
    }

    #[test]
    fn corner_popup_on_a_secondary_monitor_with_negative_origin_and_top_taskbar() {
        // Monitor left of the primary: negative origin. Taskbar docked at the top (work.y + 48)
        // and the card must sit 16 px above the work bottom and 16 px inside the right edge.
        let monitors = vec![
            MonitorArea {
                index: 0,
                bounds: Rect::new(0.0, 0.0, 2560.0, 1440.0),
                work: Rect::new(0.0, 0.0, 2560.0, 1392.0),
                scale: 1.0,
                primary: true,
            },
            MonitorArea {
                index: 1,
                bounds: Rect::new(-1920.0, 0.0, 1920.0, 1080.0),
                work: Rect::new(-1920.0, 48.0, 1920.0, 1032.0),
                scale: 1.0,
                primary: false,
            },
        ];
        // Main window on the secondary monitor (owner = secondary).
        let (index, rect) = corner_popup_rect((520.0, 150.0), Some(&monitors[1]), &monitors).unwrap();
        assert_eq!(index, 1);
        assert_eq!(rect.right(), 0.0 - POPUP_MARGIN);
        assert_eq!(rect.bottom(), (48.0 + 1032.0) - POPUP_MARGIN);
        assert!(rect.x >= -1920.0 && rect.y >= 48.0);
        // A work area offset by a negative-origin monitor stacked above the primary.
        let above = MonitorArea {
            index: 2,
            bounds: Rect::new(0.0, -1080.0, 1920.0, 1080.0),
            work: Rect::new(0.0, -1080.0, 1920.0, 1080.0),
            scale: 1.0,
            primary: false,
        };
        let (_, rect) = corner_popup_rect((520.0, 150.0), Some(&above), &[above]).unwrap();
        assert_eq!(rect.bottom(), -1080.0 + 1080.0 - POPUP_MARGIN);
        assert!(rect.y < 0.0, "card stays on the monitor above the primary");
    }

    #[test]
    fn capture_dialog_is_centered_and_never_leaves_the_work_area() {
        let monitors = two_monitors();
        let (index, rect) = centered_popup_rect((660.0, 600.0), Some(&monitors[1]), &monitors).unwrap();
        assert_eq!(index, 1);
        assert_eq!(
            (rect.x, rect.y),
            (1980.0 + (2500.0 - 660.0) / 2.0, (1440.0 - 600.0) / 2.0)
        );
        // 1366x768 at 150% is ~911x480 logical: the dialog shrinks to the work area instead of
        // hanging off the bottom or top.
        let small = vec![MonitorArea {
            index: 0,
            bounds: Rect::new(0.0, 0.0, 911.0, 512.0),
            work: Rect::new(0.0, 0.0, 911.0, 480.0),
            scale: 1.5,
            primary: true,
        }];
        let (_, rect) = centered_popup_rect((660.0, 600.0), None, &small).unwrap();
        assert_eq!(
            (rect.x, rect.y, rect.w, rect.h),
            ((911.0 - 660.0) / 2.0, 0.0, 660.0, 480.0)
        );
    }

    #[test]
    fn progress_card_grows_upward_with_content_and_never_exceeds_the_work_area() {
        let monitors = two_monitors();
        let owner = Some(&monitors[0]);
        let one_row = corner_popup_rect((520.0, 146.0), owner, &monitors).unwrap().1;
        let three_rows = corner_popup_rect((520.0, 290.0), owner, &monitors).unwrap().1;
        // Bottom edge stays fixed at the work bottom minus the fixed margin; height grows up.
        assert_eq!(one_row.bottom(), three_rows.bottom());
        assert_eq!(three_rows.bottom(), 1032.0 - POPUP_MARGIN);
        assert_eq!(three_rows.y, 1032.0 - POPUP_MARGIN - 290.0);
        // Right edge stays fixed too.
        assert_eq!(one_row.right(), three_rows.right());
        assert_eq!(three_rows.right(), 1920.0 - POPUP_MARGIN);
        // Content taller than the work area is capped to the work height and clamped inside it.
        let huge = corner_popup_rect((520.0, 5000.0), owner, &monitors).unwrap().1;
        assert_eq!(huge.h, 1032.0);
        assert_eq!(huge.y, 0.0);
        assert!(huge.y >= 0.0 && huge.bottom() <= 1032.0);
    }

    #[test]
    fn corner_popup_margin_is_exact_at_96_and_144_dpi() {
        // 2560x1440 logical equivalent at both scales: physical 2560x1440 @96 dpi and
        // physical 3840x2160 @144 dpi with a 72 physical px bottom taskbar.
        let at_96 = vec![MonitorArea::from_physical(
            0,
            Rect::new(0.0, 0.0, 2560.0, 1440.0),
            Rect::new(0.0, 0.0, 2560.0, 1392.0),
            96,
            true,
        )];
        let at_144 = vec![MonitorArea::from_physical(
            0,
            Rect::new(0.0, 0.0, 3840.0, 2160.0),
            Rect::new(0.0, 0.0, 3840.0, 2088.0),
            144,
            true,
        )];
        assert_eq!(at_96[0].scale, 1.0);
        assert_eq!(at_144[0].scale, 1.5);
        assert_eq!(at_96[0].work, at_144[0].work);
        let (_, logical_96) = corner_popup_rect((520.0, 150.0), None, &at_96).unwrap();
        let (_, logical_144) = corner_popup_rect((520.0, 150.0), None, &at_144).unwrap();
        assert_eq!(logical_96, logical_144);
        // Convert back to Win32 physical pixels: the 16 logical px margin scales with the DPI.
        let physical_96 = logical_96.scaled(at_96[0].scale);
        let physical_144 = logical_144.scaled(at_144[0].scale);
        assert_eq!(physical_96.right(), 2560.0 - 16.0);
        assert_eq!(physical_96.bottom(), 1392.0 - 16.0);
        assert_eq!(physical_144.right(), 3840.0 - 24.0);
        assert_eq!(physical_144.bottom(), 2088.0 - 24.0);
        assert_eq!((physical_96.w, physical_96.h), (520.0, 150.0));
        assert_eq!((physical_144.w, physical_144.h), (780.0, 225.0));
    }

    #[test]
    fn saved_bounds_survive_only_on_a_connected_monitor() {
        let monitors = two_monitors();
        let min = (960.0, 600.0);
        let on_secondary = SavedWindowBounds {
            rect: Rect::new(2100.0, 120.0, 1400.0, 900.0),
            maximized: true,
            physical: None,
        };
        assert_eq!(
            validate_saved_bounds(&on_secondary, min, &monitors),
            Some((1, Rect::new(2100.0, 120.0, 1400.0, 900.0)))
        );
        // Secondary unplugged: the rect is rejected so the caller centers on the primary.
        let only_primary = vec![monitors[0]];
        assert_eq!(validate_saved_bounds(&on_secondary, min, &only_primary), None);
        // A rect larger than the work area is shrunk and pulled inside it.
        let huge = SavedWindowBounds {
            rect: Rect::new(-50.0, 10.0, 2400.0, 1300.0),
            maximized: false,
            physical: None,
        };
        assert_eq!(
            validate_saved_bounds(&huge, min, &monitors),
            Some((0, Rect::new(0.0, 0.0, 1920.0, 1032.0)))
        );
        // Below the minimum size: grown back to the minimum.
        let tiny = SavedWindowBounds {
            rect: Rect::new(100.0, 100.0, 300.0, 200.0),
            maximized: false,
            physical: None,
        };
        assert_eq!(
            validate_saved_bounds(&tiny, min, &monitors).map(|(_, r)| (r.w, r.h)),
            Some(min)
        );
        // Title bar only grazing a monitor edge is not "visible".
        let grazing = SavedWindowBounds {
            rect: Rect::new(1900.0, -40.0, 800.0, 600.0),
            maximized: false,
            physical: None,
        };
        assert_eq!(validate_saved_bounds(&grazing, min, &[monitors[0]]), None);
        // Entirely off-screen (e.g. saved on a monitor left of the primary that is gone).
        let off_screen = SavedWindowBounds {
            rect: Rect::new(-2600.0, 200.0, 1280.0, 800.0),
            maximized: false,
            physical: None,
        };
        assert_eq!(validate_saved_bounds(&off_screen, min, &monitors), None);
        let nan = SavedWindowBounds {
            rect: Rect::new(f32::NAN, 0.0, 800.0, 600.0),
            maximized: false,
            physical: None,
        };
        assert_eq!(validate_saved_bounds(&nan, min, &monitors), None);
    }

    #[test]
    fn saved_bounds_round_trip_through_json() {
        let saved = SavedWindowBounds {
            rect: Rect::new(10.0, 20.0, 1280.0, 800.0),
            maximized: true,
            physical: Some(Rect::new(10.0, 20.0, 1280.0, 800.0)),
        };
        let json = serde_json::to_string(&saved).unwrap();
        assert_eq!(serde_json::from_str::<SavedWindowBounds>(&json).unwrap(), saved);
        // A file written before the physical rect was added still loads (logical fallback).
        let legacy = r#"{"rect":{"x":10.0,"y":20.0,"w":1280.0,"h":800.0},"maximized":false}"#;
        let parsed: SavedWindowBounds = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.physical, None);
        assert_eq!(parsed.rect, Rect::new(10.0, 20.0, 1280.0, 800.0));
    }

    #[test]
    fn saved_bounds_pick_the_monitor_with_the_largest_title_overlap() {
        let monitors = two_monitors();
        // 1400 px wide, starting 120 px before the secondary monitor: 120 px on monitor 0,
        // 1280 px on monitor 1. Enumeration order must not decide this.
        let spanning = SavedWindowBounds {
            rect: Rect::new(1800.0, 120.0, 1400.0, 900.0),
            maximized: false,
            physical: None,
        };
        let (index, rect) = validate_saved_bounds(&spanning, (960.0, 600.0), &monitors).unwrap();
        assert_eq!(index, 1);
        assert_eq!(rect.x, 1980.0, "clamped out of the secondary's left taskbar");
    }

    /// 1920x1080 at 100% plus a 3840x2160 monitor at 150% to its right, all in Win32 physical
    /// pixels (what `GetWindowPlacement` / `SetWindowPlacement` speak).
    fn physical_monitors() -> Vec<PhysicalMonitor> {
        vec![
            PhysicalMonitor {
                index: 0,
                bounds: Rect::new(0.0, 0.0, 1920.0, 1080.0),
                work: Rect::new(0.0, 0.0, 1920.0, 1040.0),
                scale: 1.0,
                primary: true,
            },
            PhysicalMonitor {
                index: 1,
                bounds: Rect::new(1920.0, 0.0, 3840.0, 2160.0),
                work: Rect::new(1920.0, 0.0, 3840.0, 2120.0),
                scale: 1.5,
                primary: false,
            },
        ]
    }

    #[test]
    fn invalid_physical_placement_cannot_fall_back_to_a_visible_logical_copy() {
        let saved = SavedWindowBounds {
            rect: Rect::new(100.0, 100.0, 1000.0, 620.0),
            maximized: false,
            physical: Some(Rect::new(3200.0, 100.0, 1500.0, 930.0)),
        };
        let primary = &physical_monitors()[0];
        let monitors = [MonitorArea {
            index: 0,
            bounds: primary.bounds,
            work: primary.work,
            scale: primary.scale,
            primary: true,
        }];
        assert!(validate_saved_bounds(&saved, (960.0, 600.0), &monitors).is_none());
    }

    #[test]
    fn normal_position_does_not_double_count_taskbar_offsets() {
        let mut monitor = physical_monitors()[0];
        monitor.work = Rect::new(0.0, 40.0, 1920.0, 1040.0);
        let rect = Rect::new(20.0, 0.0, 1000.0, 700.0);
        assert_eq!(
            validate_physical_bounds(rect, (960.0, 600.0), &[monitor]),
            Some((0, rect))
        );
    }

    #[test]
    fn physical_bounds_validate_across_mixed_dpi() {
        let monitors = physical_monitors();
        let min = (960.0, 600.0);

        // Saved on the 150% monitor: restored unchanged, on that monitor.
        let on_hi_dpi = Rect::new(2400.0, 200.0, 1800.0, 1200.0);
        assert_eq!(
            validate_physical_bounds(on_hi_dpi, min, &monitors),
            Some((1, on_hi_dpi))
        );

        // Saved at 100%: also unchanged.
        let on_primary = Rect::new(100.0, 100.0, 1220.0, 760.0);
        assert_eq!(
            validate_physical_bounds(on_primary, min, &monitors),
            Some((0, on_primary))
        );

        // On the 150% monitor the 960x600 logical minimum is 1440x900 physical: a smaller
        // saved rect grows to that floor and stays on the right monitor.
        let too_small = Rect::new(2000.0, 100.0, 1000.0, 700.0);
        assert_eq!(
            validate_physical_bounds(too_small, min, &monitors),
            Some((1, Rect::new(2000.0, 100.0, 1440.0, 900.0)))
        );

        // A rect wider than the work area is shrunk to fit it.
        let oversize = Rect::new(2000.0, 100.0, 9000.0, 3000.0);
        assert_eq!(
            validate_physical_bounds(oversize, min, &monitors),
            Some((1, Rect::new(1920.0, 0.0, 3840.0, 2120.0)))
        );

        // The 150% monitor was unplugged: the same rect no longer validates anywhere.
        let only_primary = vec![monitors[0]];
        assert_eq!(
            validate_physical_bounds(on_hi_dpi, min, &only_primary),
            None
        );

        // Only grazing the secondary's right edge (10 px of title bar) is not "visible".
        let grazing = Rect::new(5750.0, 100.0, 1200.0, 800.0);
        assert_eq!(validate_physical_bounds(grazing, min, &monitors), None);

        // Garbage never restores.
        assert_eq!(
            validate_physical_bounds(Rect::new(f32::NAN, 0.0, 800.0, 600.0), min, &monitors),
            None
        );
        assert_eq!(
            validate_physical_bounds(Rect::new(2000.0, 100.0, 0.0, 600.0), min, &monitors),
            None
        );
    }
}
