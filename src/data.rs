use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::settings::BrowserSettings;

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct PersistedData {
    pub settings: Option<BrowserSettings>,
    pub history: Vec<HistoryEntry>,
    /// Session restore: tabs open at save time (title + URL) and the
    /// index of the active one. Used by "Reload browser" so a restart
    /// brings the exact window back.
    #[serde(default)]
    pub tabs: Vec<SessionTab>,
    #[serde(default)]
    pub active_tab: usize,
    /// Hex-encoded encrypted history (profile cipher, see below). When
    /// `profile_password` is set, the plain `history` field is written
    /// empty and only this blob carries the real entries.
    #[serde(default)]
    pub history_enc: String,
    #[serde(default)]
    pub profile_password: bool,
    /// User bookmarks (tab context menu → "Bookmark Tab"), shown in the
    /// address-bar suggestions alongside the starter shortcuts.
    #[serde(default)]
    pub bookmarks: Vec<BookmarkEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct BookmarkEntry {
    pub title: String,
    pub url: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SessionTab {
    pub title: String,
    pub url: String,
    /// Pinned state survives a session restore like title/url do.
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub ts: String,
}

pub(crate) fn data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA").map(PathBuf::from).map(|p| p.join("VoidBrowser"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from).map(|p| p.join(".voidbrowser"))
    }
}

pub fn load_data() -> PersistedData {
    let Some(dir) = data_dir() else { return PersistedData::default(); };
    let path = dir.join("data.json");
    let Ok(s) = fs::read_to_string(path) else { return PersistedData::default(); };
    // Whole-file encoding (see save_data): a leading '{' means a legacy
    // plain-JSON file from before encoding was introduced; anything else
    // is the hex blob, decoded transparently.
    let json_text: String = if s.trim_start().starts_with('{') {
        s.clone()
    } else {
        match decode_cfg_file(s.trim()) {
            Some(text) => text,
            None => return PersistedData::default(),
        }
    };
    let mut data: PersistedData = serde_json::from_str(&json_text).unwrap_or_default();
    // Profile password was removed: a legacy locked blob can no longer be
    // unlocked (no password UI), and keeping the flag would silently
    // discard every NEW history entry on save (plain field written empty
    // while the flag is set). Migrate by dropping the undecryptable blob
    // so history accumulates normally again from now on.
    if data.profile_password && !data.history_enc.is_empty() {
        data.history.clear();
        data.profile_password = false;
        data.history_enc.clear();
        PROFILE_REMOVED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    data
}

static LAST_WRITTEN_HASH: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);

pub fn save_data(data: &PersistedData) {
    let Some(dir) = data_dir() else { return };
    let _ = fs::create_dir_all(&dir);
    // Compact JSON: the file is an encrypted hex blob anyway, so pretty
    // printing only inflated hashing/encoding/writing on every save.
    let Ok(json) = serde_json::to_string(data) else { return };
    // No system load: the app already debounces saves (300 ms after the
    // last change), and here we additionally skip the write entirely
    // when the serialized state is byte-identical to the last write.
    let hash = fnv1a64(json.as_bytes(), 0xcbf29ce484222325);
    {
        if let Ok(mut last) = LAST_WRITTEN_HASH.lock() {
            if *last == Some(hash) {
                return;
            }
            *last = Some(hash);
        }
    }
    // The whole file is coded into an unreadable blob ("myaso"): the
    // JSON is encrypted with the app's machine-bound key, so data.json
    // contains no readable settings/history/tabs at all.
    let encoded = encode_cfg_file(&json);
    let path = dir.join("data.json");
    // Atomic-ish write: temp file + rename, so a crash mid-save can
    // never leave a half-written config behind.
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, &encoded).is_ok() && fs::rename(&tmp, &path).is_ok() {
        return;
    }
    let _ = fs::write(&path, encoded);
}

// ---------- profile cipher (Void Browser's own encryption) ----------
// A small stream cipher built for this app: FNV-1a seeding + xorshift64*
// keystream, salted per save, with an FNV MAC over salt+ciphertext so a
// wrong password (or tampered file) is detected instead of silently
// producing garbage. It keeps casual snooping out of data.json; it is
// NOT a substitute for vetted crypto (AES/ChaCha) for sensitive secrets.

static PROFILE_PASSWORD: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
static PROFILE_REMOVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const ENC_MAGIC: &[u8; 8] = b"VOIDENC1";

fn fnv1a64(bytes: &[u8], mut hash: u64) -> u64 {
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

fn keystream(password: &str, salt: &[u8; 16], len: usize) -> Vec<u8> {
    let seed = splitmix(
        fnv1a64(password.as_bytes(), 0xcbf29ce484222325)
            ^ fnv1a64(salt, 0x84222325cbf29ce4),
    );
    let mut state = seed | 1;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let word = state
            .wrapping_mul(0x2545f4914f6cdd1d)
            .wrapping_add((out.len() as u64).wrapping_mul(0x9e3779b97f4a7c15));
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn random_salt() -> [u8; 16] {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x12345678);
    let addr = &PROFILE_PASSWORD as *const _ as usize as u64;
    let seed = nanos
        ^ ((std::process::id() as u64) << 32)
        ^ addr.rotate_left(17);
    let mut salt = [0u8; 16];
    for (i, b) in salt.iter_mut().enumerate() {
        *b = (splitmix(seed ^ (i as u64).wrapping_mul(0x9e3779b97f4a7c15)) >> 32) as u8;
    }
    salt
}

fn hex_encode(bytes: &[u8]) -> String {
    // Lookup-table encode: the old per-byte format! cost real time on
    // multi-MB blobs (e.g. an avatar data URL inside accounts.laccounts).
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = char::from(bytes[i]).to_digit(16)? as u8;
        let lo = char::from(bytes[i + 1]).to_digit(16)? as u8;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn mac_for(password: &str, salt: &[u8; 16], cipher: &[u8]) -> u64 {
    let mut h = fnv1a64(password.as_bytes(), 0xcbf29ce484222325);
    h = fnv1a64(salt, h);
    fnv1a64(cipher, h)
}

fn xor_bytes(data: &[u8], stream: &[u8]) -> Vec<u8> {
    data.iter().zip(stream.iter()).map(|(a, b)| a ^ b).collect()
}

#[allow(dead_code)] // Profile password UI removed; kept for legacy blob handling.
pub fn set_profile_password(password: String) {
    if let Ok(mut g) = PROFILE_PASSWORD.lock() {
        *g = Some(password);
    }
    PROFILE_REMOVED.store(false, std::sync::atomic::Ordering::Relaxed);
}

#[allow(dead_code)]
pub fn clear_profile_password() {
    if let Ok(mut g) = PROFILE_PASSWORD.lock() {
        *g = None;
    }
    PROFILE_REMOVED.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn profile_password_set() -> bool {
    PROFILE_PASSWORD.lock().map(|g| g.is_some()).unwrap_or(false)
}

/// Encrypts history with the currently set profile password.
/// Returns "" when no password is set.
pub fn encrypt_history(history: &[HistoryEntry]) -> String {
    let password = match PROFILE_PASSWORD.lock().ok().and_then(|g| g.clone()) {
        Some(pw) if !pw.is_empty() => pw,
        _ => return String::new(),
    };
    let Ok(json) = serde_json::to_string(history) else {
        return String::new();
    };
    let salt = random_salt();
    let cipher = xor_bytes(json.as_bytes(), &keystream(&password, &salt, json.len()));
    let mac = mac_for(&password, &salt, &cipher);
    let mut blob = Vec::with_capacity(8 + 16 + 8 + cipher.len());
    blob.extend_from_slice(ENC_MAGIC);
    blob.extend_from_slice(&salt);
    blob.extend_from_slice(&mac.to_le_bytes());
    blob.extend_from_slice(&cipher);
    hex_encode(&blob)
}

/// Tries to decrypt with `password`; on success also installs it as the
/// active profile password (so later saves stay encrypted).
#[allow(dead_code)]
pub fn unlock_profile(enc_hex: &str, password: &str) -> Option<Vec<HistoryEntry>> {
    let blob = hex_decode(enc_hex)?;
    if blob.len() < 32 || &blob[..8] != ENC_MAGIC {
        return None;
    }
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&blob[8..24]);
    let mac_stored = u64::from_le_bytes(blob[24..32].try_into().ok()?);
    let cipher = &blob[32..];
    if mac_for(password, &salt, cipher) != mac_stored {
        return None;
    }
    let plain = xor_bytes(cipher, &keystream(password, &salt, cipher.len()));
    let entries: Vec<HistoryEntry> = serde_json::from_slice(&plain).ok()?;
    set_profile_password(password.to_string());
    Some(entries)
}

/// (profile_password_flag, encrypted_history) for the next save: encrypts
/// when a password is active this session, preserves the on-disk blob
/// while locked (never overwrites it with the empty in-memory history),
/// and stays plain after the password was explicitly removed.
pub fn encrypted_history_for_save(history: &[HistoryEntry]) -> (bool, String) {
    if profile_password_set() {
        return (true, encrypt_history(history));
    }
    if PROFILE_REMOVED.load(std::sync::atomic::Ordering::Relaxed) {
        return (false, String::new());
    }
    let existing = load_data();
    if existing.profile_password {
        (true, existing.history_enc)
    } else {
        // Plain profile confirmed on disk: never re-read/decode the whole
        // data.json on later saves just to re-learn this. (Setting a
        // password later resets the flag — see set_profile_password.)
        PROFILE_REMOVED.store(true, std::sync::atomic::Ordering::Relaxed);
        (false, String::new())
    }
}

// ---------- whole-file encoding ----------
// data.json on disk is a single hex blob: MAGIC + salt + MAC + cipher of
// the entire JSON. The key is bound to this machine/user/profile path,
// so the file is unreadable meat at rest and useless when copied to
// another account. Legacy plain-JSON files still load (see load_data)
// and are converted on the next save.

const CFG_MAGIC: &[u8; 8] = b"VOIDCFG2";

fn cfg_app_key() -> String {
    let pc = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".to_string());
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string());
    let dir_text = data_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("VoidBrowser::cfg::v2::{pc}::{user}::{dir_text}")
}

fn encode_cfg_file(json: &str) -> String {
    let key = cfg_app_key();
    let salt = random_salt();
    let cipher = xor_bytes(json.as_bytes(), &keystream(&key, &salt, json.len()));
    let mac = mac_for(&key, &salt, &cipher);
    let mut blob = Vec::with_capacity(32 + cipher.len());
    blob.extend_from_slice(CFG_MAGIC);
    blob.extend_from_slice(&salt);
    blob.extend_from_slice(&mac.to_le_bytes());
    blob.extend_from_slice(&cipher);
    hex_encode(&blob)
}

fn decode_cfg_file(hex_text: &str) -> Option<String> {
    let blob = hex_decode(hex_text)?;
    if blob.len() < 32 || &blob[..8] != CFG_MAGIC {
        return None;
    }
    let key = cfg_app_key();
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&blob[8..24]);
    let mac_stored = u64::from_le_bytes(blob[24..32].try_into().ok()?);
    let cipher = &blob[32..];
    if mac_for(&key, &salt, cipher) != mac_stored {
        return None;
    }
    let plain = xor_bytes(cipher, &keystream(&key, &salt, cipher.len()));
    String::from_utf8(plain).ok()
}

// ---------- accounts ecosystem (.laccounts) ----------
// Your own local accounts live in a dedicated file with the .laccounts
// extension: `accounts.laccounts` in the profile dir. The whole file is
// one encrypted hex blob (VOIDACC1 magic + salt + MAC + cipher of the
// JSON), keyed to this machine/user/profile like data.json — so it is
// unreadable meat at rest, Windows has no reason to touch it, and the
// hash-skip below means it is only rewritten when something actually
// changed (no per-keystroke writes, no load on the system).
//
// Accounts are LOCAL records (name/provider/email labels only — history
// is this device's alone, never per-account). There is no local
// create-account form and no local password: the provider
// (Google/Microsoft/Apple/Firefox/Opera/GitHub/Discord/Steam) is the
// identity — "Sign in with…" opens that provider's official sign-in
// page in its own small window; Void itself never asks for or sees the
// provider password, and ships no OAuth client secrets. The legacy
// password-hash helpers below are kept only so old encrypted files keep
// loading; they are no longer used by any UI.

#[derive(Clone, Serialize, Deserialize)]
pub struct AccountEntry {
    pub id: u64,
    pub name: String,
    /// "Google" | "Microsoft" | "Apple" | "Firefox" | "Opera" | "GitHub" |
    /// "Discord" | "Steam" | ...
    pub provider: String,
    pub email: String,
    /// Custom avatar image picked from a local file (stored as a data: URL), "" = none.
    #[serde(default)]
    pub avatar_image: String,
    /// Salted password hash "v1:<salt_hex>:<hash_hex>". "" = legacy account
    /// created before passwords were mandatory — it must set one to sign in.
    #[serde(default)]
    pub password_hash: String,
    /// Provider-side identity hint (the email used at the provider), "" = none.
    #[serde(default)]
    pub provider_subject: String,
}

/// iterated salted hash -> "v1:salt:hash" -> stored instead of plaintext.
fn password_hash_with_salt(password: &str, salt: &[u8; 16]) -> u64 {
    // Stretch a little (1000 rounds of splitmix/fnv): cheap for one login,
    // slower for offline guessing against a leaked accounts file.
    let mut h = fnv1a64(password.as_bytes(), 0xcbf29ce484222325);
    h = fnv1a64(salt, h);
    for _ in 0..1000 {
        h = splitmix(h ^ fnv1a64(password.as_bytes(), h));
        h = fnv1a64(salt, h);
    }
    h
}

/// New salted hash for a freshly chosen account password.
/// Legacy only: provider sign-in replaced local account passwords.
#[allow(dead_code)]
pub fn hash_account_password(password: &str) -> String {
    let salt = random_salt();
    format!(
        "v1:{}:{:016x}",
        hex_encode(&salt),
        password_hash_with_salt(password, &salt)
    )
}

/// True when the account has no password yet (legacy entry).
/// Legacy only: provider sign-in replaced local account passwords.
#[allow(dead_code)]
pub fn account_needs_password(entry: &AccountEntry) -> bool {
    entry.password_hash.trim().is_empty()
}

/// Verify a typed password against the stored salted hash.
/// Legacy only: provider sign-in replaced local account passwords.
#[allow(dead_code)]
pub fn verify_account_password(entry: &AccountEntry, password: &str) -> bool {
    let mut parts = entry.password_hash.split(':');
    let Some(_version) = parts.next() else { return false };
    let (Some(salt_hex), Some(hash_hex), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let Some(salt_bytes) = hex_decode(salt_hex) else { return false };
    let Ok(salt) = <[u8; 16]>::try_from(salt_bytes.as_slice()) else { return false };
    let computed = format!("{:016x}", password_hash_with_salt(password, &salt));
    // Constant-time-ish compare (same length fold) — no early exit.
    let stored_lower = hash_hex.to_ascii_lowercase();
    let (a, b) = (computed.as_bytes(), stored_lower.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct AccountsData {
    #[serde(default)]
    pub accounts: Vec<AccountEntry>,
    #[serde(default)]
    pub active_account_id: Option<u64>,
    /// Legacy per-account history. History is local-only now, so this is
    /// kept ONLY so old encrypted files still parse; load_accounts()
    /// clears it and nothing reads or writes it anymore.
    #[serde(default)]
    pub histories: std::collections::BTreeMap<u64, Vec<HistoryEntry>>,
}

const ACC_MAGIC: &[u8; 8] = b"VOIDACC1";

fn acc_app_key() -> String {
    let pc = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".to_string());
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string());
    let dir_text = data_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("VoidBrowser::accounts::v1::{pc}::{user}::{dir_text}")
}

fn accounts_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("accounts.laccounts"))
}

pub fn load_accounts() -> AccountsData {
    let Some(path) = accounts_path() else { return AccountsData::default() };
    let Ok(s) = fs::read_to_string(path) else { return AccountsData::default() };
    let Some(json) = decode_acc_file(s.trim()) else { return AccountsData::default() };
    let mut data: AccountsData = serde_json::from_str(&json).unwrap_or_default();
    // Local-only history migration: any per-account history stored by an
    // older build is dropped here, so the next save rewrites the file
    // without it. Accounts themselves are untouched.
    data.histories.clear();
    data
}

fn decode_acc_file(hex_text: &str) -> Option<String> {
    let blob = hex_decode(hex_text)?;
    if blob.len() < 32 || &blob[..8] != ACC_MAGIC {
        return None;
    }
    let key = acc_app_key();
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&blob[8..24]);
    let mac_stored = u64::from_le_bytes(blob[24..32].try_into().ok()?);
    let cipher = &blob[32..];
    if mac_for(&key, &salt, cipher) != mac_stored {
        return None;
    }
    let plain = xor_bytes(cipher, &keystream(&key, &salt, cipher.len()));
    String::from_utf8(plain).ok()
}

static LAST_ACC_HASH: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);
/// Serializes whole-file writes: the provider-Done path now saves from a
/// worker thread (off the UI thread), so two saves must never share the
/// temp file at the same moment.
static ACC_SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn save_accounts(data: &AccountsData) {
    let _save_guard = ACC_SAVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(path) = accounts_path() else { return };
    let Some(dir) = path.parent() else { return };
    let _ = fs::create_dir_all(dir);
    // Compact JSON: the file is an encrypted hex blob anyway, so pretty
    // printing only inflated hashing/encoding/writing on every save.
    let Ok(json) = serde_json::to_string(data) else { return };
    // Same no-load rule as data.json: identical state = no write at all.
    let hash = fnv1a64(json.as_bytes(), 0xcbf29ce484222325);
    {
        if let Ok(mut last) = LAST_ACC_HASH.lock() {
            if *last == Some(hash) {
                return;
            }
            *last = Some(hash);
        }
    }
    let key = acc_app_key();
    let salt = random_salt();
    let cipher = xor_bytes(json.as_bytes(), &keystream(&key, &salt, json.len()));
    let mac = mac_for(&key, &salt, &cipher);
    let mut blob = Vec::with_capacity(32 + cipher.len());
    blob.extend_from_slice(ACC_MAGIC);
    blob.extend_from_slice(&salt);
    blob.extend_from_slice(&mac.to_le_bytes());
    blob.extend_from_slice(&cipher);
    let encoded = hex_encode(&blob);
    // Atomic write via a temp sibling + rename (same pattern as data.json).
    let tmp = dir.join("accounts.laccounts.tmp");
    if fs::write(&tmp, &encoded).is_ok() && fs::rename(&tmp, &path).is_ok() {
        return;
    }
    let _ = fs::write(&path, encoded);
}

// ============================ Downloads registry ============================
//
// A dedicated file (%APPDATA%\VoidBrowser\downloads.json) that records
// every download the browser ACTUALLY started/finished: file path, origin
// URL, status and timestamps. The Downloads panel reads only this file, so
// nothing phantom ever shows up. When a file disappears from disk (deleted
// in Explorer or via the panel's Delete button) the record flips to
// status "deleted" with deleted_ts set; the app purges the record ~30s
// later (both from the panel and from this file).

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DownloadRecord {
    /// Absolute path of the downloaded file ("" while only the URL is known).
    pub path: String,
    /// Page/file URL the download came from.
    pub url: String,
    /// Display name (file name part of path, else of the URL).
    pub file_name: String,
    /// "downloading" | "done" | "failed" | "deleted"
    pub status: String,
    /// Unix seconds when the download started.
    #[serde(default)]
    pub started_ts: u64,
    /// Unix seconds when it finished (done/failed), 0 while running.
    #[serde(default)]
    pub finished_ts: u64,
    /// Unix seconds when the file was noticed missing / deleted via the
    /// panel. 0 = not deleted. Records with deleted_ts older than ~30s
    /// are purged by the app.
    #[serde(default)]
    pub deleted_ts: u64,
    /// Bytes on disk (updated live while downloading; 0 = unknown).
    #[serde(default)]
    pub size_bytes: u64,
    /// Total bytes if known (Content-Length probe at download start);
    /// 0 = unknown, the panel then shows downloaded size without %.
    #[serde(default)]
    pub total_bytes: u64,
    /// Owning tab id (0 = unknown/legacy). Used to clean up downloads
    /// from incognito tabs when that tab closes.
    #[serde(default)]
    pub tab_id: usize,
    /// Started from an incognito/private tab.
    #[serde(default)]
    pub private: bool,
}

fn downloads_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("downloads.json"))
}

pub fn load_downloads() -> Vec<DownloadRecord> {
    let Some(path) = downloads_path() else { return Vec::new() };
    let Ok(s) = fs::read_to_string(path) else { return Vec::new() };
    let mut records: Vec<DownloadRecord> = serde_json::from_str(&s).unwrap_or_default();
    // A download still marked "downloading" when the app loads was
    // interrupted (app closed mid-download) — correct its status so the
    // panel never shows a phantom eternal download.
    for r in records.iter_mut() {
        if r.status == "downloading" {
            r.status = "failed".to_string();
            if r.finished_ts == 0 {
                r.finished_ts = r.started_ts;
            }
        }
    }
    // Newest first so the panel and the in-memory list agree.
    records.sort_by_key(|r| std::cmp::Reverse(r.started_ts));
    records
}

static LAST_DL_HASH: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);
static DL_SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn save_downloads(records: &[DownloadRecord]) {
    // Serialized like save_accounts (saves may come from a worker thread).
    let _guard = DL_SAVE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(path) = downloads_path() else { return };
    let Some(dir) = path.parent() else { return };
    let _ = fs::create_dir_all(dir);
    let Ok(json) = serde_json::to_string(records) else { return };
    // Same no-load rule: identical state = no write at all.
    let hash = fnv1a64(json.as_bytes(), 0xcbf29ce484222325);
    {
        if let Ok(mut last) = LAST_DL_HASH.lock() {
            if *last == Some(hash) {
                return;
            }
            *last = Some(hash);
        }
    }
    let tmp = dir.join("downloads.json.tmp");
    if fs::write(&tmp, &json).is_ok() && fs::rename(&tmp, &path).is_ok() {
        return;
    }
    let _ = fs::write(&path, json);
}
