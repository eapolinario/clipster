//! Where the user is typing.
//!
//! Clipster used to open next to the mouse pointer, which is only a proxy for
//! where the pasted text will land — the two drift apart as soon as you
//! alt-tab, or type near the bottom of the screen. This module answers the
//! sharper question: *where is the insertion point?* [`position`] then opens
//! the window just clear of it, so the window never covers the line being
//! typed.
//!
//! [`position`]: crate::position
//!
//! Windows exposes the caret two different ways, and both are needed:
//!
//! * [`GetGUIThreadInfo`] reports `rcCaret` for apps that use the classic Win32
//!   caret — Notepad and most native controls. It is a cheap, in-process read.
//! * Everything drawing its own caret — Chromium (Edge, Chrome, VS Code,
//!   Electron), Windows Terminal, WinUI — reports nothing there, and needs UI
//!   Automation's `TextPattern` instead.
//!
//! Measured on a Snapdragon X laptop: the Win32 read is immediate, and a warm
//! UI Automation query is 2-15 ms. The *first* UI Automation call costs ~230 ms
//! because it initializes the client stack, so the worker below does one
//! throwaway query at startup and the user never pays for it.
//!
//! UI Automation is a cross-process call into an app that may be busy, hung, or
//! showing a modal, so it never runs on the UI thread. A dedicated MTA worker
//! owns the automation client, and callers wait only as long as they choose to
//! (see `CARET_BUDGET`); a late or missing answer just means the window opens
//! next to the pointer, exactly as it did before.
//!
//! [`GetGUIThreadInfo`]: https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-getguithreadinfo

use std::time::Duration;

use crate::position::Rect;

/// The caret reader: a handle onto the worker thread that owns the UI
/// Automation client. Managed as Tauri state and shared by every summon.
pub struct CaretService {
    #[cfg(windows)]
    tx: std::sync::mpsc::Sender<Request>,
}

#[cfg(windows)]
struct Request {
    /// The window that held focus just before Clipster was summoned, as a raw
    /// HWND value (see [`crate::focus`]). `None` falls back to whatever is in
    /// the foreground at the moment the worker looks.
    foreground: Option<isize>,
    reply: std::sync::mpsc::SyncSender<Option<Rect>>,
}

impl CaretService {
    /// Start the worker and warm the automation client.
    #[cfg(windows)]
    pub fn spawn() -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<Request>();
        // A failed thread spawn is not worth aborting startup over: every
        // `anchor` call then fails to send and the pointer fallback takes over.
        if let Err(e) = std::thread::Builder::new()
            .name("clipster-caret".to_string())
            .spawn(move || imp::worker(rx))
        {
            eprintln!("clipster: could not start the caret reader: {e}");
        }
        Self { tx }
    }

    #[cfg(not(windows))]
    pub fn spawn() -> Self {
        Self {}
    }

    /// The caret's screen rect, or `None` when the focused app reports no
    /// caret (a canvas, a game, the desktop) or does not answer within
    /// `budget`.
    ///
    /// A timeout leaves the worker still working on the stale request, so the
    /// next summon may also fall back; that self-corrects once the app answers,
    /// and is strictly better than freezing the window the user just asked for.
    #[cfg(windows)]
    pub fn anchor(&self, foreground: Option<isize>, budget: Duration) -> Option<Rect> {
        let (reply, answer) = std::sync::mpsc::sync_channel(1);
        self.tx.send(Request { foreground, reply }).ok()?;
        answer.recv_timeout(budget).ok().flatten()
    }

    #[cfg(not(windows))]
    pub fn anchor(&self, _foreground: Option<isize>, _budget: Duration) -> Option<Rect> {
        None
    }
}

/// Turn a UI Automation bounding rectangle (`[left, top, width, height]`, in
/// physical screen pixels) into a [`Rect`], rejecting the ones that describe no
/// real place on screen.
///
/// Apps genuinely return junk here. Chromium reports
/// `(inf, inf, -inf, -inf)` for the first instant after a field takes focus,
/// and an offscreen or collapsed range can report a zero height. Anchoring on
/// any of those would fling the window into a corner, so they are treated the
/// same as "no caret" and fall through to the pointer.
fn from_bounding_rect(values: [f64; 4]) -> Option<Rect> {
    let [left, top, width, height] = values;
    if !values.iter().all(|v| v.is_finite()) {
        return None;
    }
    // A caret has no width but always has height; a rect with neither is a
    // placeholder, not a location.
    if height <= 0.0 || width < 0.0 {
        return None;
    }
    // Comfortably inside i32 while still allowing any real virtual-desktop
    // coordinate, so the casts below cannot wrap.
    const LIMIT: f64 = 1_000_000.0;
    if [left, top, width, height].iter().any(|v| v.abs() > LIMIT) {
        return None;
    }
    Some(Rect {
        x: left.round() as i32,
        y: top.round() as i32,
        width: width.round() as i32,
        height: height.round() as i32,
    })
}

#[cfg(windows)]
mod imp {
    use std::sync::mpsc::Receiver;

    use windows::core::Interface;
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED, SAFEARRAY,
    };
    use windows::Win32::System::Ole::{
        SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
        SafeArrayUnaccessData,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationTextPattern, IUIAutomationTextRange,
        TextUnit_Character, UIA_TextPatternId,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, IsWindow, GUITHREADINFO,
    };

    use super::{from_bounding_rect, Request};
    use crate::position::Rect;

    /// Owns the UI Automation client for the life of the process.
    ///
    /// The thread joins the multi-threaded apartment deliberately: an STA
    /// client would have to pump messages for every cross-process call, and the
    /// UI thread (which is an STA, because WebView2 requires one) is exactly
    /// where those calls must not run.
    pub(super) fn worker(rx: Receiver<Request>) {
        unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                // Without COM there is no UI Automation, but the Win32 caret
                // still works, so keep serving requests.
                eprintln!("clipster: could not initialize COM for the caret reader");
            }
        }

        let automation: Option<IUIAutomation> =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| eprintln!("clipster: UI Automation is unavailable: {e}"))
                .ok();

        // Pay the one-time client-initialization cost now rather than on the
        // user's first summon.
        if let Some(automation) = &automation {
            let _ = unsafe { uia_caret(automation) };
        }

        while let Ok(request) = rx.recv() {
            let rect = resolve(request.foreground, automation.as_ref());
            // The caller may have given up already; that is expected.
            let _ = request.reply.send(rect);
        }

        unsafe { CoUninitialize() };
    }

    /// The Win32 caret if the app keeps one, else the UI Automation caret.
    ///
    /// Win32 goes first because it is free, and because `rcCaret` is the caret
    /// itself where UI Automation usually returns the whole character cell.
    fn resolve(foreground: Option<isize>, automation: Option<&IUIAutomation>) -> Option<Rect> {
        let hwnd = window_to_query(foreground)?;
        if let Some(rect) = unsafe { win32_caret(hwnd) } {
            return Some(rect);
        }
        unsafe { uia_caret(automation?) }
    }

    /// The window whose caret we want: the one focus was captured from, as long
    /// as it still exists, else whatever is in the foreground now.
    fn window_to_query(foreground: Option<isize>) -> Option<HWND> {
        if let Some(raw) = foreground {
            let hwnd = HWND(raw as *mut core::ffi::c_void);
            if unsafe { IsWindow(hwnd) }.as_bool() {
                return Some(hwnd);
            }
        }
        let hwnd = unsafe { GetForegroundWindow() };
        (!hwnd.0.is_null()).then_some(hwnd)
    }

    /// The classic Win32 caret, in screen coordinates.
    ///
    /// `rcCaret` is only meaningful when `hwndCaret` names a window: apps that
    /// draw their own caret leave a zeroed rect behind, and anchoring on that
    /// would put the window in the corner of the screen.
    unsafe fn win32_caret(hwnd: HWND) -> Option<Rect> {
        let thread = GetWindowThreadProcessId(hwnd, None);
        if thread == 0 {
            return None;
        }

        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        GetGUIThreadInfo(thread, &mut info).ok()?;
        if info.hwndCaret.0.is_null() {
            return None;
        }

        let caret = info.rcCaret;
        let height = caret.bottom - caret.top;
        let width = caret.right - caret.left;
        if height <= 0 {
            return None;
        }

        // rcCaret is relative to the client area of the window that owns it.
        let mut origin = POINT {
            x: caret.left,
            y: caret.top,
        };
        if !ClientToScreen(info.hwndCaret, &mut origin).as_bool() {
            return None;
        }

        Some(Rect {
            x: origin.x,
            y: origin.y,
            width: width.max(0),
            height,
        })
    }

    /// The caret as reported by UI Automation's text pattern.
    ///
    /// The selection is the caret when nothing is selected: a degenerate range
    /// at the insertion point. Some apps (Chromium, Notepad) give that range a
    /// bounding rectangle directly; others (Windows Terminal) return nothing
    /// until it is widened to the character it sits on.
    unsafe fn uia_caret(automation: &IUIAutomation) -> Option<Rect> {
        let focused = automation.GetFocusedElement().ok()?;
        let pattern = focused.GetCurrentPattern(UIA_TextPatternId).ok()?;
        let text: IUIAutomationTextPattern = pattern.cast().ok()?;

        let selection = text.GetSelection().ok()?;
        if selection.Length().ok()? < 1 {
            return None;
        }
        let range = selection.GetElement(0).ok()?;

        if let Some(rect) = range_rect(&range) {
            return Some(rect);
        }
        // Widening the range mutates only this copy of the selection, not the
        // app's own, so the user's cursor does not move.
        range.ExpandToEnclosingUnit(TextUnit_Character).ok()?;
        range_rect(&range)
    }

    /// The first bounding rectangle of `range`, if it has one.
    ///
    /// A range that spans wrapped lines reports one rectangle per line; the
    /// first is where the range starts, which for a caret is the only one.
    unsafe fn range_rect(range: &IUIAutomationTextRange) -> Option<Rect> {
        let values = safearray_f64(range.GetBoundingRectangles().ok()?);
        let first: [f64; 4] = values.get(..4)?.try_into().ok()?;
        from_bounding_rect(first)
    }

    /// Copy a `SAFEARRAY` of doubles into a `Vec`, and release the array.
    unsafe fn safearray_f64(array: *mut SAFEARRAY) -> Vec<f64> {
        let mut values = Vec::new();
        if !array.is_null() {
            if let (Ok(lower), Ok(upper)) =
                (SafeArrayGetLBound(array, 1), SafeArrayGetUBound(array, 1))
            {
                let count = (upper - lower + 1).max(0) as usize;
                let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
                if count > 0 && SafeArrayAccessData(array, &mut data).is_ok() {
                    values.extend_from_slice(std::slice::from_raw_parts(data as *const f64, count));
                    let _ = SafeArrayUnaccessData(array);
                }
            }
            let _ = SafeArrayDestroy(array);
        }
        values
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_caret_rect_survives_conversion() {
        // Notepad, measured: a 1x25 caret at (2302, 196).
        let rect = from_bounding_rect([2302.0, 196.0, 1.0, 25.0]).unwrap();
        assert_eq!(
            rect,
            Rect {
                x: 2302,
                y: 196,
                width: 1,
                height: 25
            }
        );
    }

    #[test]
    fn fractional_coordinates_are_rounded() {
        let rect = from_bounding_rect([1976.6, 348.4, 0.5, 32.5]).unwrap();
        assert_eq!(
            rect,
            Rect {
                x: 1977,
                y: 348,
                width: 1,
                height: 33
            }
        );
    }

    #[test]
    fn chromiums_infinite_placeholder_is_rejected() {
        // What Edge reports in the instant after a text field takes focus.
        assert!(from_bounding_rect([
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY
        ])
        .is_none());
        assert!(from_bounding_rect([f64::NAN, 0.0, 1.0, 20.0]).is_none());
    }

    #[test]
    fn rects_with_no_height_are_rejected() {
        // A collapsed or scrolled-out-of-view range: not a place on screen.
        assert!(from_bounding_rect([100.0, 200.0, 1.0, 0.0]).is_none());
        assert!(from_bounding_rect([100.0, 200.0, 1.0, -5.0]).is_none());
    }

    #[test]
    fn absurd_coordinates_are_rejected_before_they_can_wrap() {
        assert!(from_bounding_rect([f64::MAX, 0.0, 1.0, 20.0]).is_none());
        assert!(from_bounding_rect([0.0, -2e9, 1.0, 20.0]).is_none());
    }

    #[test]
    fn negative_coordinates_are_kept_for_monitors_left_of_the_primary() {
        let rect = from_bounding_rect([-1800.0, -300.0, 1.0, 25.0]).unwrap();
        assert_eq!(rect.x, -1800);
        assert_eq!(rect.y, -300);
    }

    #[test]
    fn a_caret_with_no_width_is_still_a_location() {
        // Most apps report a zero-width caret; only height is load-bearing.
        let rect = from_bounding_rect([500.0, 500.0, 0.0, 18.0]).unwrap();
        assert_eq!(rect.width, 0);
        assert_eq!(rect.height, 18);
    }
}
