//! Zero-polling Win32 clipboard listener owned by the background daemon.
//!
//! Keeping this in `magicdown-daemon.exe` (instead of the UI process) means links are
//! captured even when the window is closed. The listener thread blocks in `GetMessageW`
//! and does no work until Windows posts `WM_CLIPBOARDUPDATE`; URL syntax/extension
//! validation stays in `magicdown-core::clipboard` and never performs network I/O.

use magicdown_protocol::ClipboardUrlCandidate;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Maximum number of links retained while no UI is connected.
pub const MAX_PENDING_CLIPBOARD: usize = 4;

/// How long an identical URL is treated as a duplicate copy. Distinct links copied inside
/// a burst are always forwarded; only identical text is suppressed.
const DEDUPE_WINDOW: Duration = Duration::from_secs(2);

/// Maximum number of UTF-16 units read from a single clipboard value.
const MAX_CLIPBOARD_CHARS: usize = 4096;

/// Bounded FIFO of links captured while the UI was closed.
///
/// The oldest item is dropped when the queue is full; a balloon click promotes the clicked
/// item to the back so the UI (which renders the last delivered event) shows the clicked link.
#[derive(Debug, Default)]
pub struct PendingClipboard {
    items: VecDeque<ClipboardUrlCandidate>,
}

impl PendingClipboard {
    pub fn push(&mut self, candidate: ClipboardUrlCandidate) {
        if let Some(pos) = self.items.iter().position(|c| c.url == candidate.url) {
            self.items.remove(pos);
        }
        while self.items.len() >= MAX_PENDING_CLIPBOARD {
            self.items.pop_front();
        }
        self.items.push_back(candidate);
    }

    /// Moves an existing item (or inserts the clicked one) to the end of the replay order.
    pub fn focus(&mut self, candidate: &ClipboardUrlCandidate) {
        if let Some(pos) = self.items.iter().position(|c| c.url == candidate.url) {
            if let Some(item) = self.items.remove(pos) {
                self.items.push_back(item);
            }
        } else {
            self.push(candidate.clone());
        }
    }

    /// Removes and returns every pending candidate in replay order.
    pub fn drain(&mut self) -> Vec<ClipboardUrlCandidate> {
        self.items.drain(..).collect()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }
}

/// Pure clipboard read/debounce state machine.
///
/// The debounce window starts only after a *successful* read, so a clipboard that is still
/// locked by its owner during the first update of a copy burst is retried by the next update
/// instead of being debounced away.
#[derive(Debug, Default)]
pub struct ClipboardGate {
    last_text: String,
    last_text_at: Option<Instant>,
}

impl ClipboardGate {
    /// `enabled` gates every clipboard read. There is no global debounce: every update is
    /// read, and only identical text inside [`DEDUPE_WINDOW`] is suppressed, so two distinct
    /// links copied in a burst are both forwarded.
    pub fn should_attempt(&self, enabled: bool) -> bool {
        enabled
    }

    /// Records a successful read and returns the URL to forward, if any.
    ///
    /// Identical text is suppressed only inside [`DEDUPE_WINDOW`], so copying the same link
    /// again later (or after toggling the monitor) triggers a fresh prompt.
    pub fn accept(&mut self, now: Instant, text: &str) -> Option<String> {
        let trimmed = text.trim();
        let lower = trimmed.to_ascii_lowercase();
        if trimmed.is_empty()
            || trimmed.len() > 2048
            || !(lower.starts_with("http://") || lower.starts_with("https://"))
        {
            return None;
        }
        let duplicate = self.last_text == trimmed
            && self
                .last_text_at
                .is_some_and(|last| now.duration_since(last) < DEDUPE_WINDOW);
        if duplicate {
            return None;
        }
        self.last_text = trimmed.to_string();
        self.last_text_at = Some(now);
        Some(trimmed.to_string())
    }
}

/// Handle allowing the daemon to stop the listener cleanly.
pub struct ClipboardListener {
    hwnd: Arc<std::sync::atomic::AtomicIsize>,
}

impl ClipboardListener {
    /// Posts `WM_CLOSE` so the listener removes its clipboard format listener and exits.
    pub fn shutdown(&self) {
        #[cfg(windows)]
        {
            let raw = self.hwnd.swap(0, Ordering::AcqRel);
            if raw != 0 {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        raw as windows_sys::Win32::Foundation::HWND,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                        0,
                        0,
                    );
                }
            }
        }
    }
}

/// Starts the clipboard listener thread. Candidate text is delivered on `tx` only while
/// `enabled` is set, so disabling the monitor stops clipboard reads immediately.
pub fn spawn_listener(
    tx: mpsc::UnboundedSender<String>,
    enabled: Arc<AtomicBool>,
) -> ClipboardListener {
    let hwnd = Arc::new(std::sync::atomic::AtomicIsize::new(0));

    #[cfg(windows)]
    {
        let hwnd_bg = Arc::clone(&hwnd);
        let _ = std::thread::Builder::new()
            .name("magicdown-daemon-clipboard".into())
            .spawn(move || run_listener(tx, enabled, hwnd_bg));
    }
    #[cfg(not(windows))]
    {
        let _ = (tx, enabled);
    }

    ClipboardListener { hwnd }
}

#[cfg(windows)]
fn run_listener(
    tx: mpsc::UnboundedSender<String>,
    enabled: Arc<AtomicBool>,
    hwnd_slot: Arc<std::sync::atomic::AtomicIsize>,
) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, GetClipboardData, IsClipboardFormatAvailable,
        OpenClipboard, RemoveClipboardFormatListener,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        HWND_MESSAGE, MSG, PostQuitMessage, RegisterClassW, TranslateMessage, WM_CLOSE,
        WM_CLIPBOARDUPDATE, WNDCLASSW,
    };

    const CF_UNICODETEXT: u32 = 13;

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_CLOSE {
            unsafe {
                PostQuitMessage(0);
            }
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    let class_name: Vec<u16> = "MagicDownDaemonClipboardListener\0".encode_utf16().collect();
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: class_name.as_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    unsafe { RegisterClassW(&wc) };

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return;
    }

    if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
        tracing::warn!(
            "AddClipboardFormatListener failed: {}",
            std::io::Error::last_os_error()
        );
        unsafe { DestroyWindow(hwnd) };
        return;
    }
    tracing::info!(
        "clipboard listener active (enabled={})",
        enabled.load(Ordering::Relaxed)
    );
    hwnd_slot.store(hwnd as isize, Ordering::Release);

    let mut gate = ClipboardGate::default();
    let mut msg: MSG = unsafe { std::mem::zeroed() };

    while unsafe { GetMessageW(&mut msg, hwnd, 0, 0) } > 0 {
        if msg.message == WM_CLIPBOARDUPDATE {
            let now = Instant::now();
            let is_enabled = enabled.load(Ordering::Relaxed);
            tracing::debug!("clipboard update received (enabled={is_enabled})");
            if gate.should_attempt(is_enabled)
                && let Some(text) = read_clipboard_unicode_text(CF_UNICODETEXT)
                && let Some(url) = gate.accept(now, &text)
                && tx.send(url).is_err()
            {
                break;
            }
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    hwnd_slot.store(0, Ordering::Release);
    unsafe {
        RemoveClipboardFormatListener(hwnd);
        DestroyWindow(hwnd);
    }

    fn read_clipboard_unicode_text(cf_unicode: u32) -> Option<String> {
        // A missing format is not a transient lock: do not enter the retry loop.
        if unsafe { IsClipboardFormatAvailable(cf_unicode) } == 0 {
            return None;
        }
        // The clipboard owner (browser, Explorer, PowerShell) may still hold it during the
        // first update of a copy burst; retry briefly instead of dropping the link.
        for _ in 0..6u32 {
            unsafe {
                if OpenClipboard(std::ptr::null_mut()) == 0 {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                let handle = GetClipboardData(cf_unicode);
                if handle.is_null() {
                    CloseClipboard();
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                let ptr = GlobalLock(handle) as *const u16;
                if ptr.is_null() {
                    CloseClipboard();
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                // Never scan past the allocation: GlobalSize is in bytes, and each unit is 2.
                let limit = (GlobalSize(handle) / 2).min(MAX_CLIPBOARD_CHARS);
                let mut len = 0usize;
                while len < limit && *ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(ptr, len);
                let text = String::from_utf16_lossy(slice);
                GlobalUnlock(handle);
                CloseClipboard();
                return Some(text);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use magicdown_protocol::DownloadCategory;

    fn candidate(url: &str, filename: &str) -> ClipboardUrlCandidate {
        ClipboardUrlCandidate {
            url: url.to_string(),
            filename: filename.to_string(),
            category: DownloadCategory::Archives,
        }
    }

    #[test]
    fn pending_clipboard_is_bounded_and_preserves_replay_order() {
        let mut pending = PendingClipboard::default();
        for i in 0..MAX_PENDING_CLIPBOARD + 1 {
            pending.push(candidate(
                &format!("https://example.com/f{i}.zip"),
                &format!("f{i}.zip"),
            ));
        }
        // Oldest (f0) is evicted.
        assert_eq!(pending.len(), MAX_PENDING_CLIPBOARD);
        let drained = pending.drain();
        assert_eq!(drained.first().unwrap().filename, "f1.zip");
        assert_eq!(drained.last().unwrap().filename, "f4.zip");
        assert_eq!(pending.len(), 0);
    }

    #[test]
    fn pending_clipboard_focuses_the_clicked_item_last() {
        let mut pending = PendingClipboard::default();
        let a = candidate("https://example.com/a.zip", "a.zip");
        let b = candidate("https://example.com/b.zip", "b.zip");
        let c = candidate("https://example.com/c.zip", "c.zip");
        let d = candidate("https://example.com/d.zip", "d.zip");
        pending.push(a.clone());
        pending.push(b);
        pending.push(c.clone());
        pending.push(d);
        pending.focus(&a);
        let drained = pending.drain();
        let names: Vec<_> = drained.iter().map(|c| c.filename.as_str()).collect();
        assert_eq!(names, ["b.zip", "c.zip", "d.zip", "a.zip"]);
        assert_eq!(pending.len(), 0);
    }

    #[test]
    fn pending_clipboard_deduplicates_repeated_urls() {
        let mut pending = PendingClipboard::default();
        let a = candidate("https://example.com/a.zip", "a.zip");
        let b = candidate("https://example.com/b.zip", "b.zip");
        pending.push(a.clone());
        pending.push(b);
        pending.push(a.clone());
        let drained = pending.drain();
        let urls: Vec<_> = drained.iter().map(|c| c.url.as_str()).collect();
        assert_eq!(
            urls,
            ["https://example.com/b.zip", "https://example.com/a.zip"]
        );
    }

    #[test]
    fn distinct_links_copied_in_a_burst_are_both_forwarded() {
        let t0 = Instant::now();
        let mut gate = ClipboardGate::default();
        let first = "https://example.com/releases/app-1.0.zip";
        let second = "https://example.com/releases/app-2.0.zip";

        // The first update of a copy burst may fail to read; that must not suppress later ones.
        assert!(gate.should_attempt(true));
        assert_eq!(gate.accept(t0, first).as_deref(), Some(first));
        // A different link inside the old 400 ms window must still be forwarded.
        assert_eq!(
            gate.accept(t0 + Duration::from_millis(20), second)
                .as_deref(),
            Some(second)
        );
        // Duplicate updates for the same text are suppressed by text+time, not by time alone.
        assert!(gate
            .accept(t0 + Duration::from_millis(40), second)
            .is_none());
    }

    #[test]
    fn clipboard_dedupe_is_bounded_and_respects_the_enabled_gate() {
        let t0 = Instant::now();
        let mut gate = ClipboardGate::default();
        let url = "https://example.com/releases/app.zip";
        assert!(gate.accept(t0, url).is_some());
        // Same URL inside the dedupe window is ignored.
        assert!(gate.accept(t0 + Duration::from_millis(500), url).is_none());
        // Re-copying after the window is a fresh user action.
        assert!(gate.accept(t0 + Duration::from_secs(3), url).is_some());
        // Disabled monitor never reads.
        assert!(!gate.should_attempt(false));
        assert!(gate.should_attempt(true));
        // Non-URL text is accepted into the dedupe state but never forwarded.
        assert!(
            gate.accept(t0 + Duration::from_secs(20), "just some text")
                .is_none()
        );
    }
}
