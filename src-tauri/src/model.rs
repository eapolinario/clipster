//! One-time download and on-disk caching of the CLIP model files.
//!
//! The weights are large (~605 MB) so they are not bundled; they are fetched
//! once (opt-in, with user consent) into the app data dir and integrity-checked
//! by SHA-256. Only the model download leaves the device — clipboard contents
//! never do.
//!
//! The large weights download is resumable: it streams into a `.part` file and,
//! if the connection stalls or drops, retries with an HTTP `Range` request to
//! continue from where it left off. A read timeout turns a silently stalled
//! stream into a retry rather than a permanent hang.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

/// CLIP ViT-B/32 weights (safetensors), pinned to a revision that publishes the
/// safetensors export, with the expected content hash for verification.
const MODEL_URL: &str =
    "https://huggingface.co/openai/clip-vit-base-patch32/resolve/refs%2Fpr%2F15/model.safetensors";
const MODEL_SHA256: &str = "99d28a652e6ec46629ab7047a0ac82c69b1fe11e0ce672c43af65d3a9a3fc05d";

/// Exact download size of the weights, used for progress reporting and to know
/// when a resumed download is complete.
pub const MODEL_BYTES: u64 = 605_157_884;

const TOKENIZER_URL: &str =
    "https://huggingface.co/openai/clip-vit-base-patch32/resolve/main/tokenizer.json";

/// Abort a read that makes no progress for this long, so a stalled CDN stream
/// surfaces as an error (and a resume) instead of hanging forever.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How many times to (re)attempt the resumable weights download before failing.
const MAX_ATTEMPTS: u32 = 8;

/// Paths to the cached model files.
pub struct ModelFiles {
    pub model: PathBuf,
    pub tokenizer: PathBuf,
}

fn model_path(dir: &Path) -> PathBuf {
    dir.join("model.safetensors")
}

fn tokenizer_path(dir: &Path) -> PathBuf {
    dir.join("tokenizer.json")
}

/// Whether both model files are already present in `dir` (does not re-hash).
pub fn files_present(dir: &Path) -> bool {
    model_path(dir).exists() && tokenizer_path(dir).exists()
}

/// Ensure the model files exist in `dir`, downloading any that are missing and
/// verifying the weights' SHA-256. Network I/O happens here; callers run it off
/// the UI thread. `on_progress(downloaded, total)` is invoked as the weights
/// stream in (total is [`MODEL_BYTES`]).
pub fn ensure(dir: &Path, mut on_progress: impl FnMut(u64, u64)) -> Result<ModelFiles, String> {
    fs::create_dir_all(dir).map_err(|e| format!("create model dir: {e}"))?;

    let model = model_path(dir);
    if !model.exists() {
        download_resumable(MODEL_URL, &model, MODEL_BYTES, &mut on_progress)?;
    }
    verify_sha256(&model, MODEL_SHA256)?;

    let tokenizer = tokenizer_path(dir);
    if !tokenizer.exists() {
        download_simple(TOKENIZER_URL, &tokenizer)?;
    }

    Ok(ModelFiles { model, tokenizer })
}

/// HTTP agent with a read timeout so a stalled stream errors instead of hanging.
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(READ_TIMEOUT)
        .build()
}

/// Download `url` to `dest`, resuming a partial `.part` file across stalls and
/// transient errors. `total` is the expected final size; the download is only
/// finalized once the `.part` reaches it, then renamed into place.
fn download_resumable(
    url: &str,
    dest: &Path,
    total: u64,
    on_progress: &mut impl FnMut(u64, u64),
) -> Result<(), String> {
    let tmp = dest.with_extension("part");
    let agent = agent();
    let mut last_err = String::new();

    for attempt in 1..=MAX_ATTEMPTS {
        let mut have = fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        if have > total {
            // A stale/oversized part can't be trusted; start fresh.
            let _ = fs::remove_file(&tmp);
            have = 0;
        }
        if have == total && total > 0 {
            break; // already fully downloaded in a prior attempt
        }

        let mut req = agent.get(url);
        if have > 0 {
            req = req.set("Range", &format!("bytes={have}-"));
        }
        let resp = match req.call() {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("request (attempt {attempt}): {e}");
                std::thread::sleep(backoff(attempt));
                continue;
            }
        };

        // If we asked to resume but the server ignored the Range (200 instead of
        // 206), restart the file from scratch to avoid corrupting it.
        let resuming = have > 0 && resp.status() == 206;
        let mut file = if resuming {
            OpenOptions::new().append(true).open(&tmp)
        } else {
            have = 0;
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp)
        }
        .map_err(|e| format!("open {tmp:?}: {e}"))?;

        let mut written = have;
        on_progress(written, total);
        let mut reader = resp.into_reader();
        let mut buf = vec![0u8; 1 << 18];
        let mut read_err: Option<String> = None;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(e) = file.write_all(&buf[..n]) {
                        return Err(format!("write {tmp:?}: {e}"));
                    }
                    written += n as u64;
                    on_progress(written, total);
                }
                Err(e) => {
                    read_err = Some(format!("read (attempt {attempt}): {e}"));
                    break;
                }
            }
        }
        let _ = file.flush();

        if written >= total {
            break; // complete
        }
        last_err = read_err.unwrap_or_else(|| {
            format!("connection closed early at {written}/{total} (attempt {attempt})")
        });
        std::thread::sleep(backoff(attempt));
    }

    let final_size = fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    if final_size < total {
        return Err(format!(
            "download incomplete ({final_size}/{total}): {last_err}"
        ));
    }
    fs::rename(&tmp, dest).map_err(|e| format!("finalize {dest:?}: {e}"))?;
    Ok(())
}

/// Capped exponential backoff between retry attempts.
fn backoff(attempt: u32) -> Duration {
    Duration::from_secs(2u64.saturating_pow(attempt).min(20))
}

/// Download a small file in one shot (no resume needed), via a `.part` temp file.
fn download_simple(url: &str, dest: &Path) -> Result<(), String> {
    let resp = agent()
        .get(url)
        .call()
        .map_err(|e| format!("download {url}: {e}"))?;
    let tmp = dest.with_extension("part");
    {
        let mut reader = resp.into_reader();
        let mut file = fs::File::create(&tmp).map_err(|e| format!("create {tmp:?}: {e}"))?;
        std::io::copy(&mut reader, &mut file).map_err(|e| format!("write {tmp:?}: {e}"))?;
    }
    fs::rename(&tmp, dest).map_err(|e| format!("finalize {dest:?}: {e}"))?;
    Ok(())
}

/// Verify a file's SHA-256, deleting it and erroring on mismatch so a corrupt
/// download is re-fetched next time.
fn verify_sha256(path: &Path, expected: &str) -> Result<(), String> {
    let mut file = fs::File::open(path).map_err(|e| format!("open {path:?}: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 1 << 16];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read {path:?}: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hasher.finalize();
    let actual_hex: String = actual.iter().map(|b| format!("{b:02x}")).collect();
    if actual_hex != expected {
        let _ = fs::remove_file(path);
        return Err(format!(
            "model checksum mismatch (expected {expected}, got {actual_hex}); removed"
        ));
    }
    Ok(())
}
