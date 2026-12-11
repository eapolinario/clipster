//! Restores focus to whatever app was active before Clipster's window was
//! shown, so picking a clip pastes it straight back into that app instead of
//! leaving the user to alt-tab back and press `Ctrl+V` themselves — matching
//! Windows' own `Win+V` clipboard history.

use std::sync::Mutex;

use tauri::{AppHandle, Manager, Runtime};

/// The foreground window that was active just before Clipster's window was
/// shown, captured by [`capture`]. Stored as the raw HWND pointer value
/// (`isize`) rather than `windows::Win32::Foundation::HWND` because `HWND`
/// wraps a raw pointer and isn't `Send`/`Sync`, which Tauri's managed state
/// requires.
#[derive(Default)]
pub struct FocusState(Mutex<Option<isize>>);

/// Snapshot the current foreground window so it can be restored later. Call
/// this right before showing Clipster's window (while it's still hidden) —
/// otherwise this would just capture Clipster itself.
pub fn capture(app: &AppHandle) {
    if let Some(state) = app.try_state::<FocusState>() {
        *state.0.lock().unwrap() = capture_foreground_handle();
    }
}

/// The window [`capture`] last snapshotted, left in place for the eventual
/// paste.
///
/// Placement reads this to ask the right window where its caret is (see
/// [`crate::caret`]), which has to happen before the paste consumes it.
pub fn captured<R: Runtime>(app: &AppHandle<R>) -> Option<isize> {
    app.try_state::<FocusState>()
        .and_then(|state| *state.0.lock().unwrap())
}

/// Hide Clipster's window, restore focus to whichever app was active before
/// it was shown, and simulate a paste (`Ctrl+V`) keystroke into it.
///
/// Best-effort: the clip is already on the system clipboard by the time this
/// runs, so if the previous window is gone or the synthetic keystroke doesn't
/// land, the user can still paste manually — no worse than before this
/// feature existed.
pub fn restore_and_paste(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.hide();
    }
    let target = app
        .try_state::<FocusState>()
        .and_then(|state| state.0.lock().unwrap().take());
    if let Some(hwnd) = target {
        paste_into(hwnd);
    }
}

#[cfg(windows)]
fn capture_foreground_handle() -> Option<isize> {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        None
    } else {
        Some(hwnd.0 as isize)
    }
}

#[cfg(not(windows))]
fn capture_foreground_handle() -> Option<isize> {
    None
}

/// Bring `hwnd` to the foreground and inject a `Ctrl+V` keystroke into it.
#[cfg(windows)]
fn paste_into(hwnd: isize) {
    use std::mem::size_of;
    use std::thread;
    use std::time::Duration;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
        VIRTUAL_KEY, VK_CONTROL, VK_V,
    };
    use windows::Win32::UI::WindowsAndMessaging::{IsWindow, SetForegroundWindow};

    let target = HWND(hwnd as *mut core::ffi::c_void);
    unsafe {
        // The window may have been closed while Clipster was open; don't try
        // to focus (or paste into) a stale handle.
        if IsWindow(target).0 == 0 {
            return;
        }
        let _ = SetForegroundWindow(target);
    }

    // SetForegroundWindow's focus hand-off isn't synchronous; give it a beat
    // to complete before injecting the keystroke, or it can land on the
    // wrong window.
    thread::sleep(Duration::from_millis(60));

    fn key_event(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if key_up {
                        KEYEVENTF_KEYUP
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    let inputs = [
        key_event(VK_CONTROL, false),
        key_event(VK_V, false),
        key_event(VK_V, true),
        key_event(VK_CONTROL, true),
    ];
    unsafe {
        SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

#[cfg(not(windows))]
fn paste_into(_hwnd: isize) {}
