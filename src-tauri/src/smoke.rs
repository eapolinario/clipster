//! End-to-end "encryption at rest" smoke test.
//!
//! Unlike the unit tests in [`crate::db`] (which use an in-memory database and a
//! fixed all-`0x42` key), this exercises the *real* runtime path against actual
//! on-disk artifacts:
//!
//! * a real SQLite **file** (not `:memory:`),
//! * the real **DPAPI** key seal/unseal via [`crate::crypto::load_or_create_key`],
//! * a simulated **process restart** (drop the store, re-derive the key from the
//!   sealed `clipster.key`, reopen),
//! * raw byte inspection of the `.db` file and image files on disk.
//!
//! It is the programmatic encoding of the manual pre-merge smoke test: copy
//! something, confirm it is unreadable on disk, restart, confirm it decrypts and
//! is searchable, and confirm dedupe / retention / clear-on-exit behave.

#![cfg(test)]

use std::sync::Arc;

use rusqlite::Connection;

use crate::crypto::{self, Cipher};
use crate::db::DbState;

const SENTINEL: &str = "SMOKE_TEST_PLAINTEXT_42";

/// Build a tiny solid-color PNG plus a thumbnail: returns `(png, thumb, w, h)`.
fn make_png(w: u32, h: u32, fill: [u8; 4]) -> (Vec<u8>, Vec<u8>, u32, u32) {
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    let mut img = RgbaImage::new(w, h);
    for px in img.pixels_mut() {
        *px = Rgba(fill);
    }
    let dynimg = DynamicImage::ImageRgba8(img);
    let mut png = Vec::new();
    dynimg
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .expect("encode png");
    // Reuse the same bytes for the "thumbnail" — content is irrelevant here.
    (png.clone(), png, w, h)
}

/// Open the store against a real file DB, deriving the cipher from the DPAPI
/// key sealed in `data_dir` (creating it on first call). This is exactly what
/// `lib.rs` does at startup, so calling it twice models an app restart.
fn open_store(data_dir: &std::path::Path) -> DbState {
    let key = crypto::load_or_create_key(data_dir).expect("load/create DPAPI key");
    let cipher = Arc::new(Cipher::new(&key));
    let db_path = data_dir.join("clipster.db");
    let images_dir = data_dir.join("images");
    std::fs::create_dir_all(&images_dir).expect("images dir");
    DbState::open(&db_path, &images_dir, cipher).expect("open db")
}

#[test]
fn end_to_end_encryption_at_rest_survives_restart() {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let dir = data_dir.path();

    // --- Session 1: capture a text clip and an image clip. --------------------
    let newest_image_path;
    {
        let db = open_store(dir);
        assert!(db.insert_text(SENTINEL).expect("insert text"));

        let (png, thumb, w, h) = make_png(4, 4, [9, 8, 7, 255]);
        assert!(db.insert_image(&png, &thumb, w, h).expect("insert image"));

        newest_image_path = db
            .image_path_of(
                db.recent(10)
                    .unwrap()
                    .iter()
                    .find(|c| c.kind == "image")
                    .unwrap()
                    .id,
            )
            .unwrap()
            .expect("image path");

        // Decryption round-trips within the same session.
        assert_eq!(db.read_image_bytes(&newest_image_path).unwrap(), png);
    } // store dropped == app shut down

    // --- On-disk inspection: nothing readable should be sitting in the clear. --
    let key_file = dir.join("clipster.key");
    assert!(
        key_file.exists(),
        "DPAPI-sealed key file must exist on disk"
    );

    let db_bytes = std::fs::read(dir.join("clipster.db")).expect("read db file");
    let needle = SENTINEL.as_bytes();
    assert!(
        !db_bytes.windows(needle.len()).any(|w| w == needle),
        "plaintext sentinel must not appear anywhere in the .db file"
    );

    // The `content` column specifically must be magic-framed ciphertext.
    {
        let raw_conn = Connection::open(dir.join("clipster.db")).unwrap();
        let content: Vec<u8> = raw_conn
            .query_row(
                "SELECT content FROM clips WHERE kind = 'text' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(&content[..4], b"CLP1", "content column must be ciphertext");
    }

    // The image file on disk is ciphertext, not a PNG.
    let img_on_disk = std::fs::read(&newest_image_path).expect("read image file");
    assert_eq!(&img_on_disk[..4], b"CLP1", "image file must be ciphertext");
    assert_ne!(
        &img_on_disk[..4],
        b"\x89PNG",
        "image file must not be a raw PNG on disk"
    );

    // --- Session 2: restart. Re-derive key from sealed file and reopen. -------
    {
        let db = open_store(dir);

        // Search finds the clip and returns it *decrypted* (in-memory match path).
        let hits = db.search("SMOKE", 50).expect("search");
        assert!(
            hits.iter().any(|c| c.content.as_deref() == Some(SENTINEL)),
            "search after restart must return the decrypted sentinel"
        );

        // copy_payload also decrypts back to the original text.
        let text_id = db
            .recent(10)
            .unwrap()
            .iter()
            .find(|c| c.kind == "text")
            .unwrap()
            .id;
        match db.copy_payload(text_id).unwrap() {
            Some(crate::db::CopyPayload::Text { text: t, .. }) => assert_eq!(t, SENTINEL),
            _ => panic!("expected a decrypted text copy payload"),
        }

        // The image still decrypts to the original PNG across the restart.
        let (png, _, _, _) = make_png(4, 4, [9, 8, 7, 255]);
        assert_eq!(db.read_image_bytes(&newest_image_path).unwrap(), png);

        // Dedupe still works: re-copying identical content adds no new row.
        db.insert_text(SENTINEL).unwrap();
        let text_rows = db
            .recent(100)
            .unwrap()
            .iter()
            .filter(|c| c.kind == "text")
            .count();
        assert_eq!(text_rows, 1, "identical text must dedupe to a single row");
    }
}

#[test]
fn retention_and_clear_on_exit_against_file_store() {
    let data_dir = tempfile::tempdir().expect("temp data dir");
    let dir = data_dir.path();
    let db = open_store(dir);

    for i in 0..5 {
        assert!(db.insert_text(&format!("clip-{i}")).unwrap());
    }
    // Pin the oldest so we can prove pinned clips are exempt from pruning.
    let oldest_id = db
        .recent(100)
        .unwrap()
        .iter()
        .min_by_key(|c| c.created_at)
        .unwrap()
        .id;
    db.toggle_pin(oldest_id).unwrap();

    // Cap unpinned at 2; pruning runs immediately on set_retention.
    db.set_retention(2, 0).unwrap();

    let all = db.recent(100).unwrap();
    let unpinned = all.iter().filter(|c| !c.pinned).count();
    assert_eq!(unpinned, 2, "unpinned clips must be pruned down to the cap");
    assert!(
        all.iter().any(|c| c.id == oldest_id && c.pinned),
        "pinned clip must survive pruning"
    );

    // Clear-on-exit: mirror the RunEvent::Exit hook (clear unpinned if enabled).
    db.set_clear_on_exit(true).unwrap();
    if db.clear_on_exit().unwrap() {
        db.clear_unpinned().unwrap();
    }
    let after = db.recent(100).unwrap();
    assert!(
        after.iter().all(|c| c.pinned),
        "only pinned clips remain after clear-on-exit"
    );
    assert_eq!(after.len(), 1);
}
