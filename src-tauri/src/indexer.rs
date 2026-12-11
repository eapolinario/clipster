//! Background, opt-in indexing of image clips (OCR text and CLIP embeddings).
//!
//! A dedicated worker thread waits for "wake" signals (a new image was copied,
//! a feature was enabled, or app startup) and, while a feature is enabled,
//! drains image clips that have not yet been indexed. All work runs off the DB
//! lock so it never blocks clipboard capture or the UI.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::db::DbState;
use crate::embed::{self, Embedder};
use crate::{model, ocr};

/// How many image clips to process per drained batch before re-checking state.
const BATCH: i64 = 8;

/// Progress of the one-time CLIP model download, emitted as `model-download-progress`.
#[derive(Clone, Serialize)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: u64,
}

/// Handle used to wake the indexer worker and observe its state. Cheap to clone.
#[derive(Clone)]
pub struct Indexer {
    tx: SyncSender<()>,
    /// The CLIP model files are being downloaded right now.
    downloading: Arc<AtomicBool>,
    /// Bytes downloaded so far / total for the in-progress model download.
    downloaded: Arc<AtomicU64>,
    download_total: Arc<AtomicU64>,
    /// The embedder is loaded and ready to embed images/queries.
    model_ready: Arc<AtomicBool>,
    /// The loaded embedder, published by the worker for query-time text embeds.
    embedder: Arc<Mutex<Option<Arc<Embedder>>>>,
}

impl Indexer {
    /// Nudge the worker to (re)scan for un-indexed image clips. Non-blocking;
    /// a wake is dropped if one is already pending (the worker drains fully).
    pub fn wake(&self) {
        let _ = self.tx.try_send(());
    }

    /// Whether the CLIP model is currently downloading.
    pub fn is_downloading(&self) -> bool {
        self.downloading.load(Ordering::Relaxed)
    }

    /// Bytes downloaded so far for the in-progress model download.
    pub fn downloaded_bytes(&self) -> u64 {
        self.downloaded.load(Ordering::Relaxed)
    }

    /// Total bytes for the in-progress model download (0 until known).
    pub fn download_total(&self) -> u64 {
        self.download_total.load(Ordering::Relaxed)
    }

    /// Whether the embedder is loaded and ready.
    pub fn is_model_ready(&self) -> bool {
        self.model_ready.load(Ordering::Relaxed)
    }

    /// Embed a text query if the model is loaded (used by semantic search).
    /// Applies CLIP's prompt template via `embed_query` so queries rank the way
    /// the model was trained.
    pub fn query_embedding(&self, text: &str) -> Option<Vec<f32>> {
        let embedder = self.embedder.lock().ok()?.clone()?;
        embedder.embed_query(text).ok()
    }
}

/// Spawn the indexer worker thread and return a handle to wake/observe it.
/// `model_dir` is where the CLIP model files are cached.
pub fn spawn(app: AppHandle, db: DbState, model_dir: PathBuf) -> Indexer {
    // Capacity 1: a single pending wake is enough since the worker always
    // drains every outstanding clip before sleeping again.
    let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
    let downloading = Arc::new(AtomicBool::new(false));
    let downloaded = Arc::new(AtomicU64::new(0));
    let download_total = Arc::new(AtomicU64::new(0));
    let model_ready = Arc::new(AtomicBool::new(false));
    let embedder: Arc<Mutex<Option<Arc<Embedder>>>> = Arc::new(Mutex::new(None));

    let worker = Worker {
        app,
        db,
        model_dir,
        downloading: downloading.clone(),
        downloaded: downloaded.clone(),
        download_total: download_total.clone(),
        model_ready: model_ready.clone(),
        embedder: embedder.clone(),
    };
    thread::spawn(move || worker.run(rx));

    let handle = Indexer {
        tx,
        downloading,
        downloaded,
        download_total,
        model_ready,
        embedder,
    };
    // Kick an initial backfill pass (no-op if both features are disabled).
    handle.wake();
    handle
}

struct Worker {
    app: AppHandle,
    db: DbState,
    model_dir: PathBuf,
    downloading: Arc<AtomicBool>,
    downloaded: Arc<AtomicU64>,
    download_total: Arc<AtomicU64>,
    model_ready: Arc<AtomicBool>,
    embedder: Arc<Mutex<Option<Arc<Embedder>>>>,
}

impl Worker {
    fn run(self, rx: Receiver<()>) {
        // WinRT activation (the OCR engine) requires an initialized COM apartment.
        ocr::init_thread();
        while rx.recv().is_ok() {
            // Coalesce any extra wakes that arrived while we were busy.
            while rx.try_recv().is_ok() {}

            let mut changed = false;
            if self.db.ocr_enabled().unwrap_or(false) {
                changed |= self.drain_ocr();
            }
            if self.db.embeddings_enabled().unwrap_or(false) {
                changed |= self.drain_embeddings();
            }
            if changed {
                // Something changed; refresh any open UI so new hits appear.
                let _ = self.app.emit("clips-changed", ());
            }
        }
    }

    /// OCR every pending image clip in batches. Returns true if any was indexed.
    fn drain_ocr(&self) -> bool {
        let mut indexed_any = false;
        loop {
            if !self.db.ocr_enabled().unwrap_or(false) {
                break;
            }
            let pending = match self.db.pending_ocr_clips(BATCH) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("clipster: failed to list pending OCR clips: {e}");
                    break;
                }
            };
            if pending.is_empty() {
                break;
            }
            for (clip_id, path) in pending {
                let bytes = match self.db.read_image_bytes(&path) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = self
                            .db
                            .mark_ocr_failed(clip_id, &format!("read image: {e}"));
                        continue;
                    }
                };
                match ocr::recognize_png(&bytes) {
                    Ok(text) => {
                        if let Err(e) = self.db.store_ocr_text(clip_id, &text) {
                            eprintln!("clipster: failed to store OCR text: {e}");
                        } else {
                            indexed_any = true;
                        }
                    }
                    Err(e) => {
                        let _ = self.db.mark_ocr_failed(clip_id, &e);
                    }
                }
            }
        }
        indexed_any
    }

    /// Embed every pending image clip in batches. Lazily downloads + loads the
    /// CLIP model on first use. Returns true if any clip was embedded.
    fn drain_embeddings(&self) -> bool {
        let embedder = match self.ensure_embedder() {
            Some(e) => e,
            None => return false,
        };
        let mut indexed_any = false;
        loop {
            if !self.db.embeddings_enabled().unwrap_or(false) {
                break;
            }
            let pending = match self.db.pending_embedding_clips(embed::MODEL_ID, BATCH) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("clipster: failed to list pending embedding clips: {e}");
                    break;
                }
            };
            if pending.is_empty() {
                break;
            }
            for (clip_id, path) in pending {
                let bytes = match self.db.read_image_bytes(&path) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = self
                            .db
                            .mark_embedding_failed(clip_id, &format!("read image: {e}"));
                        continue;
                    }
                };
                match embedder.embed_image_png(&bytes) {
                    Ok(vector) => {
                        if let Err(e) = self.db.store_embedding(clip_id, embed::MODEL_ID, &vector) {
                            eprintln!("clipster: failed to store embedding: {e}");
                        } else {
                            indexed_any = true;
                        }
                    }
                    Err(e) => {
                        let _ = self.db.mark_embedding_failed(clip_id, &e);
                    }
                }
            }
        }
        indexed_any
    }

    /// Return the loaded embedder, downloading + loading the model on first use.
    fn ensure_embedder(&self) -> Option<Arc<Embedder>> {
        if let Some(e) = self.embedder.lock().ok().and_then(|g| g.clone()) {
            return Some(e);
        }
        // Download (if needed) and load the model, reporting download progress.
        if !model::files_present(&self.model_dir) {
            self.downloading.store(true, Ordering::Relaxed);
            self.download_total
                .store(model::MODEL_BYTES, Ordering::Relaxed);
            let _ = self.app.emit("clips-changed", ());
        }
        let app = self.app.clone();
        let downloaded = self.downloaded.clone();
        let download_total = self.download_total.clone();
        let mut last_emit = Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        let on_progress = move |done: u64, total: u64| {
            downloaded.store(done, Ordering::Relaxed);
            download_total.store(total, Ordering::Relaxed);
            // Throttle UI updates to ~2/sec, but always emit the final 100%.
            if done >= total || last_emit.elapsed() >= std::time::Duration::from_millis(500) {
                last_emit = Instant::now();
                let _ = app.emit(
                    "model-download-progress",
                    DownloadProgress {
                        downloaded: done,
                        total,
                    },
                );
            }
        };
        let files = match model::ensure(&self.model_dir, on_progress) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("clipster: CLIP model unavailable: {e}");
                self.downloading.store(false, Ordering::Relaxed);
                let _ = self.app.emit("clips-changed", ());
                return None;
            }
        };
        self.downloading.store(false, Ordering::Relaxed);
        match Embedder::load(&files.model, &files.tokenizer) {
            Ok(embedder) => {
                if let Ok(mut g) = self.embedder.lock() {
                    *g = Some(embedder.clone());
                }
                self.model_ready.store(true, Ordering::Relaxed);
                Some(embedder)
            }
            Err(e) => {
                eprintln!("clipster: failed to load CLIP model: {e}");
                None
            }
        }
    }
}
