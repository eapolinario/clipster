//! At-rest encryption of clip contents.
//!
//! Clip text, image files, and thumbnails are encrypted with AES-256-GCM (pure
//! Rust, no OpenSSL). The 256-bit data key is generated once and sealed on disk
//! with Windows **DPAPI** (`CryptProtectData`, no extra entropy), which binds
//! it to the current Windows user account.
//!
//! This protects the history from other Windows user accounts and from offline
//! access to the files (copied data dir, backups, a mounted disk) without that
//! user's credentials. It does **not** protect against other processes running
//! as the same user: any such process can call `CryptUnprotectData` on the key
//! file and decrypt the history.
//!
//! Ciphertext is framed as `MAGIC || nonce(12) || ciphertext+tag`. Data without
//! the `MAGIC` prefix is treated as legacy plaintext and returned unchanged, so
//! pre-encryption stores keep working without an explicit migration pass.

use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use rand::RngCore;

/// Marker prefixing every ciphertext blob produced by [`Cipher::encrypt`].
const MAGIC: [u8; 4] = *b"CLP1";
/// AES-GCM nonce length in bytes.
const NONCE_LEN: usize = 12;
/// File name (under the data dir) of the DPAPI-sealed data key.
const KEY_FILE: &str = "clipster.key";

/// AES-256-GCM cipher used to encrypt/decrypt clip contents at rest.
pub struct Cipher {
    inner: Aes256Gcm,
}

impl Cipher {
    /// Build a cipher from a raw 256-bit key.
    pub fn new(key: &[u8; 32]) -> Self {
        Self {
            inner: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key)),
        }
    }

    /// Encrypt `plaintext` to `MAGIC || nonce || ciphertext+tag`.
    pub fn encrypt(&self, plaintext: &[u8]) -> Vec<u8> {
        let mut nonce = [0u8; NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let ct = self
            .inner
            .encrypt(Nonce::from_slice(&nonce), plaintext)
            .expect("AES-GCM encryption is infallible for a valid key/nonce");
        let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + ct.len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        out
    }

    /// Decrypt data produced by [`Cipher::encrypt`]. Data lacking the `MAGIC`
    /// prefix is assumed to be legacy plaintext and returned unchanged. A blob
    /// that is marked but fails authentication (corruption / key mismatch) is
    /// also returned as-is rather than panicking.
    pub fn decrypt(&self, data: &[u8]) -> Vec<u8> {
        if data.len() < MAGIC.len() + NONCE_LEN || data[..MAGIC.len()] != MAGIC {
            return data.to_vec();
        }
        let nonce = &data[MAGIC.len()..MAGIC.len() + NONCE_LEN];
        let ct = &data[MAGIC.len() + NONCE_LEN..];
        self.inner
            .decrypt(Nonce::from_slice(nonce), ct)
            .unwrap_or_else(|_| data.to_vec())
    }

    /// Encrypt a UTF-8 string.
    pub fn encrypt_str(&self, s: &str) -> Vec<u8> {
        self.encrypt(s.as_bytes())
    }

    /// Decrypt to a UTF-8 string (lossy for any invalid bytes).
    pub fn decrypt_to_string(&self, data: &[u8]) -> String {
        String::from_utf8_lossy(&self.decrypt(data)).into_owned()
    }
}

/// Load the data key from `<data_dir>/clipster.key`, creating and sealing a new
/// random key with DPAPI on first run. The plaintext key only ever lives in
/// memory; the on-disk file holds the DPAPI-protected blob.
///
/// If the existing key file cannot be unsealed (after a few retries for
/// transient DPAPI errors), it is **never** overwritten or deleted: it is
/// renamed aside to `clipster.key.unreadable-<unix-secs>` before a new key is
/// minted, so the old history stays recoverable by restoring that file.
pub fn load_or_create_key(data_dir: &Path) -> std::io::Result<[u8; 32]> {
    load_or_create_key_with(
        data_dir,
        |sealed| dpapi_unprotect(sealed).map_err(|e| e.to_string()),
        |key| dpapi_protect(key).map_err(|e| e.to_string()),
    )
}

/// Attempts at unsealing an existing key file before treating it as unusable.
const UNSEAL_ATTEMPTS: u32 = 3;

/// [`load_or_create_key`] with injectable seal/unseal, so failure paths can be
/// tested without a real DPAPI failure.
fn load_or_create_key_with(
    data_dir: &Path,
    unseal: impl Fn(&[u8]) -> Result<Vec<u8>, String>,
    seal: impl Fn(&[u8]) -> Result<Vec<u8>, String>,
) -> std::io::Result<[u8; 32]> {
    let key_path = data_dir.join(KEY_FILE);
    let mut unseal_error = None;
    if key_path.exists() {
        let sealed = std::fs::read(&key_path)?;
        let mut last_err = String::new();
        for attempt in 0..UNSEAL_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            match unseal(&sealed) {
                Ok(plain) => match <[u8; 32]>::try_from(plain.as_slice()) {
                    Ok(key) => return Ok(key),
                    // A wrong-size key is not transient; retrying will not help.
                    Err(_) => {
                        last_err = format!("unsealed key has {} bytes, expected 32", plain.len());
                        break;
                    }
                },
                Err(e) => last_err = e,
            }
        }
        unseal_error = Some(last_err);
    }
    let key: [u8; 32] = Aes256Gcm::generate_key(rand::rngs::OsRng).into();
    // Seal first, so a seal failure leaves the existing key file untouched.
    let sealed = seal(&key).map_err(std::io::Error::other)?;
    if let Some(err) = unseal_error {
        // Unusable key file (different user, profile change, corruption, or a
        // persistent DPAPI error). Keep it so old clips stay recoverable.
        let backup = set_aside_key_file(&key_path)?;
        eprintln!(
            "clipster: could not unseal {} ({err}); kept it as {} and created a new key. \
             Clips saved with the old key are unreadable until that file is restored as {KEY_FILE}.",
            key_path.display(),
            backup.display()
        );
    }
    write_new_file(&key_path, &sealed)?;
    Ok(key)
}

/// Rename an unusable key file to a unique `<name>.unreadable-<unix-secs>[-n]`
/// sibling and return the new path. Fails (without touching the file) if no
/// free name is found or the rename fails.
fn set_aside_key_file(key_path: &Path) -> std::io::Result<std::path::PathBuf> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    for n in 0..1000u32 {
        let name = if n == 0 {
            format!("{KEY_FILE}.unreadable-{secs}")
        } else {
            format!("{KEY_FILE}.unreadable-{secs}-{n}")
        };
        let backup = key_path.with_file_name(name);
        if backup.exists() {
            continue;
        }
        std::fs::rename(key_path, &backup)?;
        return Ok(backup);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("no free backup name for {}", key_path.display()),
    ))
}

/// Write `data` to a file that must not exist yet. Never truncates an existing
/// file; a partial file left by a failed write is removed.
fn write_new_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let result = file.write_all(data).and_then(|()| file.sync_all());
    if result.is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
    result
}

// --- Windows DPAPI wrappers -------------------------------------------------

use windows::core::PCWSTR;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

/// Seal bytes with DPAPI under the current user's credentials.
fn dpapi_protect(data: &[u8]) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
        Ok(take_and_free(output))
    }
}

/// Unseal bytes previously protected with [`dpapi_protect`].
fn dpapi_unprotect(data: &[u8]) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
        Ok(take_and_free(output))
    }
}

/// Copy a DPAPI output blob into an owned `Vec` and free the OS-allocated buffer.
unsafe fn take_and_free(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
    let out = if blob.pbData.is_null() {
        Vec::new()
    } else {
        std::slice::from_raw_parts(blob.pbData, blob.cbData as usize).to_vec()
    };
    if !blob.pbData.is_null() {
        let _ = LocalFree(HLOCAL(blob.pbData as *mut core::ffi::c_void));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_text_and_bytes() {
        let cipher = Cipher::new(&[7u8; 32]);
        let blob = cipher.encrypt_str("super secret token");
        assert_ne!(&blob[..4], b"sup"); // not stored as plaintext
        assert_eq!(cipher.decrypt_to_string(&blob), "super secret token");

        let bytes = vec![0u8, 1, 2, 250, 99];
        assert_eq!(cipher.decrypt(&cipher.encrypt(&bytes)), bytes);
    }

    #[test]
    fn legacy_plaintext_passes_through() {
        let cipher = Cipher::new(&[1u8; 32]);
        // Bytes without the MAGIC prefix are returned unchanged.
        assert_eq!(cipher.decrypt_to_string(b"old plaintext"), "old plaintext");
    }

    #[test]
    fn wrong_key_does_not_panic() {
        let a = Cipher::new(&[1u8; 32]);
        let b = Cipher::new(&[2u8; 32]);
        let blob = a.encrypt_str("hello");
        // Authentication fails under the wrong key; we get the raw blob back,
        // never a panic.
        let _ = b.decrypt(&blob);
    }

    #[test]
    fn dpapi_seal_roundtrips() {
        let secret = [42u8; 32];
        let sealed = dpapi_protect(&secret).expect("dpapi protect");
        assert_ne!(sealed.as_slice(), &secret); // actually sealed
        let opened = dpapi_unprotect(&sealed).expect("dpapi unprotect");
        assert_eq!(opened, secret);
    }

    fn backups(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("clipster.key.unreadable-")
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn real_dpapi_key_persists_across_loads() {
        let dir = tempfile::tempdir().unwrap();
        let a = load_or_create_key(dir.path()).unwrap();
        let b = load_or_create_key(dir.path()).unwrap();
        assert_eq!(a, b);
        assert!(backups(dir.path()).is_empty());
    }

    #[test]
    fn failed_unseal_keeps_old_key_file() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join(KEY_FILE);
        let old_sealed = b"old sealed key blob".to_vec();
        std::fs::write(&key_path, &old_sealed).unwrap();

        let key = load_or_create_key_with(
            dir.path(),
            |_| Err("simulated DPAPI failure".into()),
            |k| Ok(k.to_vec()),
        )
        .unwrap();

        // Old sealed key survives byte-for-byte under a backup name.
        let saved = backups(dir.path());
        assert_eq!(saved.len(), 1);
        assert_eq!(std::fs::read(&saved[0]).unwrap(), old_sealed);
        // A new key was written to the normal location.
        assert_eq!(std::fs::read(&key_path).unwrap(), key.to_vec());
    }

    #[test]
    fn wrong_size_key_is_set_aside_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join(KEY_FILE);
        std::fs::write(&key_path, [5u8; 16]).unwrap();

        load_or_create_key_with(dir.path(), |s| Ok(s.to_vec()), |k| Ok(k.to_vec())).unwrap();

        let saved = backups(dir.path());
        assert_eq!(saved.len(), 1);
        assert_eq!(std::fs::read(&saved[0]).unwrap(), vec![5u8; 16]);
    }

    #[test]
    fn transient_unseal_failure_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join(KEY_FILE);
        std::fs::write(&key_path, [9u8; 32]).unwrap();
        let calls = std::cell::Cell::new(0);

        let key = load_or_create_key_with(
            dir.path(),
            |s| {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    Err("transient".into())
                } else {
                    Ok(s.to_vec())
                }
            },
            |_| panic!("must not mint a new key"),
        )
        .unwrap();

        assert_eq!(key, [9u8; 32]);
        assert_eq!(calls.get(), 2);
        assert!(backups(dir.path()).is_empty());
        assert_eq!(std::fs::read(&key_path).unwrap(), vec![9u8; 32]);
    }

    #[test]
    fn repeated_failures_keep_every_old_key() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join(KEY_FILE);
        std::fs::write(&key_path, b"first").unwrap();
        let fail = |_: &[u8]| -> Result<Vec<u8>, String> { Err("nope".into()) };
        let seal = |k: &[u8]| -> Result<Vec<u8>, String> { Ok(k.to_vec()) };

        load_or_create_key_with(dir.path(), fail, seal).unwrap();
        let first_new = std::fs::read(&key_path).unwrap();
        load_or_create_key_with(dir.path(), fail, seal).unwrap();

        let contents: Vec<Vec<u8>> = backups(dir.path())
            .iter()
            .map(|p| std::fs::read(p).unwrap())
            .collect();
        assert_eq!(contents.len(), 2);
        assert!(contents.contains(&b"first".to_vec()));
        assert!(contents.contains(&first_new));
    }

    #[test]
    fn seal_failure_leaves_existing_key_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join(KEY_FILE);
        std::fs::write(&key_path, b"old").unwrap();

        let err =
            load_or_create_key_with(dir.path(), |_| Err("unseal".into()), |_| Err("seal".into()));

        assert!(err.is_err());
        assert_eq!(std::fs::read(&key_path).unwrap(), b"old");
        assert!(backups(dir.path()).is_empty());
    }

    #[test]
    fn write_new_file_never_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"keep").unwrap();
        assert!(write_new_file(&path, b"clobber").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"keep");
    }
}
