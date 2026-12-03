//! Fake signed release artifacts for updater integration tests
//! (Phase 0, plan §3.1): a zip with one fake exe, its
//! `SHA256SUMS.txt`, and a real Ed25519 signature made with a
//! throwaway test key — NEVER the production signing key
//! (`f2afa4fa…` in `src/updater.rs`).

use std::io::{Cursor, Write};

use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};

/// One fake signed release.
pub struct SignedRelease {
    /// The zip bytes (one file, `Nicord.exe`, fake contents).
    pub zip_bytes: Vec<u8>,
    /// `SHA256SUMS.txt` contents: `<sha256>  <asset_name>\n`.
    pub sums_text: String,
    /// Raw 64-byte Ed25519 signature over `sums_text`.
    pub signature: Vec<u8>,
    /// Hex of the throwaway test public key — pass to
    /// `verify_checksums_signature_with_key`, never the production key.
    pub public_key_hex: String,
    pub asset_name: String,
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Build a fake release signed with a fresh random test key.
pub fn make_signed_release() -> SignedRelease {
    let asset_name = "Nicord-test.zip".to_string();
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        zip.start_file("Nicord.exe", zip::write::SimpleFileOptions::default())
            .expect("zip start_file must succeed");
        zip.write_all(b"fake-exe-bytes-for-test-only")
            .expect("zip write must succeed");
        zip.finish().expect("zip finish must succeed");
    }
    let zip_bytes = buf.into_inner();
    let hash = hex_encode(&Sha256::digest(&zip_bytes));
    let sums_text = format!("{hash}  {asset_name}\n");
    // `SigningKey::generate` needs ed25519-dalek's `rand_core`
    // feature, which this crate does not enable — seed from the
    // thread RNG and build the key from bytes instead.
    let seed: [u8; 32] = rand::random();
    let signing = SigningKey::from_bytes(&seed);
    let signature = signing.sign(sums_text.as_bytes()).to_bytes().to_vec();
    let public_key_hex = hex_encode(&signing.verifying_key().to_bytes());
    SignedRelease {
        zip_bytes,
        sums_text,
        signature,
        public_key_hex,
        asset_name,
    }
}
