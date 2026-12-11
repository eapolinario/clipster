//! Opt-in, live end-to-end UI smoke test (ignored by default).
//!
//! This is the heavyweight counterpart to the fast logic smoke tests in
//! `src/smoke.rs`. It launches the **real** Clipster application, copies text
//! via the **real OS clipboard**, and then asserts **through the real UI**:
//!
//! 1. the running clipboard monitor captures the copy and persists it,
//! 2. the bytes on disk are encrypted (magic-framed ciphertext, never the
//!    plaintext), and
//! 3. driving the actual search box in the WebView2 DOM renders the clip back
//!    **decrypted** — proving the full pipeline (monitor -> encrypt -> DB ->
//!    IPC -> decrypt -> render) works against a live process.
//!
//! It is `#[ignore]` because it needs an interactive desktop session, the OS
//! clipboard (flaky over RDP), and a real GUI window. Run it manually:
//!
//! ```text
//! # from src-tauri, in the MSVC ARM64 env
//! cargo test --test ui_smoke -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `--test-threads=1` is required: each test spawns a real WebView2 process,
//! and two WebView2 instances launched concurrently from the same exe path
//! fight over the same default user-data folder, so one fails to come up
//! (unrelated to whatever the test is checking).
//!
//! It never touches your real clipboard history: the app is pointed at a
//! throwaway data dir via the `CLIPSTER_DATA_DIR` override.

#![cfg(windows)]

use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Message, WebSocket};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM};

/// Guard that kills the spawned app when the test ends (even on panic).
struct AppProcess(Child);
impl Drop for AppProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone, Copy)]
struct WindowVisibility {
    found: bool,
    visible: bool,
}

/// Find Clipster's top-level window and report whether it is visible.
fn process_window_visibility(process_id: u32) -> WindowVisibility {
    use windows::Win32::UI::WindowsAndMessaging::EnumWindows;

    struct Scan {
        process_id: u32,
        found: bool,
        visible: bool,
    }

    unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> BOOL {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
        };

        let scan = unsafe { &mut *(lparam.0 as *mut Scan) };
        let mut owner_process_id = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut owner_process_id));
        }
        if owner_process_id == scan.process_id {
            let mut title = [0u16; 256];
            let title_length = unsafe { GetWindowTextW(hwnd, &mut title) };
            if title_length <= 0
                || String::from_utf16_lossy(&title[..title_length as usize]) != "Clipster"
            {
                return BOOL(1);
            }
            scan.found = true;
            if unsafe { IsWindowVisible(hwnd) }.as_bool() {
                scan.visible = true;
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    let mut scan = Scan {
        process_id,
        found: false,
        visible: false,
    };
    let _ = unsafe {
        EnumWindows(
            Some(visit),
            LPARAM((&mut scan as *mut Scan).cast::<core::ffi::c_void>() as isize),
        )
    };
    WindowVisibility {
        found: scan.found,
        visible: scan.visible,
    }
}

/// Grab an ephemeral free TCP port for the WebView2 DevTools endpoint.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

/// HTTP GET returning the parsed JSON body, or `None` if the endpoint isn't up.
fn http_get_json(url: &str) -> Option<Value> {
    let body = ureq::get(url).call().ok()?.into_string().ok()?;
    serde_json::from_str(&body).ok()
}

/// Poll until `cond` returns `Some`, or the deadline elapses.
fn wait_for<T>(timeout: Duration, mut cond: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = cond() {
            return Some(v);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Find the WebView2 "page" target and return its DevTools websocket URL.
fn devtools_ws_url(port: u16) -> Option<String> {
    let list = http_get_json(&format!("http://127.0.0.1:{port}/json/list"))?;
    let targets = list.as_array()?;
    // Prefer the Clipster page by title; fall back to the first page target.
    let pick = targets
        .iter()
        .find(|t| t["type"] == "page" && t["title"].as_str() == Some("Clipster"))
        .or_else(|| targets.iter().find(|t| t["type"] == "page"))?;
    pick["webSocketDebuggerUrl"].as_str().map(String::from)
}

type Cdp = WebSocket<MaybeTlsStream<TcpStream>>;

/// Evaluate a JS expression in the page and return the (by-value) result.
/// `awaitPromise` lets the expression be an `async`/promise-returning snippet.
fn cdp_eval(socket: &mut Cdp, id: u64, expression: &str) -> Value {
    let req = serde_json::json!({
        "id": id,
        "method": "Runtime.evaluate",
        "params": { "expression": expression, "awaitPromise": true, "returnByValue": true }
    });
    socket
        .send(Message::Text(req.to_string()))
        .expect("send CDP eval");
    let _ = socket.flush();

    // Skip protocol events (no "id") until our matching response arrives.
    loop {
        let msg = socket.read().expect("read CDP response");
        let data = match msg {
            Message::Text(_) | Message::Binary(_) => msg.into_data(),
            Message::Close(_) => panic!("CDP socket closed unexpectedly"),
            _ => continue, // ping/pong/frame
        };
        let v: Value = match serde_json::from_slice(&data) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v["id"].as_u64() == Some(id) {
            return v["result"]["result"]["value"].clone();
        }
    }
}

#[test]
#[ignore = "live GUI + OS clipboard: run manually with --ignored on a desktop session"]
fn live_app_encrypts_clipboard_and_renders_decrypted_in_ui() {
    // Unique per-run sentinel so the monitor always sees a real clipboard change.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sentinel = format!("SMOKE_UI_PLAINTEXT_{nanos}");

    let data_dir = tempfile::tempdir().expect("temp data dir");
    let db_path = data_dir.path().join("clipster.db");
    let port = free_port();

    // --- Launch the real app against a throwaway data dir. --------------------
    let exe = env!("CARGO_BIN_EXE_clipster");
    let child = Command::new(exe)
        .env("CLIPSTER_DATA_DIR", data_dir.path())
        .env(
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            format!("--remote-debugging-port={port}"),
        )
        .spawn()
        .expect("spawn clipster app");
    let _app = AppProcess(child);

    // Wait for the WebView2 DevTools endpoint (implies setup() ran and the
    // clipboard monitor is live).
    let ws_url = wait_for(Duration::from_secs(40), || devtools_ws_url(port))
        .expect("WebView2 DevTools endpoint did not come up");
    // Small settle so the clipboard monitor's listener is fully attached.
    std::thread::sleep(Duration::from_millis(1500));

    // --- Copy the sentinel via the real OS clipboard. -------------------------
    // The clipboard can be transiently locked (RDP redirection; other clipboard
    // managers reacting to the change), so retry until the write sticks.
    let ps = format!(
        "$ErrorActionPreference='Stop'; \
         for ($i=0; $i -lt 30; $i++) {{ \
             try {{ Set-Clipboard -Value '{sentinel}'; exit 0 }} \
             catch {{ Start-Sleep -Milliseconds 300 }} \
         }} exit 1"
    );
    let status = Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps])
        .status()
        .expect("run Set-Clipboard");
    assert!(status.success(), "Set-Clipboard never succeeded");

    // --- The live monitor should persist an (encrypted) text clip. ------------
    let content_blob = wait_for(Duration::from_secs(15), || {
        // Read via a separate connection; retry through transient locks.
        let conn = rusqlite::Connection::open(&db_path).ok()?;
        conn.query_row(
            "SELECT content FROM clips WHERE kind = 'text' LIMIT 1",
            [],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .ok()
    })
    .expect("app did not capture the clipboard text into the DB");

    // On-disk assertions: ciphertext only, no plaintext anywhere in the file.
    assert_eq!(
        &content_blob[..4],
        b"CLP1",
        "stored content must be magic-framed ciphertext"
    );
    let raw_db = std::fs::read(&db_path).expect("read db file");
    let needle = sentinel.as_bytes();
    assert!(
        !raw_db.windows(needle.len()).any(|w| w == needle),
        "plaintext sentinel must never appear in the .db file"
    );

    // --- Drive the real search box in the WebView2 DOM and read it back. ------
    let (mut socket, _resp) = connect(&ws_url).expect("connect CDP websocket");
    if let MaybeTlsStream::Plain(s) = socket.get_mut() {
        let _ = s.set_read_timeout(Some(Duration::from_secs(15)));
    }

    // Type "SMOKE" into the search box and fire the input event the UI listens on.
    let set_search = "(() => { const s = document.getElementById('search'); \
        s.value = 'SMOKE'; \
        s.dispatchEvent(new Event('input', { bubbles: true })); \
        return true; })()";
    // Read the decrypted text rendered in the list items.
    let read_list = "Array.from(document.querySelectorAll('#list .clip .content'))\
        .map(e => e.textContent).join('\\u0001')";

    let found = wait_for(Duration::from_secs(10), || {
        cdp_eval(&mut socket, 1, set_search);
        std::thread::sleep(Duration::from_millis(400)); // debounce + IPC round-trip
        let rendered = cdp_eval(&mut socket, 2, read_list);
        rendered
            .as_str()
            .filter(|txt| txt.contains(&sentinel))
            .map(|_| ())
    });

    assert!(
        found.is_some(),
        "the decrypted sentinel was never rendered in the live UI search results"
    );

    let _ = socket.close(None);
    // `_app` (Drop) tears the application down.
    let _ = data_dir; // keep the temp dir alive until here
}

/// Regression test for the search box "lingering query" bug (issue #30):
/// typing a query, then hiding and re-showing the window (exactly what the
/// tray/hotkey handlers `toggle_window`/`show_window` do) must reset the
/// search box to empty, instead of leaving the previous query - and its
/// filtered results - stuck across window visibility toggles.
#[test]
#[ignore = "live GUI: run manually with --ignored on a desktop session"]
fn live_app_resets_search_box_on_window_refocus() {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let port = free_port();

    let exe = env!("CARGO_BIN_EXE_clipster");
    let child = Command::new(exe)
        .env("CLIPSTER_DATA_DIR", data_dir.path())
        .env(
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            format!("--remote-debugging-port={port}"),
        )
        .spawn()
        .expect("spawn clipster app");
    let _app = AppProcess(child);

    let ws_url = wait_for(Duration::from_secs(40), || devtools_ws_url(port))
        .expect("WebView2 DevTools endpoint did not come up");
    std::thread::sleep(Duration::from_millis(1500));

    let (mut socket, _resp) = connect(&ws_url).expect("connect CDP websocket");
    if let MaybeTlsStream::Plain(s) = socket.get_mut() {
        let _ = s.set_read_timeout(Some(Duration::from_secs(15)));
    }

    // Type a query into the search box, as a user would before hiding the window.
    let set_search = "(() => { const s = document.getElementById('search'); \
        s.value = 'stale query'; \
        s.dispatchEvent(new Event('input', { bubbles: true })); \
        return s.value; })()";
    let before = cdp_eval(&mut socket, 1, set_search);
    assert_eq!(
        before.as_str(),
        Some("stale query"),
        "search box did not accept the typed query"
    );

    // Hide, then re-show + refocus the real native window - the same sequence
    // `toggle_window`/`show_window` (hotkey, tray) run - firing the real
    // `tauri://focus` event the UI resets on.
    let refocus = "(async () => { \
        const { getCurrentWindow } = await import('/vendor/tauri/window.js'); \
        const w = getCurrentWindow(); \
        await w.hide(); \
        await new Promise((r) => setTimeout(r, 300)); \
        await w.show(); \
        await w.setFocus(); \
        return true; })()";
    cdp_eval(&mut socket, 2, refocus);

    // The search box should be reset to empty once the window is refocused.
    let read_search = "document.getElementById('search').value";
    let after = wait_for(Duration::from_secs(10), || {
        let v = cdp_eval(&mut socket, 3, read_search);
        v.as_str().filter(|s| s.is_empty()).map(|_| ())
    });

    assert!(
        after.is_some(),
        "search box still held the stale query after the window was refocused"
    );

    let _ = socket.close(None);
    let _ = data_dir;
}

#[test]
#[ignore = "live GUI + OS clipboard: run manually with --ignored on a desktop session"]
fn live_app_frecency_toggle_sorts_counts_pastes_and_persists() {
    use sha2::Digest;

    let data_dir = tempfile::tempdir().expect("temp data dir");
    let db_path = data_dir.path().join("clipster.db");
    let exe = env!("CARGO_BIN_EXE_clipster");
    for restart in [false, true] {
        let port = free_port();
        let child = Command::new(exe)
            .env("CLIPSTER_DATA_DIR", data_dir.path())
            .env(
                "WEBVIEW2_USER_DATA_FOLDER",
                data_dir.path().join(format!("webview-{restart}")),
            )
            .env(
                "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
                format!("--remote-debugging-port={port}"),
            )
            .spawn()
            .expect("spawn Clipster app");
        let app = AppProcess(child);
        let ws_url = wait_for(Duration::from_secs(40), || devtools_ws_url(port))
            .expect("WebView2 DevTools endpoint did not come up");
        let (mut socket, _) = connect(&ws_url).expect("connect CDP websocket");
        if let MaybeTlsStream::Plain(s) = socket.get_mut() {
            s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        }
        wait_for(Duration::from_secs(15), || {
            cdp_eval(
                &mut socket,
                1,
                "document.getElementById('splitter')?.hasAttribute('aria-valuenow')
                 ? document.getElementById('sort-toggle')?.textContent.trim() : null",
            )
            .as_str()
            .filter(|s| *s == if restart { "Frequency" } else { "Recency" })
            .map(|_| ())
        })
        .expect("sort toggle did not restore its saved mode");

        if !restart {
            // Legacy plaintext fixtures exercise the normal decrypt-on-read path.
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64;
            let frequent_hash = format!("{:x}", sha2::Sha256::digest(b"frecency-ui frequent"));
            let recent_hash = format!("{:x}", sha2::Sha256::digest(b"frecency-ui recent"));
            conn.execute(
                "INSERT INTO clips (content, hash, created_at, last_used_at, paste_count, last_pasted_at)
                 VALUES (CAST('frecency-ui frequent' AS BLOB), ?3, ?1, ?1, 5, ?2),
                        (CAST('frecency-ui recent' AS BLOB), ?4, ?2, ?2, 0, NULL)",
                rusqlite::params![now - 1000, now, frequent_hash, recent_hash],
            )
            .unwrap();
        }

        let search = "(async () => {
            const s = document.getElementById('search');
            s.value = 'frecency-ui';
            s.dispatchEvent(new Event('input', { bubbles: true }));
            await new Promise(r => setTimeout(r, 500));
            return document.querySelector('#list .clip .content')?.textContent;
        })()";
        wait_for(Duration::from_secs(10), || {
            cdp_eval(&mut socket, 2, search)
                .as_str()
                .filter(|s| {
                    *s == if restart {
                        "frecency-ui frequent"
                    } else {
                        "frecency-ui recent"
                    }
                })
                .map(|_| ())
        })
        .expect("the selected mode did not show the expected clip first");
        if !restart {
            assert_eq!(
                cdp_eval(
                    &mut socket,
                    21,
                    "document.querySelectorAll('#list .paste-count').length"
                ),
                serde_json::json!(0),
            );
            cdp_eval(
                &mut socket,
                3,
                "document.getElementById('sort-toggle').click()",
            );
            wait_for(Duration::from_secs(10), || {
                cdp_eval(
                    &mut socket,
                    4,
                    "document.getElementById('sort-toggle').getAttribute('aria-pressed') === 'true'
                     && document.querySelector('#list .clip .content')?.textContent === 'frecency-ui frequent'",
                )
                .as_bool()
                .filter(|v| *v)
            })
            .expect("Frequency mode did not move the pasted clip first");
            assert_eq!(
                cdp_eval(
                    &mut socket,
                    22,
                    "Array.from(document.querySelectorAll('#list .paste-count'), e => e.textContent)",
                ),
                serde_json::json!(["5 times", "0 times"]),
            );

            assert_eq!(
                cdp_eval(
                    &mut socket,
                    8,
                    "(() => {
                        const pin = document.querySelector('#list .clip .pin');
                        return pin.getAttribute('aria-label') === 'Pin'
                            && pin.getAttribute('aria-pressed') === 'false'
                            && pin.querySelector('svg path').getAttribute('fill') === 'none';
                    })()",
                ),
                serde_json::json!(true)
            );
            cdp_eval(
                &mut socket,
                9,
                "document.querySelector('#list .clip .pin').click()",
            );
            wait_for(Duration::from_secs(10), || {
                cdp_eval(
                    &mut socket,
                    10,
                    "(() => {
                        const pin = document.querySelector('#list .clip .pin');
                        return pin?.getAttribute('aria-label') === 'Unpin'
                            && pin.getAttribute('aria-pressed') === 'true'
                            && pin.classList.contains('active')
                            && pin.querySelector('svg path').getAttribute('fill') === 'currentColor';
                    })()",
                )
                .as_bool()
                .filter(|v| *v)
            })
            .expect("pin button did not show the filled pin state");
            cdp_eval(
                &mut socket,
                11,
                "document.querySelector('#list .clip .pin').click()",
            );
            wait_for(Duration::from_secs(10), || {
                cdp_eval(
                    &mut socket,
                    12,
                    "document.querySelector('#list .clip .pin')?.getAttribute('aria-pressed') === 'false'",
                )
                .as_bool()
                .filter(|v| *v)
            })
            .expect("pin button did not return to the unpinned state");

            let counts = cdp_eval(
                &mut socket,
                5,
                "(async () => {
                    const { invoke } = await import('/vendor/tauri/core.js');
                    const [source] = await invoke('search_clips', { query: 'frecency-ui frequent', limit: 1 });
                    await invoke('paste_clip', { id: source.id });
                    await invoke('paste_edited_clip', { id: source.id, text: 'frecency-ui edited' });
                    await new Promise(r => setTimeout(r, 1000));
                    const clips = await invoke('search_clips', { query: 'frecency-ui', limit: 10 });
                    return clips.map(c => [c.content, c.paste_count]);
                })()",
            );
            let rows = counts.as_array().expect("paste counts");
            assert!(rows.contains(&serde_json::json!(["frecency-ui frequent", 6])));
            assert!(rows.contains(&serde_json::json!(["frecency-ui edited", 1])));
            assert!(rows.contains(&serde_json::json!(["frecency-ui recent", 0])));
        } else {
            assert_eq!(
                cdp_eval(
                    &mut socket,
                    23,
                    "Array.from(document.querySelectorAll('#list .paste-count'), e => e.textContent)",
                ),
                serde_json::json!(["6 times", "1 time", "0 times"]),
            );
            cdp_eval(
                &mut socket,
                6,
                "document.getElementById('sort-toggle').click()",
            );
            wait_for(Duration::from_secs(10), || {
                cdp_eval(
                    &mut socket,
                    7,
                    "document.getElementById('sort-toggle').getAttribute('aria-pressed') === 'false'
                     && document.querySelector('#list .clip .content')?.textContent === 'frecency-ui edited'",
                )
                .as_bool()
                .filter(|v| *v)
            })
            .expect("could not return to Recency mode");
            assert_eq!(
                cdp_eval(
                    &mut socket,
                    24,
                    "document.querySelectorAll('#list .paste-count').length"
                ),
                serde_json::json!(0),
            );
        }
        let _ = socket.close(None);
        drop(app);
    }
}

#[test]
#[ignore = "live GUI + OS clipboard: run manually with --ignored on a desktop session"]
fn live_frecency_monitor_captures_text_and_images_without_double_counting() {
    use sha2::Digest;

    let data_dir = tempfile::tempdir().expect("temp data dir");
    let db_path = data_dir.path().join("clipster.db");
    let port = free_port();
    let child = Command::new(env!("CARGO_BIN_EXE_clipster"))
        .env("CLIPSTER_DATA_DIR", data_dir.path())
        .env("WEBVIEW2_USER_DATA_FOLDER", data_dir.path().join("webview"))
        .env(
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            format!("--remote-debugging-port={port}"),
        )
        .spawn()
        .expect("spawn Clipster app");
    let _app = AppProcess(child);
    let ws_url = wait_for(Duration::from_secs(40), || devtools_ws_url(port))
        .expect("WebView2 DevTools endpoint did not come up");
    let (mut socket, _) = connect(&ws_url).expect("connect CDP websocket");
    if let MaybeTlsStream::Plain(s) = socket.get_mut() {
        s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    }
    // DevTools can be available before the monitor subscribes to clipboard events.
    std::thread::sleep(Duration::from_millis(1500));
    let sentinel = format!(
        "frecency-monitor-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let text_hash = format!("{:x}", sha2::Sha256::digest(sentinel.as_bytes()));
    let text_id: i64 = wait_for(Duration::from_secs(15), || {
        // Other clipboard readers can hold the clipboard when the event arrives.
        // Retry the external copy until the monitor confirms it, not just the write.
        arboard::Clipboard::new()
            .ok()?
            .set_text(sentinel.clone())
            .ok()?;
        let conn = rusqlite::Connection::open(&db_path).ok()?;
        conn.query_row("SELECT id FROM clips WHERE hash = ?1", [&text_hash], |r| {
            r.get(0)
        })
        .ok()
    })
    .expect("the live monitor did not capture text");

    let pixels = [1, 2, 3, 255].repeat(4);
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_raw(2, 2, pixels.clone()).unwrap())
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let image_hash = format!("{:x}", sha2::Sha256::digest(png.get_ref()));
    let image_id: i64 = wait_for(Duration::from_secs(15), || {
        arboard::Clipboard::new()
            .ok()?
            .set_image(arboard::ImageData {
                width: 2,
                height: 2,
                bytes: std::borrow::Cow::Borrowed(&pixels),
            })
            .ok()?;
        let conn = rusqlite::Connection::open(&db_path).ok()?;
        conn.query_row("SELECT id FROM clips WHERE hash = ?1", [&image_hash], |r| {
            r.get(0)
        })
        .ok()
    })
    .expect("the live monitor did not capture the image");
    let image_rows_before: i64 = rusqlite::Connection::open(&db_path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM clips WHERE kind = 'image'", [], |r| {
            r.get(0)
        })
        .unwrap();
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE monitor_captures (clip_id INTEGER NOT NULL);
         CREATE TRIGGER track_monitor AFTER UPDATE OF last_used_at ON clips
         WHEN NEW.paste_count = OLD.paste_count
         BEGIN INSERT INTO monitor_captures VALUES (NEW.id); END;",
        )
        .unwrap();

    for count in 1..=5 {
        // Alternate types so each paste is a real change for the clipboard monitor.
        for id in [text_id, image_id] {
            let request = format!(
                "(async () => {{
                    const {{ invoke }} = await import('/vendor/tauri/core.js');
                    for (let attempt = 0; attempt < 20; attempt++) {{
                        try {{ await invoke('paste_clip', {{ id: {id} }}); return true; }}
                        catch (error) {{
                            if (!String(error).includes('clipboard')) throw error;
                            await new Promise(r => setTimeout(r, 100));
                        }}
                    }}
                    return false;
                }})()"
            );
            assert_eq!(cdp_eval(&mut socket, 20, &request), serde_json::json!(true));
            wait_for(Duration::from_secs(10), || {
                let conn = rusqlite::Connection::open(&db_path).ok()?;
                let actual: i64 = conn
                    .query_row("SELECT paste_count FROM clips WHERE id = ?1", [id], |r| {
                        r.get(0)
                    })
                    .ok()?;
                (actual == count).then_some(())
            })
            .expect("paste count did not increase exactly once");
            wait_for(Duration::from_secs(10), || {
                let conn = rusqlite::Connection::open(&db_path).ok()?;
                let captures: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM monitor_captures WHERE clip_id = ?1",
                        [id],
                        |r| r.get(0),
                    )
                    .ok()?;
                if captures >= count {
                    return Some(());
                }
                // Re-copy if another process blocked the monitor's clipboard read.
                // This must not change the paste count.
                let mut clipboard = arboard::Clipboard::new().ok()?;
                if id == text_id {
                    clipboard.set_text(sentinel.clone()).ok()?;
                } else {
                    clipboard
                        .set_image(arboard::ImageData {
                            width: 2,
                            height: 2,
                            bytes: std::borrow::Cow::Borrowed(&pixels),
                        })
                        .ok()?;
                }
                None
            })
            .expect("the monitor did not process the replayed clip");
        }
    }
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    for id in [text_id, image_id] {
        let (count, pasted): (i64, Option<i64>) = conn
            .query_row(
                "SELECT paste_count, last_pasted_at FROM clips WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 5);
        assert!(pasted.is_some());
    }
    let image_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM clips WHERE kind = 'image'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        image_rows, image_rows_before,
        "replayed images must deduplicate in the monitor"
    );
    cdp_eval(
        &mut socket,
        25,
        "document.getElementById('sort-toggle').click()",
    );
    let image_count_check = format!(
        "(async () => {{
            const {{ invoke }} = await import('/vendor/tauri/core.js');
            const clips = await invoke('search_clips', {{ query: '', limit: 200 }});
            const image = clips.find(c => c.id === {image_id});
            return document.getElementById('sort-toggle').textContent === 'Frequency'
                && image?.paste_count === 5
                && Array.from(document.querySelectorAll('#list .clip.image')).some(row =>
                    row.querySelector('img')?.getAttribute('src') === image.thumb
                    && row.querySelector('.paste-count')?.textContent === '5 times');
        }})()"
    );
    wait_for(Duration::from_secs(10), || {
        cdp_eval(&mut socket, 26, &image_count_check)
            .as_bool()
            .filter(|v| *v)
    })
    .expect("Frequency mode did not show the image paste count");
    let _ = socket.close(None);
}

fn assert_launch_visibility(args: &[&str], expected_visible: bool) {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let db_path = data_dir.path().join("clipster.db");

    let exe = env!("CARGO_BIN_EXE_clipster");
    let child = Command::new(exe)
        .args(args)
        .env("CLIPSTER_DATA_DIR", data_dir.path())
        .spawn()
        .expect("spawn Clipster app");
    let mut app = AppProcess(child);

    wait_for(Duration::from_secs(40), || {
        if let Some(status) = app.0.try_wait().expect("query app process") {
            panic!("Clipster exited during setup with {status}");
        }
        db_path.exists().then_some(())
    })
    .expect("Clipster did not finish setup");

    // The database is created near the beginning of setup; allow the remaining
    // hotkey and tray initialization to reach the final show-or-hide decision.
    std::thread::sleep(Duration::from_millis(1500));

    let visibility = wait_for(Duration::from_secs(10), || {
        let state = process_window_visibility(app.0.id());
        state.found.then_some(state)
    })
    .expect("Clipster's native window was not created");
    assert_eq!(
        visibility.visible, expected_visible,
        "Clipster window visibility did not match the launch mode"
    );
    assert!(
        app.0.try_wait().expect("query app process").is_none(),
        "Clipster must keep running after setup"
    );

    let _ = data_dir;
}

#[test]
#[ignore = "live GUI: run manually with --ignored on a desktop session"]
fn manual_launch_shows_the_window() {
    assert_launch_visibility(&[], true);
}

#[test]
#[ignore = "live GUI: run manually with --ignored on a desktop session"]
fn autostart_launch_keeps_the_window_hidden() {
    assert_launch_visibility(&["--autostart"], false);
}

#[test]
#[ignore = "live GUI: run manually with --ignored on a desktop session"]
fn settings_reads_launch_at_startup_registration() {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let port = free_port();

    let exe = env!("CARGO_BIN_EXE_clipster");
    let child = Command::new(exe)
        .env("CLIPSTER_DATA_DIR", data_dir.path())
        .env(
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            format!("--remote-debugging-port={port}"),
        )
        .spawn()
        .expect("spawn Clipster app");
    let _app = AppProcess(child);

    let ws_url = wait_for(Duration::from_secs(40), || devtools_ws_url(port))
        .expect("WebView2 DevTools endpoint did not come up");
    std::thread::sleep(Duration::from_millis(1500));
    let (mut socket, _resp) = connect(&ws_url).expect("connect CDP websocket");
    if let MaybeTlsStream::Plain(s) = socket.get_mut() {
        let _ = s.set_read_timeout(Some(Duration::from_secs(15)));
    }

    cdp_eval(
        &mut socket,
        1,
        "(() => { document.getElementById('settings').click(); return true; })()",
    );
    let mut last_state = Value::Null;
    let state = wait_for(Duration::from_secs(10), || {
        let value = cdp_eval(
            &mut socket,
            2,
            "(() => { \
                const overlay = document.getElementById('settings-overlay'); \
                const toggle = document.getElementById('launch-at-startup'); \
                const error = document.getElementById('launch-at-startup-error'); \
                const label = document.querySelector('label[for=\"launch-at-startup\"]'); \
                return { \
                    overlayExists: !!overlay, \
                    toggleExists: !!toggle, \
                    open: overlay ? !overlay.hidden : false, \
                    disabled: toggle ? toggle.disabled : null, \
                    role: toggle ? toggle.getAttribute('role') : null, \
                    errorHidden: error ? error.hidden : null, \
                    label: label ? label.textContent.trim() : null \
                }; \
            })()",
        );
        last_state = value.clone();
        (value["open"].as_bool() == Some(true) && value["disabled"].as_bool() == Some(false))
            .then_some(value)
    })
    .unwrap_or_else(|| {
        panic!("Settings did not finish reading the startup registration; last state: {last_state}")
    });

    assert_eq!(state["role"].as_str(), Some("switch"));
    assert_eq!(state["errorHidden"].as_bool(), Some(true));
    assert_eq!(state["label"].as_str(), Some("Launch at system startup"));

    let _ = socket.close(None);
    let _ = data_dir;
}
