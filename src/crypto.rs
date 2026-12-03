//! Token encryption: AES-256-GCM, key tied to this machine (Spec §9).
//! The token is NEVER stored in plaintext, NEVER logged, NEVER uploaded.
//!
//! User secrets are stored through `secret_store`, which prefers the
//! OS keyring and falls back to these machine-key functions. The
//! fallback blob key is a random KEK held in the OS keyring when
//! available (see `secret_store::blob_key_with`); `machine_key`
//! below is only the last-resort derivation for when the keyring
//! is unavailable or a write fails. Use `encrypt_token`/`decrypt_token`
//! directly only for the fallback path and for values that are not
//! user secrets.

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Key, Nonce,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rand::RngCore;
use sha2::digest::generic_array::GenericArray;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// Derive a 32-byte machine key from /etc/machine-id (or a
/// fallback), the real OS user id, and a Nicord-specific salt.
/// The key never leaves this machine.
///
/// This is the LAST RESORT key (B2-D01): `secret_store` prefers a
/// random KEK held in the OS keyring (see `secret_store::blob_key_with` there),
/// and only falls back to this derivation when the keyring is
/// unavailable or a write fails. The derivation is deliberately weak — the machine
/// id is world-readable and the user id is public — so a blob
/// encrypted with it is obfuscation against casual copying, never
/// confidentiality against a local attacker. Callers that encrypt
/// a user secret with it must warn loudly (see `secret_store`).
///
/// PR-05 changed the derivation's user input (T2-PR9-02): before
/// PR-05 it hashed the `USER`/`USERNAME` environment variables,
/// which any process can spoof. Decryption still tries that old
/// derivation — see `legacy_machine_key` — so blobs written by
/// older versions keep decrypting: KEK first, then this key,
/// then the legacy key (see `decrypt_token`). On macOS the input
/// changed again in this PR (A6-PR9-01: the real UID from
/// `getuid()` instead of the env vars); macOS blobs written with
/// the env-based input are exactly the legacy derivation, so they
/// still decrypt too. Do not change the
/// inputs of either derivation.
pub fn machine_key() -> Zeroizing<[u8; 32]> {
    let machine_id = std::fs::read_to_string("/etc/machine-id").unwrap_or_else(|_| {
        tracing::warn!(
            "không đọc được /etc/machine-id — khóa máy dùng hằng số dự phòng, yếu hơn nhiều"
        );
        "nicord-fallback-machine".to_string()
    });
    let user = real_user_id();
    let mut hasher = Sha256::new();
    hasher.update(b"nicord-machine-key-v1");
    hasher.update(machine_id.trim().as_bytes());
    hasher.update(user.as_bytes());
    // T2-PR9-04: the digest IS the key — `finalize_into` writes
    // it straight into the zeroizing buffer, so the caller never
    // holds a plain `GenericArray` copy of the digest to be dropped
    // unwiped (`Zeroizing` cannot wrap a `GenericArray`: it lacks
    // `DefaultIsZeroes`). A3-PR9-02: that only removes the
    // caller-side copy — the hasher's own internal state still
    // holds the digest and is dropped without wiping.
    let mut key = Zeroizing::new([0u8; 32]);
    hasher.finalize_into(GenericArray::from_mut_slice(&mut *key));
    key
}

/// The OS user identity that goes into the machine key. On Linux
/// this is the REAL user id from `/proc/self/status` — never the
/// `USER`/`USERNAME` environment variables, which any process can
/// spoof (B2-D01); the env fallback there only runs when `/proc`
/// itself is unreadable, and it warns. On macOS there is no
/// `/proc`, so the UID comes from `getuid()` instead (A6-PR9-01) —
/// the env fallback the old code used there was spoofable and ran
/// silently (T2-PR9-11). On Windows there is no
/// machine-id file, so the username + computer name stand in
/// (still weak — the KEK in the OS keyring is the real protection
/// there).
fn real_user_id() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("Uid:") {
                    if let Some(uid) = rest.split_whitespace().next() {
                        return format!("uid:{uid}");
                    }
                }
            }
        }
        tracing::warn!(
            "không đọc được UID thật từ /proc/self/status — dùng biến môi trường USER làm dự phòng"
        );
        std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "unknown".to_string())
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // A6-PR9-01: the real UID from `getuid()` — on macOS there
        // is no `/proc`, and the `USER`/`USERNAME` env vars the old
        // code hashed here are spoofable (B2-D01), so the PR's
        // "real OS user identity" claim did not hold on macOS. The
        // derived key changes on macOS vs the env-based input, but
        // blobs written with it still decrypt: on macOS the old
        // env-based derivation is byte-identical to
        // `legacy_machine_key`, which `decrypt_token` still tries.
        format!("uid:{}", unsafe { libc::getuid() })
    }
    #[cfg(not(unix))]
    {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "unknown".to_string());
        let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_string());
        format!("{host}\\{user}")
    }
}

/// The pre-PR-05 machine-key derivation (T2-PR9-02), kept
/// byte-identical for decryption only: SHA-256 over
/// `"nicord-machine-key-v1" || machine-id.trim() || user`, where
/// `user` is the `USER`/`USERNAME` environment variable (or
/// `"unknown"`). PR-05 replaced that input with the real OS user
/// id because env vars can be spoofed, which changed the key —
/// so every blob written before PR-05 is encrypted with THIS key
/// and would be lost without this fallback. Never encrypt with
/// it; new blobs use `machine_key` (or the KEK). Do not change
/// the inputs: the test below pins them with a fixed blob.
pub fn legacy_machine_key() -> Zeroizing<[u8; 32]> {
    let machine_id = std::fs::read_to_string("/etc/machine-id")
        .unwrap_or_else(|_| "nicord-fallback-machine".to_string());
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".to_string());
    legacy_machine_key_from(&machine_id, &user)
}

/// Pure form of `legacy_machine_key`, for the fixed-vector test:
/// the same hash, with the machine id and user supplied by the
/// caller instead of read from the machine.
fn legacy_machine_key_from(machine_id: &str, user: &str) -> Zeroizing<[u8; 32]> {
    let mut hasher = Sha256::new();
    hasher.update(b"nicord-machine-key-v1");
    hasher.update(machine_id.trim().as_bytes());
    hasher.update(user.as_bytes());
    // T2-PR9-04: see `machine_key` — hash straight into the
    // zeroizing buffer, never into a plain digest value.
    let mut key = Zeroizing::new([0u8; 32]);
    hasher.finalize_into(GenericArray::from_mut_slice(&mut *key));
    key
}

/// Encrypt with an explicit 32-byte key. Output: base64(nonce[12]
/// || ciphertext). Same format as `encrypt_token`, which delegates
/// here with the machine key. Portable exports use a
/// passphrase-derived key (see `pbkdf2_hmac_sha256`).
pub fn encrypt_with_key(key_bytes: &[u8; 32], plaintext: &str) -> Result<String, String> {
    let key = Key::<Aes256Gcm>::from_slice(key_bytes);
    let cipher = Aes256Gcm::new(key);
    let mut nonce_bytes = [0u8; 12];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ct = cipher
        .encrypt(nonce, plaintext.as_bytes())
        .map_err(|e| format!("mã hóa thất bại: {e}"))?;
    let mut blob = nonce_bytes.to_vec();
    blob.extend_from_slice(&ct);
    Ok(B64.encode(blob))
}

/// Decrypt a blob produced by `encrypt_with_key` with the same key.
/// The error message never says which key was wrong beyond the
/// generic hint — a wrong passphrase and a corrupt file look the same.
pub fn decrypt_with_key(key_bytes: &[u8; 32], blob_b64: &str) -> Result<String, String> {
    let blob = B64
        .decode(blob_b64)
        .map_err(|e| format!("giá trị mã hóa không hợp lệ: {e}"))?;
    if blob.len() < 12 {
        return Err("giá trị mã hóa quá ngắn".into());
    }
    let (nonce_bytes, ct) = blob.split_at(12);
    let key = Key::<Aes256Gcm>::from_slice(key_bytes);
    let cipher = Aes256Gcm::new(key);
    let pt = cipher
        .decrypt(Nonce::from_slice(nonce_bytes), ct)
        .map_err(|_| "giải mã thất bại — sai khóa hoặc dữ liệu hỏng".to_string())?;
    String::from_utf8(pt).map_err(|_| "giá trị đã giải mã không phải UTF-8 hợp lệ".to_string())
}

/// Encrypt a token with the machine key. Output: base64(nonce[12] || ciphertext).
/// Last-resort API: prefer `secret_store` (keyring first, KEK-backed
/// blob second) for user secrets. Kept for decrypting blobs written
/// by older versions and for values that are not user secrets.
pub fn encrypt_token(token: &str) -> Result<String, String> {
    encrypt_with_key(&machine_key(), token)
}

/// Decrypt a token produced by `encrypt_token`. Last-resort API:
/// see `encrypt_token`. Tries the current machine key first, then
/// the pre-PR-05 legacy derivation (T2-PR9-02), so blobs written
/// before PR-05 changed the derivation inputs still decrypt.
pub fn decrypt_token(blob_b64: &str) -> Result<String, String> {
    let current = machine_key();
    match decrypt_with_key(&current, blob_b64) {
        Ok(plain) => Ok(plain),
        Err(first_err) => {
            let legacy = legacy_machine_key();
            if *legacy != *current {
                if let Ok(plain) = decrypt_with_key(&legacy, blob_b64) {
                    return Ok(plain);
                }
            }
            Err(map_decrypt_error(first_err))
        }
    }
}

/// The error message never says which key was wrong beyond the
/// generic hint — a wrong passphrase and a corrupt file look the same.
fn map_decrypt_error(e: String) -> String {
    if e.contains("giải mã thất bại") {
        "giải mã thất bại — token đã được mã hóa trên máy khác".to_string()
    } else {
        e
    }
}

/// PBKDF2-HMAC-SHA256 (RFC 2898) via the audited `pbkdf2` crate
/// (PR-05: the hand-rolled HMAC/PBKDF2 are gone — B2-D12; the
/// `pbkdf2` crate uses the audited `hmac` crate internally). Returns an
/// error instead of panicking when `iterations` is 0: in release
/// builds `panic = "abort"`, so the old `assert!` could kill the
/// whole app on a hostile import file. Verified against RFC 6070
/// vectors. Portable exports use 600,000 iterations (OWASP's
/// recommendation for PBKDF2-HMAC-SHA256); export/import are
/// infrequent, so the ~0.2s cost is acceptable.
///
/// T2-PR9-04: the output IS the derived key, so it is returned in
/// a `Zeroizing` buffer — a plain `Vec<u8>` would leave a heap
/// copy of the key behind at every call site.
pub fn pbkdf2_hmac_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> Result<Zeroizing<Vec<u8>>, String> {
    if iterations == 0 {
        return Err("số vòng lặp PBKDF2 phải > 0".to_string());
    }
    let mut out = Zeroizing::new(vec![0u8; out_len]);
    pbkdf2::pbkdf2_hmac::<Sha256>(password, salt, iterations, &mut out);
    Ok(out)
}

/// Random salt for portable exports (16 bytes, base64 in the file).
pub fn random_salt() -> [u8; 16] {
    let mut salt = [0u8; 16];
    rand::rng().fill_bytes(&mut salt);
    salt
}

/// Show only the last 4 characters of a token, e.g. `****abcd`.
/// For an input of 4 chars or fewer (e.g. an already-truncated tail),
/// show those chars — they ARE the last 4.
/// Char-based, never byte-slicing: safe for multi-byte input.
pub fn mask_token(token: &str) -> String {
    let tail: String = token
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("****{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let token = "test-token-1234567890";
        let enc = encrypt_token(token).unwrap();
        assert_ne!(enc, token);
        assert_eq!(decrypt_token(&enc).unwrap(), token);
    }

    #[test]
    fn pbkdf2_matches_rfc6070() {
        // RFC 6070: password "password", salt "salt", 1 iteration.
        let dk = pbkdf2_hmac_sha256(b"password", b"salt", 1, 32).unwrap();
        let hex: String = dk.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        // 2 iterations.
        let dk = pbkdf2_hmac_sha256(b"password", b"salt", 2, 32).unwrap();
        let hex: String = dk.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
        // 4096 iterations.
        let dk = pbkdf2_hmac_sha256(b"password", b"salt", 4096, 32).unwrap();
        let hex: String = dk.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
        );
    }

    #[test]
    fn pbkdf2_rejects_zero_iterations_instead_of_panicking() {
        // B2-D12: the old `assert!(iterations > 0)` aborted the
        // whole app in release builds (`panic = "abort"`).
        let err = pbkdf2_hmac_sha256(b"password", b"salt", 0, 32).unwrap_err();
        assert!(err.contains("> 0"), "{err}");
    }

    #[test]
    fn pbkdf2_multi_block_output_matches_hand_computed() {
        // 64-byte output spans two PBKDF2 blocks: the first 32
        // bytes must equal the single-block RFC 6070 vector.
        let dk = pbkdf2_hmac_sha256(b"password", b"salt", 1, 64).unwrap();
        assert_eq!(dk.len(), 64);
        let hex: String = dk[..32].iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        // Second block differs from the first (block index 2).
        assert_ne!(dk[..32], dk[32..]);
    }

    #[test]
    fn explicit_key_roundtrip_and_wrong_key_fails() {
        let key = [7u8; 32];
        let enc = encrypt_with_key(&key, "secret-value").unwrap();
        assert_eq!(decrypt_with_key(&key, &enc).unwrap(), "secret-value");
        assert!(decrypt_with_key(&[8u8; 32], &enc).is_err());
    }

    #[test]
    fn mask_shows_last_four_only() {
        assert_eq!(mask_token("abcdefgh"), "****efgh");
    }

    #[test]
    fn machine_key_is_deterministic_and_zeroized_on_drop() {
        // Legacy blobs must keep decrypting: the derivation is
        // stable across calls in one process (and across restarts
        // on the same machine/user). The return type is
        // `Zeroizing<[u8; 32]>`, so the bytes are wiped when the
        // value drops — enforced by the type, checked here by the
        // signature, not by reading freed memory.
        let a = machine_key();
        let b = machine_key();
        assert_eq!(&*a, &*b);
        assert_ne!(&*a, &[0u8; 32]);
        fn assert_zeroizing(_: &Zeroizing<[u8; 32]>) {}
        assert_zeroizing(&a);
    }

    #[test]
    fn legacy_derivation_fixture_decrypts() {
        // T2-PR9-02: this blob was encrypted with the PRE-PR-05
        // derivation (machine-id "0123456789abcdef0123456789abcdef"
        // + user "legacy-user", see `legacy_machine_key_from`).
        // It pins the legacy derivation byte-identical: if anyone
        // changes the legacy inputs, this blob stops decrypting
        // and the test fails. (The nonce is random per encryption,
        // so these exact bytes were captured once from a real run
        // — any valid blob for these inputs works as the fixture.)
        let blob = "ZVb5K8t+KxxyQG022H2tiXa35LRR5LkwTeBjd3YbR2LMDL/8HVg=";
        let key = legacy_machine_key_from("0123456789abcdef0123456789abcdef", "legacy-user");
        assert_eq!(decrypt_with_key(&key, blob).unwrap(), "old-secret");
    }

    #[test]
    fn decrypt_token_falls_back_to_legacy_derivation() {
        // T2-PR9-02: a blob encrypted with the legacy (pre-PR-05)
        // derivation must decrypt through `decrypt_token`, which
        // tries the current key first and the legacy key second.
        let blob = encrypt_with_key(&legacy_machine_key(), "old-secret").unwrap();
        if *legacy_machine_key() != *machine_key() {
            // On this machine the two derivations differ, so the
            // current key alone must NOT open the legacy blob —
            // proving the legacy attempt is what saves it. (Since
            // A6-PR9-01 this check runs on every platform,
            // including macOS: the current macOS derivation uses
            // the real UID, so it no longer coincides with the
            // legacy env-based derivation. The fixture test above
            // still pins the legacy derivation itself.)
            assert!(decrypt_with_key(&machine_key(), &blob).is_err());
        }
        assert_eq!(decrypt_token(&blob).unwrap(), "old-secret");
    }

    #[test]
    fn mask_handles_unicode_and_short_inputs() {
        assert_eq!(mask_token(""), "****");
        assert_eq!(mask_token("ab"), "****ab");
        // Last 4 chars, not last 4 bytes: must not panic and must not
        // split a multi-byte char.
        assert_eq!(mask_token("abéééé"), "****éééé");
        assert_eq!(mask_token("éééé"), "****éééé");
    }
}
