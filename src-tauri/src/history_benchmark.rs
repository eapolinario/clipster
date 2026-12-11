//! Manual history-capacity benchmark; uses only temporary, encrypted data.
//!
//! Build the release app, then run:
//! cargo test --release --lib history_benchmark -- --ignored --nocapture --test-threads=1
//! Set CLIPSTER_BENCH_EXE to the release app to include real WebView2 timings.
//! Set CLIPSTER_BENCH_REPORT to a JSON output path to preserve the measurements.
//! CLIPSTER_BENCH_CASES can select comma-separated cases, e.g. 100000/text-10KiB.

use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use image::{DynamicImage, ImageFormat, RgbaImage};
use rand::{RngCore, SeedableRng};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tungstenite::{connect, stream::MaybeTlsStream, Message, WebSocket};

use crate::{crypto, db, embed};

const SAMPLES: usize = 3;
const RESULT_LIMIT: i64 = 200;

fn measure(name: &str, budget_ms: f64, mut operation: impl FnMut()) -> Value {
    operation(); // Warm the query and file caches; first-use is measured separately.
    let mut milliseconds = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let start = Instant::now();
        operation();
        milliseconds.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    milliseconds.sort_by(f64::total_cmp);
    let maximum = milliseconds[SAMPLES - 1];
    json!({
        "operation": name,
        "samples": SAMPLES,
        "median_ms": milliseconds[SAMPLES / 2],
        "max_ms": maximum,
        "budget_ms": budget_ms,
        "over_budget": maximum > budget_ms,
    })
}

fn seed(
    state: &db::DbState,
    directory: &Path,
    cipher: &crypto::Cipher,
    count: i64,
    text_bytes: usize,
    mixed: bool,
) {
    // Bulk-load fixtures, rather than timing N inserts into a growing history.
    // Capture and pruning at capacity are measured through the actual API below.
    let mut conn = Connection::open(directory.join("clipster.db")).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
    let tx = conn.transaction().unwrap();
    let mut pixels = vec![0; 128 * 128 * 4];
    rand::rngs::StdRng::seed_from_u64(51).fill_bytes(&mut pixels);
    let image = DynamicImage::ImageRgba8(RgbaImage::from_raw(128, 128, pixels).unwrap());
    let mut png = std::io::Cursor::new(Vec::new());
    image.write_to(&mut png, ImageFormat::Png).unwrap();
    let png = png.into_inner();
    let embedding: Vec<u8> = (0..512)
        .flat_map(|i| if i == 0 { 1.0_f32 } else { 0.0 }.to_le_bytes())
        .collect();
    {
        let mut clips = tx
            .prepare(
                "INSERT INTO clips
                 (id, kind, content, hash, image_path, thumb, width, height,
                  byte_size, pinned, created_at, last_used_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, 0, ?1, ?1)",
            )
            .unwrap();
        let mut embeddings = tx
            .prepare(
                "INSERT INTO clip_embedding (clip_id, model, dim, vector, created_at)
                 VALUES (?1, ?2, 512, ?3, ?1)",
            )
            .unwrap();
        for id in 1..=count {
            let is_image = mixed && id % 10 == 0;
            let text = format!(
                "history-{id:06} {} {}",
                if id == 1 {
                    "oldest-sentinel"
                } else {
                    "ordinary"
                },
                "x".repeat(text_bytes)
            );
            let content = (!is_image).then(|| cipher.encrypt_str(&text));
            let thumb = is_image.then(|| cipher.encrypt(&png));
            let filename = is_image.then(|| format!("fixture-{id}.png"));
            if let Some(name) = &filename {
                std::fs::write(directory.join("images").join(name), cipher.encrypt(&png)).unwrap();
            }
            // Unique synthetic hashes keep equal-size fixture images as separate rows.
            clips
                .execute(params![
                    id,
                    if is_image { "image" } else { "text" },
                    content,
                    format!("fixture-{id}"),
                    filename,
                    thumb,
                    is_image.then_some(128),
                    if is_image { png.len() } else { text.len() } as i64,
                ])
                .unwrap();
            if is_image {
                embeddings
                    .execute(params![id, embed::MODEL_ID, embedding])
                    .unwrap();
            }
        }
    }
    tx.commit().unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    state.set_retention(count, 0).unwrap();
}

struct AppProcess(Child);

impl Drop for AppProcess {
    fn drop(&mut self) {
        self.0.kill().expect("stop benchmark app");
        self.0.wait().expect("wait for benchmark app");
    }
}

fn evaluate(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>, expression: &str) -> Value {
    socket
        .send(Message::Text(
            json!({
                "id": 1, "method": "Runtime.evaluate",
                "params": {
                    "expression": expression, "awaitPromise": true, "returnByValue": true
                }
            })
            .to_string(),
        ))
        .unwrap();
    loop {
        let message = socket.read().expect("receive benchmark CDP response");
        if !message.is_text() {
            continue;
        }
        let response: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        if response["id"] == 1 {
            assert!(response.get("error").is_none(), "{response}");
            assert!(
                response["result"].get("exceptionDetails").is_none(),
                "{response}"
            );
            return response["result"]["result"]["value"].clone();
        }
    }
}

fn start_ui(
    exe: &Path,
    directory: &Path,
) -> (AppProcess, WebSocket<MaybeTlsStream<TcpStream>>, f64) {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let start = Instant::now();
    let mut app = AppProcess(
        Command::new(exe)
            .env("CLIPSTER_DATA_DIR", directory)
            .env("WEBVIEW2_USER_DATA_FOLDER", directory.join("webview"))
            .env(
                "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
                format!("--remote-debugging-port={port}"),
            )
            .spawn()
            .expect("launch benchmark app"),
    );
    let url = format!("http://127.0.0.1:{port}/json/list");
    let deadline = Instant::now() + Duration::from_secs(40);
    let ws_url = loop {
        assert!(Instant::now() < deadline, "WebView2 startup timed out");
        assert!(
            app.0.try_wait().unwrap().is_none(),
            "benchmark app exited during startup"
        );
        // Connection errors are expected only while the endpoint starts.
        if let Ok(response) = ureq::get(&url).timeout(Duration::from_secs(1)).call() {
            let targets: Vec<Value> =
                serde_json::from_str(&response.into_string().unwrap()).unwrap();
            if let Some(target) = targets.iter().find(|target| target["type"] == "page") {
                break target["webSocketDebuggerUrl"]
                    .as_str()
                    .expect("page WebSocket URL")
                    .to_owned();
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let (mut socket, _) = connect(&ws_url).unwrap();
    if let MaybeTlsStream::Plain(stream) = socket.get_mut() {
        stream
            .set_read_timeout(Some(Duration::from_secs(600)))
            .unwrap();
    }
    // This readiness query also waits for app.js to attach the input handler.
    let ready_deadline = Instant::now() + Duration::from_secs(15);
    while evaluate(
        &mut socket,
        "document.querySelectorAll('#list .clip').length",
    )
    .as_u64()
        != Some(RESULT_LIMIT as u64)
    {
        assert!(
            Instant::now() < ready_deadline,
            "initial history did not render"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let startup_ms = start.elapsed().as_secs_f64() * 1000.0;
    (app, socket, startup_ms)
}

fn live_ui(exe: &Path, directory: &Path) -> Value {
    let (_app, mut socket, startup_ms) = start_ui(exe, directory);
    let searches = evaluate(
        &mut socket,
        r#"(async () => {
            const search = document.getElementById('search');
            const list = document.getElementById('list');
            const results = [];
            for (const [query, expected] of [
                ['history-', 200], ['oldest-sentinel', 1],
                ['missing-sentinel', 0], ['', 200]
            ]) {
                const samples = [];
                for (let i = 0; i < 3; i++) {
                    const start = performance.now();
                    const completed = await new Promise((resolve) => {
                        const timer = setTimeout(() => {
                            observer.disconnect();
                            resolve(false);
                        }, 30000);
                        const observer = new MutationObserver(() => {
                            const rows = list.querySelectorAll('.clip');
                            if (rows.length !== expected) return;
                            if (query === 'oldest-sentinel' &&
                                !rows[0].textContent.includes(query)) return;
                            clearTimeout(timer);
                            observer.disconnect();
                            requestAnimationFrame(() =>
                                requestAnimationFrame(() => resolve(true)));
                        });
                        observer.observe(list, {childList: true});
                        observer.observe(document.getElementById('empty'), {
                            childList: true, attributes: true
                        });
                        search.value = query;
                        search.dispatchEvent(new Event('input', {bubbles: true}));
                    });
                    if (!completed) return {
                        searches: results, timed_out_query: query,
                        timeout_ms: 30000, over_budget: true
                    };
                    samples.push(performance.now() - start);
                }
                samples.sort((a, b) => a - b);
                results.push({
                    query, rows: expected, samples: samples.length,
                    median_ms: samples[1], max_ms: samples[2],
                    budget_ms: 500, over_budget: samples[2] > 500
                });
            }
            return {
                searches: results,
                dom_nodes: document.querySelectorAll('*').length,
                js_heap_bytes: performance.memory?.usedJSHeapSize ?? null
            };
        })()"#,
    );
    socket.close(None).unwrap();
    json!({"startup_ms": startup_ms, "results": searches})
}

#[test]
#[ignore = "live GUI; set CLIPSTER_BENCH_EXE to the built app and run manually"]
fn live_load_more_pages_and_resets() {
    let exe = std::env::var_os("CLIPSTER_BENCH_EXE").expect("set CLIPSTER_BENCH_EXE");
    let directory = tempfile::tempdir().unwrap();
    let images_path = directory.path().join("images");
    std::fs::create_dir(&images_path).unwrap();
    let cipher = Arc::new(crypto::Cipher::new(
        &crypto::load_or_create_key(directory.path()).unwrap(),
    ));
    let state = db::DbState::open(
        &directory.path().join("clipster.db"),
        &images_path,
        cipher.clone(),
    )
    .unwrap();
    seed(&state, directory.path(), &cipher, 405, 128, false);
    state.set_retention(db::MAX_UNPINNED_CLIPS, 0).unwrap();
    for id in 1..=205 {
        state.add_label(id, "work").unwrap();
    }
    let (_app, mut socket, _) = start_ui(Path::new(&exe), directory.path());
    // Let the initial native focus event finish its own history refresh.
    std::thread::sleep(Duration::from_millis(1500));
    let result = evaluate(
        &mut socket,
        r#"(async () => {
            const list = document.getElementById('list');
            const more = document.getElementById('load-more');
            const search = document.getElementById('search');
            const rows = () => [...list.querySelectorAll('.clip')];
            const texts = () => rows().map(row => row.querySelector('.content').textContent);
            const check = (condition, message) => {
                if (!condition) throw new Error(message);
            };
            const update = async (action) => {
                await new Promise((resolve, reject) => {
                    let started = false;
                    const timer = setTimeout(() => {
                        observer.disconnect();
                        reject(new Error('history did not update'));
                    }, 10000);
                    const observer = new MutationObserver(() => {
                        if (list.getAttribute('aria-busy') === 'true') {
                            started = true;
                            return;
                        }
                        if (!started) return;
                        clearTimeout(timer);
                        observer.disconnect();
                        requestAnimationFrame(resolve);
                    });
                    observer.observe(list, {childList: true, attributes: true});
                    observer.observe(document.getElementById('empty'), {childList: true});
                    action();
                });
                check(document.getElementById('history-error').hidden, 'history load failed');
            };
            check(rows().length === 200 && !more.hidden, 'first page');
            const first = rows()[0];
            rows()[15].click();
            const selected = list.querySelector('.selected');
            const preview = document.getElementById('preview-body').firstChild;
            const key = new KeyboardEvent('keydown', {
                key: 'Enter', bubbles: true, cancelable: true
            });
            check(more.dispatchEvent(key), 'Enter on Load more must not paste a clip');
            await update(() => {
                more.click();
                more.click();
            });
            check(rows().length === 400 && !more.hidden, 'second page');
            check(first === rows()[0], 'existing rows must not be rebuilt');
            check(selected === list.querySelector('.selected'), 'selection must remain');
            check(preview === document.getElementById('preview-body').firstChild,
                'preview must not be rebuilt');
            await update(() => more.click());
            check(rows().length === 405 && more.hidden, 'last partial page');
            check(new Set(texts()).size === 405, 'duplicate history rows');
            await update(() => {
                search.value = 'ordinary';
                search.dispatchEvent(new Event('input', {bubbles: true}));
            });
            check(rows().length === 200 && !more.hidden,
                `search reset: rows=${rows().length}, more=${!more.hidden}, query=${search.value}`);
            await update(() => more.click());
            await update(() => more.click());
            check(rows().length === 404 && more.hidden, 'search must reach all matches');
            await update(() => {
                search.value = '';
                search.dispatchEvent(new Event('input', {bubbles: true}));
            });
            await update(() => document.querySelector('#label-bar .chip').click());
            check(rows().length === 200 && !more.hidden, 'label must reset the page');
            await update(() => more.click());
            check(rows().length === 205 && more.hidden, 'label must reach all matches');
            check(texts().every(text => Number(text.match(/history-(\d+)/)[1]) <= 205),
                'label leaked unmatched rows');
            await update(() => document.querySelector('#label-bar .label-bar-clear').click());
            const {invoke} = await import('/vendor/tauri/core.js');
            let rejected = false;
            try {
                await invoke('search_clips_page', {query: '', offset: -1});
            } catch {
                rejected = true;
            }
            check(rejected, 'negative offsets must fail');
            return {initial: 200, loaded: 405, filtered: 404, labeled: 205};
        })()"#,
    );
    assert_eq!(
        result,
        json!({"initial": 200, "loaded": 405, "filtered": 404, "labeled": 205})
    );
    // Make only the synthetic store unavailable to test real command errors.
    let conn = Connection::open(directory.path().join("clipster.db")).unwrap();
    conn.execute_batch("ALTER TABLE clips RENAME TO unavailable_clips")
        .unwrap();
    let failed_page = evaluate(
        &mut socket,
        r#"(async () => {
            const more = document.getElementById('load-more');
            more.click();
            const deadline = performance.now() + 10000;
            while (document.getElementById('history-error').hidden) {
                if (performance.now() > deadline) throw new Error('page error not shown');
                await new Promise(resolve => setTimeout(resolve, 20));
            }
            return {
                rows: document.querySelectorAll('#list .clip').length,
                retry: more.textContent, enabled: !more.disabled, visible: !more.hidden
            };
        })()"#,
    );
    assert_eq!(
        failed_page,
        json!({"rows": 200, "retry": "Try again", "enabled": true, "visible": true})
    );
    conn.execute_batch("ALTER TABLE unavailable_clips RENAME TO clips")
        .unwrap();
    let retried = evaluate(
        &mut socket,
        r#"(async () => {
            document.getElementById('load-more').click();
            const deadline = performance.now() + 10000;
            while (document.querySelectorAll('#list .clip').length !== 400) {
                if (performance.now() > deadline) throw new Error('page retry failed');
                await new Promise(resolve => setTimeout(resolve, 20));
            }
            return document.getElementById('history-error').hidden;
        })()"#,
    );
    assert_eq!(retried, json!(true));
    conn.execute_batch("ALTER TABLE clips RENAME TO unavailable_clips")
        .unwrap();
    let failed_search = evaluate(
        &mut socket,
        r#"(async () => {
            const search = document.getElementById('search');
            search.value = 'ordinary';
            search.dispatchEvent(new Event('input', {bubbles: true}));
            const deadline = performance.now() + 10000;
            while (document.getElementById('history-error').hidden) {
                if (performance.now() > deadline) throw new Error('search error not shown');
                await new Promise(resolve => setTimeout(resolve, 20));
            }
            return {
                rows: document.querySelectorAll('#list .clip').length,
                retry: document.getElementById('load-more').textContent
            };
        })()"#,
    );
    assert_eq!(failed_search, json!({"rows": 0, "retry": "Try again"}));
    conn.execute_batch("ALTER TABLE unavailable_clips RENAME TO clips")
        .unwrap();
    let retried_search = evaluate(
        &mut socket,
        r#"(async () => {
            document.getElementById('load-more').click();
            const deadline = performance.now() + 10000;
            while (document.querySelectorAll('#list .clip').length !== 200) {
                if (performance.now() > deadline) throw new Error('search retry failed');
                await new Promise(resolve => setTimeout(resolve, 20));
            }
            return document.getElementById('history-error').hidden;
        })()"#,
    );
    assert_eq!(retried_search, json!(true));
    socket.close(None).unwrap();
}

#[test]
#[ignore = "live GUI; set CLIPSTER_BENCH_EXE to the built app and run manually"]
fn live_load_more_reaches_ten_thousand_items() {
    let exe = std::env::var_os("CLIPSTER_BENCH_EXE").expect("set CLIPSTER_BENCH_EXE");
    let directory = tempfile::tempdir().unwrap();
    let images_path = directory.path().join("images");
    std::fs::create_dir(&images_path).unwrap();
    let cipher = Arc::new(crypto::Cipher::new(
        &crypto::load_or_create_key(directory.path()).unwrap(),
    ));
    let state = db::DbState::open(
        &directory.path().join("clipster.db"),
        &images_path,
        cipher.clone(),
    )
    .unwrap();
    seed(&state, directory.path(), &cipher, 10_000, 128, false);
    let (_app, mut socket, _) = start_ui(Path::new(&exe), directory.path());
    std::thread::sleep(Duration::from_millis(1500));
    let result = evaluate(
        &mut socket,
        r#"(async () => {
            const more = document.getElementById('load-more');
            const count = () => document.querySelectorAll('#list .clip').length;
            for (let expected = 400; expected <= 10000; expected += 200) {
                if (more.hidden || more.disabled) throw new Error('missing next page');
                more.click();
                const deadline = performance.now() + 10000;
                while (count() !== expected || more.disabled) {
                    if (performance.now() > deadline) throw new Error('page failed at ' + expected);
                    await new Promise(resolve => setTimeout(resolve, 20));
                }
            }
            const rows = [...document.querySelectorAll('#list .clip .content')];
            if (!more.hidden) throw new Error('Load more must hide at the end');
            if (new Set(rows.map(row => row.textContent)).size !== 10000)
                throw new Error('duplicate rows');
            if (!rows.at(-1).textContent.includes('oldest-sentinel'))
                throw new Error('oldest item was not reachable');
            return rows.length;
        })()"#,
    );
    assert_eq!(result, json!(10_000));
    socket.close(None).unwrap();
}

#[test]
#[ignore = "large disk fixtures and optional live GUI; run manually in release mode"]
fn benchmark_history_capacity() {
    if cfg!(debug_assertions) {
        panic!("use --release for meaningful timings");
    }
    let exe = std::env::var_os("CLIPSTER_BENCH_EXE");
    let cases = std::env::var("CLIPSTER_BENCH_CASES").ok();
    let mut reports = Vec::new();
    for count in [10_000, 100_000] {
        for (profile, text_bytes, mixed) in [
            ("text-1KiB", 1024, false),
            ("text-10KiB", 10 * 1024, false),
            ("mixed-1KiB-10pct-images", 1024, true),
        ] {
            let case = format!("{count}/{profile}");
            if cases
                .as_ref()
                .is_some_and(|cases| !cases.split(',').any(|selected| selected == case))
            {
                continue;
            }
            let directory = tempfile::tempdir().unwrap();
            std::fs::create_dir(directory.path().join("images")).unwrap();
            let cipher = Arc::new(crypto::Cipher::new(
                &crypto::load_or_create_key(directory.path()).unwrap(),
            ));
            let db_path = directory.path().join("clipster.db");
            let images_path = directory.path().join("images");
            let state = db::DbState::open(&db_path, &images_path, cipher.clone()).unwrap();
            seed(&state, directory.path(), &cipher, count, text_bytes, mixed);
            let disk_bytes = std::fs::metadata(&db_path).unwrap().len()
                + std::fs::read_dir(&images_path)
                    .unwrap()
                    .map(|entry| entry.unwrap().metadata().unwrap().len())
                    .sum::<u64>();
            let mut timings = Vec::new();
            let start = Instant::now();
            let first = state.search("missing-sentinel", RESULT_LIMIT).unwrap();
            assert!(first.is_empty());
            let first_miss_ms = start.elapsed().as_secs_f64() * 1000.0;
            for (name, query, expected) in [
                ("recent", "", 200),
                ("common", "history-", 200),
                ("oldest", "oldest-sentinel", 1),
                ("miss", "missing-sentinel", 0),
            ] {
                timings.push(measure(name, 100.0, || {
                    let clips = state.search(query, RESULT_LIMIT).unwrap();
                    assert_eq!(clips.len(), expected);
                    if name == "oldest" {
                        assert_eq!(clips[0].id, 1);
                    }
                    let encoded = serde_json::to_vec(&clips).unwrap();
                    std::hint::black_box(encoded);
                }));
            }
            if mixed {
                let mut query = vec![0.0; 512];
                query[0] = 1.0;
                timings.push(measure("semantic-512dims-top8", 100.0, || {
                    assert_eq!(
                        state
                            .semantic_ranking(embed::MODEL_ID, &query, 0.18, 8)
                            .unwrap()
                            .len(),
                        8
                    );
                }));
            }
            eprintln!(
                "{}",
                json!({
                    "items": count, "profile": profile, "disk_bytes": disk_bytes,
                    "first_miss_ms": first_miss_ms, "timings": timings,
                })
            );
            let ui = exe.as_ref().map(|exe| {
                // A clipboard notification must not evict the sentinel during the UI test.
                state.set_retention(count + 10, 0).unwrap();
                live_ui(Path::new(exe), directory.path())
            });
            state.toggle_pin(1).unwrap();
            state.set_retention(count, 0).unwrap();
            let mut sequence = 0;
            timings.push(measure("capture-and-prune", 50.0, || {
                sequence += 1;
                assert!(state
                    .insert_text(&format!(
                        "capture-sentinel-{sequence} {}",
                        "x".repeat(text_bytes)
                    ))
                    .unwrap());
            }));
            assert_eq!(
                state.search("oldest-sentinel", RESULT_LIMIT).unwrap()[0].id,
                1
            );
            let conn = Connection::open(&db_path).unwrap();
            let unpinned: i64 = conn
                .query_row("SELECT COUNT(*) FROM clips WHERE pinned = 0", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(unpinned, count);
            assert!(state
                .search("history-000002", RESULT_LIMIT)
                .unwrap()
                .is_empty());
            let report = json!({
                "items": count, "profile": profile, "disk_bytes": disk_bytes,
                "first_miss_ms": first_miss_ms, "timings": timings,
                "live_ui": ui, "database_correctness": "passed",
            });
            eprintln!("{report}");
            reports.push(report);
            if let Some(path) = std::env::var_os("CLIPSTER_BENCH_REPORT") {
                std::fs::write(path, serde_json::to_vec_pretty(&reports).unwrap()).unwrap();
            }
        }
    }
    assert!(!reports.is_empty(), "no benchmark cases selected");
}
