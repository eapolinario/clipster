use std::borrow::Cow;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_global_shortcut::GlobalShortcutExt;

use crate::db::{self, Clip, CopyPayload, DbState, Label, LabelCount, Settings};
use crate::indexer::Indexer;
use crate::shortcut::{self, ActiveShortcut};
use crate::{embed, model, startup, updater};

/// Low cosine floor below which a semantic hit is treated as noise. Deliberately
/// looser than a strict relevance bar: the CLIP modality gap clusters even
/// correct image↔text matches around ~0.2, so an exact absolute cutoff is
/// fragile. We lean on relative top-K ranking (see `SEMANTIC_TOP_K`) and use this
/// only to drop clearly unrelated images.
const SEMANTIC_FLOOR: f32 = 0.18;

/// Cap on how many semantic image hits are blended into a search. Within each
/// pin group, keyword/OCR matches rank first; this bounds the "by meaning" tail.
const SEMANTIC_TOP_K: usize = 8;
const SEARCH_PAGE_SIZE: usize = 200;

#[derive(serde::Serialize)]
pub struct ClipPage {
    clips: Vec<Clip>,
    has_more: bool,
}

fn page_window(offset: i64) -> Result<(usize, i64), String> {
    let start = usize::try_from(offset).map_err(|_| "invalid page offset".to_string())?;
    let end = offset
        .checked_add(SEARCH_PAGE_SIZE as i64 + 1)
        .ok_or_else(|| "page offset is too large".to_string())?;
    Ok((start, end))
}

fn clip_page(results: Vec<Clip>, offset: usize) -> ClipPage {
    ClipPage {
        has_more: results.len().saturating_sub(offset) > SEARCH_PAGE_SIZE,
        clips: results
            .into_iter()
            .skip(offset)
            .take(SEARCH_PAGE_SIZE)
            .collect(),
    }
}

fn append_semantic_hits(results: &mut Vec<Clip>, semantic: Vec<Clip>, limit: usize) {
    let mut seen: std::collections::HashSet<i64> = results.iter().map(|clip| clip.id).collect();
    for clip in semantic {
        if seen.insert(clip.id) {
            results.push(clip);
        }
    }
    results.sort_by_key(|clip| !clip.pinned);
    results.truncate(limit);
}

/// Search the clipboard history in the selected sort mode.
///
/// Pins come first across all sources. Within each pin group, keyword/OCR
/// matches precede CLIP-ranked image hits. Semantic search only applies to
/// free-text queries with no `label:` filters.
#[tauri::command]
pub fn search_clips(
    state: State<'_, DbState>,
    indexer: State<'_, Indexer>,
    query: String,
    limit: Option<i64>,
) -> Result<Vec<Clip>, String> {
    search_with_semantic(&state, &query, limit.unwrap_or(200), |text, top_k| {
        if !indexer.is_model_ready() {
            return Ok(Vec::new());
        }
        let Some(mut qvec) = indexer.query_embedding(text) else {
            return Ok(Vec::new());
        };
        db::normalize(&mut qvec);
        let ranked = state
            .semantic_ranking(embed::MODEL_ID, &qvec, SEMANTIC_FLOOR, top_k)
            .map_err(|e| e.to_string())?;
        let ids: Vec<i64> = ranked.into_iter().map(|(id, _)| id).collect();
        state.clips_by_ids(&ids).map_err(|e| e.to_string())
    })
}

fn search_with_semantic(
    state: &DbState,
    query: &str,
    limit: i64,
    semantic: impl FnOnce(&str, usize) -> Result<Vec<Clip>, String>,
) -> Result<Vec<Clip>, String> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let results = state.search(query, limit).map_err(|e| e.to_string())?;

    // Blend in semantic image hits only for free-text queries (no label filters)
    // when the user has opted into embeddings and the model is loaded. Ranking is
    // relative top-K above a loose floor rather than a strict absolute cutoff, to
    // tolerate CLIP's modality gap. True rank fusion is a later phase.
    let (text, _) = db::split_query(query);
    let embeddings_on = state
        .settings()
        .map_err(|e| e.to_string())?
        .embeddings_enabled;
    if allows_semantic_search(query, embeddings_on, true) {
        return Ok(merge_search_results(
            results,
            semantic(&text, SEMANTIC_TOP_K.min(limit as usize))?,
            limit,
        ));
    }
    Ok(results)
}

/// Return a bounded page, preserving the keyword-first, deduplicated semantic tail.
#[tauri::command]
pub fn search_clips_page(
    state: State<'_, DbState>,
    indexer: State<'_, Indexer>,
    query: String,
    offset: i64,
) -> Result<ClipPage, String> {
    let (start, end) = page_window(offset)?;
    // Rank the prefix before slicing so semantic hits cannot repeat across pages
    // or appear ahead of keyword hits that happen to be on a later page.
    let results = search_clips(state, indexer, query, Some(end))?;
    Ok(clip_page(results, start))
}

fn allows_semantic_search(query: &str, embeddings_on: bool, model_ready: bool) -> bool {
    let (text, labels) = db::split_query(query);
    !text.is_empty()
        && labels.is_empty()
        && embeddings_on
        && model_ready
        && !db::has_quoted_phrase(query)
}

fn merge_search_results(mut matches: Vec<Clip>, semantic: Vec<Clip>, limit: i64) -> Vec<Clip> {
    if limit <= 0 {
        return Vec::new();
    }
    // Stable sorting keeps keyword/frecency and semantic relevance order within
    // each pin group, while pins remain first across both sources.
    append_semantic_hits(&mut matches, semantic, limit as usize);
    matches
}

/// Return the most recently used clips (pinned first).
#[tauri::command]
pub fn recent_clips(state: State<'_, DbState>, limit: Option<i64>) -> Result<Vec<Clip>, String> {
    state
        .recent(limit.unwrap_or(200))
        .map_err(|e| e.to_string())
}

/// Copy a stored clip back onto the system clipboard, bump its recency, then
/// hide Clipster and paste it straight into whatever app was focused before
/// Clipster was opened — matching Windows' native `Win+V` click-to-paste.
#[tauri::command]
pub fn paste_clip(app: AppHandle, state: State<'_, DbState>, id: i64) -> Result<(), String> {
    paste_stored_with(&state, id, write_clipboard)?;
    let _ = app.emit("clips-changed", ());
    crate::focus::restore_and_paste(&app);
    Ok(())
}

enum PreparedPaste {
    Text { text: String, html: Option<String> },
    Image(arboard::ImageData<'static>),
}

fn prepare_paste(state: &DbState, payload: CopyPayload) -> Result<PreparedPaste, String> {
    match payload {
        CopyPayload::Text { text, html } => Ok(PreparedPaste::Text { text, html }),
        CopyPayload::Image(path) => {
            let bytes = state.read_image_bytes(&path).map_err(|e| e.to_string())?;
            let rgba = image::load_from_memory(&bytes)
                .map_err(|e| e.to_string())?
                .to_rgba8();
            let (width, height) = rgba.dimensions();
            Ok(PreparedPaste::Image(arboard::ImageData {
                width: width as usize,
                height: height as usize,
                bytes: Cow::Owned(rgba.into_raw()),
            }))
        }
    }
}

fn paste_stored_with(
    state: &DbState,
    id: i64,
    write: impl FnOnce(PreparedPaste) -> Result<(), String>,
) -> Result<(), String> {
    let payload = state
        .copy_payload(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "clip not found".to_string())?;
    write(prepare_paste(state, payload)?)?;
    state.record_paste(id).map_err(|e| e.to_string())
}

fn write_clipboard(payload: PreparedPaste) -> Result<(), String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    match payload {
        // Replay the rich flavor when one was captured, so formatting survives
        // the round trip the way Windows' own clipboard history does. The plain
        // text always rides along, for targets that want only text.
        PreparedPaste::Text {
            text,
            html: Some(html),
        } => clipboard
            .set()
            .html(html.as_str(), Some(text.as_str()))
            .map_err(|e| e.to_string())?,
        PreparedPaste::Text { text, html: None } => {
            clipboard.set_text(text).map_err(|e| e.to_string())?
        }
        PreparedPaste::Image(data) => {
            clipboard.set_image(data).map_err(|e| e.to_string())?;
        }
    }

    Ok(())
}

fn validate_edited_text(payload: Option<&CopyPayload>, text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("edited clip cannot be empty".to_string());
    }
    if text.chars().count() > db::MAX_CLIP_LEN {
        return Err(format!(
            "edited clip cannot exceed {} characters",
            db::MAX_CLIP_LEN
        ));
    }
    match payload {
        Some(CopyPayload::Text { text: original, .. }) if original == text => {
            Err("edited clip is unchanged".to_string())
        }
        Some(CopyPayload::Text { .. }) => Ok(()),
        Some(CopyPayload::Image(_)) => Err("image clips cannot be edited".to_string()),
        None => Err("clip not found".to_string()),
    }
}

/// Copy changed text onto the system clipboard, store it as a new history
/// value, then paste it without changing or touching the source clip.
#[tauri::command]
pub fn paste_edited_clip(
    app: AppHandle,
    state: State<'_, DbState>,
    id: i64,
    text: String,
) -> Result<(), String> {
    paste_edited_with(&state, id, &text, write_clipboard)?;
    let _ = app.emit("clips-changed", ());
    crate::focus::restore_and_paste(&app);
    Ok(())
}

fn paste_edited_with(
    state: &DbState,
    id: i64,
    text: &str,
    write: impl FnOnce(PreparedPaste) -> Result<(), String>,
) -> Result<(), String> {
    let payload = state.copy_payload(id).map_err(|e| e.to_string())?;
    validate_edited_text(payload.as_ref(), text)?;
    write(PreparedPaste::Text {
        text: text.to_string(),
        html: None,
    })?;
    state.insert_pasted_text(text).map_err(|e| e.to_string())?;
    Ok(())
}

/// Return the full-resolution image of an image clip as a PNG `data:` URL, for
/// the preview overlay. Returns `None` for text clips or unknown ids.
#[tauri::command]
pub fn get_clip_image(state: State<'_, DbState>, id: i64) -> Result<Option<String>, String> {
    let path = match state.image_path_of(id).map_err(|e| e.to_string())? {
        Some(p) => p,
        None => return Ok(None),
    };
    let bytes = state.read_image_bytes(&path).map_err(|e| e.to_string())?;
    Ok(Some(format!("data:image/png;base64,{}", B64.encode(bytes))))
}

/// Version + app icon for the About dialog. The icon is embedded at compile
/// time and returned as a PNG `data:` URL (the window CSP allows `data:`
/// images), so `src-tauri/icons` stays the single source of truth with no
/// duplicated asset under `ui/`.
#[derive(serde::Serialize)]
pub struct AboutInfo {
    /// Package version, matching the `v<version>` release tag.
    pub version: String,
    /// App icon as a `data:image/png;base64,...` URL.
    pub icon: String,
}

/// Return the app version and icon for the About dialog. The version is the
/// one the installer registers and the updater compares (`tauri.conf.json`,
/// which falls back to `Cargo.toml`).
#[tauri::command]
pub fn about_info(app: AppHandle) -> AboutInfo {
    const ICON: &[u8] = include_bytes!("../icons/128x128.png");
    AboutInfo {
        version: app.package_info().version.to_string(),
        icon: format!("data:image/png;base64,{}", B64.encode(ICON)),
    }
}

/// "Check for updates": read the latest GitHub release with the user's GitHub
/// sign-in and compare it with this version (see `updater`). Runs off the main
/// thread because it waits for `gh` / `git` and the network.
#[tauri::command]
pub async fn check_for_update(app: AppHandle) -> Result<updater::UpdateCheck, String> {
    let current = app.package_info().version.to_string();
    tauri::async_runtime::spawn_blocking(move || updater::check(&current))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// "Update and restart": download and verify the newest installer, start it,
/// and quit. Progress is emitted as `update-progress`. On success Clipster
/// exits, and the installer starts the new version.
#[tauri::command]
pub async fn install_update(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || updater::install(&app))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// Toggle whether a clip is pinned.
#[tauri::command]
pub fn toggle_pin(app: AppHandle, state: State<'_, DbState>, id: i64) -> Result<(), String> {
    state.toggle_pin(id).map_err(|e| e.to_string())?;
    let _ = app.emit("clips-changed", ());
    Ok(())
}

/// Permanently delete a single clip.
#[tauri::command]
pub fn delete_clip(app: AppHandle, state: State<'_, DbState>, id: i64) -> Result<(), String> {
    state.delete(id).map_err(|e| e.to_string())?;
    let _ = app.emit("clips-changed", ());
    Ok(())
}

/// Delete every unpinned clip (the "clear history" action).
#[tauri::command]
pub fn clear_unpinned(app: AppHandle, state: State<'_, DbState>) -> Result<(), String> {
    state.clear_unpinned().map_err(|e| e.to_string())?;
    let _ = app.emit("clips-changed", ());
    Ok(())
}

/// Attach a label to a clip (creating it if needed). Returns the label.
#[tauri::command]
pub fn add_label(
    app: AppHandle,
    state: State<'_, DbState>,
    clip_id: i64,
    name: String,
) -> Result<Option<Label>, String> {
    let label = state.add_label(clip_id, &name).map_err(|e| e.to_string())?;
    let _ = app.emit("clips-changed", ());
    Ok(label)
}

/// Detach a label from a clip.
#[tauri::command]
pub fn remove_label(
    app: AppHandle,
    state: State<'_, DbState>,
    clip_id: i64,
    label_id: i64,
) -> Result<(), String> {
    state
        .remove_label(clip_id, label_id)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("clips-changed", ());
    Ok(())
}

/// List all labels in use, with clip counts (for the filter UI / autocomplete).
#[tauri::command]
pub fn list_labels(state: State<'_, DbState>) -> Result<Vec<LabelCount>, String> {
    state.list_labels().map_err(|e| e.to_string())
}

/// Current app settings (e.g. whether OCR image indexing is enabled).
#[tauri::command]
pub fn get_settings(state: State<'_, DbState>) -> Result<Settings, String> {
    state.settings().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_frecency_enabled(
    app: AppHandle,
    state: State<'_, DbState>,
    enabled: bool,
) -> Result<(), String> {
    state
        .set_frecency_enabled(enabled)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("clips-changed", ());
    Ok(())
}

/// Enable or disable opt-in OCR indexing of image clips.
///
/// Enabling resets prior failures and kicks the background indexer to backfill
/// any existing screenshots. Disabling stops new images from being OCR'd and
/// hides OCR text from search, but retains already-extracted text so re-enabling
/// is instant (no re-OCR). Use "clear history" to purge stored OCR text.
#[tauri::command]
pub fn set_ocr_enabled(
    app: AppHandle,
    state: State<'_, DbState>,
    indexer: State<'_, Indexer>,
    enabled: bool,
) -> Result<(), String> {
    state.set_ocr_enabled(enabled).map_err(|e| e.to_string())?;
    if enabled {
        state.reset_failed_ocr().map_err(|e| e.to_string())?;
        indexer.wake();
    }
    let _ = app.emit("clips-changed", ());
    Ok(())
}

/// How many image clips are still awaiting OCR indexing (0 when OCR is off or
/// the backfill is complete). Drives the indexing-progress hint in the UI.
#[tauri::command]
pub fn ocr_pending_count(state: State<'_, DbState>) -> Result<i64, String> {
    if !state.ocr_enabled().map_err(|e| e.to_string())? {
        return Ok(0);
    }
    state.ocr_pending_count().map_err(|e| e.to_string())
}

/// Enable or disable opt-in CLIP visual embeddings for semantic image search.
///
/// Enabling resets prior failures and wakes the indexer, which lazily downloads
/// the model (~600 MB, one time) and backfills existing images. Disabling stops
/// new images from being embedded and hides semantic hits from search, but
/// retains already-computed vectors so re-enabling is instant (no re-embed). Use
/// "clear history" to purge stored vectors.
#[tauri::command]
pub fn set_embeddings_enabled(
    app: AppHandle,
    state: State<'_, DbState>,
    indexer: State<'_, Indexer>,
    enabled: bool,
) -> Result<(), String> {
    state
        .set_embeddings_enabled(enabled)
        .map_err(|e| e.to_string())?;
    if enabled {
        state.reset_failed_embeddings().map_err(|e| e.to_string())?;
        indexer.wake();
    }
    let _ = app.emit("clips-changed", ());
    Ok(())
}

/// Update retention limits: the unpinned-clip cap and the age-out in days
/// (`0` disables the age sweep). Applying new limits prunes immediately.
#[tauri::command]
pub fn set_retention(
    app: AppHandle,
    state: State<'_, DbState>,
    max_unpinned: i64,
    max_age_days: i64,
) -> Result<(), String> {
    state
        .set_retention(max_unpinned, max_age_days)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("clips-changed", ());
    Ok(())
}

/// Enable or disable wiping all unpinned history when the app exits.
#[tauri::command]
pub fn set_clear_on_exit(state: State<'_, DbState>, enabled: bool) -> Result<(), String> {
    state.set_clear_on_exit(enabled).map_err(|e| e.to_string())
}

/// Choose whether the window opens next to the text insertion point (the
/// default, falling back to the mouse pointer) or centered on the screen.
/// Applies the next time Clipster is shown.
#[tauri::command]
pub fn set_window_at_cursor(state: State<'_, DbState>, enabled: bool) -> Result<(), String> {
    state
        .set_window_at_cursor(enabled)
        .map_err(|e| e.to_string())
}

/// Persist the width of the clip list, in CSS pixels, after the user drags the
/// splitter. Out-of-range values are clamped, and the stored value is echoed
/// back so the UI can settle on exactly what was kept.
#[tauri::command]
pub fn set_list_pane_width(state: State<'_, DbState>, width: i64) -> Result<i64, String> {
    state.set_list_pane_width(width).map_err(|e| e.to_string())
}

/// Whether Clipster is registered to launch for the current user at sign-in.
#[tauri::command]
pub fn get_launch_at_startup(app: AppHandle) -> Result<bool, String> {
    let registration = app.autolaunch();
    startup::registration_enabled(&*registration)
}

/// Enable or disable Clipster's per-user Windows startup registration.
#[tauri::command]
pub fn set_launch_at_startup(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let registration = app.autolaunch();
    startup::set_registration_enabled(&*registration, enabled)
}

/// The persisted global toggle-hotkey accelerator string (e.g.
/// `"Control+Shift+KeyV"`), for display in the settings UI.
#[tauri::command]
pub fn get_shortcut(state: State<'_, DbState>) -> Result<String, String> {
    state.shortcut().map_err(|e| e.to_string())
}

/// Rebind the global toggle hotkey to `accelerator` (a `KeyboardEvent.code`
/// based accelerator string such as `"Control+Alt+KeyK"`).
///
/// The new binding is validated and registered *before* the old one is
/// released, so a rejected combo (bad syntax, no modifier, or already owned by
/// another app) leaves the current hotkey working and returns an error for the
/// UI to surface. On success the new binding is persisted and echoed back.
#[tauri::command]
pub fn set_shortcut(
    app: AppHandle,
    state: State<'_, DbState>,
    active: State<'_, ActiveShortcut>,
    accelerator: String,
) -> Result<String, String> {
    let next = shortcut::parse(&accelerator)?;
    let mut current = active
        .0
        .lock()
        .map_err(|_| "shortcut state was poisoned".to_string())?;
    shortcut::swap(app.global_shortcut(), *current, next)?;
    state
        .set_shortcut(&accelerator)
        .map_err(|e| e.to_string())?;
    *current = next;
    Ok(accelerator)
}

/// Status of the semantic-embedding feature, for the settings UI: whether it is
/// enabled, whether the model is downloading / ready, and how many image clips
/// are still awaiting embedding.
#[derive(serde::Serialize)]
pub struct EmbeddingStatus {
    pub enabled: bool,
    pub downloading: bool,
    pub model_ready: bool,
    pub pending: i64,
    /// One-time model download size in megabytes, for the consent prompt.
    pub download_mb: u64,
    /// Bytes downloaded so far / total, for a progress indicator (0 when idle).
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

/// Report the current state of the semantic-embedding indexer (see
/// [`EmbeddingStatus`]). Drives the settings toggle and progress hint.
#[tauri::command]
pub fn embedding_status(
    state: State<'_, DbState>,
    indexer: State<'_, Indexer>,
) -> Result<EmbeddingStatus, String> {
    let enabled = state.embeddings_enabled().map_err(|e| e.to_string())?;
    let pending = if enabled {
        state
            .embedding_pending_count(embed::MODEL_ID)
            .map_err(|e| e.to_string())?
    } else {
        0
    };
    Ok(EmbeddingStatus {
        enabled,
        downloading: indexer.is_downloading(),
        model_ready: indexer.is_model_ready(),
        pending,
        download_mb: model::MODEL_BYTES / (1024 * 1024),
        downloaded_bytes: indexer.downloaded_bytes(),
        total_bytes: indexer.download_total(),
    })
}

/// Rename a label.
#[tauri::command]
pub fn rename_label(
    app: AppHandle,
    state: State<'_, DbState>,
    label_id: i64,
    name: String,
) -> Result<(), String> {
    state
        .rename_label(label_id, &name)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("clips-changed", ());
    Ok(())
}

/// Delete a label entirely (removing it from all clips).
#[tauri::command]
pub fn delete_label(
    app: AppHandle,
    state: State<'_, DbState>,
    label_id: i64,
) -> Result<(), String> {
    state.delete_label(label_id).map_err(|e| e.to_string())?;
    let _ = app.emit("clips-changed", ());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::Rng;
    use std::sync::Arc;

    fn store() -> (DbState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let key = rand::rngs::OsRng.gen::<[u8; 32]>();
        let db = DbState::open(
            &dir.path().join("clips.db"),
            dir.path(),
            Arc::new(crate::crypto::Cipher::new(&key)),
        )
        .unwrap();
        (db, dir)
    }

    fn sql(dir: &tempfile::TempDir, sql: &str) {
        rusqlite::Connection::open(dir.path().join("clips.db"))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    fn image(db: &DbState) -> i64 {
        image_with_color(db, [0, 0, 0, 255])
    }

    fn image_with_color(db: &DbState, color: [u8; 4]) -> i64 {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(2, 2, image::Rgba(color)))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        db.insert_image(png.get_ref(), png.get_ref(), 2, 2).unwrap();
        db.recent(100).unwrap().iter().map(|c| c.id).max().unwrap()
    }

    #[test]
    fn frecency_failed_pastes_do_not_count_or_write_for_invalid_clips() {
        let (db, dir) = store();
        assert!(paste_stored_with(&db, 99, |_| panic!("must not write")).is_err());
        db.insert_text("source").unwrap();
        let id = db.recent(1).unwrap()[0].id;
        assert_eq!(
            paste_stored_with(&db, id, |_| Err("clipboard locked".into())),
            Err("clipboard locked".into())
        );
        assert_eq!(
            paste_edited_with(&db, id, "changed", |_| Err("clipboard locked".into())),
            Err("clipboard locked".into())
        );
        for text in ["source", "", "   "] {
            assert!(paste_edited_with(&db, id, text, |_| panic!("must not write")).is_err());
        }
        let source = db.recent(1).unwrap().remove(0);
        assert_eq!(source.paste_count, 0);
        assert_eq!(source.last_pasted_at, None);
        assert_eq!(db.recent(10).unwrap().len(), 1);

        let image_id = image(&db);
        assert!(paste_edited_with(&db, image_id, "text", |_| panic!("must not write")).is_err());
        let path = db.image_path_of(image_id).unwrap().unwrap();
        std::fs::write(&path, b"invalid PNG").unwrap();
        assert!(paste_stored_with(&db, image_id, |_| panic!("must not write")).is_err());
        std::fs::remove_file(path).unwrap();
        assert!(paste_stored_with(&db, image_id, |_| panic!("must not write")).is_err());
        assert_eq!(db.clips_by_ids(&[image_id]).unwrap()[0].paste_count, 0);

        sql(&dir, "DELETE FROM clips WHERE kind = 'text'");
        assert!(paste_stored_with(&db, id, |_| panic!("must not write")).is_err());
        assert!(paste_edited_with(&db, id, "changed", |_| panic!("must not write")).is_err());
    }

    #[test]
    fn frecency_database_failures_are_reported_after_clipboard_write() {
        let (db, dir) = store();
        db.insert_text("source").unwrap();
        let id = db.recent(1).unwrap()[0].id;
        sql(
            &dir,
            "CREATE TRIGGER fail_paste BEFORE UPDATE OF paste_count ON clips
                   BEGIN SELECT RAISE(ABORT, 'test database failure'); END;
                   CREATE TRIGGER fail_insert BEFORE INSERT ON clips
                   BEGIN SELECT RAISE(ABORT, 'test database failure'); END;",
        );
        let mut wrote = false;
        let error = paste_stored_with(&db, id, |_| {
            wrote = true;
            Ok(())
        })
        .unwrap_err();
        assert!(wrote);
        assert!(error.contains("test database failure"));
        assert!(paste_edited_with(&db, id, "changed", |_| Ok(())).is_err());
        let clip = db.recent(1).unwrap().remove(0);
        assert_eq!(clip.paste_count, 0);
        assert_eq!(clip.last_pasted_at, None);
        assert_eq!(db.recent(10).unwrap().len(), 1);

        // A concurrent delete after the clipboard write must not report success.
        sql(&dir, "DROP TRIGGER fail_paste; DROP TRIGGER fail_insert;");
        assert!(paste_stored_with(&db, id, |_| {
            db.delete(id).unwrap();
            Ok(())
        })
        .is_err());
    }

    #[test]
    fn frecency_paste_requests_count_without_a_target_window() {
        let (db, _dir) = store();
        db.insert_rich_text("source", Some("label"), Some("<b>source</b>"))
            .unwrap();
        let id = db.recent(1).unwrap()[0].id;
        paste_stored_with(&db, id, |payload| {
            let PreparedPaste::Text { text, html } = payload else {
                panic!("text expected")
            };
            assert_eq!(text, "source");
            assert_eq!(html.as_deref(), Some("<b>source</b>"));
            Ok(())
        })
        .unwrap();
        assert_eq!(db.clips_by_ids(&[id]).unwrap()[0].paste_count, 1);
        let image_id = image(&db);
        paste_stored_with(&db, image_id, |payload| {
            let PreparedPaste::Image(data) = payload else {
                panic!("image expected")
            };
            assert_eq!((data.width, data.height, data.bytes.len()), (2, 2, 16));
            Ok(())
        })
        .unwrap();
        assert_eq!(db.clips_by_ids(&[image_id]).unwrap()[0].paste_count, 1);
    }

    #[test]
    fn frecency_edited_destination_preserves_metadata_with_monitor_captures() {
        for capture_before in [false, true] {
            let (db, _dir) = store();
            db.insert_text("source").unwrap();
            let source = db.recent(1).unwrap()[0].id;
            db.record_paste(source).unwrap();
            db.insert_rich_text(
                "destination",
                Some("link label"),
                Some("<b>destination</b>"),
            )
            .unwrap();
            let destination = db.recent(1).unwrap()[0].id;
            db.add_label(destination, "work").unwrap();
            db.toggle_pin(destination).unwrap();
            db.record_paste(destination).unwrap();
            let source_before = db.clips_by_ids(&[source]).unwrap().remove(0);
            paste_edited_with(&db, source, "destination", |payload| {
                let PreparedPaste::Text { text, html } = payload else {
                    panic!("text expected")
                };
                assert_eq!(text, "destination");
                assert!(html.is_none());
                if capture_before {
                    db.insert_text("destination").unwrap();
                }
                Ok(())
            })
            .unwrap();
            if !capture_before {
                db.insert_text("destination").unwrap();
            }
            let clip = db.clips_by_ids(&[destination]).unwrap().remove(0);
            assert_eq!(clip.paste_count, 2);
            assert!(clip.pinned);
            assert!(clip.has_html);
            assert_eq!(clip.display_text.as_deref(), Some("link label"));
            assert_eq!(clip.labels[0].name, "work");
            let source_after = db.clips_by_ids(&[source]).unwrap().remove(0);
            assert_eq!(source_after.paste_count, source_before.paste_count);
            assert_eq!(source_after.last_used_at, source_before.last_used_at);
            assert_eq!(source_after.last_pasted_at, source_before.last_pasted_at);
            assert_eq!(source_after.content, source_before.content);
            assert_eq!(db.recent(10).unwrap().len(), 2);
        }
    }

    #[test]
    fn frecency_semantic_limits_and_disabled_paths_do_not_call_the_model() {
        let (db, _dir) = store();
        db.set_embeddings_enabled(true).unwrap();
        for frecency in [false, true] {
            db.set_frecency_enabled(frecency).unwrap();
            for limit in [0, -1, i64::MIN] {
                assert!(
                    search_with_semantic(&db, "query", limit, |_, _| panic!("must not embed"))
                        .unwrap()
                        .is_empty()
                );
            }
            for query in ["", "  ", "label:work query", "\"quoted phrase\""] {
                assert!(
                    search_with_semantic(&db, query, 10, |_, _| panic!("must not embed"))
                        .unwrap()
                        .is_empty()
                );
            }
        }
        db.set_embeddings_enabled(false).unwrap();
        assert!(
            search_with_semantic(&db, "query", 10, |_, _| panic!("must not embed"))
                .unwrap()
                .is_empty()
        );
        db.set_embeddings_enabled(true).unwrap();
        assert_eq!(
            search_with_semantic(&db, "query", 10, |_, _| Err("model error".into())).unwrap_err(),
            "model error"
        );
    }

    #[test]
    fn frecency_setting_write_and_read_failures_do_not_report_success() {
        let (db, dir) = store();
        sql(
            &dir,
            "CREATE TRIGGER fail_setting BEFORE INSERT ON settings
                   BEGIN SELECT RAISE(ABORT, 'test setting failure'); END;",
        );
        assert!(db.set_frecency_enabled(true).is_err());
        assert!(!db.settings().unwrap().frecency_enabled);
        sql(&dir, "DROP TRIGGER fail_setting;");
        db.set_frecency_enabled(true).unwrap();
        sql(
            &dir,
            "CREATE TRIGGER fail_setting BEFORE UPDATE ON settings
                   BEGIN SELECT RAISE(ABORT, 'test setting failure'); END;",
        );
        assert!(db.set_frecency_enabled(false).is_err());
        assert!(db.settings().unwrap().frecency_enabled);
        sql(&dir, "DROP TABLE settings;");
        assert!(search_with_semantic(&db, "query", 10, |_, _| panic!("must not embed")).is_err());
    }

    #[test]
    fn frecency_pages_preserve_term_phrase_and_label_filters() {
        let (db, dir) = store();
        for i in 0..205 {
            db.insert_text(&format!("alpha beta value {i}")).unwrap();
        }
        let frequent = db.search("\"value 0\"", 1).unwrap()[0].id;
        db.record_paste(frequent).unwrap();
        db.set_frecency_enabled(true).unwrap();
        db.add_label(frequent, "work").unwrap();
        sql(&dir, "UPDATE clips SET last_used_at = id");
        for query in ["beta alpha", "\"alpha beta\""] {
            let all =
                search_with_semantic(&db, query, 1000, |_, _| panic!("must not embed")).unwrap();
            assert_eq!(all[0].id, all.iter().map(|c| c.id).max().unwrap());
            assert_eq!(all[1].id, frequent);
            let mut ids = Vec::new();
            for offset in [0, SEARCH_PAGE_SIZE as i64] {
                let (start, end) = page_window(offset).unwrap();
                let results =
                    search_with_semantic(&db, query, end, |_, _| panic!("must not embed")).unwrap();
                let page = clip_page(results, start);
                assert_eq!(page.has_more, offset == 0);
                ids.extend(page.clips.into_iter().map(|c| c.id));
            }
            assert_eq!(ids, all.iter().map(|c| c.id).collect::<Vec<_>>());
        }
        let results = search_with_semantic(&db, "beta alpha label:work", 10, |_, _| {
            panic!("must not embed")
        })
        .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, frequent);
    }

    #[test]
    fn frecency_mixed_search_keeps_pins_relevance_deduplication_and_limits() {
        let (db, dir) = store();
        db.insert_text("needle frequent").unwrap();
        let frequent = db.recent(1).unwrap()[0].id;
        db.record_paste(frequent).unwrap();
        db.insert_text("needle recent").unwrap();
        let recent = db.recent(1).unwrap()[0].id;
        let ocr = image(&db);
        db.store_ocr_text(ocr, "needle OCR").unwrap();
        db.set_ocr_enabled(true).unwrap();
        let pinned = image_with_color(&db, [1, 2, 3, 255]);
        db.toggle_pin(pinned).unwrap();
        let tail = image_with_color(&db, [4, 5, 6, 255]);
        db.set_embeddings_enabled(true).unwrap();
        sql(&dir, "UPDATE clips SET last_used_at = id");
        for (mode, keyword_order) in [
            (false, vec![ocr, recent, frequent]),
            (true, vec![frequent, ocr, recent]),
        ] {
            db.set_frecency_enabled(mode).unwrap();
            let semantic = db.clips_by_ids(&[ocr, pinned, tail]).unwrap();
            let results = search_with_semantic(&db, "needle", 10, |query, top_k| {
                assert_eq!(query, "needle");
                assert_eq!(top_k, SEMANTIC_TOP_K);
                Ok(semantic)
            })
            .unwrap();
            let expected: Vec<i64> = [vec![pinned], keyword_order, vec![tail]].concat();
            assert_eq!(results.iter().map(|c| c.id).collect::<Vec<_>>(), expected);
            let results = search_with_semantic(&db, "needle", 2, |_, top_k| {
                assert_eq!(top_k, 2);
                Ok(db.clips_by_ids(&[pinned, tail]).unwrap())
            })
            .unwrap();
            assert_eq!(
                results.iter().map(|c| c.id).collect::<Vec<_>>(),
                expected[..2]
            );
        }
        db.add_label(frequent, "work").unwrap();
        let results =
            search_with_semantic(&db, "needle label:work", 1, |_, _| panic!("must not embed"))
                .unwrap();
        assert_eq!(results[0].id, frequent);
    }

    fn history(count: usize) -> (DbState, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let key = crate::crypto::load_or_create_key(directory.path()).unwrap();
        let state = DbState::open(
            &directory.path().join("history.db"),
            directory.path(),
            std::sync::Arc::new(crate::crypto::Cipher::new(&key)),
        )
        .unwrap();
        for i in 0..count {
            state.insert_text(&format!("history-{i:04}")).unwrap();
        }
        (state, directory)
    }

    #[test]
    fn page_offsets_must_be_nonnegative_and_not_overflow() {
        assert_eq!(page_window(0), Ok((0, 201)));
        assert_eq!(page_window(200), Ok((200, 401)));
        assert!(page_window(-1).is_err());
        assert!(page_window(i64::MAX).is_err());
    }

    #[test]
    fn history_pages_cover_all_results_without_duplicates() {
        let (state, _directory) = history(405);
        state.toggle_pin(1).unwrap();
        let expected = state.recent(1000).unwrap();
        let mut ids = Vec::new();
        for (offset, length, has_more) in [(0, 200, true), (200, 200, true), (400, 5, false)] {
            let (start, end) = page_window(offset).unwrap();
            let page = clip_page(state.search("", end).unwrap(), start);
            assert_eq!(page.clips.len(), length);
            assert_eq!(page.has_more, has_more);
            ids.extend(page.clips.iter().map(|clip| clip.id));
        }
        assert_eq!(ids, expected.iter().map(|clip| clip.id).collect::<Vec<_>>());
        assert_eq!(ids[0], 1);
        let page = clip_page(state.search("", 606).unwrap(), 405);
        assert!(page.clips.is_empty());
        assert!(!page.has_more);
    }

    #[test]
    fn exact_page_boundary_does_not_offer_an_empty_next_page() {
        let (state, _directory) = history(200);
        let page = clip_page(state.search("", 201).unwrap(), 0);
        assert_eq!(page.clips.len(), 200);
        assert!(!page.has_more);
    }

    #[test]
    fn filtered_pages_skip_matches_not_unmatched_rows() {
        let (state, _directory) = history(405);
        let label = state.add_label(1, "work").unwrap().unwrap();
        for id in 2..=205 {
            state.add_label(id, &label.name).unwrap();
        }
        let query = "history- label:work";
        let expected = state.search(query, 1000).unwrap();
        let first = clip_page(state.search(query, 201).unwrap(), 0);
        let last = clip_page(state.search(query, 401).unwrap(), 200);
        assert_eq!(first.clips.len(), 200);
        assert!(first.has_more);
        assert_eq!(last.clips.len(), 5);
        assert!(!last.has_more);
        let ids: Vec<_> = first
            .clips
            .iter()
            .chain(last.clips.iter())
            .map(|clip| clip.id)
            .collect();
        assert_eq!(ids, expected.iter().map(|clip| clip.id).collect::<Vec<_>>());
    }

    #[test]
    fn semantic_tail_can_cross_a_page_boundary_without_repeating() {
        let (state, _directory) = history(208);
        let ranked = state.recent(1000).unwrap();
        // The eight semantic hits include two that already matched keywords.
        let semantic = ranked[196..204].to_vec();
        let mut prefix = ranked[..198].to_vec();
        append_semantic_hits(&mut prefix, semantic.clone(), 201);
        let mut merged = ranked[..198].to_vec();
        append_semantic_hits(&mut merged, semantic, 401);
        let first = clip_page(prefix, 0);
        let last = clip_page(merged, 200);
        assert_eq!(first.clips.len(), 200);
        assert!(first.has_more);
        assert_eq!(last.clips.len(), 4);
        assert!(!last.has_more);
        assert!(first
            .clips
            .iter()
            .all(|first| last.clips.iter().all(|last| first.id != last.id)));
    }

    #[test]
    fn edited_text_must_change_a_text_clip() {
        let text = CopyPayload::Text {
            text: "before".to_string(),
            html: None,
        };
        assert!(validate_edited_text(Some(&text), "after").is_ok());
        assert_eq!(
            validate_edited_text(Some(&text), "before"),
            Err("edited clip is unchanged".to_string())
        );

        // A rich clip is edited on its plain text, and the markup is irrelevant.
        let rich = CopyPayload::Text {
            text: "before".to_string(),
            html: Some("<b>before</b>".to_string()),
        };
        assert!(validate_edited_text(Some(&rich), "after").is_ok());
        assert_eq!(
            validate_edited_text(Some(&rich), "before"),
            Err("edited clip is unchanged".to_string())
        );

        let image = CopyPayload::Image("clip.png".into());
        assert_eq!(
            validate_edited_text(Some(&image), "after"),
            Err("image clips cannot be edited".to_string())
        );
        assert_eq!(
            validate_edited_text(None, "after"),
            Err("clip not found".to_string())
        );
    }

    #[test]
    fn edited_text_must_be_nonempty_and_within_the_clip_limit() {
        let text = CopyPayload::Text {
            text: "before".to_string(),
            html: None,
        };
        assert_eq!(
            validate_edited_text(Some(&text), " \r\n "),
            Err("edited clip cannot be empty".to_string())
        );

        let too_long = "x".repeat(db::MAX_CLIP_LEN + 1);
        assert_eq!(
            validate_edited_text(Some(&text), &too_long),
            Err(format!(
                "edited clip cannot exceed {} characters",
                db::MAX_CLIP_LEN
            ))
        );
    }

    #[test]
    fn quoted_phrase_search_does_not_add_semantic_image_results() {
        assert!(!allows_semantic_search("\"http plugin\"", true, true));
        assert!(!allows_semantic_search("http \"plugin docs\"", true, true));
        assert!(allows_semantic_search("http plugin", true, true));
        assert!(!allows_semantic_search("label:work", true, true));
        assert!(!allows_semantic_search("http plugin", false, true));
        assert!(!allows_semantic_search("http plugin", true, false));
    }
}
