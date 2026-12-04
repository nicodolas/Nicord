//! Secret storage: OS keyring first, machine-encrypted file fallback.
//!
//! Every stored secret value is one of:
//!
//! - `""` (empty): no secret stored.
//! - `"kr:<entry>"`: the secret lives in the OS keyring (Windows
//!   Credential Manager, macOS Keychain, Linux Secret Service)
//!   under service `"Nicord"` and username `<entry>`. The stored
//!   string holds no secret material.
//! - anything else: a machine-encrypted blob, base64(nonce ||
//!   ciphertext) from `crypto.rs`.
//!
//! The `"kr:"` prefix can never collide with a real blob: base64
//! output contains no `':'`, so `strip_prefix("kr:")` only matches
//! references this module wrote.
//!
//! Reads (`load_secret`) resolve both forms. Writes
//! (`store_secret`) try the keyring first and fall back to a blob
//! when the keyring is unavailable or the write fails, so the app
//! keeps working exactly as before on machines without a
//! credential store (headless Linux, locked keychain). A one-time
//! migration (`migrate_secret`, run at startup) moves existing
//! blobs into the keyring when it is available, verifying the
//! round-trip before committing to the reference; anything it
//! cannot migrate stays a blob and keeps working.
//!
//! Blob key (PR-05, B2-D01): a blob is encrypted with a random
//! 32-byte KEK held in the OS keyring itself under entry
//! `"machine-key"` — on Windows that entry lives in Credential
//! Manager, so it is DPAPI-protected; on macOS/Linux it lives in
//! the platform store. The KEK is generated once (first blob
//! encryption — reads never generate one, T2-PR9-07) and reused
//! afterwards, so blobs stay decryptable.
//! When the keyring is unavailable or a write fails, the blob falls
//! back to the derived `crypto::machine_key` (machine id + real
//! UID) — and that fallback warns loudly every time (B2-D11) and
//! is surfaced in the startup health report, because a derived
//! key is obfuscation against casual copying, not protection
//! against a local attacker. Decryption tries the current blob
//! key first, then the legacy derived key, so blobs written
//! before the KEK existed keep working.
//!
//! A `kr:` reference whose keyring entry cannot be read fails
//! closed with a clear error: the caller treats it as "no usable
//! credential" and the user can re-enter the secret (the write
//! path falls back to a blob, so re-entering always works). There
//! is no lockout: no migration ever deletes a blob before its
//! keyring round-trip is verified.
//!
//! Availability is probed via `keyring::Entry::store_status`,
//! which initializes the platform store once without prompting or
//! writing anything. The `Keyring` trait exists so tests can run
//! against an in-memory mock instead of the OS store; production
//! always uses `OsKeyring`.
//!
//! Threading: every OS-keyring operation runs on a fresh plain
//! thread, serialized behind one mutex (see `on_keyring_thread`).
//! The Linux backend (zbus blocking API) runs its own executor
//! and must not be called from an async context, but Nicord
//! resolves senders from inside the engine's async loop — a
//! dedicated thread is never in an async context, on any
//! platform. Operations are infrequent (at most one per scenario
//! per engine tick, plus explicit UI actions), so a thread spawn
//! per operation is negligible.

use crate::crypto::{
    decrypt_token, decrypt_with_key, encrypt_token, encrypt_with_key, machine_key,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rand::RngCore;
use zeroize::Zeroizing;

/// Keyring service name: every Nicord entry lives under it.
pub const KEYRING_SERVICE: &str = "Nicord";

/// Keyring entry for the account token (user-token mode).
pub const ENTRY_ACCOUNT_TOKEN: &str = "account-token";

/// Keyring entry for the legacy single webhook URL (config-level;
/// destinations have their own entries).
pub const ENTRY_LEGACY_WEBHOOK: &str = "legacy-webhook";

/// Keyring entry for one destination's webhook URL.
pub fn destination_entry(dest_id: &str) -> String {
    format!("destination:{dest_id}")
}

/// Keyring entry for one Call API node's URL (idea #5).
pub fn api_url_entry(node_id: &str) -> String {
    format!("api-url:{node_id}")
}

/// Keyring entry holding the random machine-blob KEK (base64 of
/// 32 bytes). See the module docs: blobs are encrypted with this
/// key when the keyring is reachable, and only fall back to the
/// derived `crypto::machine_key` when it is not.
pub const ENTRY_MACHINE_KEK: &str = "machine-key";

/// Prefix marking a stored value as a keyring reference.
const KEYRING_PREFIX: &str = "kr:";

/// A keyring read failure, with a missing entry distinguished
/// from an uncertain read (T2-PR9-01): only a confirmed-missing
/// entry may be replaced by a fresh KEK. A read that fails for
/// any other reason (timeout, locked store, backend error) must
/// never be treated as "no KEK yet" — overwriting the stored key
/// on such a read would make every KEK-encrypted blob
/// undecryptable.
#[derive(Debug)]
pub enum KeyringError {
    /// No entry exists under this name (never set, or deleted).
    NotFound,
    /// Anything else: backend failure, timeout, locked store, ...
    Other(String),
}

impl std::fmt::Display for KeyringError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // Same wording as `keyring::Error::NoEntry`, so existing
            // messages and tests keep matching.
            KeyringError::NotFound => write!(f, "No matching credential found"),
            KeyringError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for KeyringError {}

impl From<String> for KeyringError {
    fn from(s: String) -> Self {
        KeyringError::Other(s)
    }
}

/// Minimal keyring operations Nicord needs. `OsKeyring` talks to
/// the platform store; tests use an in-memory mock.
pub trait Keyring {
    fn available(&self) -> bool;
    fn get(&self, entry: &str) -> Result<String, KeyringError>;
    fn set(&self, entry: &str, secret: &str) -> Result<(), String>;
    fn delete(&self, entry: &str) -> Result<(), String>;
}

/// The OS credential store, via the `keyring` crate (v1 API).
pub struct OsKeyring;

/// Serializes all OS-keyring access: platform stores may misbehave
/// under concurrent access to one entry, and the operations are
/// infrequent enough that serializing costs nothing measurable.
static KEYRING_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Serializes the whole KEK get-then-maybe-generate-and-set
/// sequence in `blob_key_with` (T2-PR9-01). `KEYRING_MUTEX`
/// only serializes one keyring operation at a time, so without
/// this lock two callers could both observe "no KEK yet" and
/// store two different keys — the last writer wins and blobs
/// encrypted with the other key become unreadable. This lock
/// nests outside the per-operation `KEYRING_MUTEX` (held only
/// inside `on_keyring_thread`); the order KEK_INIT -> KEYRING is
/// the same everywhere, so no deadlock.
static KEK_INIT_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Maximum time to wait for one OS-keyring operation. A hung
/// platform store (a stalled D-Bus daemon, a keychain prompt the
/// user never answers) must not freeze Nicord: on timeout the
/// operation fails and callers degrade (reads fail closed, writes
/// fall back to a blob, availability probes report false). The
/// abandoned worker thread keeps running — it cannot be killed
/// safely — and its late result is discarded; the mutex is
/// released, so a later operation may run concurrently with the
/// hung one, which is the lesser evil versus freezing forever.
const KEYRING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Run `f` on a fresh plain thread, serialized behind
/// `KEYRING_MUTEX`, and return its result. A panic on the worker
/// thread becomes an error instead of crashing the caller: secret
/// reads fail closed and secret writes fall back to a blob.
fn on_keyring_thread<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    on_keyring_thread_with_timeout(f, KEYRING_TIMEOUT)
}

fn on_keyring_thread_with_timeout<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
    timeout: std::time::Duration,
) -> Result<T, String> {
    let _guard = KEYRING_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let (tx, rx) = std::sync::mpsc::channel();
    // A spawn failure drops `tx` immediately: `recv_timeout` then
    // reports Disconnected, the same error path as a worker panic.
    let _ = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(timeout).map_err(|e| match e {
        std::sync::mpsc::RecvTimeoutError::Timeout => {
            "thao tác khóa hệ thống hết thời gian (kho lưu trữ nền tảng không phản hồi)".to_string()
        }
        std::sync::mpsc::RecvTimeoutError::Disconnected => {
            "thao tác khóa hệ thống thất bại (luồng phụ gặp lỗi)".to_string()
        }
    })
}

impl Keyring for OsKeyring {
    fn available(&self) -> bool {
        // Store initialization itself talks to the platform store
        // (on Linux, it connects to D-Bus), so it goes through the
        // keyring thread like every other operation.
        on_keyring_thread(|| keyring::Entry::store_status().is_ok()).unwrap_or(false)
    }

    fn get(&self, entry: &str) -> Result<String, KeyringError> {
        let entry = entry.to_string();
        // The keyring thread's timeout/panic error (a `String`)
        // becomes `KeyringError::Other` via the `From` impl below.
        on_keyring_thread(move || {
            let e = keyring::Entry::new(KEYRING_SERVICE, &entry).map_err(|e| match e {
                keyring::Error::NoEntry => KeyringError::NotFound,
                other => KeyringError::Other(other.to_string()),
            })?;
            e.get_password().map_err(|e| match e {
                keyring::Error::NoEntry => KeyringError::NotFound,
                other => KeyringError::Other(other.to_string()),
            })
        })?
    }

    fn set(&self, entry: &str, secret: &str) -> Result<(), String> {
        let entry = entry.to_string();
        // The worker thread gets its own copy of the secret, so
        // that copy is a `Zeroizing<String>`: an ordinary `String`
        // would be dropped without wiping and leave the plaintext
        // in freed heap memory (T2-PR9-03). Only this clone is
        // wiped — `set` takes `&str` and never touches the
        // caller's buffer, so a caller passing a plain `String`
        // must wipe its own copy (A2-PR9-03).
        let secret = Zeroizing::new(secret.to_string());
        on_keyring_thread(move || {
            let e = keyring::Entry::new(KEYRING_SERVICE, &entry).map_err(|e| e.to_string())?;
            e.set_password(&secret).map_err(|e| e.to_string())
        })?
    }

    fn delete(&self, entry: &str) -> Result<(), String> {
        let entry = entry.to_string();
        on_keyring_thread(move || {
            let e = keyring::Entry::new(KEYRING_SERVICE, &entry).map_err(|e| e.to_string())?;
            e.delete_credential().map_err(|e| e.to_string())
        })?
    }
}

/// Resolve a stored secret to plaintext: keyring references via the
/// OS keyring, anything else as a machine-encrypted blob. Empty
/// input errors, matching `decrypt_token`'s behaviour.
pub fn load_secret(stored: &str) -> Result<String, String> {
    load_secret_with(stored, &OsKeyring)
}

pub fn load_secret_with(stored: &str, kr: &dyn Keyring) -> Result<String, String> {
    if let Some(entry) = stored.strip_prefix(KEYRING_PREFIX) {
        if entry.is_empty() {
            return Err("tham chiếu khóa không hợp lệ".to_string());
        }
        return kr
            .get(entry)
            .map_err(|e| format!("không đọc được secret từ khóa hệ thống: {e}"));
    }
    decrypt_machine_blob_with(stored, kr)
}

/// Decode a stored KEK from its base64 form (A8-PR9-01): the rule
/// "a usable KEK is base64 that decodes to exactly 32 bytes" used
/// to be spelled out in four places (`blob_key_with`,
/// `blob_key_for_decrypt_with`, `machine_kek_available_with`,
/// `verify_stored_kek`) and had already drifted in shape between
/// them. The base64 string is key material too — it decodes
/// straight to the KEK — so this takes the owned `String` and
/// wipes it as well (T2-PR9-04, A3-PR9-01), instead of the `&str`
/// shape the review suggested: a borrowed slice would leave the
/// caller's `String` to drop unwiped. Returns `None` for
/// undecodable or wrong-length input.
fn decode_kek(b64: String) -> Option<Zeroizing<[u8; 32]>> {
    let b64 = Zeroizing::new(b64);
    let bytes = B64.decode(b64.trim()).map(Zeroizing::new).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&bytes);
    Some(key)
}

/// The key a machine blob is encrypted with: the random KEK from
/// the OS keyring when reachable, else the derived machine key
/// (last resort — warns loudly, B2-D01/B2-D11). The returned key
/// is wiped from RAM when it drops (`Zeroizing`, B2-D13).
///
/// Only a confirmed-missing or confirmed-corrupt KEK entry is
/// replaced (T2-PR9-01): a read that fails for any other reason
/// (timeout, locked store, backend error) falls back to the
/// derived key WITHOUT overwriting the stored KEK, so a transient
/// keyring failure can never destroy existing KEK-encrypted blobs.
/// The whole get-then-maybe-set sequence runs under
/// `KEK_INIT_MUTEX`, so concurrent callers generate at most one KEK.
fn blob_key_with(kr: &dyn Keyring) -> Zeroizing<[u8; 32]> {
    let _init_guard = KEK_INIT_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    match kr.get(ENTRY_MACHINE_KEK) {
        Ok(b64) => {
            // The decoded bytes ARE the KEK (T2-PR9-04, A3-PR9-01,
            // A8-PR9-01): `decode_kek` decodes into a zeroizing
            // buffer and wipes the base64 string too.
            if let Some(key) = decode_kek(b64) {
                return key;
            }
            // The entry was read successfully but holds garbage:
            // blobs under it are already undecryptable, so
            // replacing it is safe — and the only way to recover.
            tracing::warn!(
                "mục khóa máy trong khóa hệ thống bị hỏng — tạo khóa mới (blob cũ mã bằng khóa đó sẽ không giải mã được)"
            );
            generate_and_store_kek(kr)
        }
        // No KEK yet: generate a fresh random one and try to keep
        // it in the keyring so later blobs use the same key.
        Err(KeyringError::NotFound) => generate_and_store_kek(kr),
        // Uncertain read: never overwrite, never probe further —
        // fall back to the derived key (T2-PR9-01, T2-PR9-07).
        Err(KeyringError::Other(e)) => {
            tracing::warn!(
                "không đọc được khóa máy từ khóa hệ thống ({e}) — dùng khóa suy ra từ máy, không ghi đè khóa đã lưu"
            );
            machine_key()
        }
    }
}

/// Generate a fresh random KEK and try to store it, so later
/// blobs use the same key. When the keyring cannot take it, fall
/// back to the derived key (warns loudly, B2-D11). Caller must
/// hold `KEK_INIT_MUTEX`.
fn generate_and_store_kek(kr: &dyn Keyring) -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(&mut *key);
    if kr.available() {
        // T2-PR9-04: the base64 form of the KEK is key material
        // too — keep it in a zeroizing buffer until `set` returns.
        let encoded = Zeroizing::new(B64.encode(key.as_slice()));
        match kr.set(ENTRY_MACHINE_KEK, &encoded) {
            Ok(()) => return verify_stored_kek(kr, key),
            Err(e) => tracing::warn!(
                "không lưu được khóa máy vào khóa hệ thống ({e}); secret sẽ mã bằng khóa suy ra từ máy"
            ),
        }
    }
    // Last resort: the derived key. Warn every time — a blob
    // encrypted with it is only obfuscation against casual
    // copying, and the user must know their secret is not in the
    // OS keyring.
    tracing::warn!(
        "secret đang lưu dạng mã hoá theo máy (không dùng khóa hệ thống) — chỉ chống xem qua loa, không chống được process local khác"
    );
    machine_key()
}

/// After storing a fresh KEK, read the entry back and use the
/// stored value (A2-PR9-02). `KEK_INIT_MUTEX` only serializes
/// callers inside one process: two Nicord processes starting at
/// once can both observe "no KEK yet", generate different keys,
/// and the last writer wins — blobs encrypted with the loser's
/// key would become unreadable as soon as every later read sees
/// the winner's key. Reading back closes that hole for the
/// common interleavings: whatever is actually stored is what
/// the blob is encrypted with, so both processes converge on
/// the same (last-written) key. A residual millisecond race
/// remains — a third writer landing between our `set` and this
/// read-back — but the window shrinks from "any interleaving"
/// to a single keyring round-trip, and a mismatch is warned
/// about instead of silent. When the read-back fails or holds
/// garbage, do NOT keep the key we just generated (A9-PR9-01):
/// it was never verified to be in the store, and the decrypt path
/// falls back to the derived key for exactly those two cases, so
/// a blob encrypted with the unverified key would not decrypt.
/// Return the derived key instead — it always decrypts through
/// the existing fallback chain.
///
/// A read-back that errors is retried once first (A11-PR9-01):
/// the `set` just succeeded, so a single transient glitch must
/// not turn the blob into a derived-key one while a valid KEK
/// sits in the store — the next startup's health check would
/// read the KEK fine and stop warning about that blob. A garbage
/// value is not retried (the entry itself is corrupt, not the
/// read). Only two consecutive read failures fall back to the
/// derived key; that residual case is documented at the T2-PR9-05
/// premise in `health.rs`.
fn verify_stored_kek(kr: &dyn Keyring, generated: Zeroizing<[u8; 32]>) -> Zeroizing<[u8; 32]> {
    for _ in 0..2 {
        match kr.get(ENTRY_MACHINE_KEK) {
            Ok(b64) => {
                if let Some(stored) = decode_kek(b64) {
                    if *stored != *generated {
                        tracing::warn!(
                            "khóa máy trong khóa hệ thống khác với khóa vừa tạo — có thể một tiến trình Nicord khác đã tạo khóa trước; dùng khóa đang lưu để blob giải mã được"
                        );
                    }
                    return stored;
                }
                tracing::warn!(
                    "không đọc lại được khóa máy vừa lưu (giá trị hỏng) — dùng khóa suy ra từ máy để blob giải mã được"
                );
                return machine_key();
            }
            Err(_) => continue,
        }
    }
    tracing::warn!(
        "không đọc lại được khóa máy vừa lưu — dùng khóa suy ra từ máy để blob giải mã được"
    );
    machine_key()
}

/// Resolve the blob key for READING only (T2-PR9-07): at most one
/// keyring probe (`get`). When the KEK cannot be retrieved — no
/// entry, a corrupt entry, or an uncertain read — go straight to
/// the derived key instead of probing further. Unlike
/// `blob_key_with`, this never generates or stores a KEK, so a
/// read has no write side effect and no extra `available`/`set`
/// probes on a hung keyring.
fn blob_key_for_decrypt_with(kr: &dyn Keyring) -> Zeroizing<[u8; 32]> {
    match kr.get(ENTRY_MACHINE_KEK) {
        Ok(b64) => {
            // Same rule as `blob_key_with` (T2-PR9-04, A3-PR9-01,
            // A8-PR9-01): decode through the shared helper so the
            // base64 string and the decoded bytes are both wiped.
            if let Some(key) = decode_kek(b64) {
                return key;
            }
            tracing::warn!(
                "mục khóa máy trong khóa hệ thống bị hỏng — thử giải mã bằng khóa suy ra từ máy"
            );
        }
        Err(KeyringError::NotFound) => {}
        Err(KeyringError::Other(e)) => {
            tracing::warn!(
                "không đọc được khóa máy từ khóa hệ thống ({e}) — thử giải mã bằng khóa suy ra từ máy"
            );
        }
    }
    machine_key()
}

/// Encrypt a secret into a machine blob with the current blob key
/// (KEK when the keyring is reachable, derived key otherwise).
/// This is the only way new blobs should be written; `crypto`
/// functions encrypt with the derived key directly and are kept
/// for decrypting blobs from older versions. The keyring is always
/// injected (T2-PR9-09): there is no `OsKeyring` convenience
/// wrapper, so no caller can accidentally touch the real keyring
/// when a mock was meant.
pub fn encrypt_machine_blob_with(plaintext: &str, kr: &dyn Keyring) -> Result<String, String> {
    encrypt_with_key(&blob_key_with(kr), plaintext)
}

/// Whether a usable machine KEK is readable from the OS keyring
/// right now (T2-PR9-05). Read-only: at most one `get` probe, no
/// KEK generation and no extra `available`/`set` probes, so a
/// health check never stalls the app the way the write path can
/// (T2-PR9-07). The entry must decode to exactly 32 bytes — a
/// corrupt entry is not a usable KEK, same rule as the decrypt
/// path. An uncertain read returns `false` (conservative: the
/// caller keeps warning rather than claiming protection it could
/// not verify).
pub fn machine_kek_available() -> bool {
    machine_kek_available_with(&OsKeyring)
}

pub fn machine_kek_available_with(kr: &dyn Keyring) -> bool {
    match kr.get(ENTRY_MACHINE_KEK) {
        // Same rule as the key readers (A8-PR9-01): a usable KEK
        // is base64 that decodes to exactly 32 bytes.
        Ok(b64) => decode_kek(b64).is_some(),
        Err(_) => false,
    }
}

/// Decrypt a machine blob: tries the current blob key first, then
/// the derived keys (`decrypt_token` tries the current derived key
/// and the pre-PR-05 legacy derivation, T2-PR9-02), so blobs
/// written before the KEK existed — or before PR-05 changed the
/// derivation inputs — still decrypt.
pub fn decrypt_machine_blob_with(blob_b64: &str, kr: &dyn Keyring) -> Result<String, String> {
    // The read-only resolver (T2-PR9-07): one keyring probe, no
    // KEK generation and no extra probes on the read path.
    let key = blob_key_for_decrypt_with(kr);
    match decrypt_with_key(&key, blob_b64) {
        Ok(plain) => Ok(plain),
        Err(first_err) => decrypt_token(blob_b64).map_err(|_| first_err),
    }
}

/// Store a secret under `entry`, returning the value to persist:
/// a `kr:` reference when the keyring accepted it, otherwise a
/// machine-encrypted blob. Never fails closed on keyring trouble:
/// the secret must still be saved.
pub fn store_secret(entry: &str, plaintext: &str) -> Result<String, String> {
    store_secret_with(entry, plaintext, &OsKeyring)
}

pub fn store_secret_with(entry: &str, plaintext: &str, kr: &dyn Keyring) -> Result<String, String> {
    // An empty secret means "no secret": never write an empty entry
    // into the platform store (and never return a `kr:` ref for
    // nothing). The blob form of "" round-trips through
    // `load_secret` as "", and callers treat "" as unset.
    if plaintext.is_empty() {
        return encrypt_token(plaintext);
    }
    if kr.available() {
        match kr.set(entry, plaintext) {
            Ok(()) => return Ok(format!("{KEYRING_PREFIX}{entry}")),
            Err(e) => {
                tracing::warn!("ghi khóa thất bại ({e}); dùng bộ nhớ mã hóa theo máy thay thế");
            }
        }
    } else {
        // B2-D11: never fall back silently — the user must know
        // this secret is NOT in the OS keyring.
        tracing::warn!(
            "khóa hệ thống không có sẵn — secret '{entry}' sẽ lưu dạng mã hoá theo máy (không dùng khóa hệ thống)"
        );
    }
    encrypt_machine_blob_with(plaintext, kr)
}

/// Remove a stored secret from the keyring, if it is a reference.
/// Best-effort: errors are ignored (a stale entry is harmless, and
/// deletion must never block the UI flow that triggered it).
/// Blobs need no cleanup — deleting the row/file removes them.
pub fn delete_secret(stored: &str) {
    delete_secret_with(stored, &OsKeyring);
}

pub fn delete_secret_with(stored: &str, kr: &dyn Keyring) {
    if let Some(entry) = stored.strip_prefix(KEYRING_PREFIX) {
        if !entry.is_empty() {
            let _ = kr.delete(entry);
        }
    }
}

/// Migrate one stored blob into the keyring: returns the new
/// `kr:` reference when the secret was written AND read back
/// successfully, otherwise `None` (keep the current value).
/// Empty values and existing references are left alone, as are
/// blobs that cannot be decrypted (e.g. from another machine).
pub fn migrate_secret(stored: &str, entry: &str) -> Option<String> {
    migrate_secret_with(stored, entry, &OsKeyring)
}

pub fn migrate_secret_with(stored: &str, entry: &str, kr: &dyn Keyring) -> Option<String> {
    if stored.is_empty() || stored.starts_with(KEYRING_PREFIX) {
        return None;
    }
    if !kr.available() {
        return None;
    }
    let plain = decrypt_machine_blob_with(stored, kr).ok()?;
    kr.set(entry, &plain).ok()?;
    if kr.get(entry).ok().as_deref() != Some(plain.as_str()) {
        let _ = kr.delete(entry);
        return None;
    }
    Some(format!("{KEYRING_PREFIX}{entry}"))
}

#[cfg(test)]
pub struct MockKeyring {
    available: bool,
    fail_sets: bool,
    fail_gets: bool,
    map: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

#[cfg(test)]
impl MockKeyring {
    pub fn new(available: bool) -> Self {
        Self {
            available,
            fail_sets: false,
            fail_gets: false,
            map: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn failing_sets() -> Self {
        Self {
            available: true,
            fail_sets: true,
            fail_gets: false,
            map: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Every `get` fails with an uncertain backend error
    /// (T2-PR9-01: a transient keyring failure, not "missing").
    /// `set` still works, so tests can seed an entry and then
    /// verify a failing read never overwrites it.
    pub fn failing_gets() -> Self {
        Self {
            available: true,
            fail_sets: false,
            fail_gets: true,
            map: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn contains(&self, entry: &str) -> bool {
        self.map.lock().unwrap().contains_key(entry)
    }

    /// Read the raw stored value, bypassing `fail_gets` — lets
    /// tests verify a failing read left the entry untouched.
    pub fn stored_value(&self, entry: &str) -> Option<String> {
        self.map.lock().unwrap().get(entry).cloned()
    }
}

#[cfg(test)]
impl Keyring for MockKeyring {
    fn available(&self) -> bool {
        self.available
    }

    fn get(&self, entry: &str) -> Result<String, KeyringError> {
        if self.fail_gets {
            return Err(KeyringError::Other("mock read failure".to_string()));
        }
        self.map
            .lock()
            .unwrap()
            .get(entry)
            .cloned()
            .ok_or(KeyringError::NotFound)
    }

    fn set(&self, entry: &str, secret: &str) -> Result<(), String> {
        if self.fail_sets {
            return Err("mock write failure".to_string());
        }
        self.map
            .lock()
            .unwrap()
            .insert(entry.to_string(), secret.to_string());
        Ok(())
    }

    fn delete(&self, entry: &str) -> Result<(), String> {
        self.map.lock().unwrap().remove(entry);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::legacy_machine_key;

    #[test]
    fn keyring_thread_returns_the_result() {
        let r = on_keyring_thread_with_timeout(|| 42, std::time::Duration::from_secs(5));
        assert_eq!(r.unwrap(), 42);
    }

    #[test]
    fn keyring_thread_times_out_instead_of_hanging() {
        let r = on_keyring_thread_with_timeout(
            || {
                std::thread::sleep(std::time::Duration::from_secs(30));
                1
            },
            std::time::Duration::from_millis(50),
        );
        let err = r.unwrap_err();
        assert!(err.contains("hết thời gian"), "{err}");
    }

    #[test]
    fn keyring_thread_turns_a_panic_into_an_error() {
        let r =
            on_keyring_thread_with_timeout(|| panic!("boom"), std::time::Duration::from_secs(5));
        let err = r.unwrap_err();
        assert!(err.contains("luồng phụ"), "{err}");
    }

    #[test]
    fn blob_fallback_roundtrip_when_keyring_unavailable() {
        let kr = MockKeyring::new(false);
        let stored = store_secret_with(ENTRY_ACCOUNT_TOKEN, "tok-123", &kr).unwrap();
        assert!(!stored.starts_with(KEYRING_PREFIX));
        assert!(!kr.contains(ENTRY_ACCOUNT_TOKEN));
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "tok-123");
    }

    #[test]
    fn empty_secret_never_touches_the_keyring() {
        let kr = MockKeyring::new(true);
        let stored = store_secret_with(ENTRY_ACCOUNT_TOKEN, "", &kr).unwrap();
        assert!(!stored.starts_with(KEYRING_PREFIX));
        assert!(!kr.contains(ENTRY_ACCOUNT_TOKEN));
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "");
    }

    #[test]
    fn keyring_roundtrip_when_available() {
        let kr = MockKeyring::new(true);
        let stored = store_secret_with(ENTRY_ACCOUNT_TOKEN, "tok-123", &kr).unwrap();
        assert_eq!(stored, format!("{KEYRING_PREFIX}{ENTRY_ACCOUNT_TOKEN}"));
        assert!(kr.contains(ENTRY_ACCOUNT_TOKEN));
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "tok-123");
        // The stored reference holds no secret material.
        assert!(!stored.contains("tok-123"));
    }

    #[test]
    fn machine_kek_available_reads_the_stored_kek() {
        // T2-PR9-05: the health check's KEK probe is read-only —
        // it reports a usable stored KEK and nothing else.
        let kr = MockKeyring::new(true);
        assert!(!machine_kek_available_with(&kr));
        // Probing an empty store creates no entry.
        assert!(!kr.contains(ENTRY_MACHINE_KEK));
        // A valid 32-byte KEK, stored the way the blob path
        // stores it, is reported available.
        let stored = encrypt_machine_blob_with("tok-123", &kr).unwrap();
        assert!(!stored.starts_with(KEYRING_PREFIX));
        assert!(machine_kek_available_with(&kr));
        // Probing never creates or changes the entry (A3-PR9-04):
        // capture the stored value BEFORE the probe and compare
        // after — the old assertion only compared two post-probe
        // reads, so a probe that overwrote the entry still passed.
        let before = kr.stored_value(ENTRY_MACHINE_KEK).unwrap();
        assert!(machine_kek_available_with(&kr));
        assert_eq!(kr.stored_value(ENTRY_MACHINE_KEK).unwrap(), before);
    }

    #[test]
    fn machine_kek_available_rejects_bad_entries() {
        let kr = MockKeyring::new(true);
        kr.set(ENTRY_MACHINE_KEK, "not-valid-base64!!!").unwrap();
        assert!(!machine_kek_available_with(&kr));
        kr.set(ENTRY_MACHINE_KEK, &B64.encode([7u8; 16])).unwrap();
        assert!(!machine_kek_available_with(&kr));
        // An uncertain read is not a usable KEK (conservative:
        // the health warning stays on).
        let kr = MockKeyring::failing_gets();
        kr.set(ENTRY_MACHINE_KEK, &B64.encode([7u8; 32])).unwrap();
        assert!(!machine_kek_available_with(&kr));
    }

    #[test]
    fn keyring_write_failure_falls_back_to_blob() {
        let kr = MockKeyring::failing_sets();
        let stored = store_secret_with(ENTRY_ACCOUNT_TOKEN, "tok-123", &kr).unwrap();
        assert!(!stored.starts_with(KEYRING_PREFIX));
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "tok-123");
    }

    #[test]
    fn blob_uses_keyring_kek_and_reuses_it() {
        // B2-D01: with a keyring, blobs are encrypted with a
        // random KEK held in the keyring — not with the derived
        // machine key.
        let kr = MockKeyring::new(false);
        let stored = store_secret_with(ENTRY_ACCOUNT_TOKEN, "tok-123", &kr).unwrap();
        assert!(!stored.starts_with(KEYRING_PREFIX));
        // No keyring: no KEK entry was created.
        assert!(!kr.contains(ENTRY_MACHINE_KEK));
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "tok-123");

        let kr = MockKeyring::new(true);
        // (store_secret would take the keyring path here, so
        // exercise the blob path directly.)
        let stored = encrypt_machine_blob_with("tok-123", &kr).unwrap();
        assert!(!stored.starts_with(KEYRING_PREFIX));
        // The KEK was generated once and stored in the keyring.
        let kek_b64 = kr.get(ENTRY_MACHINE_KEK).unwrap();
        let kek = B64.decode(&kek_b64).unwrap();
        assert_eq!(kek.len(), 32);
        // A second blob reuses the same KEK (entry unchanged) and
        // both blobs decrypt.
        let stored2 = encrypt_machine_blob_with("tok-456", &kr).unwrap();
        assert_eq!(kr.get(ENTRY_MACHINE_KEK).unwrap(), kek_b64);
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "tok-123");
        assert_eq!(load_secret_with(&stored2, &kr).unwrap(), "tok-456");
        // The blob is NOT encrypted with the derived key: the
        // legacy path alone must fail on it.
        assert!(decrypt_token(&stored).is_err());
    }

    /// Test-only keyring whose KEK `set` stores a fixed different
    /// value, simulating another Nicord process overwriting our
    /// KEK between our `set` and our read-back (A2-PR9-02).
    struct OverwritingKekKeyring {
        inner: MockKeyring,
        winner_b64: String,
    }

    /// Test-only keyring whose KEK `get` fails once an entry has
    /// been stored, simulating a keyring read error between our
    /// `set` and the read-back in `verify_stored_kek` (A9-PR9-01).
    /// The first `get` (before any `set`) reports NotFound, so the
    /// KEK path reaches the generate-and-verify step.
    struct FailingReadbackKeyring {
        inner: MockKeyring,
        stored: std::sync::Mutex<bool>,
    }

    impl Keyring for FailingReadbackKeyring {
        fn available(&self) -> bool {
            self.inner.available()
        }

        fn get(&self, entry: &str) -> Result<String, KeyringError> {
            if entry == ENTRY_MACHINE_KEK && *self.stored.lock().unwrap() {
                return Err(KeyringError::Other("read-back lỗi".to_string()));
            }
            self.inner.get(entry)
        }

        fn set(&self, entry: &str, secret: &str) -> Result<(), String> {
            let result = self.inner.set(entry, secret);
            if entry == ENTRY_MACHINE_KEK && result.is_ok() {
                *self.stored.lock().unwrap() = true;
            }
            result
        }

        fn delete(&self, entry: &str) -> Result<(), String> {
            self.inner.delete(entry)
        }
    }

    /// Test-only keyring whose KEK `get` fails exactly once
    /// after a successful KEK `set`, then behaves normally —
    /// a single transient read glitch between our `set` and
    /// the read-back in `verify_stored_kek` (A11-PR9-01). The
    /// first `get` (before any `set`) is unaffected: the failure
    /// is only armed by a successful KEK `set`.
    struct FlakyReadbackKeyring {
        inner: MockKeyring,
        fail_next: std::sync::Mutex<bool>,
    }

    impl Keyring for FlakyReadbackKeyring {
        fn available(&self) -> bool {
            self.inner.available()
        }

        fn get(&self, entry: &str) -> Result<String, KeyringError> {
            if entry == ENTRY_MACHINE_KEK {
                let mut fail = self.fail_next.lock().unwrap();
                if *fail {
                    *fail = false;
                    return Err(KeyringError::Other("read-back lỗi thoáng qua".to_string()));
                }
            }
            self.inner.get(entry)
        }

        fn set(&self, entry: &str, secret: &str) -> Result<(), String> {
            let result = self.inner.set(entry, secret);
            if entry == ENTRY_MACHINE_KEK && result.is_ok() {
                *self.fail_next.lock().unwrap() = true;
            }
            result
        }

        fn delete(&self, entry: &str) -> Result<(), String> {
            self.inner.delete(entry)
        }
    }

    /// Test-only keyring whose KEK `set` stores a fixed garbage
    /// value, simulating a store that keeps a corrupt entry
    /// (A9-PR9-01).
    struct CorruptKekKeyring {
        inner: MockKeyring,
    }

    impl Keyring for CorruptKekKeyring {
        fn available(&self) -> bool {
            self.inner.available()
        }

        fn get(&self, entry: &str) -> Result<String, KeyringError> {
            self.inner.get(entry)
        }

        fn set(&self, entry: &str, secret: &str) -> Result<(), String> {
            if entry == ENTRY_MACHINE_KEK {
                self.inner.set(entry, "không-phải-base64!!!")
            } else {
                self.inner.set(entry, secret)
            }
        }

        fn delete(&self, entry: &str) -> Result<(), String> {
            self.inner.delete(entry)
        }
    }

    impl Keyring for OverwritingKekKeyring {
        fn available(&self) -> bool {
            self.inner.available()
        }

        fn get(&self, entry: &str) -> Result<String, KeyringError> {
            self.inner.get(entry)
        }

        fn set(&self, entry: &str, secret: &str) -> Result<(), String> {
            if entry == ENTRY_MACHINE_KEK {
                self.inner.set(entry, &self.winner_b64)
            } else {
                self.inner.set(entry, secret)
            }
        }

        fn delete(&self, entry: &str) -> Result<(), String> {
            self.inner.delete(entry)
        }
    }

    #[test]
    fn unverified_kek_falls_back_to_derived_key_on_corrupt_readback() {
        // A9-PR9-01: when the read-back value is corrupt, the entry
        // does NOT hold our generated key — returning it would
        // encrypt a blob nothing can decrypt (the decrypt path
        // falls back to the derived key for a corrupt entry). The
        // blob must be encrypted with the derived key instead, so
        // the normal read path decrypts it.
        let kr = CorruptKekKeyring {
            inner: MockKeyring::new(true),
        };
        let stored = encrypt_machine_blob_with("tok-123", &kr).unwrap();
        assert_eq!(
            decrypt_with_key(&machine_key(), &stored).unwrap(),
            "tok-123"
        );
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "tok-123");
    }

    #[test]
    fn unverified_kek_falls_back_to_derived_key_on_failed_readback() {
        // A9-PR9-01: same for a read-back that errors after a
        // successful `set` — the key was never verified to be
        // stored, so the blob must use the derived key.
        let kr = FailingReadbackKeyring {
            inner: MockKeyring::new(true),
            stored: std::sync::Mutex::new(false),
        };
        let stored = encrypt_machine_blob_with("tok-123", &kr).unwrap();
        assert_eq!(
            decrypt_with_key(&machine_key(), &stored).unwrap(),
            "tok-123"
        );
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "tok-123");
    }

    #[test]
    fn readback_retry_uses_stored_kek_after_transient_failure() {
        // A11-PR9-01: a single transient read error between the
        // KEK `set` and its read-back must NOT turn the blob into
        // a derived-key one — the keyring still holds a valid KEK,
        // and a blob encrypted with the derived key would be
        // misclassified as KEK-backed by the next startup's
        // health check (`machine_kek_available()` reads the KEK
        // fine by then and suppresses the weak-protection
        // warning). Retrying the read-back once recovers the
        // stored KEK. Negative control: without the retry this
        // test fails — the blob would decrypt with the derived
        // key instead of the stored KEK.
        let kr = FlakyReadbackKeyring {
            inner: MockKeyring::new(true),
            fail_next: std::sync::Mutex::new(false),
        };
        let stored = encrypt_machine_blob_with("tok-123", &kr).unwrap();
        // The blob is encrypted with the stored KEK, not the
        // derived key: the derived-key path alone must fail.
        let kek_b64 = kr.inner.stored_value(ENTRY_MACHINE_KEK).unwrap();
        let kek_bytes = B64.decode(&kek_b64).unwrap();
        assert_eq!(kek_bytes.len(), 32);
        let mut kek = [0u8; 32];
        kek.copy_from_slice(&kek_bytes);
        assert_eq!(decrypt_with_key(&kek, &stored).unwrap(), "tok-123");
        assert!(decrypt_token(&stored).is_err());
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "tok-123");
        assert!(machine_kek_available_with(&kr));
    }

    #[test]
    fn kek_init_uses_the_stored_key_when_another_process_wins() {
        // A2-PR9-02: if another process overwrites the KEK entry
        // between our generate and our read-back, the blob must be
        // encrypted with the stored (winner's) key — otherwise it
        // becomes undecryptable as soon as every later read sees
        // the winner's key.
        let winner = [9u8; 32];
        let kr = OverwritingKekKeyring {
            inner: MockKeyring::new(true),
            winner_b64: B64.encode(winner),
        };
        let stored = encrypt_machine_blob_with("tok-123", &kr).unwrap();
        // The blob decrypts with the stored (winner's) KEK...
        assert_eq!(decrypt_with_key(&winner, &stored).unwrap(), "tok-123");
        // ...and through the normal read path, which only ever
        // sees the winner's KEK.
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "tok-123");
        // The stored entry is the winner's key.
        assert_eq!(
            kr.inner.stored_value(ENTRY_MACHINE_KEK).unwrap(),
            B64.encode(winner)
        );
    }

    #[test]
    fn legacy_derived_key_blob_still_decrypts() {
        // Blobs written before PR-05 (encrypted with the legacy
        // derivation from `USER`/`USERNAME`, T2-PR9-02) must keep
        // decrypting. The fixture here is a REAL legacy blob: it
        // is encrypted with the legacy key itself, not with the
        // current `encrypt_token` — the old version of this test
        // used `encrypt_token`, which only proved a new-key
        // round trip.
        let kr = MockKeyring::new(true);
        let legacy = encrypt_with_key(&legacy_machine_key(), "old-secret").unwrap();
        assert_eq!(load_secret_with(&legacy, &kr).unwrap(), "old-secret");
        // Migration of a legacy blob still works.
        let migrated = migrate_secret_with(&legacy, ENTRY_LEGACY_WEBHOOK, &kr).unwrap();
        assert_eq!(migrated, format!("{KEYRING_PREFIX}{ENTRY_LEGACY_WEBHOOK}"));
        assert_eq!(load_secret_with(&migrated, &kr).unwrap(), "old-secret");
    }

    #[test]
    fn kek_read_error_never_overwrites_stored_kek() {
        // T2-PR9-01: an uncertain KEK read (transient backend
        // failure) must not be treated as "no KEK yet" — the
        // stored key must survive, and blobs keep working via
        // the derived-key fallback.
        let kr = MockKeyring::failing_gets();
        let kek_b64 = B64.encode([7u8; 32]);
        kr.set(ENTRY_MACHINE_KEK, &kek_b64).unwrap();
        // Encrypt falls back to the derived key without touching
        // the stored KEK, and the blob still round-trips.
        let stored = encrypt_machine_blob_with("tok-123", &kr).unwrap();
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "tok-123");
        assert_eq!(
            kr.stored_value(ENTRY_MACHINE_KEK).as_deref(),
            Some(kek_b64.as_str())
        );
        // A blob encrypted with the stored KEK fails closed while
        // reads fail — it must not silently decrypt with a fresh
        // key — and the stored KEK is still untouched.
        let kek_blob = encrypt_with_key(&[7u8; 32], "kek-secret").unwrap();
        assert!(load_secret_with(&kek_blob, &kr).is_err());
        assert_eq!(
            kr.stored_value(ENTRY_MACHINE_KEK).as_deref(),
            Some(kek_b64.as_str())
        );
    }

    #[test]
    fn concurrent_kek_init_stores_a_single_kek() {
        // T2-PR9-01: concurrent first-use callers must not
        // generate two different KEKs — the last writer would win
        // and blobs encrypted with the other key would become
        // unreadable.
        use std::sync::Arc;
        let kr = Arc::new(MockKeyring::new(true));
        let blobs: Vec<String> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|i| {
                    let kr = Arc::clone(&kr);
                    s.spawn(move || encrypt_machine_blob_with(&format!("tok-{i}"), &*kr).unwrap())
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        // Every blob decrypts against the one stored KEK.
        for (i, blob) in blobs.iter().enumerate() {
            assert_eq!(load_secret_with(blob, &*kr).unwrap(), format!("tok-{i}"));
        }
    }

    #[test]
    fn decrypt_path_never_creates_a_kek() {
        // T2-PR9-07: reading a blob must not generate a KEK or
        // probe the keyring beyond the single `get`.
        let kr = MockKeyring::new(true);
        let blob = encrypt_token("tok-123").unwrap();
        assert_eq!(load_secret_with(&blob, &kr).unwrap(), "tok-123");
        assert!(!kr.contains(ENTRY_MACHINE_KEK));
    }

    #[test]
    fn corrupted_kek_entry_is_replaced_not_fatal() {
        let kr = MockKeyring::new(true);
        kr.set(ENTRY_MACHINE_KEK, "not-valid-base64!!!").unwrap();
        let stored = encrypt_machine_blob_with("tok-123", &kr).unwrap();
        assert_eq!(load_secret_with(&stored, &kr).unwrap(), "tok-123");
        // The entry now holds a fresh valid 32-byte KEK.
        let kek = B64.decode(kr.get(ENTRY_MACHINE_KEK).unwrap()).unwrap();
        assert_eq!(kek.len(), 32);
    }

    #[test]
    fn keyring_reference_fails_closed_when_unavailable_or_missing() {
        let kr = MockKeyring::new(false);
        let err = load_secret_with("kr:account-token", &kr).unwrap_err();
        assert!(err.contains("khóa hệ thống"), "{err}");
        let kr = MockKeyring::new(true);
        let err = load_secret_with("kr:account-token", &kr).unwrap_err();
        assert!(err.contains("No matching credential"), "{err}");
        assert!(load_secret_with("kr:", &kr).is_err());
        assert!(load_secret_with("", &kr).is_err());
    }

    #[test]
    fn migration_moves_blob_to_keyring_and_verifies() {
        let kr = MockKeyring::new(true);
        let blob = encrypt_token("webhook-url").unwrap();
        let migrated = migrate_secret_with(&blob, ENTRY_LEGACY_WEBHOOK, &kr).unwrap();
        assert_eq!(migrated, format!("{KEYRING_PREFIX}{ENTRY_LEGACY_WEBHOOK}"));
        assert_eq!(load_secret_with(&migrated, &kr).unwrap(), "webhook-url");
        // Idempotent: references and empties are left alone.
        assert!(migrate_secret_with(&migrated, ENTRY_LEGACY_WEBHOOK, &kr).is_none());
        assert!(migrate_secret_with("", ENTRY_LEGACY_WEBHOOK, &kr).is_none());
        // Undecryptable blobs stay put.
        assert!(migrate_secret_with("not-a-blob!!!", ENTRY_LEGACY_WEBHOOK, &kr).is_none());
    }

    #[test]
    fn migration_is_noop_without_keyring() {
        let kr = MockKeyring::new(false);
        let blob = encrypt_token("webhook-url").unwrap();
        assert!(migrate_secret_with(&blob, ENTRY_LEGACY_WEBHOOK, &kr).is_none());
    }

    #[test]
    fn delete_secret_removes_keyring_entry_only() {
        let kr = MockKeyring::new(true);
        let stored = store_secret_with("destination:abc", "url", &kr).unwrap();
        delete_secret_with(&stored, &kr);
        assert!(!kr.contains("destination:abc"));
        // Deleting a blob is a harmless no-op.
        let blob = encrypt_token("x").unwrap();
        delete_secret_with(&blob, &kr);
    }

    #[tokio::test]
    async fn os_keyring_calls_from_async_context_do_not_panic() {
        // This test runs inside a tokio runtime: the OS-keyring
        // path must never panic here (operations run on a
        // dedicated thread). The result depends on the machine —
        // this VM has no Secret Service daemon, so reads fail —
        // but the calls must return either way.
        let _ = load_secret("kr:nicord-test-nonexistent-entry");
        let _ = OsKeyring.available();
    }

    #[test]
    fn destination_entries_are_namespaced() {
        assert_eq!(
            destination_entry("550e8400-e29b-41d4-a716-446655440000"),
            "destination:550e8400-e29b-41d4-a716-446655440000"
        );
    }
}
