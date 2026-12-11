use std::io;
use std::thread;

use clipboard_master::{CallbackResult, ClipboardHandler, Master};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};

use crate::db::{DbState, MAX_CLIP_LEN, MAX_IMAGE_BYTES, THUMB_MAX_DIM};
use crate::indexer::Indexer;
use crate::richtext;

/// Reacts to OS clipboard-change notifications by recording new text or image
/// clips. Uses OS-level notifications (no polling).
struct Handler {
    app: AppHandle,
    db: DbState,
    /// Wakes the background OCR indexer when a new image clip is stored.
    indexer: Indexer,
    clipboard: arboard::Clipboard,
    /// Last text we stored, so repeated notifications for the same copy (some
    /// apps fire several) don't churn the history.
    last_text: Option<String>,
    /// Hash of the last image's raw pixels, to skip re-encoding duplicates.
    last_image_hash: Option<String>,
}

/// Lowercase hex SHA-256 of `bytes`.
fn hash_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// Encode an `arboard` RGBA image to (full PNG, thumbnail PNG, width, height).
/// Returns `None` for malformed images or ones whose PNG exceeds the size cap.
fn encode_image(img: &arboard::ImageData) -> Option<(Vec<u8>, Vec<u8>, u32, u32)> {
    let w = u32::try_from(img.width).ok()?;
    let h = u32::try_from(img.height).ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    let expected = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if img.bytes.len() != expected {
        return None;
    }

    let buf = image::RgbaImage::from_raw(w, h, img.bytes.to_vec())?;
    let dynimg = image::DynamicImage::ImageRgba8(buf);

    let mut png = Vec::new();
    dynimg
        .write_to(&mut io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    if png.len() > MAX_IMAGE_BYTES {
        return None;
    }

    let mut thumb = Vec::new();
    dynimg
        .thumbnail(THUMB_MAX_DIM, THUMB_MAX_DIM)
        .write_to(&mut io::Cursor::new(&mut thumb), image::ImageFormat::Png)
        .ok()?;

    Some((png, thumb, w, h))
}

impl Handler {
    /// Record a text clip if it is new; returns true if text was handled (so the
    /// caller should not also look for an image).
    fn handle_text(&mut self) -> bool {
        let text = match self.clipboard.get_text() {
            Ok(t) => t,
            Err(_) => return false,
        };
        if text.trim().is_empty() {
            return false; // treat empty text as "no text" and fall through to image
        }
        if text.chars().count() <= MAX_CLIP_LEN && self.last_text.as_deref() != Some(text.as_str())
        {
            self.last_text = Some(text.clone());
            self.last_image_hash = None;
            // Rich content carries an HTML flavor alongside the plain text.
            // Keeping it lets a paste reproduce the original formatting, and
            // for a copied hyperlink it also yields the words the user saw, so
            // a history of long, near-identical URLs stays readable. Anything
            // missing or unhelpful simply leaves an ordinary plain-text clip.
            let html = self
                .clipboard
                .get()
                .html()
                .ok()
                .filter(|h| !h.trim().is_empty());
            let display = html
                .as_deref()
                .and_then(|h| richtext::display_text(&text, h));
            match self
                .db
                .insert_rich_text(&text, display.as_deref(), html.as_deref())
            {
                Ok(true) => {
                    let _ = self.app.emit("clips-changed", ());
                }
                Ok(false) => {}
                Err(e) => eprintln!("clipster: failed to store text clip: {e}"),
            }
        }
        true
    }

    fn handle_image(&mut self) {
        let img = match self.clipboard.get_image() {
            Ok(i) => i,
            Err(_) => return,
        };
        let raw_hash = hash_hex(&img.bytes);
        if self.last_image_hash.as_deref() == Some(raw_hash.as_str()) {
            return;
        }
        self.last_image_hash = Some(raw_hash);
        self.last_text = None;

        let Some((png, thumb, w, h)) = encode_image(&img) else {
            return;
        };
        match self.db.insert_image(&png, &thumb, w, h) {
            Ok(true) => {
                self.indexer.wake();
                let _ = self.app.emit("clips-changed", ());
            }
            Ok(false) => {}
            Err(e) => eprintln!("clipster: failed to store image clip: {e}"),
        }
    }
}

impl ClipboardHandler for Handler {
    fn on_clipboard_change(&mut self) -> CallbackResult {
        // Respect apps (password managers, etc.) that flag the current clipboard
        // as "do not record" via the Windows clipboard-exclusion formats. This
        // mirrors what Windows' own Win+V history does.
        if clipboard_excluded() {
            self.last_text = None;
            self.last_image_hash = None;
            return CallbackResult::Next;
        }
        if !self.handle_text() {
            self.handle_image();
        }
        CallbackResult::Next
    }

    fn on_clipboard_error(&mut self, error: io::Error) -> CallbackResult {
        eprintln!("clipster: clipboard listener error: {error}");
        CallbackResult::Next
    }
}

/// Pure exclusion policy: exclude when the sensitive-content marker is present,
/// or when the app explicitly opted the clip out of clipboard *history*
/// (DWORD `0`).
///
/// `CanUploadToCloudClipboard` is deliberately NOT consulted: it governs
/// cross-device cloud roaming, not local history, and is routinely `0` on
/// perfectly ordinary content (cloud clipboard disabled by policy, or
/// RDP-redirected clips). Treating it as "do not record" silently suppressed
/// nearly every clip on such machines. Password managers set the two markers we
/// do honor, so secret protection is unaffected.
fn exclusion_decision(exclude_monitor: bool, can_include_history: Option<u32>) -> bool {
    exclude_monitor || can_include_history == Some(0)
}

/// Whether the current clipboard contents are flagged "do not record" by the
/// owning application via a Windows clipboard-exclusion format:
/// `ExcludeClipboardContentFromMonitorProcessing` (presence alone excludes) or
/// `CanIncludeInClipboardHistory` (DWORD `0` excludes). `CanUploadToCloudClipboard`
/// is intentionally ignored (see `exclusion_decision`). See the Win32
/// clipboard-formats docs.
#[cfg(windows)]
fn clipboard_excluded() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    // Register (or look up) a clipboard format id by name.
    unsafe fn register(name: &str) -> u32 {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        RegisterClipboardFormatW(PCWSTR(wide.as_ptr()))
    }
    unsafe fn available(fmt: u32) -> bool {
        fmt != 0 && IsClipboardFormatAvailable(fmt).is_ok()
    }
    // Read a DWORD-valued clipboard format; `None` if absent/unreadable.
    // The clipboard must already be open.
    unsafe fn dword(fmt: u32) -> Option<u32> {
        if !available(fmt) {
            return None;
        }
        let handle = GetClipboardData(fmt).ok()?;
        let hglobal = HGLOBAL(handle.0);
        let ptr = GlobalLock(hglobal) as *const u32;
        if ptr.is_null() {
            return None;
        }
        let value = *ptr;
        let _ = GlobalUnlock(hglobal);
        Some(value)
    }

    unsafe {
        // Strongest marker: presence alone means "don't process at all", and it
        // needs no clipboard open.
        let exclude_monitor = register("ExcludeClipboardContentFromMonitorProcessing");
        if available(exclude_monitor) {
            return true;
        }

        let hist = register("CanIncludeInClipboardHistory");
        if !available(hist) {
            return false;
        }

        // Opening can transiently fail if another process holds the clipboard;
        // "can't tell" is treated as not-excluded (the strong marker is handled).
        if OpenClipboard(None).is_err() {
            return false;
        }
        let hist_val = dword(hist);
        let _ = CloseClipboard();
        exclusion_decision(false, hist_val)
    }
}

#[cfg(not(windows))]
fn clipboard_excluded() -> bool {
    false
}

/// Start listening for system clipboard changes on a dedicated thread.
///
/// Uses OS-level notifications (no polling): on Windows this is
/// `AddClipboardFormatListener` / `WM_CLIPBOARDUPDATE` via `clipboard-master`.
pub fn spawn_monitor(app: AppHandle, db: DbState, indexer: Indexer) {
    thread::spawn(move || {
        let mut clipboard = match arboard::Clipboard::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("clipster: failed to access clipboard: {e}");
                return;
            }
        };

        // Seed with the current clipboard contents so we don't immediately
        // re-record whatever the user copied before launching Clipster.
        let last_text = clipboard.get_text().ok().filter(|t| !t.trim().is_empty());
        let last_image_hash = clipboard.get_image().ok().map(|img| hash_hex(&img.bytes));

        let handler = Handler {
            app,
            db,
            indexer,
            clipboard,
            last_text,
            last_image_hash,
        };

        match Master::new(handler) {
            Ok(mut master) => {
                if let Err(e) = master.run() {
                    eprintln!("clipster: clipboard monitor stopped: {e}");
                }
            }
            Err(e) => eprintln!("clipster: failed to start clipboard monitor: {e}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::exclusion_decision;

    #[test]
    fn exclusion_policy_covers_all_markers() {
        // The monitor-exclusion (sensitive-content) marker is present.
        assert!(exclusion_decision(true, None));
        // History explicitly disallowed (DWORD 0).
        assert!(exclusion_decision(false, Some(0)));
        // History allowed (1) or absent -> record normally.
        assert!(!exclusion_decision(false, Some(1)));
        assert!(!exclusion_decision(false, None));
    }

    /// Opt-in: exercises the real Win32 path. Places the
    /// `ExcludeClipboardContentFromMonitorProcessing` marker on the OS clipboard
    /// and asserts `clipboard_excluded()` honors it, then confirms plain text is
    /// recordable. Ignored by default: it uses the real clipboard, which is
    /// flaky over RDP and when another clipboard app is running.
    #[cfg(windows)]
    #[test]
    #[ignore = "uses the real OS clipboard; run manually with --ignored"]
    fn real_exclusion_marker_is_honored() {
        let _clipboard = crate::clipboard_test_lock();
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW,
            SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };

        unsafe fn open_retry() {
            for _ in 0..30 {
                if OpenClipboard(None).is_ok() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            panic!("could not open clipboard");
        }

        unsafe {
            let wide: Vec<u16> = "ExcludeClipboardContentFromMonitorProcessing"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let fmt = RegisterClipboardFormatW(PCWSTR(wide.as_ptr()));
            assert_ne!(fmt, 0, "failed to register clipboard format");

            open_retry();
            EmptyClipboard().unwrap();
            let hmem = GlobalAlloc(GMEM_MOVEABLE, 4).unwrap();
            let p = GlobalLock(hmem) as *mut u32;
            *p = 0;
            let _ = GlobalUnlock(hmem);
            // The clipboard takes ownership of hmem after SetClipboardData.
            SetClipboardData(fmt, HANDLE(hmem.0)).unwrap();
            let _ = CloseClipboard();

            assert!(
                super::clipboard_excluded(),
                "exclusion marker must be honored"
            );
        }

        // A subsequent plain-text copy must not be excluded.
        let mut cb = arboard::Clipboard::new().unwrap();
        cb.set_text("clipster-not-excluded").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !super::clipboard_excluded(),
            "plain text must be recordable"
        );
    }

    /// Opt-in regression guard (issue #2 follow-up): on RDP or when cloud
    /// clipboard is disabled by policy, ordinary content is routinely tagged
    /// `CanUploadToCloudClipboard = 0`. That marker governs cross-device cloud
    /// roaming, not local history, so it must NOT be treated as "do not
    /// record" — otherwise nearly every clip is silently dropped. Places text
    /// plus that marker on the real OS clipboard and asserts it is recordable.
    #[cfg(windows)]
    #[test]
    #[ignore = "uses the real OS clipboard; run manually with --ignored"]
    fn cloud_upload_block_is_not_excluded() {
        let _clipboard = crate::clipboard_test_lock();
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW,
            SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
        };

        const CF_UNICODETEXT: u32 = 13;

        unsafe fn reg(name: &str) -> u32 {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            RegisterClipboardFormatW(PCWSTR(wide.as_ptr()))
        }
        unsafe fn dword_handle(v: u32) -> HANDLE {
            let h = GlobalAlloc(GMEM_MOVEABLE, 4).unwrap();
            let p = GlobalLock(h) as *mut u32;
            *p = v;
            let _ = GlobalUnlock(h);
            HANDLE(h.0)
        }
        unsafe fn text_handle(s: &str) -> HANDLE {
            let wide: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
            let h = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2).unwrap();
            let p = GlobalLock(h) as *mut u16;
            std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
            let _ = GlobalUnlock(h);
            HANDLE(h.0)
        }
        unsafe fn open_retry() {
            for _ in 0..30 {
                if OpenClipboard(None).is_ok() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            panic!("could not open clipboard");
        }

        unsafe {
            let cloud = reg("CanUploadToCloudClipboard");
            assert_ne!(cloud, 0, "failed to register clipboard format");
            open_retry();
            EmptyClipboard().unwrap();
            // The clipboard takes ownership of both handles after SetClipboardData.
            SetClipboardData(CF_UNICODETEXT, text_handle("clipster-cloud-blocked")).unwrap();
            SetClipboardData(cloud, dword_handle(0)).unwrap();
            let _ = CloseClipboard();

            assert!(
                !super::clipboard_excluded(),
                "CanUploadToCloudClipboard=0 must NOT exclude (cloud roaming != local history)"
            );
        }
    }
}
