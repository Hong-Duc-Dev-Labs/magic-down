//! Win32 glue for the floating popups: topmost/no-activate placement, free-space lookup,
//! folder picking and shell actions. Kept out of the views so tests never touch a window.

use std::path::Path;

#[cfg(windows)]
mod win {
    use super::*;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows_sys::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog,
        SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE, GWLP_WNDPROC,
        HWND_TOPMOST, IsIconic, IsWindow, IsWindowVisible, SPI_SETWORKAREA, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos,
        WM_DISPLAYCHANGE,
        WM_DPICHANGED, WM_NCCALCSIZE, WM_SETTINGCHANGE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_POPUP,
    };

    static ORIGINAL_PROCS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<isize, isize>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

    /// Cached monitor list plus the raw `HMONITOR` handles in the same EnumDisplayMonitors
    /// order, invalidated on `WM_DISPLAYCHANGE` rather than re-enumerating on every UI tick.
    static MONITOR_CACHE: std::sync::LazyLock<
        std::sync::Mutex<Option<(Vec<crate::placement::MonitorArea>, Vec<isize>)>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

    pub fn invalidate_monitor_cache() {
        if let Ok(mut cache) = MONITOR_CACHE.lock() {
            *cache = None;
        }
    }

    /// Messages that can move or rescale a monitor work area. `WM_DISPLAYCHANGE` covers
    /// resolution/topology; a taskbar move or auto-hide toggle broadcasts `WM_SETTINGCHANGE`
    /// with `SPI_SETWORKAREA`; per-monitor scale changes send `WM_DPICHANGED`.
    fn message_invalidates_monitor_cache(msg: u32, wparam: WPARAM) -> bool {
        msg == WM_DISPLAYCHANGE
            || msg == WM_DPICHANGED
            || (msg == WM_SETTINGCHANGE && wparam == SPI_SETWORKAREA as WPARAM)
    }

    fn note_window_message(msg: u32, wparam: WPARAM) {
        if message_invalidates_monitor_cache(msg, wparam) {
            invalidate_monitor_cache();
        }
    }

    unsafe extern "system" fn display_change_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _uid: usize,
        _data: usize,
    ) -> LRESULT {
        note_window_message(msg, wparam);
        unsafe { windows_sys::Win32::UI::Shell::DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    /// Subclasses the main window so `WM_DISPLAYCHANGE` invalidates the cached monitor list
    /// immediately; periodic refresh then sees the new work areas on its next placement pass.
    pub fn install_display_change_hook(window: &gpui::Window) {
        let Some(hwnd) = hwnd_of(window) else {
            return;
        };
        unsafe {
            windows_sys::Win32::UI::Shell::SetWindowSubclass(
                hwnd,
                Some(display_change_proc),
                0x4D44,
                0,
            );
        }
    }

    fn original_procs() -> &'static std::sync::Mutex<std::collections::HashMap<isize, isize>> {
        &ORIGINAL_PROCS
    }

    /// GPUI reserves the invisible resize border (8 px at 100% DPI) inside popup windows by
    /// shrinking the client area in `WM_NCCALCSIZE`. For our floating cards that shows up as an
    /// offset translucent frame, so this subclass keeps the client area equal to the window
    /// rect: the card then covers the whole window and its own radius is the only outline.
    unsafe extern "system" fn popup_window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        note_window_message(msg, wparam);
        if msg == WM_NCCALCSIZE && wparam != 0 {
            return 0;
        }
        let original = original_procs()
            .lock()
            .ok()
            .and_then(|map| map.get(&(hwnd as isize)).copied())
            .unwrap_or(0);
        if original == 0 {
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        let proc: windows_sys::Win32::UI::WindowsAndMessaging::WNDPROC =
            unsafe { std::mem::transmute(original) };
        unsafe { CallWindowProcW(proc, hwnd, msg, wparam, lparam) }
    }

    fn adopt_full_client_area(hwnd: HWND) {
        unsafe {
            let previous = SetWindowLongPtrW(
                hwnd,
                GWLP_WNDPROC,
                popup_window_proc as *const () as isize,
            );
            // Idempotent: re-asserting topmost must not store our own subclass as the
            // "original" proc (that would recurse forever on the next message).
            if previous != 0 && previous != popup_window_proc as *const () as isize {
                if let Ok(mut map) = original_procs().lock() {
                    map.insert(hwnd as isize, previous);
                }
            }
            // Recompute the non-client area; our subclass answers WM_NCCALCSIZE with zero
            // insets, so the client rect becomes the whole window.
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_FLAGS | SWP_FRAMECHANGED,
            );
        }
    }

    pub fn wide(value: &str) -> Vec<u16> {
        OsStr::new(value).encode_wide().chain(Some(0)).collect()
    }

    /// `SET_WINDOW_POS_FLAGS` keeps geometry; only the z-order changes.
    const SWP_FLAGS: u32 = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;

    /// Makes a GPUI popup window topmost and frameless-to-the-edge. `no_activate` adds
    /// `WS_EX_NOACTIVATE` for the HUD cards (B/C), which must never steal focus; the capture
    /// dialog (A) is a form and passes `false`, so clicking back into it re-activates it and
    /// keystrokes land in its fields.
    pub fn make_popup_topmost(window: &mut gpui::Window, no_activate: bool) {
        let Ok(handle) = <gpui::Window as HasWindowHandle>::window_handle(window) else {
            return;
        };
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return;
        };
        let hwnd = win32.hwnd.get() as HWND;
        unsafe {
            let ex_style = windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                hwnd,
                GWL_EXSTYLE,
            );
            let mut desired = ex_style | WS_EX_TOOLWINDOW as isize | 0x0000_0008; // WS_EX_TOPMOST
            if no_activate {
                desired |= WS_EX_NOACTIVATE as isize;
            } else {
                desired &= !(WS_EX_NOACTIVATE as isize);
            }
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, desired);
        }
        adopt_full_client_area(hwnd);
    }

    /// Whether Win32 says this popup owns the foreground. GPUI's own active flag can be true for
    /// a `WS_EX_NOACTIVATE` card that Windows never actually activated.
    pub fn popup_is_foreground(window: &gpui::Window) -> bool {
        let Some(hwnd) = hwnd_of(window) else {
            return false;
        };
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() == hwnd }
    }

    /// Drops `WS_EX_NOACTIVATE` so the card can take the foreground. Called on the user's first
    /// click: the style keeps the card from stealing focus when it appears, but it also blocks
    /// `SetForegroundWindow`, so `Esc`/`Tab` never reached a clicked card while another app owned
    /// the foreground.
    pub fn allow_popup_activation(window: &gpui::Window) {
        let Some(hwnd) = hwnd_of(window) else {
            return;
        };
        unsafe {
            let style =
                windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style & !(WS_EX_NOACTIVATE as isize));
        }
    }

    struct PopupMove {
        hwnd: isize,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    }

    /// Serialises live popup moves on a worker so `SetWindowPos` never runs while the UI thread
    /// is inside a gpui window update: Win32 sends `WM_SIZE` synchronously, and gpui's resize
    /// callback cannot lease the already-leased window, leaving the viewport at its old size.
    static POPUP_MOVER: std::sync::LazyLock<
        std::sync::Mutex<std::sync::mpsc::Sender<PopupMove>>,
    > = std::sync::LazyLock::new(|| {
        let (tx, rx) = std::sync::mpsc::channel::<PopupMove>();
        let _ = std::thread::Builder::new()
            .name("magicdown-popup-mover".into())
            .spawn(move || {
                while let Ok(mv) = rx.recv() {
                    unsafe {
                        SetWindowPos(
                            mv.hwnd as HWND,
                            std::ptr::null_mut(),
                            mv.x,
                            mv.y,
                            mv.width,
                            mv.height,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
            });
        std::sync::Mutex::new(tx)
    });

    fn popup_move_request(
        window: &gpui::Window,
        logical_x: f32,
        logical_y: f32,
        logical_width: f32,
        logical_height: f32,
        monitor_scale: f32,
    ) -> Option<PopupMove> {
        let handle = <gpui::Window as HasWindowHandle>::window_handle(window).ok()?;
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return None;
        };
        let scale = if monitor_scale.is_finite() && monitor_scale > 0.0 {
            monitor_scale
        } else {
            window.scale_factor()
        };
        Some(PopupMove {
            hwnd: win32.hwnd.get() as isize,
            x: (logical_x * scale).round() as i32,
            y: (logical_y * scale).round() as i32,
            width: (logical_width * scale).round() as i32,
            height: (logical_height * scale).round() as i32,
        })
    }

    /// Places a popup at an exact logical rect on a monitor with `monitor_scale` (1.0 = 96 dpi).
    ///
    /// The client area equals the window rect after [`make_popup_topmost`], so Win32 physical
    /// `SetWindowPos` is exact: no GPUI border-offset shift, and the right/bottom margin is the
    /// requested logical margin scaled by the target monitor rather than by whatever DPI the
    /// window happened to be created on. Live resizes run on the mover worker; see
    /// [`POPUP_MOVER`].
    pub fn set_popup_rect(
        window: &mut gpui::Window,
        logical_x: f32,
        logical_y: f32,
        logical_width: f32,
        logical_height: f32,
        monitor_scale: f32,
    ) {
        let Some(mv) =
            popup_move_request(window, logical_x, logical_y, logical_width, logical_height, monitor_scale)
        else {
            return;
        };
        if let Ok(tx) = POPUP_MOVER.lock() {
            let _ = tx.send(mv);
        }
    }

    /// Synchronous variant used only during `open_window` construction (no update lease is
    /// active yet, and the window should be at its final rect before the first frame).
    pub fn set_popup_rect_now(
        window: &mut gpui::Window,
        logical_x: f32,
        logical_y: f32,
        logical_width: f32,
        logical_height: f32,
        monitor_scale: f32,
    ) {
        let Some(mv) =
            popup_move_request(window, logical_x, logical_y, logical_width, logical_height, monitor_scale)
        else {
            return;
        };
        unsafe {
            SetWindowPos(
                mv.hwnd as HWND,
                std::ptr::null_mut(),
                mv.x,
                mv.y,
                mv.width,
                mv.height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    fn hwnd_of(window: &gpui::Window) -> Option<HWND> {
        let handle = <gpui::Window as HasWindowHandle>::window_handle(window).ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get() as HWND),
            _ => None,
        }
    }

    /// Re-asserts `HWND_TOPMOST` without touching geometry or activation. Used after a native
    /// folder dialog closes, because the shell dialog host can leave its own window above the
    /// popup that owned the modal.
    pub fn reassert_popup_topmost(window: &gpui::Window) {
        let Some(hwnd) = hwnd_of(window) else {
            return;
        };
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    /// Places (or re-places) a centered popup on the monitor it currently belongs to, clamping
    /// the size to that monitor's work area, and returns the placement now in effect.
    /// Compares the full rect + monitor scale against `applied`, so a work-area, taskbar or
    /// DPI change re-applies even when the popup's own height did not change.
    pub fn apply_centered_popup(
        window: &mut gpui::Window,
        logical_width: f32,
        logical_height: f32,
        applied: Option<crate::placement::PopupRectKey>,
    ) -> Option<crate::placement::PopupRectKey> {
        let monitors = monitor_areas();
        let owner = window_monitor_index(window)
            .and_then(|index| monitors.iter().find(|m| m.index == index));
        let Some((index, rect)) = crate::placement::centered_popup_rect(
            (logical_width, logical_height),
            owner,
            &monitors,
        ) else {
            return applied;
        };
        let scale = monitors
            .iter()
            .find(|m| m.index == index)
            .map(|m| m.scale)
            .unwrap_or(1.0);
        let key = crate::placement::PopupRectKey::new(index, rect, scale);
        if applied.is_some_and(|previous| previous.same(&key)) {
            return applied;
        }
        set_popup_rect(window, rect.x, rect.y, rect.w, rect.h, scale);
        Some(key)
    }

    /// Raw HWND of a gpui window as an isize that can be carried by the view loop.
    pub fn window_hwnd(window: &gpui::Window) -> Option<isize> {
        hwnd_of(window).map(|hwnd| hwnd as isize)
    }

    /// Whether the mouse pointer is over the top-level window `hwnd` right now (Windows
    /// `WindowFromPoint`, so a covering window counts as not hovered and child hitboxes on the
    /// card cannot end the hover early).
    pub fn cursor_over_window(hwnd: isize) -> bool {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GA_ROOT, GetAncestor, GetCursorPos, WindowFromPoint,
        };
        if hwnd == 0 {
            return false;
        }
        let mut point = POINT { x: 0, y: 0 };
        let under = unsafe {
            if GetCursorPos(&mut point) == 0 {
                return false;
            }
            WindowFromPoint(point)
        };
        if under.is_null() {
            return false;
        }
        unsafe { GetAncestor(under, GA_ROOT) == hwnd as HWND }
    }

    /// Cached monitors in `EnumDisplayMonitors` order (gpui's `DisplayId` index on Windows),
    /// each with its bounds and work area in that monitor's logical pixels. Refreshed only
    /// after `WM_DISPLAYCHANGE` invalidates the cache.
    pub fn monitor_areas() -> Vec<crate::placement::MonitorArea> {
        if let Ok(cache) = MONITOR_CACHE.lock()
            && let Some((areas, _)) = cache.as_ref()
        {
            return areas.clone();
        }
        let (areas, handles) = enumerate_monitor_areas();
        if let Ok(mut cache) = MONITOR_CACHE.lock() {
            *cache = Some((areas.clone(), handles));
        }
        areas
    }

    fn enumerate_monitor_areas() -> (Vec<crate::placement::MonitorArea>, Vec<isize>) {
        use crate::placement::MonitorArea;
        use windows_sys::Win32::Foundation::{BOOL, RECT};
        use windows_sys::Win32::Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
        };
        use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
        use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

        unsafe extern "system" fn collect(
            monitor: HMONITOR,
            _: HDC,
            _: *mut RECT,
            data: LPARAM,
        ) -> BOOL {
            let list = unsafe { &mut *(data as *mut Vec<HMONITOR>) };
            list.push(monitor);
            1
        }

        let mut handles: Vec<HMONITOR> = Vec::new();
        unsafe {
            EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null(),
                Some(collect),
                &mut handles as *mut _ as LPARAM,
            );
        }
        let physical = |r: RECT| {
            crate::placement::Rect::new(
                r.left as f32,
                r.top as f32,
                (r.right - r.left) as f32,
                (r.bottom - r.top) as f32,
            )
        };
        let raw_handles: Vec<isize> = handles.iter().map(|h| *h as isize).collect();
        let areas = handles
            .into_iter()
            .enumerate()
            .filter_map(|(index, monitor)| unsafe {
                let mut info: MONITORINFO = std::mem::zeroed();
                info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                if GetMonitorInfoW(monitor, &mut info) == 0 {
                    return None;
                }
                let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
                let dpi = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
                    >= 0
                    && dpi_x > 0
                {
                    dpi_x
                } else {
                    96
                };
                Some(MonitorArea::from_physical(
                    index,
                    physical(info.rcMonitor),
                    physical(info.rcWork),
                    dpi,
                    info.dwFlags & MONITORINFOF_PRIMARY != 0,
                ))
            })
            .collect();
        (areas, raw_handles)
    }

    /// Monitors in `EnumDisplayMonitors` order with their bounds, work area and DPI scale in
    /// **Win32 physical pixels**. `GetWindowPlacement`/`SetWindowPlacement` use exactly these
    /// coordinates, so a saved placement is validated and restored without any DPI division.
    pub fn physical_monitor_areas() -> Vec<crate::placement::PhysicalMonitor> {
        use crate::placement::{PhysicalMonitor, Rect};
        use windows_sys::Win32::Foundation::{BOOL, RECT};
        use windows_sys::Win32::Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
        };
        use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
        use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

        unsafe extern "system" fn collect(
            monitor: HMONITOR,
            _: HDC,
            _: *mut RECT,
            data: LPARAM,
        ) -> BOOL {
            let list = unsafe { &mut *(data as *mut Vec<HMONITOR>) };
            list.push(monitor);
            1
        }

        let mut handles: Vec<HMONITOR> = Vec::new();
        unsafe {
            EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null(),
                Some(collect),
                &mut handles as *mut _ as LPARAM,
            );
        }
        let physical = |r: RECT| {
            Rect::new(
                r.left as f32,
                r.top as f32,
                (r.right - r.left) as f32,
                (r.bottom - r.top) as f32,
            )
        };
        handles
            .into_iter()
            .enumerate()
            .filter_map(|(index, monitor)| unsafe {
                let mut info: MONITORINFO = std::mem::zeroed();
                info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                if GetMonitorInfoW(monitor, &mut info) == 0 {
                    return None;
                }
                let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
                let scale = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
                    >= 0
                    && dpi_x > 0
                {
                    dpi_x as f32 / 96.0
                } else {
                    1.0
                };
                Some(PhysicalMonitor {
                    index,
                    bounds: physical(info.rcMonitor),
                    work: physical(info.rcWork),
                    scale,
                    primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
                })
            })
            .collect()
    }

    /// Win32 `GetWindowPlacement`: the physical rect to restore when the window is not
    /// maximized, and whether it is maximized right now. `None` when the handle is not a Win32
    /// window or the call fails (the caller keeps gpui's logical rect as a fallback).
    pub fn window_placement(window: &gpui::Window) -> Option<(crate::placement::Rect, bool)> {
        use crate::placement::Rect;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowPlacement, SW_SHOWMAXIMIZED, WINDOWPLACEMENT,
        };
        let hwnd = hwnd_of(window)?;
        let mut placement: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
        placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        let ok = unsafe { GetWindowPlacement(hwnd, &mut placement) };
        if ok == 0 {
            return None;
        }
        let r = placement.rcNormalPosition;
        Some((
            Rect::new(
                r.left as f32,
                r.top as f32,
                (r.right - r.left) as f32,
                (r.bottom - r.top) as f32,
            ),
            placement.showCmd == SW_SHOWMAXIMIZED as u32,
        ))
    }

    /// Restores a saved physical placement with `SetWindowPlacement`, which takes physical
    /// screen coordinates and therefore bypasses gpui's logical->device conversion at window
    /// creation (that one applies the *creation* monitor's DPI to a rect saved on another).
    /// Returns whether Win32 accepted the placement.
    pub fn set_window_placement(window: &gpui::Window, rect: crate::placement::Rect, maximized: bool) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SW_SHOWMAXIMIZED, SW_SHOWNORMAL, SetWindowPlacement, WINDOWPLACEMENT,
        };
        let Some(hwnd) = hwnd_of(window) else {
            return false;
        };
        let mut placement: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
        placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        placement.flags = 0;
        placement.showCmd = if maximized {
            SW_SHOWMAXIMIZED as u32
        } else {
            SW_SHOWNORMAL as u32
        };
        if rect.w <= 1.0 || rect.h <= 1.0 {
            return false;
        }
        placement.rcNormalPosition = windows_sys::Win32::Foundation::RECT {
            left: rect.x.round() as i32,
            top: rect.y.round() as i32,
            right: (rect.x + rect.w).round() as i32,
            bottom: (rect.y + rect.h).round() as i32,
        };
        unsafe { SetWindowPlacement(hwnd, &placement) != 0 }
    }

    /// Index (into [`monitor_areas`]) of the monitor showing most of `window`.
    pub fn window_monitor_index(window: &gpui::Window) -> Option<usize> {
        use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
        let hwnd = hwnd_of(window)?;
        let target = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) } as isize;
        // Ensure the cache is populated, then reuse its handles (no EnumDisplayMonitors).
        let _ = monitor_areas();
        let cache = MONITOR_CACHE.lock().ok()?;
        let (_, handles) = cache.as_ref()?;
        handles.iter().position(|m| *m == target)
    }

    /// `HIGHCONTRASTW` (declared here so no extra windows-sys feature is needed).
    #[repr(C)]
    struct HighContrast {
        cb_size: u32,
        dw_flags: u32,
        default_scheme: *mut u16,
    }

    /// System colors when Windows high contrast is on, `None` otherwise.
    pub fn high_contrast_colors() -> Option<crate::theme::SystemColors> {
        use windows_sys::Win32::Graphics::Gdi::{
            COLOR_BTNFACE, COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_HOTLIGHT,
            COLOR_WINDOW, COLOR_WINDOWTEXT, GetSysColor,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::SystemParametersInfoW;
        const SPI_GETHIGHCONTRAST: u32 = 0x0042;
        const HCF_HIGHCONTRASTON: u32 = 0x0000_0001;
        let mut hc = HighContrast {
            cb_size: std::mem::size_of::<HighContrast>() as u32,
            dw_flags: 0,
            default_scheme: std::ptr::null_mut(),
        };
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETHIGHCONTRAST,
                hc.cb_size,
                &mut hc as *mut _ as *mut core::ffi::c_void,
                0,
            )
        };
        if ok == 0 || hc.dw_flags & HCF_HIGHCONTRASTON == 0 {
            return None;
        }
        // COLORREF is 0x00BBGGRR.
        let color = |index| {
            let c = unsafe { GetSysColor(index) };
            ((c & 0xff) << 16) | (c & 0xff00) | ((c >> 16) & 0xff)
        };
        Some(crate::theme::SystemColors {
            window: color(COLOR_WINDOW),
            window_text: color(COLOR_WINDOWTEXT),
            highlight: color(COLOR_HIGHLIGHT),
            highlight_text: color(COLOR_HIGHLIGHTTEXT),
            gray_text: color(COLOR_GRAYTEXT),
            button_face: color(COLOR_BTNFACE),
            hot_light: color(COLOR_HOTLIGHT),
        })
    }

    /// Raw `SHQueryUserNotificationState` result (`QUNS_*`), `None` if the query failed.
    pub fn user_notification_state() -> Option<i32> {
        use windows_sys::Win32::UI::Shell::SHQueryUserNotificationState;
        let mut state = 0i32;
        let hr = unsafe { SHQueryUserNotificationState(&mut state) };
        (hr >= 0).then_some(state)
    }

    fn drive_root(path: &str) -> Vec<u16> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return wide("C:\\");
        }
        let mut root = String::new();
        for ch in trimmed.chars() {
            root.push(ch);
            if ch == '\\' || ch == '/' {
                break;
            }
        }
        if !root.ends_with('\\') && !root.ends_with('/') {
            root.push('\\');
        }
        wide(&root)
    }

    /// Free bytes on the volume that holds `path` (`None` when the drive is unreachable).
    pub fn free_bytes(path: &str) -> Option<u64> {
        let root = drive_root(path);
        let mut available = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                root.as_ptr(),
                &mut available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(available)
    }

    const IID_IFILEOPENDIALOG: windows_sys::core::GUID =
        windows_sys::core::GUID::from_u128(0xd57c7288_d4ad_4768_be02_9d969532d960);
    const IID_ISHELLITEM: windows_sys::core::GUID =
        windows_sys::core::GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);

    /// Reads one COM vtable slot from an interface pointer.
    unsafe fn com_slot<T: Copy>(this: *mut core::ffi::c_void, index: usize) -> T {
        let vtable = unsafe { *(this as *const *const *const core::ffi::c_void) };
        let slot = unsafe { *vtable.add(index) };
        unsafe { std::mem::transmute_copy(&slot) }
    }

    /// The dialog owner: the invoking popup/window while it is visible and not minimized,
    /// otherwise a fresh hidden top-level owner that belongs to nobody (so Windows can never
    /// fall back to showing or activating the main app window). A hidden owner is visible to
    /// the shell only as the modal parent; it is never shown itself and is destroyed as soon
    /// as the dialog closes.
    fn dialog_owner(requested: HWND) -> (HWND, bool) {
        if !requested.is_null()
            && unsafe { IsWindow(requested) } != 0
            && unsafe { IsWindowVisible(requested) } != 0
            && unsafe { IsIconic(requested) } == 0
        {
            return (requested, false);
        }
        let class = wide("STATIC");
        let name = wide("MagicDownFolderPickerOwner");
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let owner = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class.as_ptr(),
                name.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            )
        };
        (owner, !owner.is_null())
    }

    /// Runs the modern `IFileOpenDialog` folder picker on the calling thread (an STA) with an
    /// explicit Win32 owner. `IFileOpenDialog::Show(owner)` is the only reliable way to keep
    /// the dialog parented to the popup (or to a hidden owner) instead of an unrelated window.
    unsafe fn pick_folder_dialog(
        initial: Option<String>,
        title: &str,
        requested_owner: HWND,
    ) -> Option<std::path::PathBuf> {
        let initialized =
            unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        if initialized < 0 {
            return None;
        }
        let (owner, temp_owner) = dialog_owner(requested_owner);

        let mut dialog: *mut core::ffi::c_void = std::ptr::null_mut();
        let create_hr = unsafe {
            CoCreateInstance(
                &FileOpenDialog,
                std::ptr::null_mut(),
                CLSCTX_ALL,
                &IID_IFILEOPENDIALOG,
                &mut dialog,
            )
        };
        let mut picked = None;
        if create_hr >= 0 && !dialog.is_null() {
            unsafe {
                let release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32 =
                    com_slot(dialog, 2);
                let show: unsafe extern "system" fn(*mut core::ffi::c_void, HWND) -> i32 =
                    com_slot(dialog, 3);
                let set_options: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> i32 =
                    com_slot(dialog, 9);
                let set_folder: unsafe extern "system" fn(
                    *mut core::ffi::c_void,
                    *mut core::ffi::c_void,
                ) -> i32 = com_slot(dialog, 12);
                let set_title: unsafe extern "system" fn(
                    *mut core::ffi::c_void,
                    *const u16,
                ) -> i32 = com_slot(dialog, 17);
                let get_result: unsafe extern "system" fn(
                    *mut core::ffi::c_void,
                    *mut *mut core::ffi::c_void,
                ) -> i32 = com_slot(dialog, 20);

                let _ = set_options(
                    dialog,
                    FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR,
                );
                if !title.trim().is_empty() {
                    let title_wide = wide(title);
                    let _ = set_title(dialog, title_wide.as_ptr());
                }
                if let Some(folder) = initial.filter(|s| !s.trim().is_empty()) {
                    let folder_wide = wide(&folder);
                    let mut item: *mut core::ffi::c_void = std::ptr::null_mut();
                    if SHCreateItemFromParsingName(
                        folder_wide.as_ptr(),
                        std::ptr::null_mut(),
                        &IID_ISHELLITEM,
                        &mut item,
                    ) >= 0
                        && !item.is_null()
                    {
                        let _ = set_folder(dialog, item);
                        let release_item: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32 =
                            com_slot(item, 2);
                        release_item(item);
                    }
                }

                if show(dialog, owner) >= 0 {
                    let mut item: *mut core::ffi::c_void = std::ptr::null_mut();
                    if get_result(dialog, &mut item) >= 0 && !item.is_null() {
                        // IShellItem vtable: IUnknown 0-2, BindToHandler 3, GetParent 4,
                        // GetDisplayName 5. Slot 4 is GetParent and would crash or yield null.
                        let get_display_name: unsafe extern "system" fn(
                            *mut core::ffi::c_void,
                            i32,
                            *mut *mut u16,
                        ) -> i32 = com_slot(item, 5);
                        let mut raw: *mut u16 = std::ptr::null_mut();
                        if get_display_name(item, SIGDN_FILESYSPATH, &mut raw) >= 0
                            && !raw.is_null()
                        {
                            let mut len = 0usize;
                            while *raw.add(len) != 0 {
                                len += 1;
                            }
                            let path = String::from_utf16_lossy(std::slice::from_raw_parts(
                                raw, len,
                            ));
                            CoTaskMemFree(raw as *const core::ffi::c_void);
                            if !path.trim().is_empty() {
                                picked = Some(std::path::PathBuf::from(path));
                            }
                        }
                        let release_item: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32 =
                            com_slot(item, 2);
                        release_item(item);
                    }
                }
                release(dialog);
            }
        }
        if temp_owner && !owner.is_null() {
            unsafe {
                DestroyWindow(owner);
            }
        }
        if initialized >= 0 {
            unsafe { CoUninitialize() };
        }
        picked
    }

    /// Opens the folder picker with an explicit owner, never via gpui's active-window lookup
    /// (which can select the main app window while a popup or no window owns the foreground).
    pub fn pick_folder(
        initial: Option<String>,
        title: String,
        owner: Option<&gpui::Window>,
    ) -> tokio::sync::oneshot::Receiver<Option<std::path::PathBuf>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let owner_raw = owner
            .and_then(hwnd_of)
            .map(|hwnd| hwnd as isize)
            .unwrap_or(0);
        let spawned = std::thread::Builder::new()
            .name("magicdown-folder-picker".into())
            .spawn(move || {
                let owner = owner_raw as HWND;
                let picked = unsafe { pick_folder_dialog(initial, &title, owner) };
                let _ = tx.send(picked);
            });
        if spawned.is_err() {
            // rx resolves to Err, which callers treat as "cancelled".
        }
        rx
    }

    /// Opens Explorer with `path` selected (or the folder itself when nothing is selected).
    pub fn reveal_in_explorer(path: &Path) {
        let mut args: Vec<String> = Vec::new();
        if path.is_dir() {
            args.push(path.to_string_lossy().to_string());
        } else {
            args.push("/select,".to_string());
            args.push(path.to_string_lossy().to_string());
        }
        let _ = std::process::Command::new("explorer")
            .args(&args)
            .creation_flags(0x0800_0000)
            .spawn();
    }

    /// Opens a completed file with its default application (shell association).
    pub fn open_path(path: &Path) {
        let mut command = std::process::Command::new("cmd");
        command
            .arg("/C")
            .arg("start")
            .arg("")
            .arg(path)
            .creation_flags(0x0800_0000);
        let _ = command.spawn();
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn work_area_dpi_and_display_messages_invalidate_the_monitor_cache() {
            // Prime the cache through the public path (enumerates real monitors on Windows).
            let _ = monitor_areas();
            assert!(MONITOR_CACHE.lock().unwrap().is_some());

            // An unrelated setting change keeps the cache.
            note_window_message(WM_SETTINGCHANGE, 0);
            assert!(MONITOR_CACHE.lock().unwrap().is_some());

            // Taskbar moved / auto-hide toggled.
            note_window_message(WM_SETTINGCHANGE, SPI_SETWORKAREA as WPARAM);
            assert!(MONITOR_CACHE.lock().unwrap().is_none());

            let _ = monitor_areas();
            note_window_message(WM_DPICHANGED, 0);
            assert!(MONITOR_CACHE.lock().unwrap().is_none());

            let _ = monitor_areas();
            note_window_message(WM_DISPLAYCHANGE, 0);
            assert!(MONITOR_CACHE.lock().unwrap().is_none());
        }
    }
}

#[cfg(windows)]
pub use win::{
    allow_popup_activation, cursor_over_window, free_bytes, high_contrast_colors,
    install_display_change_hook, make_popup_topmost, monitor_areas,
    open_path, physical_monitor_areas, pick_folder,
    apply_centered_popup, popup_is_foreground, reassert_popup_topmost, reveal_in_explorer,
    set_popup_rect, set_popup_rect_now, set_window_placement, user_notification_state,
    window_hwnd, window_monitor_index, window_placement,
};

#[cfg(not(windows))]
pub fn make_popup_topmost(_window: &mut gpui::Window, _no_activate: bool) {}

#[cfg(not(windows))]
pub fn allow_popup_activation(_window: &gpui::Window) {}

#[cfg(not(windows))]
pub fn popup_is_foreground(_window: &gpui::Window) -> bool {
    true
}

#[cfg(not(windows))]
pub fn install_display_change_hook(_window: &gpui::Window) {}

#[cfg(not(windows))]
pub fn invalidate_monitor_cache() {}

#[cfg(not(windows))]
pub fn monitor_areas() -> Vec<crate::placement::MonitorArea> {
    Vec::new()
}

#[cfg(not(windows))]
pub fn window_monitor_index(_window: &gpui::Window) -> Option<usize> {
    None
}

#[cfg(not(windows))]
pub fn physical_monitor_areas() -> Vec<crate::placement::PhysicalMonitor> {
    Vec::new()
}

#[cfg(not(windows))]
pub fn window_placement(_window: &gpui::Window) -> Option<(crate::placement::Rect, bool)> {
    None
}

#[cfg(not(windows))]
pub fn set_window_placement(
    _window: &gpui::Window,
    _rect: crate::placement::Rect,
    _maximized: bool,
) -> bool {
    false
}

#[cfg(not(windows))]
pub fn high_contrast_colors() -> Option<crate::theme::SystemColors> {
    None
}

#[cfg(not(windows))]
pub fn user_notification_state() -> Option<i32> {
    None
}

#[cfg(not(windows))]
pub fn set_popup_rect(
    _window: &mut gpui::Window,
    _logical_x: f32,
    _logical_y: f32,
    _logical_width: f32,
    _logical_height: f32,
    _monitor_scale: f32,
) {
}

#[cfg(not(windows))]
pub fn set_popup_rect_now(
    _window: &mut gpui::Window,
    _logical_x: f32,
    _logical_y: f32,
    _logical_width: f32,
    _logical_height: f32,
    _monitor_scale: f32,
) {
}

#[cfg(not(windows))]
pub fn free_bytes(_path: &str) -> Option<u64> {
    None
}

#[cfg(not(windows))]
pub fn reassert_popup_topmost(_window: &gpui::Window) {}

#[cfg(not(windows))]
pub fn apply_centered_popup(
    _window: &mut gpui::Window,
    _logical_width: f32,
    _logical_height: f32,
    applied: Option<crate::placement::PopupRectKey>,
) -> Option<crate::placement::PopupRectKey> {
    applied
}

#[cfg(not(windows))]
pub fn window_hwnd(_window: &gpui::Window) -> Option<isize> {
    None
}

#[cfg(not(windows))]
pub fn cursor_over_window(_hwnd: isize) -> bool {
    false
}

#[cfg(not(windows))]
pub fn pick_folder(
    _initial: Option<String>,
    _title: String,
    _owner: Option<&gpui::Window>,
) -> tokio::sync::oneshot::Receiver<Option<std::path::PathBuf>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let _ = tx.send(None);
    rx
}

#[cfg(not(windows))]
pub fn reveal_in_explorer(_path: &Path) {}

#[cfg(not(windows))]
pub fn open_path(_path: &Path) {}
