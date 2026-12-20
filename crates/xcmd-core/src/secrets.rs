//! Saved passwords of portable xcmd: in its folder (`data/secrets/`),
//! encrypted with a key that xcmd derives from a master password, which it
//! alone asks for. Plugins get the key from xcmd when they need it
//! (`unlock`); they never see the master password.
//!
//! * `key.json`: the Argon2id salt and costs, and a value encrypted with
//!   the key (to tell a wrong master password); or that passwords aren't
//!   saved here (`"saving":false`).
//! * `<package>/<hash>.bin`: one saved password, XChaCha20-Poly1305 with a
//!   fresh nonce, bound to its package and file name. `<hash>` is the
//!   SHA-256 of what the plugin calls it (`xcmd.sftp` / `user@host:22`), so
//!   the files don't tell which hosts there are. One file each: forgetting a password needs
//!   no key, and finding none needs no master password.
//!
//! Used when [`SECRETS_VAR`] is `file` (xcmd sets it in portable mode);
//! otherwise plugins use the system's keyring.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use sha2::{Digest, Sha256};
use xcmd_protocol::json::{self, Json};
use zeroize::Zeroizing;

/// `file`: saved passwords are kept here, not in the system's keyring.
pub const SECRETS_VAR: &str = "XCMD_SECRETS";

/// The key of the saved passwords.
pub type Key = Zeroizing<[u8; 32]>;

const KEY_FILE: &str = "key.json";
const MAGIC: &[u8; 4] = b"XCS1";
/// What `key.json` holds encrypted, to tell the right key.
const CHECK: &[u8] = b"xcmd saved passwords";
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// The folder of the saved passwords, when they are kept in files: the
/// settings folder's `secrets/`.
pub fn store_dir() -> Option<PathBuf> {
    if std::env::var_os(SECRETS_VAR).is_none_or(|v| v != "file") {
        return None;
    }
    Some(crate::config::config_file()?.parent()?.join("secrets"))
}

/// The package and name a plugin's password goes by here, from the
/// keyring's service and account it uses otherwise (`xcmd.sftp`,
/// `user@host:22`): the package is the service's part after `xcmd.`.
pub fn entry_name(service: &str, account: &str) -> (String, String) {
    let package = service.strip_prefix("xcmd.").unwrap_or(service).split('.').next().unwrap_or(service).to_owned();
    (package, format!("{service}\n{account}"))
}

/// The key as `unlock_answer` carries it.
pub fn encode_key(key: &Key) -> String {
    B64.encode(key.as_ref())
}

pub fn decode_key(text: &str) -> Option<Key> {
    let bytes = Zeroizing::new(B64.decode(text).ok()?);
    let key: [u8; 32] = bytes.as_slice().try_into().ok()?;
    Some(Zeroizing::new(key))
}

/// Whether passwords are saved here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Not decided yet: the first save asks for a master password.
    Unset,
    /// The user chose not to save passwords.
    Off,
    /// Saved under a master password.
    On,
}

pub fn state(dir: &Path) -> State {
    match fs::read_to_string(dir.join(KEY_FILE)).ok().and_then(|t| json::parse(&t).ok()) {
        None => State::Unset,
        Some(j) if j.get("saving").and_then(Json::as_bool) == Some(false) => State::Off,
        Some(_) => State::On,
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

/// The key of `password` with `salt` and the given Argon2id costs.
fn derive(password: &str, salt: &[u8], m: u32, t: u32, p: u32) -> io::Result<Key> {
    let params = Params::new(m, t, p, Some(32)).map_err(|_| invalid("Invalid key settings"))?;
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, key.as_mut())
        .map_err(|_| invalid("Cannot derive the key"))?;
    Ok(key)
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes)
}

/// `plain` encrypted with `key`, bound to `context`: nonce, then ciphertext.
fn seal(key: &Key, context: &[u8], plain: &[u8]) -> io::Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| invalid("Invalid key"))?;
    let nonce = random::<24>()?;
    let sealed = cipher
        .encrypt(&XNonce::from(nonce), Payload { msg: plain, aad: context })
        .map_err(|_| invalid("Cannot encrypt"))?;
    let mut out = Vec::with_capacity(MAGIC.len() + nonce.len() + sealed.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// What [`seal`] made, decrypted; an error for another key or context.
fn open(key: &Key, context: &[u8], sealed: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
    let rest = sealed.strip_prefix(MAGIC.as_slice()).ok_or_else(|| invalid("Not a saved password"))?;
    if rest.len() < 24 {
        return Err(invalid("Not a saved password"));
    }
    let (nonce, ciphertext) = rest.split_at(24);
    let nonce: [u8; 24] = nonce.try_into().map_err(|_| invalid("Not a saved password"))?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref()).map_err(|_| invalid("Invalid key"))?;
    cipher
        .decrypt(&XNonce::from(nonce), Payload { msg: ciphertext, aad: context })
        .map(Zeroizing::new)
        .map_err(|_| invalid("The saved password can't be read with this key"))
}

/// Writes `bytes` to `path` through a new file renamed over it.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| invalid("No folder"))?;
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    io::Write::write_all(&mut temp, bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map(|_| ()).map_err(|e| e.error)
}

fn key_json(salt: &[u8], m: u32, t: u32, p: u32, check: &[u8]) -> String {
    let mut text = String::new();
    Json::Obj(vec![
        ("kdf".into(), Json::Str("argon2id".into())),
        ("m".into(), Json::Int(m.into())),
        ("t".into(), Json::Int(t.into())),
        ("p".into(), Json::Int(p.into())),
        ("salt".into(), Json::Str(B64.encode(salt))),
        ("check".into(), Json::Str(B64.encode(check))),
    ])
    .write_to(&mut text);
    text
}

/// A new master password: a new salt and key (what was saved under another
/// key can't be read with it).
fn new_key_file(password: &str) -> io::Result<(Key, String)> {
    if password.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Type a master password"));
    }
    let (m, t, p) = (Params::DEFAULT_M_COST, Params::DEFAULT_T_COST, Params::DEFAULT_P_COST);
    let salt = random::<16>()?;
    let key = derive(password, &salt, m, t, p)?;
    let check = seal(&key, KEY_FILE.as_bytes(), CHECK)?;
    Ok((key, key_json(&salt, m, t, p, &check)))
}

/// Saves passwords under master `password` from now on (the first save).
pub fn create(dir: &Path, password: &str) -> io::Result<Key> {
    if state(dir) == State::On {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "A master password is set already"));
    }
    let (key, text) = new_key_file(password)?;
    replace(&dir.join(KEY_FILE), text.as_bytes())?;
    Ok(key)
}

/// Passwords aren't saved here (asked once, at the first save).
pub fn turn_off(dir: &Path) -> io::Result<()> {
    replace(&dir.join(KEY_FILE), br#"{"saving":false}"#)
}

/// The key of master `password`; an error for a wrong one.
pub fn unlock(dir: &Path, password: &str) -> io::Result<Key> {
    let text = fs::read_to_string(dir.join(KEY_FILE))?;
    let j = json::parse(&text).map_err(|_| invalid("Invalid key.json"))?;
    let cost = |k: &str| j.get(k).and_then(Json::as_u64).and_then(|n| u32::try_from(n).ok()).ok_or_else(|| invalid("Invalid key.json"));
    let bytes = |k: &str| j.get(k).and_then(Json::as_str).and_then(|s| B64.decode(s).ok()).ok_or_else(|| invalid("Invalid key.json"));
    if j.get("kdf").and_then(Json::as_str) != Some("argon2id") {
        return Err(invalid("Unknown key derivation in key.json"));
    }
    let key = derive(password, &bytes("salt")?, cost("m")?, cost("t")?, cost("p")?)?;
    match open(&key, KEY_FILE.as_bytes(), &bytes("check")?) {
        Ok(check) if check.as_slice() == CHECK => Ok(key),
        _ => Err(io::Error::new(io::ErrorKind::PermissionDenied, "Wrong master password")),
    }
}

/// The file of saved password `name` (as the plugin calls it).
fn entry_file(dir: &Path, package: &str, name: &str) -> io::Result<PathBuf> {
    if !xcmd_protocol::manifest::valid_id(package) {
        return Err(invalid("Invalid package id"));
    }
    let hash = format!("{:x}", Sha256::digest(name.as_bytes()));
    Ok(dir.join(package).join(format!("{hash}.bin")))
}

/// What a saved password is bound to: its package and its file's name, so
/// that it can't be passed off as another.
fn context(package: &str, file: &Path) -> Vec<u8> {
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    format!("{package}\n{stem}").into_bytes()
}

/// Is there a saved password `name` of `package`? (No key needed.)
pub fn has(dir: &Path, package: &str, name: &str) -> bool {
    entry_file(dir, package, name).is_ok_and(|f| f.is_file())
}

pub fn get(dir: &Path, key: &Key, package: &str, name: &str) -> io::Result<Option<Zeroizing<String>>> {
    let file = entry_file(dir, package, name)?;
    let sealed = match fs::read(&file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let plain = open(key, &context(package, &file), &sealed)?;
    let text = String::from_utf8(plain.to_vec()).map_err(|_| invalid("The saved password isn't text"))?;
    Ok(Some(Zeroizing::new(text)))
}

pub fn set(dir: &Path, key: &Key, package: &str, name: &str, secret: &str) -> io::Result<()> {
    let file = entry_file(dir, package, name)?;
    replace(&file, &seal(key, &context(package, &file), secret.as_bytes())?)
}

/// Forgets saved password `name` of `package` (no key needed).
pub fn delete(dir: &Path, package: &str, name: &str) -> io::Result<()> {
    match fs::remove_file(entry_file(dir, package, name)?) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Every saved password's file, by package.
fn entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(packages) = fs::read_dir(dir) else { return Vec::new() };
    packages
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
        .flat_map(|(package, folder)| {
            fs::read_dir(folder).into_iter().flatten().flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "bin"))
                .map(move |p| (package.clone(), p))
        })
        .collect()
}

/// A new master password for the passwords saved under `key`: each is
/// encrypted with the new key, then the new key's file replaces the old.
/// The names are hashes, so each password is re-sealed with the context
/// read from it (its own, checked by the old key).
pub fn change(dir: &Path, key: &Key, new_password: &str) -> io::Result<Key> {
    // The old key must be right before anything changes.
    let text = fs::read_to_string(dir.join(KEY_FILE))?;
    let j = json::parse(&text).map_err(|_| invalid("Invalid key.json"))?;
    let check = j.get("check").and_then(Json::as_str).and_then(|s| B64.decode(s).ok()).ok_or_else(|| invalid("Invalid key.json"))?;
    if open(key, KEY_FILE.as_bytes(), &check)?.as_slice() != CHECK {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Wrong master password"));
    }
    let (new_key, new_text) = new_key_file(new_password)?;
    let mut sealed = Vec::new();
    for (package, file) in entries(dir) {
        let plain = open(key, &context(&package, &file), &fs::read(&file)?)?;
        sealed.push((file.clone(), seal(&new_key, &context(&package, &file), &plain)?));
    }
    for (file, bytes) in sealed {
        replace(&file, &bytes)?;
    }
    replace(&dir.join(KEY_FILE), new_text.as_bytes())?;
    Ok(new_key)
}

/// Forgets every saved password, and the master password.
pub fn forget(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_are_saved_under_a_master_password() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("secrets");
        assert_eq!(state(&dir), State::Unset);
        assert!(!has(&dir, "sftp", "xcmd.sftp\nme@host:22"), "none: no key needed to say so");
        let key = create(&dir, "correct horse").unwrap();
        assert_eq!(state(&dir), State::On);
        assert!(create(&dir, "again").is_err(), "one master password");
        set(&dir, &key, "sftp", "xcmd.sftp\nme@host:22", "s3cret").unwrap();
        assert!(has(&dir, "sftp", "xcmd.sftp\nme@host:22"));
        assert_eq!(get(&dir, &key, "sftp", "xcmd.sftp\nme@host:22").unwrap().as_deref().map(String::as_str), Some("s3cret"));
        assert_eq!(get(&dir, &key, "sftp", "other").unwrap(), None);

        // Nothing in the files tells the host or the password.
        let files: Vec<_> = entries(&dir);
        assert_eq!(files.len(), 1);
        let bytes = fs::read(&files[0].1).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("s3cret") && !files[0].1.to_string_lossy().contains("host"));

        // The right master password unlocks; another doesn't.
        assert_eq!(*unlock(&dir, "correct horse").unwrap(), *key);
        assert_eq!(unlock(&dir, "wrong").unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        // A file moved to another name, or another package, can't be read.
        let moved = entry_file(&dir, "sftp", "xcmd.sftp\nyou@host:22").unwrap();
        fs::copy(&files[0].1, &moved).unwrap();
        assert!(get(&dir, &key, "sftp", "xcmd.sftp\nyou@host:22").is_err());
        delete(&dir, "sftp", "xcmd.sftp\nyou@host:22").unwrap();

        // A new master password: saved passwords read with the new key only.
        let new_key = change(&dir, &key, "battery staple").unwrap();
        assert_eq!(get(&dir, &new_key, "sftp", "xcmd.sftp\nme@host:22").unwrap().as_deref().map(String::as_str), Some("s3cret"));
        assert!(get(&dir, &key, "sftp", "xcmd.sftp\nme@host:22").is_err());
        assert!(unlock(&dir, "correct horse").is_err());
        assert!(change(&dir, &key, "x").is_err(), "the old key is wrong now");

        // Forgetting one needs no key; forgetting all, nothing.
        delete(&dir, "sftp", "xcmd.sftp\nme@host:22").unwrap();
        assert!(!has(&dir, "sftp", "xcmd.sftp\nme@host:22"));
        forget(&dir).unwrap();
        assert_eq!(state(&dir), State::Unset);
        assert!(get(&dir, &key, "../x", "n").is_err(), "a package id only");
    }

    #[test]
    fn plugins_names_and_keys() {
        assert_eq!(entry_name("xcmd.sftp.key", "SHA256:abc"), ("sftp".to_owned(), "xcmd.sftp.key\nSHA256:abc".to_owned()));
        assert_eq!(entry_name("xcmd.mssql", "sa@db").0, "mssql");
        let key = Zeroizing::new([7u8; 32]);
        assert_eq!(*decode_key(&encode_key(&key)).unwrap(), *key);
        assert!(decode_key("c2hvcnQ=").is_none(), "32 bytes only");
    }

    #[test]
    fn saving_can_be_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        turn_off(dir.path()).unwrap();
        assert_eq!(state(dir.path()), State::Off);
        create(dir.path(), "pw").unwrap();
        assert_eq!(state(dir.path()), State::On, "turned on again later");
        let empty = tempfile::tempdir().unwrap();
        assert!(create(empty.path(), "").is_err(), "an empty master password isn't one");
    }
}
