//! Local integrity check for theme files.
//!
//! Theames keeps the SHA-256 of every `.theame` the user has trusted in a store of its own
//! (`trust.dat` in the Theames data folder, apart from the themes folder). The store is encrypted
//! and authenticated with AES-256-GCM, so it can't be read or changed without the key, and the key
//! lives in the OS key store: the macOS Keychain (readable without a prompt only by Theames' own
//! signed app) or, on Windows, a DPAPI-protected file (tied to the user's Windows login).
//!
//! Every theme file is checked against the store each time it is loaded (`Theame::open`). A file
//! that isn't in the store, or that changed since it was trusted, is never applied. Files get
//! trusted when:
//! - Theames installs them from an update the user approved (already checked against the hashes
//!   server), or
//! - the user approves them in a native Theames dialog (not something a script in Teams can click).
//!
//! First run with no key and no store (a new install, or an upgrade from 1.x): the themes already
//! installed are trusted once. A store that is missing or unreadable while its key still exists is
//! treated as tampering: nothing is trusted until the user approves it again.

use aes_gcm::aead::{Aead, KeyInit, OsRng, Payload};
use aes_gcm::{AeadCore, Aes256Gcm, Key, Nonce};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const STORE_FILE: &str = "trust.dat";
const AAD: &[u8] = b"theames-trust-v1";

/// How a theme file compares with the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Matches the hash the user trusted.
    Trusted,
    /// Never trusted (e.g. dropped into the themes folder).
    New,
    /// Different from the version that was trusted.
    Changed,
}

#[derive(Default, Serialize, Deserialize)]
struct Contents {
    /// theme file name -> lowercase hex SHA-256
    hashes: BTreeMap<String, String>,
    /// Theames' private P-256 key for the extension channel (base64, 32 bytes). See `channel`.
    #[serde(default)]
    channel_key: Option<String>,
    /// The paired extension's public key (base64 SEC1, uncompressed).
    #[serde(default)]
    ext_pub: Option<String>,
}

struct Store {
    path: PathBuf,
    key: Key<Aes256Gcm>,
    contents: Contents,
}

static STORE: OnceLock<Mutex<Store>> = OnceLock::new();

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// Load (or create) the store. Called once at start, before any theme is opened.
pub fn init(base_dir: &Path, themes_dir: &Path) -> Result<()> {
    let path = base_dir.join(STORE_FILE);
    let account = key_account(base_dir);
    let existing_key = keystore::load(base_dir, &account)?;
    let have_store = path.exists();
    let (key, contents) = match (existing_key, have_store) {
        (Some(key), true) => {
            let key = *Key::<Aes256Gcm>::from_slice(&key);
            match decrypt(&key, &std::fs::read(&path)?) {
                Ok(c) => (key, c),
                Err(e) => {
                    eprintln!("[theames] SECURITY: the theme trust store can't be read ({e}); every theme needs approving again");
                    (key, Contents::default())
                }
            }
        }
        (Some(key), false) => {
            eprintln!("[theames] SECURITY: the theme trust store is missing but its key exists; every theme needs approving again");
            (*Key::<Aes256Gcm>::from_slice(&key), Contents::default())
        }
        (None, has) => {
            if has {
                eprintln!("[theames] SECURITY: the theme trust store's key is gone; every theme needs approving again");
            }
            let key = Aes256Gcm::generate_key(OsRng);
            keystore::save(base_dir, &account, key.as_slice())?;
            let mut contents = Contents::default();
            if !has {
                // a new install or an upgrade from 1.x: trust what's installed now, once
                for file in crate::theame::list(themes_dir) {
                    if let Ok(data) = std::fs::read(themes_dir.join(&file)) {
                        contents.hashes.insert(file, sha256_hex(&data));
                    }
                }
                println!("[theames] trust store created; trusted the {} installed theme(s)", contents.hashes.len());
            }
            (key, contents)
        }
    };
    let store = Store { path, key, contents };
    store.save()?;
    STORE.set(Mutex::new(store)).map_err(|_| anyhow!("trust store already loaded"))?;
    Ok(())
}

fn with<T>(f: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
    let m = STORE.get().ok_or_else(|| anyhow!("the theme trust store isn't loaded"))?;
    let mut s = m.lock().map_err(|_| anyhow!("trust store lock poisoned"))?;
    f(&mut s)
}

/// Compare a theme file's bytes with the store.
pub fn state(file: &str, data: &[u8]) -> Result<State> {
    with(|s| {
        Ok(match s.contents.hashes.get(file) {
            Some(h) if *h == sha256_hex(data) => State::Trusted,
            Some(_) => State::Changed,
            None => State::New,
        })
    })
}

/// Fail unless `data` is the trusted version of `file`.
pub fn verify(file: &str, data: &[u8]) -> Result<()> {
    match state(file, data)? {
        State::Trusted => Ok(()),
        State::New => bail!("{file} isn't trusted yet (approve it in the Theames panel)"),
        State::Changed => bail!("{file} changed since it was trusted; not loading it"),
    }
}

/// Trust this exact content of `file` (by hash).
pub fn trust(file: &str, sha256: &str) -> Result<()> {
    with(|s| {
        s.contents.hashes.insert(file.to_string(), sha256.to_ascii_lowercase());
        s.save()
    })
}

/// Stop trusting `file` (it was removed or replaced by another theme).
pub fn forget(file: &str) -> Result<()> {
    with(|s| {
        if s.contents.hashes.remove(file).is_some() {
            s.save()?;
        }
        Ok(())
    })
}

/// Theames' private key for the extension channel, made (and kept in this store) on first use.
pub fn channel_key() -> Result<[u8; 32]> {
    use base64::Engine as _;
    let b = base64::engine::general_purpose::STANDARD;
    with(|s| {
        if let Some(k) = s.contents.channel_key.as_deref().and_then(|k| b.decode(k).ok()).filter(|k| k.len() == 32) {
            return Ok(k.try_into().unwrap());
        }
        let key = p256::SecretKey::random(&mut OsRng);
        let bytes: [u8; 32] = key.to_bytes().into();
        s.contents.channel_key = Some(b.encode(bytes));
        s.contents.ext_pub = None; // a new key means pairing again
        s.save()?;
        Ok(bytes)
    })
}

/// The paired extension's public key, if one has paired.
pub fn ext_pub() -> Option<Vec<u8>> {
    use base64::Engine as _;
    with(|s| Ok(s.contents.ext_pub.as_deref().and_then(|k| base64::engine::general_purpose::STANDARD.decode(k).ok()))).ok().flatten()
}

pub fn set_ext_pub(key: &[u8]) -> Result<()> {
    use base64::Engine as _;
    with(|s| {
        s.contents.ext_pub = Some(base64::engine::general_purpose::STANDARD.encode(key));
        s.save()
    })
}

/// Uninstall: delete the store and its key.
pub fn remove_all(base_dir: &Path) {
    let _ = std::fs::remove_file(base_dir.join(STORE_FILE));
    keystore::delete(base_dir, &key_account(base_dir));
}

impl Store {
    fn save(&self) -> Result<()> {
        let plain = serde_json::to_vec(&self.contents)?;
        let cipher = Aes256Gcm::new(&self.key);
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let mut out = nonce.to_vec();
        out.extend(cipher.encrypt(&nonce, Payload { msg: &plain, aad: AAD }).map_err(|_| anyhow!("encrypting the trust store"))?);
        let tmp = self.path.with_extension("dat.tmp");
        std::fs::write(&tmp, &out)?;
        std::fs::rename(&tmp, &self.path).context("saving the trust store")?;
        Ok(())
    }
}

fn decrypt(key: &Key<Aes256Gcm>, data: &[u8]) -> Result<Contents> {
    if data.len() < 12 + 16 {
        bail!("too short");
    }
    let (nonce, body) = data.split_at(12);
    let plain = Aes256Gcm::new(key)
        .decrypt(Nonce::from_slice(nonce), Payload { msg: body, aad: AAD })
        .map_err(|_| anyhow!("it was changed or isn't Theames'"))?;
    Ok(serde_json::from_slice(&plain)?)
}

/// One key per Theames data folder (the real one, or a THEAMES_HOME used for testing).
fn key_account(base_dir: &Path) -> String {
    if std::env::var_os("THEAMES_HOME").is_none() {
        return "theme-trust-key".into();
    }
    format!("theme-trust-key-{}", &sha256_hex(base_dir.to_string_lossy().as_bytes())[..12])
}

#[cfg(target_os = "macos")]
mod keystore {
    use anyhow::Result;
    use security_framework::passwords::{delete_generic_password, get_generic_password, set_generic_password};
    use std::path::Path;
    const SERVICE: &str = "Theames";
    const NOT_FOUND: i32 = -25300; // errSecItemNotFound

    pub fn load(_base: &Path, account: &str) -> Result<Option<Vec<u8>>> {
        match get_generic_password(SERVICE, account) {
            Ok(k) if k.len() == 32 => Ok(Some(k)),
            Ok(_) => Ok(None),
            Err(e) if e.code() == NOT_FOUND => Ok(None),
            Err(e) => Err(anyhow::anyhow!("reading the trust key from the Keychain: {e}")),
        }
    }
    pub fn save(_base: &Path, account: &str, key: &[u8]) -> Result<()> {
        set_generic_password(SERVICE, account, key).map_err(|e| anyhow::anyhow!("saving the trust key to the Keychain: {e}"))
    }
    pub fn delete(_base: &Path, account: &str) {
        let _ = delete_generic_password(SERVICE, account);
    }
}

#[cfg(windows)]
mod keystore {
    use anyhow::{bail, Result};
    use std::path::Path;

    #[repr(C)]
    struct Blob {
        len: u32,
        data: *mut u8,
    }
    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(input: *const Blob, desc: *const u16, entropy: *const Blob, reserved: *mut std::ffi::c_void, prompt: *mut std::ffi::c_void, flags: u32, out: *mut Blob) -> i32;
        fn CryptUnprotectData(input: *const Blob, desc: *mut *mut u16, entropy: *const Blob, reserved: *mut std::ffi::c_void, prompt: *mut std::ffi::c_void, flags: u32, out: *mut Blob) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    const UI_FORBIDDEN: u32 = 0x1;
    const ENTROPY: &[u8] = b"theames-trust-key";

    fn file(base: &Path, account: &str) -> std::path::PathBuf {
        base.join(format!("{account}.bin"))
    }
    fn run(data: &[u8], protect: bool) -> Result<Vec<u8>> {
        let input = Blob { len: data.len() as u32, data: data.as_ptr() as *mut u8 };
        let entropy = Blob { len: ENTROPY.len() as u32, data: ENTROPY.as_ptr() as *mut u8 };
        let mut out = Blob { len: 0, data: std::ptr::null_mut() };
        // SAFETY: valid input blobs for the call; the output buffer is copied, then freed with LocalFree.
        let ok = unsafe {
            if protect {
                CryptProtectData(&input, std::ptr::null(), &entropy, std::ptr::null_mut(), std::ptr::null_mut(), UI_FORBIDDEN, &mut out)
            } else {
                CryptUnprotectData(&input, std::ptr::null_mut(), &entropy, std::ptr::null_mut(), std::ptr::null_mut(), UI_FORBIDDEN, &mut out)
            }
        };
        if ok == 0 || out.data.is_null() {
            bail!("DPAPI {} failed", if protect { "protect" } else { "unprotect" });
        }
        let v = unsafe { std::slice::from_raw_parts(out.data, out.len as usize).to_vec() };
        unsafe { LocalFree(out.data as *mut std::ffi::c_void) };
        Ok(v)
    }
    pub fn load(base: &Path, account: &str) -> Result<Option<Vec<u8>>> {
        let Ok(sealed) = std::fs::read(file(base, account)) else { return Ok(None) };
        match run(&sealed, false) {
            Ok(k) if k.len() == 32 => Ok(Some(k)),
            _ => Ok(None),
        }
    }
    pub fn save(base: &Path, account: &str, key: &[u8]) -> Result<()> {
        std::fs::create_dir_all(base)?;
        std::fs::write(file(base, account), run(key, true)?)?;
        Ok(())
    }
    pub fn delete(base: &Path, account: &str) {
        let _ = std::fs::remove_file(file(base, account));
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod keystore {
    // Development builds elsewhere: a plain key file (no OS key store).
    use anyhow::Result;
    use std::path::Path;
    fn file(base: &Path, account: &str) -> std::path::PathBuf {
        base.join(format!("{account}.bin"))
    }
    pub fn load(base: &Path, account: &str) -> Result<Option<Vec<u8>>> {
        Ok(std::fs::read(file(base, account)).ok().filter(|k| k.len() == 32))
    }
    pub fn save(base: &Path, account: &str, key: &[u8]) -> Result<()> {
        std::fs::create_dir_all(base)?;
        Ok(std::fs::write(file(base, account), key)?)
    }
    pub fn delete(base: &Path, account: &str) {
        let _ = std::fs::remove_file(file(base, account));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn store_roundtrip_and_tamper() {
        let key = Aes256Gcm::generate_key(OsRng);
        let dir = std::env::temp_dir().join(format!("theames-trust-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut contents = Contents::default();
        contents.hashes.insert("A.theame".into(), "ab".repeat(32));
        let s = Store { path: dir.join(STORE_FILE), key, contents };
        s.save().unwrap();
        let raw = std::fs::read(dir.join(STORE_FILE)).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("A.theame"), "store is encrypted");
        assert_eq!(decrypt(&key, &raw).unwrap().hashes["A.theame"], "ab".repeat(32));
        let mut bad = raw.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(decrypt(&key, &bad).is_err(), "a changed byte is detected");
        let other = Aes256Gcm::generate_key(OsRng);
        assert!(decrypt(&other, &raw).is_err(), "another key can't read it");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
