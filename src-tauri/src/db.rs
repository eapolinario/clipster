use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum number of characters stored for a single text clip. Anything longer
/// is ignored by the monitor so we never persist huge blobs of text.
pub const MAX_CLIP_LEN: usize = 100_000;

/// Maximum size (in characters) of the rich (HTML) flavor kept alongside a text
/// clip so formatting survives a paste. Rich markup is far more verbose than
/// the text it carries, and a clip whose markup exceeds this is still stored —
/// it just pastes as plain text, exactly as every clip did before.
pub const MAX_HTML_LEN: usize = 200_000;

/// Maximum size (in bytes) of an encoded PNG we are willing to store. Larger
/// images are skipped to bound disk/DB growth.
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;

/// Longest edge (in pixels) of the thumbnail kept in the DB for list rendering.
pub const THUMB_MAX_DIM: u32 = 320;

/// Soft cap on the number of unpinned clips retained. On each insert, the
/// oldest unpinned clips beyond this count are pruned (pinned clips are exempt).
pub const MAX_UNPINNED_CLIPS: i64 = 10_000;

/// Width of the clip list, in CSS pixels, when the user has not resized it.
pub const DEFAULT_LIST_PANE_WIDTH: i64 = 300;

/// Bounds for the clip-list width. The lower bound keeps a row readable; the
/// upper bound stops a stored value from pushing the preview off a large
/// screen. The UI narrows the upper bound further to whatever the current
/// window can spare, so neither pane can ever collapse.
pub const MIN_LIST_PANE_WIDTH: i64 = 220;
pub const MAX_LIST_PANE_WIDTH: i64 = 1200;

const CREATE_CLIPS_SQL: &str = "
    CREATE TABLE IF NOT EXISTS clips (
        id           INTEGER PRIMARY KEY AUTOINCREMENT,
        kind         TEXT    NOT NULL DEFAULT 'text',   -- 'text' | 'image'
        content      TEXT,                              -- text body (NULL for images)
        display_text BLOB,                              -- label for a copied link (NULL otherwise)
        html         BLOB,                              -- rich flavor, so a paste keeps formatting
        hash         TEXT    NOT NULL UNIQUE,           -- sha256 of text/png: dedupe key
        image_path   TEXT,                              -- <hash>.png filename (NULL for text)
        thumb        BLOB,                              -- small PNG thumbnail (image clips)
        width        INTEGER,
        height       INTEGER,
        byte_size    INTEGER,
        pinned       INTEGER NOT NULL DEFAULT 0,
        created_at   INTEGER NOT NULL,
        last_used_at INTEGER NOT NULL,
        paste_count  INTEGER NOT NULL DEFAULT 0,
        last_pasted_at INTEGER
    );";

const CREATE_AUX_SQL: &str = "
    CREATE INDEX IF NOT EXISTS idx_clips_recency
        ON clips (pinned DESC, last_used_at DESC, id DESC);
    -- Reserved seam for the opt-in semantic-search roadmap (OCR / embeddings).
    -- Indexing jobs will write here keyed by clip id; unused for now.
    CREATE TABLE IF NOT EXISTS clip_index_status (
        clip_id    INTEGER NOT NULL,
        stage      TEXT    NOT NULL,                    -- e.g. 'ocr' | 'embedding'
        status     TEXT    NOT NULL DEFAULT 'pending',  -- 'pending' | 'done' | 'failed'
        error      TEXT,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (clip_id, stage),
        FOREIGN KEY (clip_id) REFERENCES clips(id) ON DELETE CASCADE
    );
    CREATE TABLE IF NOT EXISTS labels (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        name       TEXT    NOT NULL UNIQUE COLLATE NOCASE,
        color      TEXT,
        created_at INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS clip_labels (
        clip_id  INTEGER NOT NULL,
        label_id INTEGER NOT NULL,
        PRIMARY KEY (clip_id, label_id),
        FOREIGN KEY (clip_id)  REFERENCES clips(id)  ON DELETE CASCADE,
        FOREIGN KEY (label_id) REFERENCES labels(id) ON DELETE CASCADE
    );
    CREATE INDEX IF NOT EXISTS idx_clip_labels_label ON clip_labels(label_id);
    -- Small key/value store for app settings (e.g. the opt-in OCR toggle).
    CREATE TABLE IF NOT EXISTS settings (
        key   TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
    -- Full-text index for text extracted from clips (OCR of image clips, and
    -- later captions). Folded into search so screenshots become findable.
    -- `clip_id`/`source`/`model_version` are stored but not full-text indexed.
    CREATE VIRTUAL TABLE IF NOT EXISTS clip_text_index USING fts5(
        text,
        clip_id UNINDEXED,
        source UNINDEXED,
        model_version UNINDEXED,
        tokenize = 'unicode61 remove_diacritics 2'
    );
    -- Visual embeddings for semantic image search (phase 2). One row per
    -- (clip, model); the vector is a little-endian f32 BLOB of length `dim`.
    CREATE TABLE IF NOT EXISTS clip_embedding (
        clip_id    INTEGER NOT NULL,
        model      TEXT    NOT NULL,
        dim        INTEGER NOT NULL,
        vector     BLOB    NOT NULL,
        created_at INTEGER NOT NULL,
        PRIMARY KEY (clip_id, model),
        FOREIGN KEY (clip_id) REFERENCES clips(id) ON DELETE CASCADE
    );";

/// The columns returned for list/search rows, in the order `row_to_clip` reads.
/// The trailing column is a JSON array of the clip's labels.
///
/// The rich (HTML) flavor is deliberately reported only as a boolean: it can be
/// large, and it must never reach the WebView, where it would be markup from an
/// arbitrary source.
const CLIP_SELECT: &str = "id, kind, content, display_text, html IS NOT NULL, thumb, width, \
    height, byte_size, pinned, created_at, last_used_at, \
    COALESCE((SELECT json_group_array(json_object('id', l.id, 'name', l.name, 'color', l.color)) \
              FROM clip_labels cl JOIN labels l ON l.id = cl.label_id WHERE cl.clip_id = clips.id), '[]'), \
    paste_count, last_pasted_at";

/// A single entry in the clipboard history. For text clips `content` is set; for
/// image clips `thumb` carries a `data:image/png;base64,...` preview plus dims.
#[derive(Debug, Clone, Serialize)]
pub struct Clip {
    pub id: i64,
    pub kind: String,
    pub content: Option<String>,
    /// Human-readable label for a clip copied as a hyperlink (the anchor text).
    /// `None` for everything else; the UI falls back to `content`. Never the
    /// value that gets pasted — see [`crate::richtext`].
    pub display_text: Option<String>,
    /// Whether a rich (HTML) flavor is stored, so a paste keeps its formatting.
    /// The markup itself is never sent to the UI.
    pub has_html: bool,
    pub thumb: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub byte_size: Option<i64>,
    pub pinned: bool,
    pub created_at: i64,
    pub last_used_at: i64,
    pub paste_count: i64,
    pub last_pasted_at: Option<i64>,
    pub labels: Vec<Label>,
}

/// A user-defined label (tag) that can be attached to clips.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Label {
    pub id: i64,
    pub name: String,
    pub color: Option<String>,
}

/// A label plus how many clips currently carry it (for the filter UI).
#[derive(Debug, Serialize)]
pub struct LabelCount {
    pub id: i64,
    pub name: String,
    pub color: Option<String>,
    pub count: i64,
}

/// User-facing app settings (persisted in the `settings` table).
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Settings {
    /// Rank by paste frequency and recency instead of clipboard recency.
    pub frecency_enabled: bool,
    /// Whether image clips are OCR-indexed so their text becomes searchable.
    pub ocr_enabled: bool,
    /// Whether image clips are embedded (CLIP) for semantic image search.
    pub embeddings_enabled: bool,
    /// Soft cap on retained unpinned clips; oldest beyond this are pruned on
    /// insert. Pinned clips are always exempt. Defaults to [`MAX_UNPINNED_CLIPS`].
    pub retention_max_unpinned: i64,
    /// Age-out threshold in days for unpinned clips (by `last_used_at`).
    /// `0` disables the age sweep. Pinned clips are exempt.
    pub retention_max_age_days: i64,
    /// Whether to delete all unpinned history when the app exits.
    pub clear_on_exit: bool,
    /// Whether the window opens next to the mouse pointer instead of centered.
    pub window_at_cursor: bool,
    /// Width of the clip list in CSS pixels, as the user last left it.
    pub list_pane_width: i64,
}

/// What to place back on the system clipboard when a stored clip is re-copied.
pub enum CopyPayload {
    /// A text clip. `html` carries the rich flavor when one was captured, so a
    /// paste keeps its formatting the way Windows' own clipboard history does.
    Text {
        text: String,
        html: Option<String>,
    },
    Image(PathBuf),
}

/// Thread-safe handle to the SQLite-backed clipboard store plus the directory
/// where full-resolution image files live.
///
/// Cloning is cheap (clones two `Arc`s) so the same store can be shared between
/// Tauri command handlers and the background clipboard monitor.
#[derive(Clone)]
pub struct DbState {
    conn: Arc<Mutex<Connection>>,
    images_dir: Arc<PathBuf>,
    cipher: Arc<crate::crypto::Cipher>,
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Lowercase hex SHA-256 of `bytes` — the stable content identity used for
/// dedupe (and, later, for attaching semantic-search indexes).
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
        params![name],
        |_| Ok(()),
    )
    .optional()
    .map(|o| o.is_some())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Rebuild a pre-image (v1) `clips` table into the current schema, preserving
/// the existing text rows (their ids and timestamps).
fn migrate_v1_to_v2(conn: &Connection) -> rusqlite::Result<()> {
    let olds: Vec<(i64, String, i64, i64, i64)> = {
        let mut stmt =
            conn.prepare("SELECT id, content, pinned, created_at, last_used_at FROM clips")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    conn.execute_batch("BEGIN; ALTER TABLE clips RENAME TO clips_old;")?;
    conn.execute_batch(CREATE_CLIPS_SQL)?;
    for (id, content, pinned, created_at, last_used_at) in &olds {
        let hash = sha256_hex(content.as_bytes());
        conn.execute(
            "INSERT OR IGNORE INTO clips (id, kind, content, hash, pinned, created_at, last_used_at)
             VALUES (?1, 'text', ?2, ?3, ?4, ?5, ?6)",
            params![id, content, hash, pinned, created_at, last_used_at],
        )?;
    }
    conn.execute_batch("DROP TABLE clips_old; COMMIT;")?;
    Ok(())
}

fn init(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
    if table_exists(conn, "clips")? && !has_column(conn, "clips", "kind")? {
        migrate_v1_to_v2(conn)?;
    } else {
        conn.execute_batch(CREATE_CLIPS_SQL)?;
    }
    // Stores created before link labels and rich paste existed lack these
    // columns. Adding nullable columns rewrites no rows, so existing clips
    // simply keep behaving exactly as they did.
    if !has_column(conn, "clips", "display_text")? {
        conn.execute_batch("ALTER TABLE clips ADD COLUMN display_text BLOB;")?;
    }
    if !has_column(conn, "clips", "html")? {
        conn.execute_batch("ALTER TABLE clips ADD COLUMN html BLOB;")?;
    }
    if !has_column(conn, "clips", "paste_count")? {
        conn.execute_batch("ALTER TABLE clips ADD COLUMN paste_count INTEGER NOT NULL DEFAULT 0;")?;
    }
    if !has_column(conn, "clips", "last_pasted_at")? {
        conn.execute_batch("ALTER TABLE clips ADD COLUMN last_pasted_at INTEGER;")?;
    }
    conn.execute_batch(CREATE_AUX_SQL)?;
    Ok(())
}

/// Read a string-valued setting, returning `None` when unset.
fn str_setting(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |r| r.get::<_, String>(0),
    )
    .optional()
}

/// Read a boolean setting (`"1"` = true), falling back to `default` when unset.
fn bool_setting(conn: &Connection, key: &str, default: bool) -> rusqlite::Result<bool> {
    Ok(match str_setting(conn, key)? {
        Some(v) => v == "1",
        None => default,
    })
}

/// Read an integer setting, falling back to `default` when unset or unparsable.
fn int_setting(conn: &Connection, key: &str, default: i64) -> rusqlite::Result<i64> {
    Ok(str_setting(conn, key)?
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(default))
}

/// Upsert a string-valued setting.
fn set_setting(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = ?2",
        params![key, value],
    )?;
    Ok(())
}

/// Hold a clip-list width inside the supported range.
fn clamp_list_pane_width(width: i64) -> i64 {
    width.clamp(MIN_LIST_PANE_WIDTH, MAX_LIST_PANE_WIDTH)
}

fn clip_order(frecency: bool, now: i64) -> String {
    if frecency {
        // The newest clip (by copy or paste) takes the first slot after pins.
        // zoxide's weights scaled by four to keep scores integral. The copy
        // itself counts as one use, so a new clip with no pastes still scores
        // above zero and ranks by recency among the rest.
        format!(
            "pinned DESC, (last_used_at = (SELECT MAX(last_used_at) FROM clips)) DESC,
             ((paste_count + 1) * CASE
                WHEN last_used_at > {} THEN 16
                WHEN last_used_at > {} THEN 8
                WHEN last_used_at > {} THEN 2
                ELSE 1 END) DESC, last_used_at DESC, id DESC",
            now.saturating_sub(3_600_000),
            now.saturating_sub(86_400_000),
            now.saturating_sub(604_800_000),
        )
    } else {
        "pinned DESC, last_used_at DESC, id DESC".to_string()
    }
}

/// Delete the oldest unpinned clips beyond `MAX_UNPINNED_CLIPS`, removing any
/// backing image files. Runs while the DB lock is already held.
fn prune_locked(conn: &Connection, images_dir: &Path) -> rusqlite::Result<()> {
    // Age-out sweep: drop unpinned clips last used before the configured cutoff.
    let max_age_days = int_setting(conn, "retention_max_age_days", 0)?;
    if max_age_days > 0 {
        let cutoff = now_millis().saturating_sub(max_age_days.saturating_mul(86_400_000));
        let aged: Vec<(i64, Option<String>)> = {
            let mut stmt = conn.prepare(
                "SELECT id, image_path FROM clips
                 WHERE pinned = 0 AND last_used_at < ?1",
            )?;
            let rows = stmt.query_map(params![cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (id, image_path) in &aged {
            delete_clip_locked(conn, images_dir, *id, image_path.as_deref())?;
        }
    }

    let max_unpinned = int_setting(conn, "retention_max_unpinned", MAX_UNPINNED_CLIPS)?.max(1);
    let unpinned: i64 = conn.query_row("SELECT COUNT(*) FROM clips WHERE pinned = 0", [], |r| {
        r.get(0)
    })?;
    if unpinned <= max_unpinned {
        return Ok(());
    }
    let excess = unpinned - max_unpinned;

    let victims: Vec<(i64, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT id, image_path FROM clips
             WHERE pinned = 0
             ORDER BY last_used_at ASC, id ASC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![excess], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (id, image_path) in &victims {
        delete_clip_locked(conn, images_dir, *id, image_path.as_deref())?;
    }
    Ok(())
}

/// Remove a single clip row, its OCR index entry, and any backing image file.
/// Embedding/index-status rows cascade via their foreign keys. Lock held.
fn delete_clip_locked(
    conn: &Connection,
    images_dir: &Path,
    id: i64,
    image_path: Option<&str>,
) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM clips WHERE id = ?1", params![id])?;
    conn.execute(
        "DELETE FROM clip_text_index WHERE clip_id = ?1",
        params![id],
    )?;
    if let Some(name) = image_path {
        let _ = std::fs::remove_file(images_dir.join(name));
    }
    Ok(())
}

impl DbState {
    /// Open (creating if needed) the database at `db_path` and ensure the schema
    /// exists. `images_dir` must already exist; it stores full-size image files.
    /// `cipher` encrypts clip contents (text, image files, thumbnails) at rest.
    pub fn open(
        db_path: &Path,
        images_dir: &Path,
        cipher: Arc<crate::crypto::Cipher>,
    ) -> rusqlite::Result<Self> {
        let conn = Connection::open(db_path)?;
        init(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            images_dir: Arc::new(images_dir.to_path_buf()),
            cipher,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("db mutex poisoned")
    }

    /// Read a stored image file and decrypt it to its original PNG bytes.
    /// Transparently passes through legacy (pre-encryption) plaintext files.
    pub fn read_image_bytes(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        let raw = std::fs::read(path)?;
        Ok(self.cipher.decrypt(&raw))
    }

    /// Insert a freshly copied text clip, or bump the recency of an identical
    /// existing one. Returns `true` when the store changed.
    #[cfg(test)]
    pub fn insert_text(&self, content: &str) -> rusqlite::Result<bool> {
        self.insert_rich_text(content, None, None)
    }

    /// Insert a text clip together with whatever rich flavors were on the
    /// clipboard: `display` is the label shown in the list (the anchor text of
    /// a copied hyperlink, see [`crate::richtext`]), and `html` is the markup
    /// replayed on paste so formatting survives.
    ///
    /// `content` stays the value that is stored, hashed, searched, and pasted
    /// when no markup is available. Re-copying the same text refreshes both
    /// flavors but never clears an existing one with `None`. Markup longer than
    /// [`MAX_HTML_LEN`] is dropped, leaving an ordinary plain-text clip.
    pub fn insert_rich_text(
        &self,
        content: &str,
        display: Option<&str>,
        html: Option<&str>,
    ) -> rusqlite::Result<bool> {
        self.insert_rich_text_with_paste(content, display, html, false)
    }

    /// Store an edited paste and count it for the resulting value, not its source.
    pub fn insert_pasted_text(&self, content: &str) -> rusqlite::Result<bool> {
        self.insert_rich_text_with_paste(content, None, None, true)
    }

    fn insert_rich_text_with_paste(
        &self,
        content: &str,
        display: Option<&str>,
        html: Option<&str>,
        pasted: bool,
    ) -> rusqlite::Result<bool> {
        let now = now_millis();
        let hash = sha256_hex(content.as_bytes());
        let enc = self.cipher.encrypt_str(content);
        let enc_display = display.map(|d| self.cipher.encrypt_str(d));
        let enc_html = html
            .filter(|h| !h.trim().is_empty() && h.chars().count() <= MAX_HTML_LEN)
            .map(|h| self.cipher.encrypt_str(h));
        let conn = self.lock();
        let changed = conn.execute(
            "INSERT INTO clips (kind, content, display_text, html, hash, pinned, created_at, last_used_at,
                               paste_count, last_pasted_at)
             VALUES ('text', ?1, ?2, ?3, ?4, 0, ?5, ?5, ?6, ?7)
             ON CONFLICT(hash) DO UPDATE SET
                 last_used_at = ?5,
                 paste_count = paste_count + ?6,
                 last_pasted_at = COALESCE(?7, last_pasted_at),
                 display_text = COALESCE(?2, display_text),
                 html = COALESCE(?3, html)",
            params![enc, enc_display, enc_html, hash, now, i64::from(pasted), pasted.then_some(now)],
        )?;
        prune_locked(&conn, &self.images_dir)?;
        Ok(changed > 0)
    }

    /// Insert a freshly copied image clip (full PNG written to disk, thumbnail
    /// kept in the DB), or bump the recency of an identical existing one.
    pub fn insert_image(
        &self,
        png: &[u8],
        thumb_png: &[u8],
        width: u32,
        height: u32,
    ) -> rusqlite::Result<bool> {
        let now = now_millis();
        let hash = sha256_hex(png);
        let filename = format!("{hash}.png");
        let path = self.images_dir.join(&filename);

        if !path.exists() {
            // The full-resolution PNG is encrypted before it touches disk.
            if let Err(e) = std::fs::write(&path, self.cipher.encrypt(png)) {
                eprintln!("clipster: failed to write image file: {e}");
                return Ok(false);
            }
        }

        let enc_thumb = self.cipher.encrypt(thumb_png);
        let conn = self.lock();
        let changed = conn.execute(
            "INSERT INTO clips
                 (kind, hash, image_path, thumb, width, height, byte_size, pinned, created_at, last_used_at)
             VALUES ('image', ?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)
             ON CONFLICT(hash) DO UPDATE SET last_used_at = ?7",
            params![hash, filename, enc_thumb, width as i64, height as i64, png.len() as i64, now],
        )?;
        prune_locked(&conn, &self.images_dir)?;
        Ok(changed > 0)
    }

    /// Search the history. The query may contain `label:<name>` tokens (use
    /// quotes for names with spaces, e.g. `label:"work stuff"`); the remaining
    /// words are matched against text-clip content and link labels. Unquoted
    /// words may match in any order; double-quoted text must match as a phrase.
    /// Image clips have no text, so they appear only via label filters or an
    /// empty text query. With no filters at all, returns the most recent clips.
    pub fn search(&self, query: &str, limit: i64) -> rusqlite::Result<Vec<Clip>> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let settings = self.settings()?;
        let (terms, labels) = parse_query(query);
        if terms.is_empty() && labels.is_empty() {
            return self.sorted_recent(limit, settings.frecency_enabled);
        }

        // OCR text only feeds search while the feature is enabled. Disabling OCR
        // retains extracted text (so re-enabling is instant) but hides it here.
        let ocr_enabled = settings.ocr_enabled;
        let cipher = self.cipher.clone();
        let conn = self.lock();

        // Image clips whose extracted OCR text matches, via the FTS index.
        // (OCR/embedding indexes are derived data kept outside the encrypted
        // payload, so they remain queryable in SQL.)
        let ocr_ids: std::collections::HashSet<i64> =
            match build_fts_query(&terms).filter(|_| ocr_enabled && !terms.is_empty()) {
                Some(fts) => {
                    let mut stmt = conn.prepare(
                        "SELECT clip_id FROM clip_text_index WHERE clip_text_index MATCH ?1",
                    )?;
                    let rows = stmt.query_map(params![fts], |r| r.get::<_, i64>(0))?;
                    rows.collect::<rusqlite::Result<_>>()?
                }
                None => std::collections::HashSet::new(),
            };

        // Candidate rows after label filtering, in the chosen order. Content is
        // encrypted at rest, so the text match is applied in memory below.
        let mut sql = format!("SELECT {CLIP_SELECT} FROM clips WHERE 1=1");
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        for name in &labels {
            sql.push_str(
                " AND EXISTS (SELECT 1 FROM clip_labels cl JOIN labels l ON l.id = cl.label_id \
                  WHERE cl.clip_id = clips.id AND l.name = ? COLLATE NOCASE)",
            );
            values.push(name.clone().into());
        }
        sql.push_str(" ORDER BY ");
        sql.push_str(&clip_order(settings.frecency_enabled, now_millis()));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values.iter()), |r| row_to_clip(r, &cipher))?;

        let cap = limit.max(0) as usize;
        let mut out = Vec::new();
        for clip in rows {
            let clip = clip?;
            let text_hit = terms.iter().all(|term| clip_matches_term(&clip, term))
                || ocr_ids.contains(&clip.id);
            if text_hit {
                out.push(clip);
                if out.len() >= cap {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Return the most recently used clips (text and image), pinned first.
    pub fn recent(&self, limit: i64) -> rusqlite::Result<Vec<Clip>> {
        self.sorted_recent(limit, false)
    }

    fn sorted_recent(&self, limit: i64, frecency: bool) -> rusqlite::Result<Vec<Clip>> {
        let cipher = self.cipher.clone();
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {CLIP_SELECT} FROM clips
             ORDER BY {}
             LIMIT ?1",
            clip_order(frecency, now_millis())
        ))?;
        let rows = stmt.query_map(params![limit], |r| row_to_clip(r, &cipher))?;
        rows.collect()
    }

    /// Fetch specific clips by id, returned in the same order as `ids` (ids with
    /// no matching clip are skipped). Used to materialize semantic-search hits.
    pub fn clips_by_ids(&self, ids: &[i64]) -> rusqlite::Result<Vec<Clip>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let cipher = self.cipher.clone();
        let conn = self.lock();
        let placeholders = vec!["?"; ids.len()].join(",");
        let sql = format!("SELECT {CLIP_SELECT} FROM clips WHERE id IN ({placeholders})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(ids.iter()), |r| row_to_clip(r, &cipher))?;
        let mut by_id: std::collections::HashMap<i64, Clip> = std::collections::HashMap::new();
        for clip in rows {
            let clip = clip?;
            by_id.insert(clip.id, clip);
        }
        Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
    }

    /// Resolve what should be placed on the clipboard when re-copying clip `id`.
    pub fn copy_payload(&self, id: i64) -> rusqlite::Result<Option<CopyPayload>> {
        let conn = self.lock();
        let row = conn
            .query_row(
                "SELECT kind, content, html, image_path FROM clips WHERE id = ?1",
                params![id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<Vec<u8>>>(1)?,
                        r.get::<_, Option<Vec<u8>>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?;
        Ok(match row {
            Some((kind, _, _, Some(name))) if kind == "image" => {
                Some(CopyPayload::Image(self.images_dir.join(name)))
            }
            Some((kind, Some(content), html, _)) if kind != "image" => Some(CopyPayload::Text {
                text: self.cipher.decrypt_to_string(&content),
                html: html.map(|h| self.cipher.decrypt_to_string(&h)),
            }),
            _ => None,
        })
    }

    /// Absolute path of the full-resolution image file for an image clip.
    pub fn image_path_of(&self, id: i64) -> rusqlite::Result<Option<PathBuf>> {
        let conn = self.lock();
        let name: Option<String> = conn
            .query_row(
                "SELECT image_path FROM clips WHERE id = ?1 AND kind = 'image'",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(name.map(|n| self.images_dir.join(n)))
    }

    /// Record a Clipster paste. Clipboard captures do not increment this count.
    pub fn record_paste(&self, id: i64) -> rusqlite::Result<()> {
        let conn = self.lock();
        let changed = conn.execute(
            "UPDATE clips SET last_used_at = ?2, last_pasted_at = ?2,
                              paste_count = paste_count + 1 WHERE id = ?1",
            params![id, now_millis()],
        )?;
        if changed == 0 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    /// Toggle the pinned flag of a clip.
    pub fn toggle_pin(&self, id: i64) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE clips SET pinned = 1 - pinned WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// Permanently delete a single clip (and its image file, if any).
    pub fn delete(&self, id: i64) -> rusqlite::Result<()> {
        let conn = self.lock();
        let name: Option<String> = conn
            .query_row(
                "SELECT image_path FROM clips WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        conn.execute("DELETE FROM clips WHERE id = ?1", params![id])?;
        conn.execute(
            "DELETE FROM clip_text_index WHERE clip_id = ?1",
            params![id],
        )?;
        if let Some(name) = name {
            let _ = std::fs::remove_file(self.images_dir.join(name));
        }
        Ok(())
    }

    /// Delete every clip that is not pinned (mirrors Windows' "clear history"),
    /// removing any backing image files.
    pub fn clear_unpinned(&self) -> rusqlite::Result<()> {
        let conn = self.lock();
        let names: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT image_path FROM clips WHERE pinned = 0 AND image_path IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        conn.execute(
            "DELETE FROM clip_text_index \
             WHERE clip_id IN (SELECT id FROM clips WHERE pinned = 0)",
            [],
        )?;
        conn.execute("DELETE FROM clips WHERE pinned = 0", [])?;
        for name in names {
            let _ = std::fs::remove_file(self.images_dir.join(name));
        }
        Ok(())
    }

    /// Attach a label to a clip, creating the label if it does not yet exist
    /// (case-insensitive). Returns the label, or `None` if the clip is gone.
    pub fn add_label(&self, clip_id: i64, name: &str) -> rusqlite::Result<Option<Label>> {
        let name = name.trim();
        if name.is_empty() {
            return Ok(None);
        }
        let conn = self.lock();
        let exists = conn
            .query_row(
                "SELECT 1 FROM clips WHERE id = ?1",
                params![clip_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Ok(None);
        }
        conn.execute(
            "INSERT INTO labels (name, created_at) VALUES (?1, ?2) ON CONFLICT(name) DO NOTHING",
            params![name, now_millis()],
        )?;
        let label = conn.query_row(
            "SELECT id, name, color FROM labels WHERE name = ?1 COLLATE NOCASE",
            params![name],
            |r| {
                Ok(Label {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    color: r.get(2)?,
                })
            },
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO clip_labels (clip_id, label_id) VALUES (?1, ?2)",
            params![clip_id, label.id],
        )?;
        Ok(Some(label))
    }

    /// Detach a label from a clip.
    pub fn remove_label(&self, clip_id: i64, label_id: i64) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM clip_labels WHERE clip_id = ?1 AND label_id = ?2",
            params![clip_id, label_id],
        )?;
        Ok(())
    }

    /// List every label attached to at least one clip, with usage counts.
    pub fn list_labels(&self) -> rusqlite::Result<Vec<LabelCount>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT l.id, l.name, l.color, COUNT(cl.clip_id) AS cnt
             FROM labels l JOIN clip_labels cl ON cl.label_id = l.id
             GROUP BY l.id
             ORDER BY l.name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(LabelCount {
                id: r.get(0)?,
                name: r.get(1)?,
                color: r.get(2)?,
                count: r.get(3)?,
            })
        })?;
        rows.collect()
    }

    /// Rename a label. Errors if another label already uses the new name.
    pub fn rename_label(&self, label_id: i64, name: &str) -> rusqlite::Result<()> {
        let name = name.trim();
        if name.is_empty() {
            return Ok(());
        }
        let conn = self.lock();
        conn.execute(
            "UPDATE labels SET name = ?2 WHERE id = ?1",
            params![label_id, name],
        )?;
        Ok(())
    }

    /// Delete a label entirely (removing it from all clips via cascade).
    pub fn delete_label(&self, label_id: i64) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM labels WHERE id = ?1", params![label_id])?;
        Ok(())
    }

    // --- Settings & OCR indexing (opt-in semantic search, phase 1) ----------

    /// Current app settings (with defaults for anything unset).
    pub fn settings(&self) -> rusqlite::Result<Settings> {
        let conn = self.lock();
        Ok(Settings {
            frecency_enabled: bool_setting(&conn, "frecency_enabled", false)?,
            ocr_enabled: bool_setting(&conn, "ocr_enabled", false)?,
            embeddings_enabled: bool_setting(&conn, "embeddings_enabled", false)?,
            retention_max_unpinned: int_setting(
                &conn,
                "retention_max_unpinned",
                MAX_UNPINNED_CLIPS,
            )?,
            retention_max_age_days: int_setting(&conn, "retention_max_age_days", 0)?,
            clear_on_exit: bool_setting(&conn, "clear_on_exit", false)?,
            window_at_cursor: bool_setting(&conn, "window_at_cursor", true)?,
            list_pane_width: clamp_list_pane_width(int_setting(
                &conn,
                "list_pane_width",
                DEFAULT_LIST_PANE_WIDTH,
            )?),
        })
    }

    pub fn set_frecency_enabled(&self, enabled: bool) -> rusqlite::Result<()> {
        let conn = self.lock();
        set_setting(&conn, "frecency_enabled", if enabled { "1" } else { "0" })
    }

    /// Configure how much history is retained: the unpinned-clip cap and the
    /// optional age-out (in days; `0` disables it). Values are clamped to sane
    /// bounds. Applying new limits prunes immediately so the store conforms.
    pub fn set_retention(&self, max_unpinned: i64, max_age_days: i64) -> rusqlite::Result<()> {
        let max_unpinned = max_unpinned.max(1);
        let max_age_days = max_age_days.max(0);
        let conn = self.lock();
        set_setting(&conn, "retention_max_unpinned", &max_unpinned.to_string())?;
        set_setting(&conn, "retention_max_age_days", &max_age_days.to_string())?;
        prune_locked(&conn, &self.images_dir)?;
        Ok(())
    }

    /// Whether unpinned history is wiped when the app exits (default: off).
    pub fn clear_on_exit(&self) -> rusqlite::Result<bool> {
        let conn = self.lock();
        bool_setting(&conn, "clear_on_exit", false)
    }

    /// Enable or disable wiping unpinned history on exit.
    pub fn set_clear_on_exit(&self, enabled: bool) -> rusqlite::Result<()> {
        let conn = self.lock();
        set_setting(&conn, "clear_on_exit", if enabled { "1" } else { "0" })
    }

    /// Whether the window opens next to the spot the paste will land in —
    /// the caret, or the mouse pointer when the focused app reports none
    /// (default: on). When off it is centered on the screen. See
    /// [`crate::position`].
    ///
    /// The stored key is still `window_at_cursor`: it predates caret anchoring,
    /// and renaming it would silently reset the setting for every existing
    /// user. The choice it records — "next to what I am doing" versus
    /// "centered" — has not changed.
    pub fn window_at_cursor(&self) -> rusqlite::Result<bool> {
        let conn = self.lock();
        bool_setting(&conn, "window_at_cursor", true)
    }

    /// Choose between opening next to the caret and opening centered.
    pub fn set_window_at_cursor(&self, enabled: bool) -> rusqlite::Result<()> {
        let conn = self.lock();
        set_setting(&conn, "window_at_cursor", if enabled { "1" } else { "0" })
    }

    /// Width of the clip list in CSS pixels. Values outside the supported range
    /// are clamped rather than rejected, so a resize never fails, and the kept
    /// value is returned so the UI can settle on it. The current width is read
    /// back through [`DbState::settings`], which clamps a corrupt or stale
    /// stored value the same way.
    pub fn set_list_pane_width(&self, width: i64) -> rusqlite::Result<i64> {
        let width = clamp_list_pane_width(width);
        let conn = self.lock();
        set_setting(&conn, "list_pane_width", &width.to_string())?;
        Ok(width)
    }

    /// The persisted global toggle-hotkey accelerator string (e.g.
    /// `"Control+Shift+KeyV"`), falling back to the default when unset. Parsing
    /// and validation live in [`crate::shortcut`].
    pub fn shortcut(&self) -> rusqlite::Result<String> {
        let conn = self.lock();
        Ok(str_setting(&conn, "toggle_shortcut")?
            .unwrap_or_else(|| crate::shortcut::DEFAULT_SHORTCUT.to_string()))
    }

    /// Persist the global toggle-hotkey accelerator string. The caller is
    /// responsible for having validated/registered it first (see
    /// `commands::set_shortcut`).
    pub fn set_shortcut(&self, accelerator: &str) -> rusqlite::Result<()> {
        let conn = self.lock();
        set_setting(&conn, "toggle_shortcut", accelerator)
    }

    /// Whether opt-in OCR indexing of image clips is enabled (default: off).
    pub fn ocr_enabled(&self) -> rusqlite::Result<bool> {
        let conn = self.lock();
        let v: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'ocr_enabled'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.as_deref() == Some("1"))
    }

    /// Enable or disable OCR indexing of image clips.
    pub fn set_ocr_enabled(&self, enabled: bool) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('ocr_enabled', ?1)
             ON CONFLICT(key) DO UPDATE SET value = ?1",
            params![if enabled { "1" } else { "0" }],
        )?;
        Ok(())
    }

    /// Image clips that have not yet been through OCR indexing, most-recent
    /// first. Returns `(clip_id, absolute_png_path)` pairs, capped at `limit`.
    ///
    /// The seam for honoring clipboard-exclusion/secret clips (issue #2) is
    /// here: once that lands, excluded clips should be filtered out of this
    /// query so their contents are never sent to OCR.
    pub fn pending_ocr_clips(&self, limit: i64) -> rusqlite::Result<Vec<(i64, PathBuf)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT c.id, c.image_path FROM clips c
             WHERE c.kind = 'image' AND c.image_path IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1 FROM clip_index_status s
                   WHERE s.clip_id = c.id AND s.stage = 'ocr'
               )
             ORDER BY c.last_used_at DESC, c.id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, name) = row?;
            out.push((id, self.images_dir.join(name)));
        }
        Ok(out)
    }

    /// Record the OCR text for an image clip and mark it indexed. Passing empty
    /// text marks the clip done without adding a searchable row (so it is not
    /// re-processed). Keyed by clip id, which is unique per content hash.
    pub fn store_ocr_text(&self, clip_id: i64, text: &str) -> rusqlite::Result<()> {
        let now = now_millis();
        let conn = self.lock();
        conn.execute(
            "DELETE FROM clip_text_index WHERE clip_id = ?1",
            params![clip_id],
        )?;
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            conn.execute(
                "INSERT INTO clip_text_index (text, clip_id, source, model_version)
                 VALUES (?1, ?2, 'ocr', 'windows-ocr')",
                params![trimmed, clip_id],
            )?;
        }
        conn.execute(
            "INSERT INTO clip_index_status (clip_id, stage, status, error, updated_at)
             VALUES (?1, 'ocr', 'done', NULL, ?2)
             ON CONFLICT(clip_id, stage)
                 DO UPDATE SET status = 'done', error = NULL, updated_at = ?2",
            params![clip_id, now],
        )?;
        Ok(())
    }

    /// Mark an image clip's OCR attempt as failed so it is not retried in a
    /// loop (e.g. no OCR language pack installed, or a corrupt image).
    pub fn mark_ocr_failed(&self, clip_id: i64, error: &str) -> rusqlite::Result<()> {
        let now = now_millis();
        let conn = self.lock();
        conn.execute(
            "INSERT INTO clip_index_status (clip_id, stage, status, error, updated_at)
             VALUES (?1, 'ocr', 'failed', ?2, ?3)
             ON CONFLICT(clip_id, stage)
                 DO UPDATE SET status = 'failed', error = ?2, updated_at = ?3",
            params![clip_id, error, now],
        )?;
        Ok(())
    }

    /// Number of image clips still awaiting OCR indexing (for a progress hint).
    pub fn ocr_pending_count(&self) -> rusqlite::Result<i64> {
        let conn = self.lock();
        conn.query_row(
            "SELECT COUNT(*) FROM clips c
             WHERE c.kind = 'image' AND c.image_path IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1 FROM clip_index_status s
                   WHERE s.clip_id = c.id AND s.stage = 'ocr'
               )",
            [],
            |r| r.get(0),
        )
    }

    /// Forget previous OCR failures so those clips are re-attempted on the next
    /// indexing pass. Returns how many failed clips were reset.
    pub fn reset_failed_ocr(&self) -> rusqlite::Result<usize> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM clip_index_status WHERE stage = 'ocr' AND status = 'failed'",
            [],
        )
    }

    /// Remove all OCR-derived data (extracted text and indexing status). This is
    /// the explicit purge primitive: disabling OCR now *retains* extracted text
    /// for instant re-enable, so callers wanting to actually wipe it use this.
    /// Other index sources (future captions) are left intact.
    #[allow(dead_code)] // purge primitive; not yet wired to a UI affordance
    pub fn clear_ocr_index(&self) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM clip_text_index WHERE source = 'ocr'", [])?;
        conn.execute("DELETE FROM clip_index_status WHERE stage = 'ocr'", [])?;
        Ok(())
    }

    // --- Visual embeddings (semantic image search, phase 2) -----------------

    /// Whether opt-in visual-embedding indexing is enabled (default: off).
    pub fn embeddings_enabled(&self) -> rusqlite::Result<bool> {
        let conn = self.lock();
        let v: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'embeddings_enabled'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.as_deref() == Some("1"))
    }

    /// Enable or disable visual-embedding indexing of image clips.
    pub fn set_embeddings_enabled(&self, enabled: bool) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('embeddings_enabled', ?1)
             ON CONFLICT(key) DO UPDATE SET value = ?1",
            params![if enabled { "1" } else { "0" }],
        )?;
        Ok(())
    }

    /// Image clips that have not yet been embedded with `model`, most-recent
    /// first. Returns `(clip_id, absolute_png_path)` pairs, capped at `limit`.
    pub fn pending_embedding_clips(
        &self,
        model: &str,
        limit: i64,
    ) -> rusqlite::Result<Vec<(i64, PathBuf)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT c.id, c.image_path FROM clips c
             WHERE c.kind = 'image' AND c.image_path IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1 FROM clip_embedding e
                   WHERE e.clip_id = c.id AND e.model = ?1
               )
               AND NOT EXISTS (
                   SELECT 1 FROM clip_index_status s
                   WHERE s.clip_id = c.id AND s.stage = 'embedding'
                     AND s.status = 'failed'
               )
             ORDER BY c.last_used_at DESC, c.id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![model, limit], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, name) = row?;
            out.push((id, self.images_dir.join(name)));
        }
        Ok(out)
    }

    /// Number of image clips still awaiting embedding with `model`.
    pub fn embedding_pending_count(&self, model: &str) -> rusqlite::Result<i64> {
        let conn = self.lock();
        conn.query_row(
            "SELECT COUNT(*) FROM clips c
             WHERE c.kind = 'image' AND c.image_path IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1 FROM clip_embedding e
                   WHERE e.clip_id = c.id AND e.model = ?1
               )
               AND NOT EXISTS (
                   SELECT 1 FROM clip_index_status s
                   WHERE s.clip_id = c.id AND s.stage = 'embedding'
                     AND s.status = 'failed'
               )",
            params![model],
            |r| r.get(0),
        )
    }

    /// Store (or replace) the L2-normalized embedding vector for an image clip
    /// and mark the embedding stage done.
    pub fn store_embedding(
        &self,
        clip_id: i64,
        model: &str,
        vector: &[f32],
    ) -> rusqlite::Result<()> {
        let now = now_millis();
        let blob = vector_to_blob(vector);
        let conn = self.lock();
        conn.execute(
            "INSERT INTO clip_embedding (clip_id, model, dim, vector, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(clip_id, model)
                 DO UPDATE SET dim = ?3, vector = ?4, created_at = ?5",
            params![clip_id, model, vector.len() as i64, blob, now],
        )?;
        conn.execute(
            "INSERT INTO clip_index_status (clip_id, stage, status, error, updated_at)
             VALUES (?1, 'embedding', 'done', NULL, ?2)
             ON CONFLICT(clip_id, stage)
                 DO UPDATE SET status = 'done', error = NULL, updated_at = ?2",
            params![clip_id, now],
        )?;
        Ok(())
    }

    /// Mark an image clip's embedding attempt as failed so it is not retried in
    /// a loop (e.g. a corrupt image).
    pub fn mark_embedding_failed(&self, clip_id: i64, error: &str) -> rusqlite::Result<()> {
        let now = now_millis();
        let conn = self.lock();
        conn.execute(
            "INSERT INTO clip_index_status (clip_id, stage, status, error, updated_at)
             VALUES (?1, 'embedding', 'failed', ?2, ?3)
             ON CONFLICT(clip_id, stage)
                 DO UPDATE SET status = 'failed', error = ?2, updated_at = ?3",
            params![clip_id, error, now],
        )?;
        Ok(())
    }

    /// Rank image clips by cosine similarity of their stored embedding to
    /// `query` (which must be L2-normalized, same `model`). Returns clip ids
    /// with a similarity >= `min_score`, best first, capped at `limit`.
    pub fn semantic_ranking(
        &self,
        model: &str,
        query: &[f32],
        min_score: f32,
        limit: usize,
    ) -> rusqlite::Result<Vec<(i64, f32)>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT clip_id, vector FROM clip_embedding WHERE model = ?1")?;
        let rows = stmt.query_map(params![model], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut scored: Vec<(i64, f32)> = Vec::new();
        for row in rows {
            let (clip_id, blob) = row?;
            let v = blob_to_vector(&blob);
            if v.len() != query.len() {
                continue;
            }
            let score = dot(query, &v);
            if score >= min_score {
                scored.push((clip_id, score));
            }
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        scored.truncate(limit);
        Ok(scored)
    }

    /// Forget previous embedding failures so those clips are re-attempted.
    pub fn reset_failed_embeddings(&self) -> rusqlite::Result<usize> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM clip_index_status WHERE stage = 'embedding' AND status = 'failed'",
            [],
        )
    }

    /// Remove all embedding data (vectors and indexing status). This is the
    /// explicit purge primitive: disabling embeddings now *retains* vectors for
    /// instant re-enable (no re-embed), so callers wanting to actually wipe them
    /// use this.
    #[allow(dead_code)] // purge primitive; not yet wired to a UI affordance
    pub fn clear_embeddings(&self) -> rusqlite::Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM clip_embedding", [])?;
        conn.execute(
            "DELETE FROM clip_index_status WHERE stage = 'embedding'",
            [],
        )?;
        Ok(())
    }
}

/// Encode an f32 vector as a little-endian byte BLOB for SQLite storage.
fn vector_to_blob(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Decode a little-endian f32 BLOB (see `vector_to_blob`) back into a vector.
fn blob_to_vector(blob: &[u8]) -> Vec<f32> {
    blob.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Dot product of two equal-length vectors (== cosine similarity when both are
/// already L2-normalized, which is how embeddings are stored).
fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// L2-normalize a vector in place to unit length (no-op for a zero vector), so
/// later dot products are cosine similarities.
pub fn normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

/// Build an FTS5 MATCH expression from free-text terms. Unquoted words become
/// prefix terms; quoted phrases remain exact token sequences. Non-alphanumeric
/// characters are dropped, so the result can never contain FTS5 syntax.
/// Returns `None` if no usable term remains.
fn build_fts_query(terms: &[SearchTerm]) -> Option<String> {
    let mut fts_terms = Vec::new();
    for term in terms {
        let cleaned: String = term
            .text
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect();
        let words: Vec<&str> = cleaned.split_whitespace().collect();
        if term.phrase {
            if !words.is_empty() {
                fts_terms.push(format!("\"{}\"", words.join(" ")));
            }
        } else {
            for word in words {
                fts_terms.push(format!("\"{word}\"*"));
            }
        }
    }
    if fts_terms.is_empty() {
        None
    } else {
        Some(fts_terms.join(" "))
    }
}

struct SearchTerm {
    text: String,
    phrase: bool,
}

fn clip_matches_term(clip: &Clip, term: &SearchTerm) -> bool {
    let fields = [clip.content.as_deref(), clip.display_text.as_deref()];
    if term.phrase {
        fields
            .into_iter()
            .flatten()
            .any(|field| phrase_matches(field, &term.text))
    } else {
        let needle = term.text.to_lowercase();
        fields
            .into_iter()
            .flatten()
            .any(|field| field.to_lowercase().contains(&needle))
    }
}

fn phrase_matches(text: &str, phrase: &str) -> bool {
    let words = |value: &str| {
        value
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
    };
    let phrase = words(phrase);
    let text = words(text);
    !phrase.is_empty()
        && text
            .windows(phrase.len())
            .any(|window| window == phrase.as_slice())
}

/// Split a raw search string into free-text terms and any `label:` filters.
fn parse_query(query: &str) -> (Vec<SearchTerm>, Vec<String>) {
    let mut text = Vec::new();
    let mut labels = Vec::new();
    for (tok, phrase) in tokenize(query) {
        match tok.strip_prefix("label:") {
            Some(name) if !name.is_empty() => labels.push(name.to_string()),
            Some(_) => {}
            None => text.push(SearchTerm { text: tok, phrase }),
        }
    }
    (text, labels)
}

/// Public wrapper over [`parse_query`] so commands can decide when to blend in
/// semantic image results (free text present, no label filters).
pub fn split_query(query: &str) -> (String, Vec<String>) {
    let (terms, labels) = parse_query(query);
    (
        terms
            .into_iter()
            .map(|term| term.text)
            .collect::<Vec<_>>()
            .join(" "),
        labels,
    )
}

/// Return whether free-text search contains a quoted phrase.
pub fn has_quoted_phrase(query: &str) -> bool {
    parse_query(query).0.iter().any(|term| term.phrase)
}

/// Whitespace tokenizer that keeps `"quoted segments"` together (quotes removed),
/// so `label:"two words"` parses as a single token and text phrases stay marked.
fn tokenize(input: &str) -> Vec<(String, bool)> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut phrase = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if matches!(chars.peek(), Some('"') | Some('\\')) => {
                cur.push(chars.next().unwrap());
            }
            '"' => {
                in_quotes = !in_quotes;
                phrase = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    tokens.push((std::mem::take(&mut cur), phrase));
                    phrase = false;
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push((cur, phrase));
    }
    tokens
}

fn row_to_clip(row: &rusqlite::Row<'_>, cipher: &crate::crypto::Cipher) -> rusqlite::Result<Clip> {
    let content: Option<Vec<u8>> = row.get(2)?;
    let display_text: Option<Vec<u8>> = row.get(3)?;
    let thumb: Option<Vec<u8>> = row.get(5)?;
    let labels_json: String = row.get(12)?;
    let mut labels: Vec<Label> = serde_json::from_str(&labels_json).unwrap_or_default();
    labels.sort_by_key(|a| a.name.to_lowercase());
    Ok(Clip {
        id: row.get(0)?,
        kind: row.get(1)?,
        content: content.map(|c| cipher.decrypt_to_string(&c)),
        display_text: display_text.map(|d| cipher.decrypt_to_string(&d)),
        has_html: row.get::<_, i64>(4)? != 0,
        thumb: thumb.map(|b| format!("data:image/png;base64,{}", B64.encode(cipher.decrypt(&b)))),
        width: row.get(6)?,
        height: row.get(7)?,
        byte_size: row.get(8)?,
        pinned: row.get::<_, i64>(9)? != 0,
        created_at: row.get(10)?,
        last_used_at: row.get(11)?,
        labels,
        paste_count: row.get(13)?,
        last_pasted_at: row.get(14)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn mem() -> (DbState, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let conn = Connection::open_in_memory().expect("open in-memory db");
        init(&conn).expect("init schema");
        let db = DbState {
            conn: Arc::new(Mutex::new(conn)),
            images_dir: Arc::new(dir.path().to_path_buf()),
            cipher: Arc::new(crate::crypto::Cipher::new(&[0x42; 32])),
        };
        (db, dir)
    }

    fn contents(clips: &[Clip]) -> Vec<String> {
        clips
            .iter()
            .map(|c| c.content.clone().unwrap_or_default())
            .collect()
    }

    /// Build a solid-color PNG plus its thumbnail; returns (png, thumb, w, h).
    fn make_png(w: u32, h: u32, fill: [u8; 4]) -> (Vec<u8>, Vec<u8>, u32, u32) {
        use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
        let mut img = RgbaImage::new(w, h);
        for p in img.pixels_mut() {
            *p = Rgba(fill);
        }
        let dynimg = DynamicImage::ImageRgba8(img);
        let mut png = Vec::new();
        dynimg
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        let mut tpng = Vec::new();
        dynimg
            .thumbnail(64, 64)
            .write_to(&mut Cursor::new(&mut tpng), ImageFormat::Png)
            .unwrap();
        (png, tpng, w, h)
    }

    #[test]
    fn dedupes_identical_text() {
        let (db, _d) = mem();
        db.insert_text("hello").unwrap();
        db.insert_text("hello").unwrap();
        assert_eq!(db.recent(10).unwrap().len(), 1);
    }

    #[test]
    fn frecency_counts_pastes_not_copies_or_previews() {
        let (db, _d) = mem();
        db.insert_text("hello").unwrap();
        let id = db.recent(1).unwrap()[0].id;
        assert_eq!(db.recent(1).unwrap()[0].paste_count, 0);
        assert_eq!(db.recent(1).unwrap()[0].last_pasted_at, None);
        db.record_paste(id).unwrap();
        db.record_paste(id).unwrap();
        let pasted_at = db.recent(1).unwrap()[0].last_pasted_at;
        db.insert_rich_text("hello", Some("label"), Some("<b>hello</b>"))
            .unwrap();
        db.copy_payload(id).unwrap();
        db.search("hello", 10).unwrap();
        let clip = db.recent(1).unwrap().remove(0);
        assert_eq!(clip.paste_count, 2);
        assert_eq!(clip.last_pasted_at, pasted_at);
        assert!(pasted_at.is_some());
        assert!(!clip.pinned);
        assert!(db.record_paste(i64::MAX).is_err());

        let (png, thumb, w, h) = make_png(2, 2, [1, 2, 3, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let image_id = db.recent(1).unwrap()[0].id;
        db.record_paste(image_id).unwrap();
        db.insert_image(&png, &thumb, w, h).unwrap();
        let image = db.clips_by_ids(&[image_id]).unwrap().remove(0);
        assert_eq!(image.paste_count, 1);
        assert!(image.last_pasted_at.is_some());
    }

    #[test]
    fn frecency_edited_pastes_count_the_result_only() {
        let (db, _d) = mem();
        db.insert_text("source").unwrap();
        db.insert_pasted_text("changed").unwrap();
        db.insert_pasted_text("changed").unwrap();
        db.insert_text("changed").unwrap();
        let clips = db.recent(10).unwrap();
        assert_eq!(clips.len(), 2);
        assert_eq!(clips[0].paste_count, 2);
        assert_eq!(clips[1].paste_count, 0);
        assert_eq!(clips[1].last_pasted_at, None);
    }

    #[test]
    fn frecency_applies_time_weights_and_stable_ties() {
        let (db, _d) = mem();
        let now = 1_000_000_000;
        for (text, age) in [
            ("old", 604_800_001),
            ("week boundary", 604_800_000),
            ("week", 86_400_001),
            ("day boundary", 86_400_000),
            ("day", 3_600_001),
            ("hour boundary", 3_600_000),
            ("hour", 3_599_999),
            ("future", -1),
        ] {
            db.insert_text(text).unwrap();
            let id = db.recent(1).unwrap()[0].id;
            db.lock()
                .execute(
                    "UPDATE clips SET paste_count = 1, last_pasted_at = ?2,
                                      last_used_at = id WHERE id = ?1",
                    params![id, now - age],
                )
                .unwrap();
        }
        let conn = db.lock();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {CLIP_SELECT} FROM clips ORDER BY {}",
                clip_order(true, now)
            ))
            .unwrap();
        let clips = stmt
            .query_map([], |r| row_to_clip(r, &db.cipher))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            contents(&clips),
            vec![
                "future",
                "hour",
                "hour boundary",
                "day",
                "day boundary",
                "week",
                "week boundary",
                "old"
            ]
        );
    }

    #[test]
    fn frecency_balances_paste_count_against_age() {
        let (db, _d) = mem();
        let now = 1_000_000_000;
        for text in ["recent", "old", "newest"] {
            db.insert_text(text).unwrap();
        }
        let conn = db.lock();
        conn.execute(
            "UPDATE clips SET paste_count = 1, last_pasted_at = ?1, last_used_at = ?1
             WHERE id = 1",
            params![now],
        )
        .unwrap();
        for (old_count, expected_first) in [(30, 1), (31, 1), (32, 2)] {
            conn.execute(
                "UPDATE clips SET paste_count = ?1, last_pasted_at = ?2, last_used_at = ?2
                 WHERE id = 2",
                params![old_count, now - 604_800_000],
            )
            .unwrap();
            let first: i64 = conn
                .query_row(
                    &format!(
                        "SELECT id FROM clips ORDER BY {} LIMIT 1 OFFSET 1",
                        clip_order(true, now)
                    ),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(first, expected_first);
        }
    }

    #[test]
    fn frecency_sorts_before_limits_and_keeps_pins_and_filters() {
        let (db, _d) = mem();
        db.insert_text("match frequent").unwrap();
        let frequent = db.recent(1).unwrap()[0].id;
        db.record_paste(frequent).unwrap();
        for i in 0..205 {
            db.insert_text(&format!("match new {i}")).unwrap();
        }
        db.lock()
            .execute("UPDATE clips SET last_used_at = id", [])
            .unwrap();
        assert!(!db.settings().unwrap().frecency_enabled);
        assert_eq!(contents(&db.search("", 1).unwrap()), vec!["match new 204"]);
        db.set_frecency_enabled(true).unwrap();
        assert!(db.settings().unwrap().frecency_enabled);
        assert_eq!(contents(&db.search("", 1).unwrap()), vec!["match new 204"]);
        assert_eq!(
            contents(&db.search("match", 2).unwrap()),
            vec!["match new 204", "match frequent"]
        );

        let pinned = db.recent(1).unwrap()[0].id;
        db.toggle_pin(pinned).unwrap();
        assert_eq!(
            contents(&db.search("", 2).unwrap()),
            vec!["match new 204", "match frequent"]
        );
        db.add_label(frequent, "work").unwrap();
        db.add_label(pinned - 1, "work").unwrap();
        assert_eq!(
            contents(&db.search("match label:work", 1).unwrap()),
            vec!["match frequent"]
        );
        assert!(db.search("match", 0).unwrap().is_empty());
        assert!(db.search("", -1).unwrap().is_empty());
        db.set_frecency_enabled(false).unwrap();
        assert_eq!(
            contents(&db.search("label:work", 1).unwrap()),
            vec!["match new 203"]
        );
    }

    #[test]
    fn frecency_sorts_ocr_matches() {
        let (db, _d) = mem();
        let (png, thumb, w, h) = make_png(2, 2, [1, 2, 3, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let id = db.recent(1).unwrap()[0].id;
        db.set_ocr_enabled(true).unwrap();
        db.store_ocr_text(id, "needle").unwrap();
        db.record_paste(id).unwrap();
        db.insert_text("needle text").unwrap();
        db.insert_text("unrelated").unwrap();
        db.lock()
            .execute("UPDATE clips SET last_used_at = id", [])
            .unwrap();
        db.set_frecency_enabled(true).unwrap();
        assert_eq!(db.search("needle", 1).unwrap()[0].id, id);
    }

    #[test]
    fn frecency_migrates_old_history_and_survives_reopen() {
        use rand::Rng;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clips.db");
        let key = rand::rngs::OsRng.gen::<[u8; 32]>();
        let cipher = Arc::new(crate::crypto::Cipher::new(&key));
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE clips (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL DEFAULT 'text',
                    content BLOB, hash TEXT NOT NULL UNIQUE, image_path TEXT, thumb BLOB,
                    width INTEGER, height INTEGER, byte_size INTEGER, pinned INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL, last_used_at INTEGER NOT NULL
                 );
                 INSERT INTO clips (content, hash, pinned, created_at, last_used_at)
                    VALUES (CAST('legacy' AS BLOB), 'legacy', 1, 10, 20);"
            ).unwrap();
        }
        {
            let db = DbState::open(&path, dir.path(), cipher.clone()).unwrap();
            let clip = db.recent(1).unwrap().remove(0);
            assert_eq!(clip.id, 1);
            assert_eq!(clip.content.as_deref(), Some("legacy"));
            assert!(clip.pinned);
            assert_eq!(clip.created_at, 10);
            assert_eq!(clip.last_used_at, 20);
            assert_eq!(clip.paste_count, 0);
            assert_eq!(clip.last_pasted_at, None);
            db.record_paste(clip.id).unwrap();
            db.set_frecency_enabled(true).unwrap();
        }
        let db = DbState::open(&path, dir.path(), cipher).unwrap();
        assert!(db.settings().unwrap().frecency_enabled);
        let clip = db.search("", 1).unwrap().remove(0);
        assert_eq!(clip.paste_count, 1);
        assert!(clip.last_pasted_at.is_some());
    }

    #[test]
    fn frecency_monitor_capture_order_counts_text_and_images_once() {
        for capture_before in [true, false] {
            let (db, _dir) = mem();
            db.insert_text("text").unwrap();
            let text = db.recent(1).unwrap()[0].id;
            let (png, thumb, w, h) = make_png(2, 2, [1, 2, 3, 255]);
            db.insert_image(&png, &thumb, w, h).unwrap();
            let image = db.recent(1).unwrap()[0].id;
            let capture = || {
                db.insert_text("text").unwrap();
                db.insert_image(&png, &thumb, w, h).unwrap();
            };
            if capture_before {
                capture();
            }
            db.record_paste(text).unwrap();
            db.record_paste(image).unwrap();
            let timestamps: Vec<_> = db
                .clips_by_ids(&[text, image])
                .unwrap()
                .iter()
                .map(|c| c.last_pasted_at)
                .collect();
            if !capture_before {
                capture();
            }
            let clips = db.clips_by_ids(&[text, image]).unwrap();
            assert_eq!(clips.len(), 2);
            for (clip, timestamp) in clips.iter().zip(timestamps) {
                assert_eq!(clip.paste_count, 1);
                assert_eq!(clip.last_pasted_at, timestamp);
            }
        }
    }

    #[test]
    fn frecency_ages_without_writes_and_recopies_refresh_recency() {
        let (db, _dir) = mem();
        let pasted = 1_000_000_000;
        db.insert_text("recent paste").unwrap();
        db.insert_text("old frequent").unwrap();
        db.insert_text("newest").unwrap();
        db.lock()
            .execute(
                "UPDATE clips SET paste_count = CASE id WHEN 1 THEN 1 WHEN 2 THEN 9 ELSE 0 END,
                              last_pasted_at = CASE id WHEN 1 THEN ?1 ELSE 0 END,
                              last_used_at = CASE id WHEN 1 THEN ?1 WHEN 3 THEN ?1 + 1 ELSE 0 END",
                params![pasted],
            )
            .unwrap();
        let rank = |now| {
            let conn = db.lock();
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT id FROM clips ORDER BY {}",
                    clip_order(true, now)
                ))
                .unwrap();
            stmt.query_map([], |r| r.get::<_, i64>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(rank(pasted), vec![3, 1, 2]);
        assert_eq!(rank(pasted + 3_600_000 - 1), vec![3, 1, 2]);
        assert_eq!(rank(pasted + 3_600_000), vec![3, 1, 2]);
        assert_eq!(rank(pasted + 86_400_000 - 1), vec![3, 1, 2]);
        assert_eq!(rank(pasted + 86_400_000), vec![3, 2, 1]);
        assert_eq!(rank(pasted + 604_800_000 - 1), vec![3, 2, 1]);
        assert_eq!(rank(pasted + 604_800_000), vec![3, 2, 1]);
        db.insert_text("recent paste").unwrap();
        let recopy = db.clips_by_ids(&[1]).unwrap().remove(0);
        assert_eq!(recopy.paste_count, 1);
        assert_eq!(recopy.last_pasted_at, Some(pasted));
        assert_eq!(rank(pasted + 604_800_000), vec![1, 2, 3]);
    }

    #[test]
    fn frecency_ranks_a_new_copy_above_older_pasted_clips() {
        let (db, _dir) = mem();
        db.insert_text("old pasted").unwrap();
        db.lock()
            .execute(
                "UPDATE clips SET paste_count = 3, last_pasted_at = 1, last_used_at = 1",
                [],
            )
            .unwrap();
        db.insert_text("new copy").unwrap();
        db.set_frecency_enabled(true).unwrap();
        assert_eq!(
            contents(&db.search("", 2).unwrap()),
            vec!["new copy", "old pasted"]
        );
    }

    #[test]
    fn frecency_equal_scores_and_timestamps_use_descending_ids() {
        let (db, _dir) = mem();
        for text in ["first", "second", "third"] {
            db.insert_text(text).unwrap();
        }
        db.lock()
            .execute(
                "UPDATE clips SET paste_count = 2, last_pasted_at = 1, last_used_at = 1",
                [],
            )
            .unwrap();
        db.set_frecency_enabled(true).unwrap();
        assert_eq!(
            contents(&db.search("", 10).unwrap()),
            vec!["third", "second", "first"]
        );
        db.lock()
            .execute(
                "UPDATE clips SET paste_count = 0, last_pasted_at = NULL",
                [],
            )
            .unwrap();
        assert_eq!(
            contents(&db.search("", 10).unwrap()),
            vec!["third", "second", "first"]
        );
    }

    #[test]
    fn frecency_independent_connections_do_not_lose_counts_on_restart() {
        use rand::Rng;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clips.db");
        let key = rand::rngs::OsRng.gen::<[u8; 32]>();
        let cipher = Arc::new(crate::crypto::Cipher::new(&key));
        let db = DbState::open(&path, dir.path(), cipher.clone()).unwrap();
        db.insert_text("shared").unwrap();
        let id = db.recent(1).unwrap()[0].id;
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let worker = DbState::open(&path, dir.path(), cipher.clone()).unwrap();
                // Independent connections compete for SQLite's file write lock.
                // Slow CI disks can exceed the default wait during this stress test.
                worker
                    .lock()
                    .busy_timeout(std::time::Duration::from_secs(30))
                    .unwrap();
                worker
            })
            .collect();
        let barrier = Arc::new(std::sync::Barrier::new(workers.len()));
        let threads: Vec<_> = workers
            .into_iter()
            .map(|worker| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..50 {
                        worker.record_paste(id).unwrap();
                        worker.insert_text("shared").unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert!(!db.settings().unwrap().frecency_enabled);
        for enabled in [true, false, true, false] {
            db.set_frecency_enabled(enabled).unwrap();
            assert_eq!(db.search("", 1).unwrap()[0].paste_count, 200);
        }
        let before = db.recent(1).unwrap().remove(0);
        drop(db);
        let db = DbState::open(&path, dir.path(), cipher).unwrap();
        let after = db.recent(1).unwrap().remove(0);
        assert_eq!(after.paste_count, 200);
        assert_eq!(after.last_pasted_at, before.last_pasted_at);
        assert_eq!(db.recent(10).unwrap().len(), 1);
    }

    #[test]
    fn frecency_does_not_change_retention_clear_delete_or_recapture() {
        let (db, _dir) = mem();
        for text in ["old frequent", "pinned", "recent"] {
            db.insert_text(text).unwrap();
        }
        db.toggle_pin(2).unwrap();
        db.lock()
            .execute(
                "UPDATE clips SET last_used_at = id, paste_count = 10000, last_pasted_at = 1",
                [],
            )
            .unwrap();
        db.set_frecency_enabled(true).unwrap();
        db.set_retention(1, 0).unwrap();
        assert!(db.clips_by_ids(&[1]).unwrap().is_empty());
        assert_eq!(
            contents(&db.search("", 10).unwrap()),
            vec!["pinned", "recent"]
        );
        db.clear_unpinned().unwrap();
        assert_eq!(contents(&db.search("", 10).unwrap()), vec!["pinned"]);
        db.insert_text("recent").unwrap();
        let clip = db.search("recent", 1).unwrap().remove(0);
        assert_eq!(clip.paste_count, 0);
        assert_eq!(clip.last_pasted_at, None);
        db.record_paste(clip.id).unwrap();
        db.delete(clip.id).unwrap();
        db.insert_text("recent").unwrap();
        assert_eq!(db.search("recent", 1).unwrap()[0].paste_count, 0);
        db.lock()
            .execute("UPDATE clips SET last_used_at = 1", [])
            .unwrap();
        db.set_retention(10, 1).unwrap();
        assert_eq!(contents(&db.search("", 10).unwrap()), vec!["pinned"]);
        assert_eq!(db.recent(1).unwrap()[0].paste_count, 10000);
    }

    #[test]
    fn edited_text_is_a_new_clip_and_keeps_the_source() {
        let (db, _d) = mem();
        db.insert_text("before").unwrap();
        let source = db.recent(10).unwrap().remove(0);

        db.insert_text("after").unwrap();

        let clips = db.recent(10).unwrap();
        assert_eq!(contents(&clips), vec!["after", "before"]);
        let unchanged = clips.iter().find(|clip| clip.id == source.id).unwrap();
        assert_eq!(unchanged.content.as_deref(), Some("before"));
    }

    #[test]
    fn orders_pinned_first_then_most_recent() {
        let (db, _d) = mem();
        db.insert_text("alpha").unwrap();
        db.insert_text("beta").unwrap();
        db.insert_text("gamma").unwrap();

        let alpha = db
            .recent(10)
            .unwrap()
            .into_iter()
            .find(|c| c.content.as_deref() == Some("alpha"))
            .unwrap();
        db.toggle_pin(alpha.id).unwrap();

        assert_eq!(
            contents(&db.recent(10).unwrap()),
            vec!["alpha", "gamma", "beta"]
        );
    }

    #[test]
    fn search_treats_like_wildcards_literally() {
        let (db, _d) = mem();
        db.insert_text("100% sure").unwrap();
        db.insert_text("definitely").unwrap();
        db.insert_text("a_b").unwrap();

        assert_eq!(contents(&db.search("100%", 10).unwrap()), vec!["100% sure"]);
        assert_eq!(contents(&db.search("%", 10).unwrap()), vec!["100% sure"]);
        assert_eq!(contents(&db.search("_", 10).unwrap()), vec!["a_b"]);
    }

    #[test]
    fn search_requires_every_word_across_link_content_and_label() {
        let (db, _d) = mem();
        let matching_url = "http://example.com/one";
        db.insert_rich_text(matching_url, Some("Plugin docs"), None)
            .unwrap();
        db.insert_rich_text("http://example.com/two", Some("Other docs"), None)
            .unwrap();
        db.insert_rich_text("ftp://example.com/plugin", Some("Plugin docs"), None)
            .unwrap();

        assert_eq!(
            contents(&db.search("HTTP Plugin", 10).unwrap()),
            vec![matching_url]
        );
        assert_eq!(
            contents(&db.search("plugin http", 10).unwrap()),
            vec![matching_url]
        );
        assert!(db.search("http missing", 10).unwrap().is_empty());
    }

    #[test]
    fn search_double_quotes_require_an_exact_phrase() {
        let (db, _d) = mem();
        db.insert_text("http plugin").unwrap();
        db.insert_text("http for the plugin").unwrap();
        db.insert_text("xhttp pluginz").unwrap();
        db.insert_text("HTTP-plugin").unwrap();

        assert_eq!(
            contents(&db.search("\"http plugin\"", 10).unwrap()),
            vec!["HTTP-plugin", "http plugin"]
        );
        assert_eq!(
            contents(&db.search("http plugin", 10).unwrap()),
            vec![
                "HTTP-plugin",
                "xhttp pluginz",
                "http for the plugin",
                "http plugin"
            ]
        );
        assert!(db.search("\"http plug\"", 10).unwrap().is_empty());
    }

    #[test]
    fn quoted_phrase_does_not_match_across_link_fields() {
        let (db, _d) = mem();
        let split_match = "http://example.com/http";
        db.insert_rich_text(split_match, Some("Plugin docs"), None)
            .unwrap();
        db.insert_text("http and plugin").unwrap();
        db.insert_text("http plugin").unwrap();

        assert_eq!(
            contents(&db.search("\"http plugin\"", 10).unwrap()),
            vec!["http plugin"]
        );
        assert_eq!(
            contents(&db.search("http plugin", 10).unwrap()),
            vec![
                "http plugin".to_string(),
                "http and plugin".to_string(),
                split_match.to_string()
            ]
        );
    }

    #[test]
    fn mixed_terms_keep_phrases_together_and_match_punctuation() {
        let (db, _d) = mem();
        db.insert_text("HTTP / Plugin docs").unwrap();
        db.insert_text("HTTP and Plugin reference docs").unwrap();

        assert_eq!(
            contents(&db.search("http \"plugin docs\"", 10).unwrap()),
            vec!["HTTP / Plugin docs"]
        );
    }

    #[test]
    fn search_keeps_label_filters_limits_and_pinned_order() {
        let (db, _d) = mem();
        db.insert_text("http plugin pinned").unwrap();
        db.insert_text("http plugin recent").unwrap();
        db.insert_text("http plugin unlabelled").unwrap();
        let clips = db.recent(10).unwrap();
        let pinned = clips
            .iter()
            .find(|clip| clip.content.as_deref() == Some("http plugin pinned"))
            .unwrap();
        let labelled = clips
            .iter()
            .find(|clip| clip.content.as_deref() == Some("http plugin recent"))
            .unwrap();
        db.add_label(labelled.id, "Work stuff").unwrap();
        db.add_label(pinned.id, "Work stuff").unwrap();
        db.toggle_pin(pinned.id).unwrap();

        let hits = db
            .search("\"http plugin\" label:\"work stuff\"", 1)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, pinned.id);
    }

    #[test]
    fn quoted_phrase_parser_handles_mixed_labels_empty_and_unclosed_quotes() {
        let (terms, labels) = parse_query(r#"http "plugin docs" label:"work stuff""#);
        assert_eq!(
            terms
                .iter()
                .map(|term| (term.text.as_str(), term.phrase))
                .collect::<Vec<_>>(),
            vec![("http", false), ("plugin docs", true)]
        );
        assert_eq!(labels, vec!["work stuff"]);

        let (empty, labels) = parse_query(r#""""#);
        assert!(empty.is_empty());
        assert!(labels.is_empty());

        let (unclosed, _) = parse_query(r#""plugin docs"#);
        assert_eq!(unclosed.len(), 1);
        assert_eq!(unclosed[0].text, "plugin docs");
        assert!(unclosed[0].phrase);

        let (escaped, _) = parse_query(r#""say \"hi\"""#);
        assert_eq!(escaped.len(), 1);
        assert_eq!(escaped[0].text, r#"say "hi""#);
        assert!(escaped[0].phrase);
    }

    #[test]
    fn unclosed_and_escaped_quotes_still_search_as_phrases() {
        let (db, _d) = mem();
        db.insert_text("plugin docs").unwrap();
        db.insert_text("say \"hi\"").unwrap();
        db.insert_text("say hi there").unwrap();

        assert_eq!(
            contents(&db.search("\"plugin docs", 10).unwrap()),
            vec!["plugin docs"]
        );
        assert_eq!(
            contents(&db.search(r#""say \"hi\"""#, 10).unwrap()),
            vec!["say hi there", "say \"hi\""]
        );
    }

    #[test]
    fn quoted_search_phrase_matches_ocr_as_a_phrase() {
        let (db, _d) = mem();
        let (png, thumb, w, h) = make_png(2, 2, [1, 2, 3, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let first = db.recent(1).unwrap()[0].id;
        let (png, thumb, w, h) = make_png(3, 2, [4, 5, 6, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let second = db
            .recent(2)
            .unwrap()
            .into_iter()
            .find(|clip| clip.id != first)
            .unwrap()
            .id;
        let (png, thumb, w, h) = make_png(4, 2, [7, 8, 9, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let third = db
            .recent(3)
            .unwrap()
            .into_iter()
            .find(|clip| clip.id != first && clip.id != second)
            .unwrap()
            .id;

        db.set_ocr_enabled(true).unwrap();
        db.store_ocr_text(first, "HTTP-plugin").unwrap();
        db.store_ocr_text(second, "http for the plugin").unwrap();
        db.store_ocr_text(third, "http only").unwrap();

        let hits = db.search("\"http plugin\"", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, first);

        let hits = db.search("http plugin", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().any(|clip| clip.id == first));
        assert!(hits.iter().any(|clip| clip.id == second));
    }

    #[test]
    fn empty_query_returns_recent() {
        let (db, _d) = mem();
        db.insert_text("only").unwrap();
        assert_eq!(db.search("   ", 10).unwrap().len(), 1);
    }

    #[test]
    fn image_insert_dedupes_and_writes_file() {
        let (db, _d) = mem();
        let (png, thumb, w, h) = make_png(3, 2, [10, 20, 30, 255]);
        assert!(db.insert_image(&png, &thumb, w, h).unwrap());
        db.insert_image(&png, &thumb, w, h).unwrap(); // identical -> dedupe

        let clips = db.recent(10).unwrap();
        assert_eq!(clips.len(), 1);
        let clip = &clips[0];
        assert_eq!(clip.kind, "image");
        assert_eq!(clip.width, Some(3));
        assert_eq!(clip.height, Some(2));
        assert!(clip.content.is_none());
        assert!(clip
            .thumb
            .as_deref()
            .unwrap()
            .starts_with("data:image/png;base64,"));

        let path = db.image_path_of(clip.id).unwrap().unwrap();
        assert!(path.exists());
    }

    #[test]
    fn search_excludes_images_but_recent_includes_them() {
        let (db, _d) = mem();
        db.insert_text("hello world").unwrap();
        let (png, thumb, w, h) = make_png(2, 2, [1, 2, 3, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();

        // Recent shows both kinds.
        assert_eq!(db.recent(10).unwrap().len(), 2);
        // A text query never matches an image clip.
        let hits = db.search("hello", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, "text");
    }

    #[test]
    fn ocr_text_makes_images_searchable_and_settings_persist() {
        let (db, _d) = mem();

        // OCR is off by default.
        assert!(!db.ocr_enabled().unwrap());
        assert!(!db.settings().unwrap().ocr_enabled);
        db.set_ocr_enabled(true).unwrap();
        assert!(db.ocr_enabled().unwrap());

        db.insert_text("plain note").unwrap();
        let (png, thumb, w, h) = make_png(3, 3, [7, 8, 9, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let image = db
            .recent(10)
            .unwrap()
            .into_iter()
            .find(|c| c.kind == "image")
            .unwrap();

        // The image clip is pending until indexed, then no longer pending.
        let pending = db.pending_ocr_clips(10).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, image.id);

        db.store_ocr_text(image.id, "Invoice total 1234 USD")
            .unwrap();
        assert!(db.pending_ocr_clips(10).unwrap().is_empty());

        // The screenshot is now findable by its OCR'd text.
        let hits = db.search("invoice", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, image.id);
        // Prefix matching works too.
        assert_eq!(db.search("invo", 10).unwrap().len(), 1);
        // A non-matching term finds nothing.
        assert!(db.search("zzzznope", 10).unwrap().is_empty());
        // Text clips still match by substring.
        assert_eq!(
            contents(&db.search("plain", 10).unwrap()),
            vec!["plain note"]
        );
    }

    #[test]
    fn deleting_an_image_clears_its_ocr_index() {
        let (db, _d) = mem();
        db.set_ocr_enabled(true).unwrap();
        let (png, thumb, w, h) = make_png(2, 2, [1, 1, 1, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let image = db.recent(10).unwrap().into_iter().next().unwrap();
        db.store_ocr_text(image.id, "secret receipt").unwrap();
        assert_eq!(db.search("receipt", 10).unwrap().len(), 1);

        db.delete(image.id).unwrap();
        // The FTS row is gone, so the term no longer matches anything.
        assert!(db.search("receipt", 10).unwrap().is_empty());
    }

    #[test]
    fn empty_ocr_text_marks_done_without_a_match() {
        let (db, _d) = mem();
        let (png, thumb, w, h) = make_png(2, 2, [2, 2, 2, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let image = db.recent(10).unwrap().into_iter().next().unwrap();

        db.store_ocr_text(image.id, "   ").unwrap();
        // No longer pending, but nothing was indexed.
        assert!(db.pending_ocr_clips(10).unwrap().is_empty());
        assert!(db.search("anything", 10).unwrap().is_empty());
    }

    #[test]
    fn failed_ocr_is_not_retried() {
        let (db, _d) = mem();
        let (png, thumb, w, h) = make_png(2, 2, [3, 3, 3, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let image = db.recent(10).unwrap().into_iter().next().unwrap();

        db.mark_ocr_failed(image.id, "no ocr language installed")
            .unwrap();
        assert!(db.pending_ocr_clips(10).unwrap().is_empty());
        assert_eq!(db.ocr_pending_count().unwrap(), 0);

        // Resetting failures makes the clip pending again so it is retried.
        assert_eq!(db.reset_failed_ocr().unwrap(), 1);
        assert_eq!(db.pending_ocr_clips(10).unwrap().len(), 1);
        assert_eq!(db.ocr_pending_count().unwrap(), 1);
    }

    #[test]
    fn ocr_pending_count_tracks_unindexed_images() {
        let (db, _d) = mem();
        assert_eq!(db.ocr_pending_count().unwrap(), 0);
        db.insert_text("not an image").unwrap();
        assert_eq!(db.ocr_pending_count().unwrap(), 0); // text clips don't count

        let (png, thumb, w, h) = make_png(2, 2, [9, 9, 9, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        assert_eq!(db.ocr_pending_count().unwrap(), 1);

        let image = db
            .recent(10)
            .unwrap()
            .into_iter()
            .find(|c| c.kind == "image")
            .unwrap();
        db.store_ocr_text(image.id, "done").unwrap();
        assert_eq!(db.ocr_pending_count().unwrap(), 0);
    }

    #[test]
    fn disabling_ocr_hides_but_retains_extracted_text() {
        let (db, _d) = mem();
        db.set_ocr_enabled(true).unwrap();
        let (png, thumb, w, h) = make_png(2, 2, [4, 4, 4, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let image = db.recent(10).unwrap().into_iter().next().unwrap();
        db.store_ocr_text(image.id, "WW Traffic diagram").unwrap();
        assert_eq!(db.search("traffic", 10).unwrap().len(), 1);

        // Disabling hides OCR hits from search without re-marking the clip pending
        // (the text is retained, so re-enabling needs no re-OCR).
        db.set_ocr_enabled(false).unwrap();
        assert!(db.search("traffic", 10).unwrap().is_empty());
        assert!(db.pending_ocr_clips(10).unwrap().is_empty());

        // Re-enabling surfaces the retained text again.
        db.set_ocr_enabled(true).unwrap();
        assert_eq!(db.search("traffic", 10).unwrap().len(), 1);
    }

    #[test]
    fn clear_ocr_index_purges_text_and_status() {
        let (db, _d) = mem();
        db.set_ocr_enabled(true).unwrap();
        let (png, thumb, w, h) = make_png(2, 2, [5, 5, 5, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let image = db.recent(10).unwrap().into_iter().next().unwrap();
        db.store_ocr_text(image.id, "find me").unwrap();
        assert_eq!(db.search("find", 10).unwrap().len(), 1);

        db.clear_ocr_index().unwrap();
        // The extracted text is gone and the clip is pending again.
        assert!(db.search("find", 10).unwrap().is_empty());
        assert_eq!(db.pending_ocr_clips(10).unwrap().len(), 1);
        // The image clip itself still exists.
        assert_eq!(db.recent(10).unwrap().len(), 1);
    }

    #[test]
    fn embeddings_store_rank_and_settings_persist() {
        let (db, _d) = mem();
        const MODEL: &str = "test-clip";

        // Embeddings are off by default.
        assert!(!db.embeddings_enabled().unwrap());
        assert!(!db.settings().unwrap().embeddings_enabled);
        db.set_embeddings_enabled(true).unwrap();
        assert!(db.embeddings_enabled().unwrap());
        assert!(db.settings().unwrap().embeddings_enabled);

        // Two image clips, pending until embedded.
        let (png_a, thumb, w, h) = make_png(2, 2, [10, 20, 30, 255]);
        db.insert_image(&png_a, &thumb, w, h).unwrap();
        let (png_b, thumb, w, h) = make_png(2, 2, [200, 10, 10, 255]);
        db.insert_image(&png_b, &thumb, w, h).unwrap();
        let images: Vec<_> = db.recent(10).unwrap();
        assert_eq!(db.embedding_pending_count(MODEL).unwrap(), 2);
        assert_eq!(db.pending_embedding_clips(MODEL, 10).unwrap().len(), 2);

        // Store orthogonal unit vectors so cosine ordering is predictable.
        let red = images[1].id; // most recent first
        let green = images[0].id;
        db.store_embedding(red, MODEL, &[1.0, 0.0, 0.0]).unwrap();
        db.store_embedding(green, MODEL, &[0.0, 1.0, 0.0]).unwrap();
        assert_eq!(db.embedding_pending_count(MODEL).unwrap(), 0);
        assert!(db.pending_embedding_clips(MODEL, 10).unwrap().is_empty());

        // A query aligned with `red` ranks it first, above threshold.
        let ranked = db
            .semantic_ranking(MODEL, &[1.0, 0.0, 0.0], 0.2, 10)
            .unwrap();
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].0, red);
        assert!((ranked[0].1 - 1.0).abs() < 1e-5);

        // clips_by_ids preserves input order and skips unknown ids.
        let clips = db.clips_by_ids(&[green, 999_999, red]).unwrap();
        assert_eq!(
            clips.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![green, red]
        );
    }

    #[test]
    fn failed_embedding_is_not_retried_until_reset() {
        let (db, _d) = mem();
        const MODEL: &str = "test-clip";
        let (png, thumb, w, h) = make_png(2, 2, [3, 3, 3, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let image = db.recent(10).unwrap().into_iter().next().unwrap();

        db.mark_embedding_failed(image.id, "decode error").unwrap();
        assert!(db.pending_embedding_clips(MODEL, 10).unwrap().is_empty());
        assert_eq!(db.embedding_pending_count(MODEL).unwrap(), 0);

        assert_eq!(db.reset_failed_embeddings().unwrap(), 1);
        assert_eq!(db.pending_embedding_clips(MODEL, 10).unwrap().len(), 1);
    }

    #[test]
    fn clear_embeddings_purges_vectors_and_status() {
        let (db, _d) = mem();
        const MODEL: &str = "test-clip";
        let (png, thumb, w, h) = make_png(2, 2, [5, 5, 5, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let image = db.recent(10).unwrap().into_iter().next().unwrap();
        db.store_embedding(image.id, MODEL, &[1.0, 0.0]).unwrap();
        assert_eq!(
            db.semantic_ranking(MODEL, &[1.0, 0.0], 0.2, 10)
                .unwrap()
                .len(),
            1
        );

        db.clear_embeddings().unwrap();
        // Vectors gone, and the clip is pending again (but the clip survives).
        assert!(db
            .semantic_ranking(MODEL, &[1.0, 0.0], 0.2, 10)
            .unwrap()
            .is_empty());
        assert_eq!(db.pending_embedding_clips(MODEL, 10).unwrap().len(), 1);
        assert_eq!(db.recent(10).unwrap().len(), 1);
    }

    #[test]
    fn deleting_an_image_clears_its_embedding() {
        let (db, _d) = mem();
        const MODEL: &str = "test-clip";
        let (png, thumb, w, h) = make_png(2, 2, [1, 1, 1, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let image = db.recent(10).unwrap().into_iter().next().unwrap();
        db.store_embedding(image.id, MODEL, &[1.0, 0.0]).unwrap();

        db.delete(image.id).unwrap();
        // FK cascade removed the vector row.
        assert!(db
            .semantic_ranking(MODEL, &[1.0, 0.0], 0.2, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn copy_payload_returns_text_or_image_path() {
        let (db, _d) = mem();
        db.insert_text("payload").unwrap();
        let (png, thumb, w, h) = make_png(2, 2, [4, 5, 6, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();

        let all = db.recent(10).unwrap();
        let text = all.iter().find(|c| c.kind == "text").unwrap();
        let image = all.iter().find(|c| c.kind == "image").unwrap();

        match db.copy_payload(text.id).unwrap() {
            Some(CopyPayload::Text { text: t, .. }) => assert_eq!(t, "payload"),
            other => panic!("expected text, got {:?}", other.is_some()),
        }
        match db.copy_payload(image.id).unwrap() {
            Some(CopyPayload::Image(p)) => assert!(p.exists()),
            other => panic!("expected image, got {:?}", other.is_some()),
        }
        assert!(db.copy_payload(999_999).unwrap().is_none());
    }

    #[test]
    fn delete_image_removes_file_and_row() {
        let (db, _d) = mem();
        let (png, thumb, w, h) = make_png(2, 2, [7, 8, 9, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let clip = db.recent(1).unwrap().pop().unwrap();
        let path = db.image_path_of(clip.id).unwrap().unwrap();
        assert!(path.exists());

        db.delete(clip.id).unwrap();
        assert_eq!(db.recent(10).unwrap().len(), 0);
        assert!(!path.exists());
    }

    #[test]
    fn clear_unpinned_keeps_pinned_and_removes_image_files() {
        let (db, _d) = mem();
        db.insert_text("keep").unwrap();
        let (png, thumb, w, h) = make_png(2, 2, [9, 9, 9, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();

        let keep = db
            .recent(10)
            .unwrap()
            .into_iter()
            .find(|c| c.content.as_deref() == Some("keep"))
            .unwrap();
        db.toggle_pin(keep.id).unwrap();
        let img = db
            .recent(10)
            .unwrap()
            .into_iter()
            .find(|c| c.kind == "image")
            .unwrap();
        let img_path = db.image_path_of(img.id).unwrap().unwrap();

        db.clear_unpinned().unwrap();
        let remaining = db.recent(10).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].content.as_deref(), Some("keep"));
        assert!(!img_path.exists());
    }

    #[test]
    fn retention_prunes_oldest_unpinned_but_keeps_pinned() {
        let (db, _d) = mem();
        assert_eq!(db.settings().unwrap().retention_max_unpinned, 10_000);
        db.insert_text("pinned-survivor").unwrap();
        let pinned = db.recent(1).unwrap().pop().unwrap();
        db.toggle_pin(pinned.id).unwrap();

        let total = (MAX_UNPINNED_CLIPS + 5) as usize;
        for i in 0..total {
            db.insert_text(&format!("clip-{i}")).unwrap();
        }

        let conn = db.lock();
        let unpinned: i64 = conn
            .query_row("SELECT COUNT(*) FROM clips WHERE pinned = 0", [], |r| {
                r.get(0)
            })
            .unwrap();
        let pinned_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM clips WHERE pinned = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(unpinned, MAX_UNPINNED_CLIPS);
        assert_eq!(pinned_count, 1);
        drop(conn);
        // Oldest unpinned clip was pruned; the pinned one survived.
        assert!(db.search("clip-0", 1).unwrap().is_empty());
        let retained = db.recent(MAX_UNPINNED_CLIPS + 1).unwrap();
        assert_eq!(retained[0].content.as_deref(), Some("pinned-survivor"));
        assert_eq!(retained.last().unwrap().content.as_deref(), Some("clip-5"));
    }

    #[test]
    fn set_retention_lowers_cap_and_prunes_immediately() {
        let (db, _d) = mem();
        for i in 0..10 {
            db.insert_text(&format!("clip-{i}")).unwrap();
        }
        // Tighten the cap to 3; applying it should prune down right away.
        db.set_retention(3, 0).unwrap();
        let kept = db.recent(100).unwrap();
        assert_eq!(kept.len(), 3);
        // The three most-recently-used survive (clip-9, clip-8, clip-7).
        assert_eq!(
            contents(&kept),
            vec![
                "clip-9".to_string(),
                "clip-8".to_string(),
                "clip-7".to_string()
            ]
        );
        // Setting is persisted and reflected in `settings()`.
        assert_eq!(db.settings().unwrap().retention_max_unpinned, 3);
    }

    #[test]
    fn age_sweep_drops_old_unpinned_but_keeps_pinned_and_recent() {
        let (db, _d) = mem();
        db.insert_text("old-unpinned").unwrap();
        db.insert_text("old-pinned").unwrap();
        let all = db.recent(10).unwrap();
        let unpinned_id = all
            .iter()
            .find(|c| c.content.as_deref() == Some("old-unpinned"))
            .unwrap()
            .id;
        let pinned = all
            .iter()
            .find(|c| c.content.as_deref() == Some("old-pinned"))
            .unwrap();
        db.toggle_pin(pinned.id).unwrap();

        // Backdate both "old" clips well beyond a 1-day horizon. Content is
        // encrypted at rest, so we target rows by id rather than by content.
        let long_ago = now_millis() - 5 * 86_400_000;
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE clips SET last_used_at = ?1 WHERE id IN (?2, ?3)",
                params![long_ago, unpinned_id, pinned.id],
            )
            .unwrap();
        }

        // Enable a 1-day age-out; inserting a fresh clip triggers the sweep.
        db.set_retention(MAX_UNPINNED_CLIPS, 1).unwrap();
        db.insert_text("fresh").unwrap();

        let remaining = contents(&db.recent(10).unwrap());
        assert!(remaining.contains(&"fresh".to_string()));
        assert!(remaining.contains(&"old-pinned".to_string())); // pinned is exempt
        assert!(!remaining.contains(&"old-unpinned".to_string())); // aged out
    }

    #[test]
    fn clear_on_exit_setting_roundtrips() {
        let (db, _d) = mem();
        assert!(!db.clear_on_exit().unwrap()); // default off
        assert!(!db.settings().unwrap().clear_on_exit);
        db.set_clear_on_exit(true).unwrap();
        assert!(db.clear_on_exit().unwrap());
        assert!(db.settings().unwrap().clear_on_exit);
    }

    #[test]
    fn link_clips_keep_the_url_and_gain_a_label() {
        let (db, _d) = mem();
        let url = "https://example.com/team/project/_queries/query/a1b2c3d4/";
        db.insert_rich_text(url, Some("Q3 Release - Blockers"), None)
            .unwrap();

        let clip = &db.recent(10).unwrap()[0];
        // The label is only a label: the stored (and pasted) value is the URL.
        assert_eq!(clip.content.as_deref(), Some(url));
        assert_eq!(clip.display_text.as_deref(), Some("Q3 Release - Blockers"));
        match db.copy_payload(clip.id).unwrap().unwrap() {
            CopyPayload::Text { text: t, .. } => assert_eq!(t, url),
            CopyPayload::Image(_) => panic!("expected a text payload"),
        }
    }

    #[test]
    fn plain_text_clips_have_no_label() {
        let (db, _d) = mem();
        db.insert_text("just some text").unwrap();
        assert_eq!(db.recent(10).unwrap()[0].display_text, None);
    }

    #[test]
    fn recopying_a_link_refreshes_the_label_but_never_clears_it() {
        let (db, _d) = mem();
        let url = "https://example.com/a/very/long/path";
        db.insert_rich_text(url, Some("First name"), None).unwrap();
        db.insert_rich_text(url, Some("Renamed board"), None)
            .unwrap();
        assert_eq!(
            db.recent(10).unwrap()[0].display_text.as_deref(),
            Some("Renamed board")
        );

        // The same URL copied from somewhere with no markup keeps the label.
        db.insert_text(url).unwrap();
        assert_eq!(
            db.recent(10).unwrap()[0].display_text.as_deref(),
            Some("Renamed board")
        );
        assert_eq!(db.recent(10).unwrap().len(), 1); // still one clip
    }

    #[test]
    fn a_link_is_searchable_by_its_label() {
        let (db, _d) = mem();
        let url = "https://example.com/team/project/_queries/query/a1b2c3d4/";
        db.insert_rich_text(url, Some("Q3 Release - Blockers"), None)
            .unwrap();
        db.insert_rich_text("https://example.com/other", Some("Something else"), None)
            .unwrap();

        // Findable by words that appear nowhere in the URL.
        let hits = contents(&db.search("blockers", 10).unwrap());
        assert_eq!(hits, vec![url.to_string()]);
        // ...and still findable by the URL itself.
        assert_eq!(
            contents(&db.search("a1b2c3d4", 10).unwrap()),
            vec![url.to_string()]
        );
    }

    #[test]
    fn display_text_is_encrypted_at_rest() {
        let (db, _d) = mem();
        db.insert_rich_text("https://example.com/x", Some("Secret Board Name"), None)
            .unwrap();
        let raw: Vec<u8> = {
            let conn = db.lock();
            conn.query_row("SELECT display_text FROM clips LIMIT 1", [], |r| r.get(0))
                .unwrap()
        };
        let needle = b"Secret Board Name";
        assert!(!raw.windows(needle.len()).any(|w| w == needle));
        assert_eq!(&raw[..4], b"CLP1");
        // The API still returns the decrypted label.
        assert_eq!(
            db.recent(1).unwrap()[0].display_text.as_deref(),
            Some("Secret Board Name")
        );
    }

    #[test]
    fn a_store_without_the_label_column_is_migrated_in_place() {
        // A pre-label store: same schema minus `display_text`.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE clips (
                 id           INTEGER PRIMARY KEY AUTOINCREMENT,
                 kind         TEXT    NOT NULL DEFAULT 'text',
                 content      TEXT,
                 hash         TEXT    NOT NULL UNIQUE,
                 image_path   TEXT,
                 thumb        BLOB,
                 width        INTEGER,
                 height       INTEGER,
                 byte_size    INTEGER,
                 pinned       INTEGER NOT NULL DEFAULT 0,
                 created_at   INTEGER NOT NULL,
                 last_used_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        assert!(!has_column(&conn, "clips", "display_text").unwrap());

        init(&conn).unwrap();
        assert!(has_column(&conn, "clips", "display_text").unwrap());

        // Running init again must stay a no-op (no duplicate-column error).
        init(&conn).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let db = DbState {
            conn: Arc::new(Mutex::new(conn)),
            images_dir: Arc::new(dir.path().to_path_buf()),
            cipher: Arc::new(crate::crypto::Cipher::new(&[9u8; 32])),
        };
        // Existing rows read back with no label; new ones can carry one.
        db.insert_text("old plain clip").unwrap();
        db.insert_rich_text("https://example.com/z", Some("Named link"), None)
            .unwrap();
        let clips = db.recent(10).unwrap();
        assert_eq!(clips[0].display_text.as_deref(), Some("Named link"));
        assert_eq!(clips[1].display_text, None);
    }

    #[test]
    fn rich_text_survives_the_round_trip_to_the_clipboard() {
        let (db, _d) = mem();
        let html = "<p><b>Bold</b> and <i>italic</i></p>";
        db.insert_rich_text("Bold and italic", None, Some(html))
            .unwrap();

        let clip = &db.recent(10).unwrap()[0];
        assert!(clip.has_html, "the UI must know formatting is preserved");
        match db.copy_payload(clip.id).unwrap().unwrap() {
            CopyPayload::Text { text, html: got } => {
                assert_eq!(text, "Bold and italic");
                assert_eq!(got.as_deref(), Some(html));
            }
            CopyPayload::Image(_) => panic!("expected a text payload"),
        }
    }

    #[test]
    fn a_plain_clip_pastes_as_plain_text() {
        let (db, _d) = mem();
        db.insert_text("just some text").unwrap();
        let clip = &db.recent(10).unwrap()[0];
        assert!(!clip.has_html);
        match db.copy_payload(clip.id).unwrap().unwrap() {
            CopyPayload::Text { text, html } => {
                assert_eq!(text, "just some text");
                assert_eq!(html, None);
            }
            CopyPayload::Image(_) => panic!("expected a text payload"),
        }
    }

    #[test]
    fn markup_beyond_the_cap_falls_back_to_plain_text() {
        let (db, _d) = mem();
        // A giant selection still becomes a clip; it just loses its formatting.
        let huge = format!("<p>{}</p>", "x".repeat(MAX_HTML_LEN));
        db.insert_rich_text("big selection", None, Some(&huge))
            .unwrap();
        let clip = &db.recent(10).unwrap()[0];
        assert!(!clip.has_html);
        assert_eq!(clip.content.as_deref(), Some("big selection"));

        // Exactly at the cap is kept.
        let at_cap = "y".repeat(MAX_HTML_LEN);
        db.insert_rich_text("at the cap", None, Some(&at_cap))
            .unwrap();
        assert!(db.recent(10).unwrap()[0].has_html);
    }

    #[test]
    fn blank_markup_is_not_stored() {
        let (db, _d) = mem();
        db.insert_rich_text("text", None, Some("  \r\n ")).unwrap();
        assert!(!db.recent(10).unwrap()[0].has_html);
    }

    #[test]
    fn recopying_refreshes_markup_but_never_clears_it() {
        let (db, _d) = mem();
        db.insert_rich_text("same text", None, Some("<b>first</b>"))
            .unwrap();
        db.insert_rich_text("same text", None, Some("<i>second</i>"))
            .unwrap();
        let clip = &db.recent(10).unwrap()[0];
        match db.copy_payload(clip.id).unwrap().unwrap() {
            CopyPayload::Text { html, .. } => assert_eq!(html.as_deref(), Some("<i>second</i>")),
            CopyPayload::Image(_) => panic!("expected a text payload"),
        }

        // The same text copied from a plain source keeps the markup.
        db.insert_text("same text").unwrap();
        let clip = &db.recent(10).unwrap()[0];
        assert!(clip.has_html);
        assert_eq!(db.recent(10).unwrap().len(), 1);
    }

    #[test]
    fn markup_is_encrypted_at_rest() {
        let (db, _d) = mem();
        db.insert_rich_text("text", None, Some("<b>Secret Markup</b>"))
            .unwrap();
        let raw: Vec<u8> = {
            let conn = db.lock();
            conn.query_row("SELECT html FROM clips LIMIT 1", [], |r| r.get(0))
                .unwrap()
        };
        let needle = b"Secret Markup";
        assert!(!raw.windows(needle.len()).any(|w| w == needle));
        assert_eq!(&raw[..4], b"CLP1");
    }

    #[test]
    fn the_markup_itself_never_reaches_the_ui() {
        // `Clip` reports only a boolean, so a page's markup cannot be
        // serialized into the WebView.
        let (db, _d) = mem();
        db.insert_rich_text("text", None, Some("<img src=x onerror=alert(1)>"))
            .unwrap();
        let json = serde_json::to_string(&db.recent(10).unwrap()[0]).unwrap();
        assert!(json.contains("\"has_html\":true"));
        assert!(!json.contains("onerror"));
    }

    /// Full fidelity round trip through the real Windows clipboard: place rich
    /// content the way an app does, capture it the way the monitor does, store
    /// it, then replay it the way `paste_clip` does and confirm the markup
    /// survived.
    ///
    /// Ignored by default: it needs an interactive desktop session and it
    /// replaces the clipboard contents.
    /// Run with `cargo test --lib -- --ignored rich_paste_roundtrip`.
    #[test]
    #[ignore]
    fn rich_paste_roundtrip_through_the_real_clipboard() {
        // Other live tests take over the same global clipboard.
        let _clipboard = crate::clipboard_test_lock();

        fn retry<T>(what: &str, mut op: impl FnMut() -> Result<T, arboard::Error>) -> T {
            let mut last = None;
            for _ in 0..40 {
                match op() {
                    Ok(v) => return v,
                    Err(e) => {
                        last = Some(e);
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
            panic!("{what} kept failing: {last:?}");
        }

        let (db, _d) = mem();
        let mut clipboard = arboard::Clipboard::new().expect("open clipboard");
        let markup = "<p><b>Bold</b> and <i>italic</i></p>";
        let plain = "Bold and italic";

        // 1. An app puts rich content on the clipboard.
        retry("placing rich content", || {
            clipboard.set().html(markup, Some(plain))
        });

        // 2. The monitor captures both flavors.
        let captured_text = retry("reading plain text", || clipboard.get_text());
        let captured_html = retry("reading markup", || clipboard.get().html());
        assert_eq!(captured_text, plain);
        db.insert_rich_text(&captured_text, None, Some(&captured_html))
            .unwrap();

        // 3. Something else takes the clipboard, as it would in real use.
        retry("clearing", || clipboard.set_text("something else"));

        // 4. `paste_clip` replays the stored clip.
        let id = db.recent(1).unwrap()[0].id;
        match db.copy_payload(id).unwrap().unwrap() {
            CopyPayload::Text {
                text,
                html: Some(html),
            } => retry("replaying rich content", || {
                clipboard.set().html(html.as_str(), Some(text.as_str()))
            }),
            other => panic!(
                "expected stored markup, got {}",
                match other {
                    CopyPayload::Text { html: None, .. } => "a plain-text payload",
                    _ => "an image payload",
                }
            ),
        }

        // 5. What a target app would now receive.
        let pasted_text = retry("reading pasted text", || clipboard.get_text());
        let pasted_html = retry("reading pasted markup", || clipboard.get().html());
        assert_eq!(pasted_text, plain, "plain text must ride along");
        assert!(
            pasted_html.contains("<b>Bold</b>") && pasted_html.contains("<i>italic</i>"),
            "formatting must survive the round trip, got {pasted_html:?}"
        );
    }

    #[test]
    fn list_pane_width_roundtrips_and_defaults() {
        let (db, _d) = mem();
        assert_eq!(
            db.settings().unwrap().list_pane_width,
            DEFAULT_LIST_PANE_WIDTH
        );
        assert_eq!(
            db.settings().unwrap().list_pane_width,
            DEFAULT_LIST_PANE_WIDTH
        );

        assert_eq!(db.set_list_pane_width(480).unwrap(), 480);
        assert_eq!(db.settings().unwrap().list_pane_width, 480);
        assert_eq!(db.settings().unwrap().list_pane_width, 480);
    }

    #[test]
    fn list_pane_width_is_clamped_to_usable_bounds() {
        let (db, _d) = mem();
        // A pane too narrow to read, or wide enough to hide the preview, is
        // pulled back rather than rejected: a resize must never fail.
        assert_eq!(db.set_list_pane_width(0).unwrap(), MIN_LIST_PANE_WIDTH);
        assert_eq!(db.settings().unwrap().list_pane_width, MIN_LIST_PANE_WIDTH);
        assert_eq!(db.set_list_pane_width(-500).unwrap(), MIN_LIST_PANE_WIDTH);
        assert_eq!(db.set_list_pane_width(99_999).unwrap(), MAX_LIST_PANE_WIDTH);
        assert_eq!(db.settings().unwrap().list_pane_width, MAX_LIST_PANE_WIDTH);
    }

    #[test]
    fn a_corrupt_stored_width_still_reads_back_usable() {
        let (db, _d) = mem();
        {
            let conn = db.lock();
            set_setting(&conn, "list_pane_width", "not a number").unwrap();
        }
        assert_eq!(
            db.settings().unwrap().list_pane_width,
            DEFAULT_LIST_PANE_WIDTH
        );
        {
            let conn = db.lock();
            set_setting(&conn, "list_pane_width", "-42").unwrap();
        }
        assert_eq!(db.settings().unwrap().list_pane_width, MIN_LIST_PANE_WIDTH);
        assert_eq!(db.settings().unwrap().list_pane_width, MIN_LIST_PANE_WIDTH);
    }

    #[test]
    fn window_at_cursor_setting_roundtrips() {
        let (db, _d) = mem();
        // Opening next to the pointer is the default.
        assert!(db.window_at_cursor().unwrap());
        assert!(db.settings().unwrap().window_at_cursor);
        db.set_window_at_cursor(false).unwrap();
        assert!(!db.window_at_cursor().unwrap());
        assert!(!db.settings().unwrap().window_at_cursor);
        db.set_window_at_cursor(true).unwrap();
        assert!(db.window_at_cursor().unwrap());
    }

    #[test]
    fn shortcut_setting_roundtrips() {
        let (db, _d) = mem();
        // Unset -> the default binding.
        assert_eq!(db.shortcut().unwrap(), crate::shortcut::DEFAULT_SHORTCUT);
        db.set_shortcut("Control+Alt+KeyK").unwrap();
        assert_eq!(db.shortcut().unwrap(), "Control+Alt+KeyK");
    }

    #[test]
    fn set_retention_clamps_invalid_values() {
        let (db, _d) = mem();
        // A non-positive cap is clamped to at least 1; negative age to 0.
        db.set_retention(0, -7).unwrap();
        let s = db.settings().unwrap();
        assert_eq!(s.retention_max_unpinned, 1);
        assert_eq!(s.retention_max_age_days, 0);
    }

    #[test]
    fn text_content_is_encrypted_at_rest() {
        let (db, _d) = mem();
        db.insert_text("hunter2-secret").unwrap();
        let raw: Vec<u8> = {
            let conn = db.lock();
            conn.query_row("SELECT content FROM clips LIMIT 1", [], |r| r.get(0))
                .unwrap()
        };
        // The stored column is ciphertext (magic-prefixed), not the plaintext.
        let needle = b"hunter2-secret";
        assert!(!raw.windows(needle.len()).any(|w| w == needle));
        assert_eq!(&raw[..4], b"CLP1");
        // The API still returns the decrypted text.
        assert_eq!(
            db.recent(1).unwrap()[0].content.as_deref(),
            Some("hunter2-secret")
        );
    }

    #[test]
    fn image_file_is_encrypted_on_disk() {
        let (db, dir) = mem();
        let (png, thumb, w, h) = make_png(3, 3, [9, 8, 7, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();
        let path = dir.path().join(format!("{}.png", sha256_hex(&png)));
        let on_disk = std::fs::read(&path).unwrap();
        // Bytes on disk are encrypted, not the raw PNG.
        assert_ne!(on_disk, png);
        assert_eq!(&on_disk[..4], b"CLP1");
        // Decryption recovers the original PNG exactly.
        assert_eq!(db.read_image_bytes(&path).unwrap(), png);
    }

    #[test]
    fn add_label_and_search_by_label_includes_images() {
        let (db, _d) = mem();
        db.insert_text("hello world").unwrap();
        let (png, thumb, w, h) = make_png(2, 2, [1, 2, 3, 255]);
        db.insert_image(&png, &thumb, w, h).unwrap();

        let all = db.recent(10).unwrap();
        let text = all.iter().find(|c| c.kind == "text").unwrap();
        let image = all.iter().find(|c| c.kind == "image").unwrap();

        let lbl = db.add_label(text.id, "Work").unwrap().unwrap();
        // Same name, different case -> same label (case-insensitive).
        let lbl2 = db.add_label(image.id, "work").unwrap().unwrap();
        assert_eq!(lbl.id, lbl2.id);

        // A label filter returns both the text and the image clip.
        let hits = db.search("label:work", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits
            .iter()
            .all(|c| c.labels.iter().any(|l| l.name.eq_ignore_ascii_case("work"))));

        // Combined text + label narrows to the text clip.
        let combined = db.search("hello label:work", 10).unwrap();
        assert_eq!(combined.len(), 1);
        assert_eq!(combined[0].kind, "text");
    }

    #[test]
    fn label_with_spaces_uses_quotes() {
        let (db, _d) = mem();
        db.insert_text("a").unwrap();
        let c = db.recent(1).unwrap().pop().unwrap();
        db.add_label(c.id, "two words").unwrap();
        let hits = db.search("label:\"two words\"", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, c.id);
    }

    #[test]
    fn list_labels_reports_counts_and_remove_works() {
        let (db, _d) = mem();
        db.insert_text("one").unwrap();
        db.insert_text("two").unwrap();
        let clips = db.recent(10).unwrap();
        let l = db.add_label(clips[0].id, "tag").unwrap().unwrap();
        db.add_label(clips[1].id, "tag").unwrap();

        let labels = db.list_labels().unwrap();
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].name, "tag");
        assert_eq!(labels[0].count, 2);

        db.remove_label(clips[0].id, l.id).unwrap();
        assert_eq!(db.list_labels().unwrap()[0].count, 1);
    }

    #[test]
    fn delete_label_and_clip_cascade_clear_associations() {
        let (db, _d) = mem();
        db.insert_text("x").unwrap();
        let c = db.recent(1).unwrap().pop().unwrap();
        let l = db.add_label(c.id, "temp").unwrap().unwrap();
        assert_eq!(db.list_labels().unwrap().len(), 1);

        db.delete_label(l.id).unwrap();
        assert!(db.list_labels().unwrap().is_empty());
        assert!(db.recent(1).unwrap()[0].labels.is_empty());

        // Deleting the clip cascades its label associations away.
        db.add_label(c.id, "temp2").unwrap();
        db.delete(c.id).unwrap();
        assert!(db.list_labels().unwrap().is_empty());
    }
}
