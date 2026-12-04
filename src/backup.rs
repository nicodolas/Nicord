//! Config export/import for backup and cross-machine use.
//!
//! The problem: secrets in `config.json` and the destinations table
//! are stored machine-locally — either as OS-keyring references or
//! as blobs encrypted with a machine-tied key (see `secret_store`
//! and `crypto::machine_key`) — so copying those files to another
//! machine leaves the secrets unusable there. Portable exports
//! solve this by resolving every secret and re-encrypting it under
//! a passphrase-derived key (PBKDF2-HMAC-SHA256, 600k iterations,
//! AES-256-GCM). Import decrypts with the passphrase and stores
//! each secret locally again (keyring when available, else a
//! machine blob).
//!
//! Three modes:
//! - `portable`: secrets included, passphrase-encrypted. For moving
//!   to another machine. The file MUST be treated like a password
//!   vault — a weak passphrase means weak protection.
//! - `safe`: secrets omitted (destinations arrive without URLs,
//!   token/webhook fields empty). For sharing a setup or a public
//!   backup. The user re-enters credentials on the other machine.
//! - `local`: every secret is resolved and stored as a
//!   machine-encrypted blob (B2-D02) — never a bare `kr:`
//!   reference, so restoring the backup brings back the secrets
//!   as they were when backed up, even after an import overwrote
//!   the keyring entries. Only restorable on the SAME machine.
//!   Used for the automatic backup taken before an import
//!   replaces the current config.
//!
//! What is exported: AppConfig (minus secrets, which live in the
//! `secrets` block), destinations, scenarios, templates. What is
//! NOT exported: send logs (history, not config) and meta counters.
//! Scenario `variables` are exported as-is: if the user stored a
//! secret in a variable, it is in the file. That is documented in
//! the UI and in CONFIG-RULES.md.
//!
//! Import REPLACES the current config, destinations, scenarios,
//! and templates (it does not merge). A local-mode backup of the
//! current state is written first, and the UI requires explicit
//! confirmation. Invalid entries are skipped with warnings, never
//! silently dropped.

use crate::{
    crypto::{decrypt_with_key, encrypt_with_key, pbkdf2_hmac_sha256, random_salt},
    destination::Destination,
    scenario::Scenario,
    secret_store::{
        destination_entry, encrypt_machine_blob_with, load_secret_with, store_secret_with, Keyring,
        OsKeyring, ENTRY_ACCOUNT_TOKEN, ENTRY_LEGACY_WEBHOOK,
    },
    store::{AppConfig, Store, WebhookHealth},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub const EXPORT_FORMAT: &str = "nicord-export";
pub const EXPORT_VERSION: u32 = 1;
pub const EXPORT_KDF_ITERATIONS: u32 = 600_000;

/// Export modes (see module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportMode {
    Portable,
    Safe,
    Local,
}

/// The `secrets` block of a portable export. All values are
/// AES-GCM blobs under the passphrase-derived key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortableSecrets {
    pub kdf: String,
    pub iterations: u32,
    pub salt_b64: String,
    /// Portable-encrypted account token ("" when none stored).
    #[serde(default)]
    pub token: String,
    /// Portable-encrypted legacy webhook URL ("" when none stored).
    #[serde(default)]
    pub webhook_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportFile {
    pub format: String,
    pub version: u32,
    pub exported_at: String,
    pub mode: ExportMode,
    /// AppConfig with secret fields cleared (the real secrets live
    /// in `secrets` for portable/local, nowhere for safe).
    pub app_config: AppConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<PortableSecrets>,
    #[serde(default)]
    pub destinations: Vec<Destination>,
    #[serde(default)]
    pub scenarios: Vec<Scenario>,
    #[serde(default)]
    pub templates: Vec<TemplateEntry>,
    /// Durable template counters (idea #6). Not secrets: included
    /// in every mode. Missing in older files → empty (a fresh
    /// counter starts at 1). Import replaces the whole set.
    #[serde(default)]
    pub counters: std::collections::HashMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateEntry {
    pub name: String,
    pub content: String,
}

#[derive(Debug, Default)]
pub struct ImportReport {
    pub scenarios_imported: usize,
    pub scenarios_skipped: usize,
    pub destinations_imported: usize,
    pub destinations_skipped: usize,
    pub templates_imported: usize,
    pub warnings: Vec<String>,
}

/// Derive a 32-byte export key from a passphrase + salt. The key
/// is wiped from RAM when it drops (`Zeroizing`, B2-D13); an
/// iteration count of 0 is an error, never a panic (B2-D12).
fn export_key(
    passphrase: &str,
    salt: &[u8],
    iterations: u32,
) -> Result<Zeroizing<[u8; 32]>, String> {
    // T2-PR9-04: `pbkdf2_hmac_sha256` returns a `Zeroizing` buffer,
    // so the derived key is wiped when this copy drops, too.
    let dk = pbkdf2_hmac_sha256(passphrase.as_bytes(), salt, iterations, 32)?;
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&dk);
    Ok(key)
}

/// Build an export file from the current state. `passphrase` is
/// required for portable mode, ignored otherwise. The returned
/// warnings name database rows too corrupt to parse that were left
/// out of the export; the caller must show them.
pub fn build_export(
    store: &Store,
    config: &AppConfig,
    mode: ExportMode,
    passphrase: &str,
) -> Result<(ExportFile, Vec<String>), String> {
    build_export_with_iterations(store, config, mode, passphrase, EXPORT_KDF_ITERATIONS)
}

/// Build an export with an explicit KDF iteration count. Production
/// uses `EXPORT_KDF_ITERATIONS`; tests use a small count for speed.
/// The count is recorded in the file, and import honors it.
fn build_export_with_iterations(
    store: &Store,
    config: &AppConfig,
    mode: ExportMode,
    passphrase: &str,
    iterations: u32,
) -> Result<(ExportFile, Vec<String>), String> {
    build_export_with_iterations_with(store, config, mode, passphrase, iterations, &OsKeyring)
}

/// Build an export with an explicit KDF iteration count and an
/// injectable keyring (tests use a mock).
fn build_export_with_iterations_with(
    store: &Store,
    config: &AppConfig,
    mode: ExportMode,
    passphrase: &str,
    iterations: u32,
    kr: &dyn Keyring,
) -> Result<(ExportFile, Vec<String>), String> {
    if mode == ExportMode::Portable && passphrase.is_empty() {
        return Err("cần mật khẩu cho file xuất portable".into());
    }
    let mut app_config = config.clone();
    // Secrets never live in `app_config` inside the file.
    app_config.encrypted_token.clear();
    app_config.encrypted_webhook_url.clear();

    let (destinations, mut load_warnings) = store.load_destinations_with_warnings()?;
    let (mut scenarios, scenario_warnings) = store.load_scenarios_with_warnings()?;
    load_warnings.extend(scenario_warnings);
    let templates = store
        .load_templates()?
        .into_iter()
        .map(|(_, name, content)| TemplateEntry { name, content })
        .collect::<Vec<_>>();

    let (secrets, destinations) = match mode {
        ExportMode::Safe => {
            // Strip every destination URL; the user re-pastes them.
            let stripped: Vec<Destination> = destinations
                .into_iter()
                .map(|mut d| {
                    d.encrypted_url.clear();
                    d
                })
                .collect();
            (None, stripped)
        }
        ExportMode::Local => {
            // B2-D02: snapshot every secret as a machine-encrypted
            // blob — never a bare `kr:` reference. The old code
            // copied the stored values as-is, so a local backup
            // held only references; after an import overwrote the
            // keyring entries, restoring that backup resolved the
            // references to the NEW secrets instead of the ones
            // that were backed up. The secrets block is not needed:
            // the blob values stay in their original fields.
            // A secret that cannot be resolved fails the export
            // loudly (like portable mode): a backup that cannot
            // restore its secrets would be a false safety net.
            app_config.encrypted_token =
                local_snapshot(&config.encrypted_token, kr, "token tài khoản")?;
            app_config.encrypted_webhook_url =
                local_snapshot(&config.encrypted_webhook_url, kr, "webhook URL")?;
            let mut snapshotted = Vec::with_capacity(destinations.len());
            for mut d in destinations {
                d.encrypted_url = local_snapshot(
                    &d.encrypted_url,
                    kr,
                    &format!("đích đến '{}'", d.display_name()),
                )?;
                snapshotted.push(d);
            }
            for s in scenarios.iter_mut() {
                snapshot_scenario_api_urls(s, kr)?;
            }
            (None, snapshotted)
        }
        ExportMode::Portable => {
            let salt = random_salt();
            let key = export_key(passphrase, &salt, iterations)?;
            // Decrypt with the machine key, re-encrypt with the
            // export key. A secret that cannot be decrypted locally
            // (e.g. copied from another machine) is exported empty
            // with a warning in the report — never as a broken blob.
            let mut warnings = Vec::new();
            let token =
                portable_reencrypt(&config.encrypted_token, &key, &mut warnings, "token", kr);
            let webhook_url = portable_reencrypt(
                &config.encrypted_webhook_url,
                &key,
                &mut warnings,
                "webhook URL",
                kr,
            );
            let mut ported = Vec::with_capacity(destinations.len());
            for mut d in destinations {
                if d.encrypted_url.trim().is_empty() {
                    ported.push(d);
                    continue;
                }
                let re = portable_reencrypt(
                    &d.encrypted_url,
                    &key,
                    &mut warnings,
                    &format!("đích đến '{}'", d.display_name()),
                    kr,
                );
                d.encrypted_url = re;
                ported.push(d);
            }
            if !warnings.is_empty() {
                // Surface via a sentinel: the caller reads warnings
                // from the export result. For now, encode them as a
                // warning destination is wrong — instead, fail loudly
                // so the user knows the export is incomplete.
                return Err(format!(
                    "không xuất được các secret này (có thể thuộc về máy khác): {}",
                    warnings.join("; ")
                ));
            }
            let secrets = PortableSecrets {
                kdf: "pbkdf2-hmac-sha256".to_string(),
                iterations,
                salt_b64: B64.encode(salt),
                token,
                webhook_url,
            };
            (Some(secrets), ported)
        }
    };

    Ok((
        ExportFile {
            format: EXPORT_FORMAT.to_string(),
            version: EXPORT_VERSION,
            exported_at: chrono::Utc::now().to_rfc3339(),
            mode,
            app_config,
            secrets,
            destinations,
            scenarios,
            templates,
            counters: store.load_counters(),
        },
        load_warnings,
    ))
}

/// Resolve a stored secret (keyring reference or machine blob)
/// and re-encrypt it under the export key. Empty input stays empty.
/// Failures append a warning and yield an empty string (the caller
/// decides whether to abort).
fn portable_reencrypt(
    stored: &str,
    key: &[u8; 32],
    warnings: &mut Vec<String>,
    what: &str,
    kr: &dyn Keyring,
) -> String {
    if stored.trim().is_empty() {
        return String::new();
    }
    match load_secret_with(stored, kr).and_then(|plain| encrypt_with_key(key, &plain)) {
        Ok(re) => re,
        Err(_) => {
            warnings.push(what.to_string());
            String::new()
        }
    }
}

/// Resolve one stored secret and re-encrypt it as a machine blob
/// (B2-D02): a local backup must hold the secret itself, never a
/// bare `kr:` reference — after an import overwrites the keyring
/// entry, a backup holding only the reference restores the NEW
/// secret, not the one that was backed up. Empty input stays empty.
/// A secret that cannot be resolved fails loudly, like portable
/// mode: writing a backup that cannot restore its secrets would be
/// a false safety net. The plaintext is `Zeroizing` (B2-D13): it is
/// wiped as soon as the blob is formed.
fn local_snapshot(stored: &str, kr: &dyn Keyring, what: &str) -> Result<String, String> {
    if stored.trim().is_empty() {
        return Ok(String::new());
    }
    let plain = Zeroizing::new(
        load_secret_with(stored, kr)
            .map_err(|e| format!("không đọc được secret của {what} để sao lưu: {e}"))?,
    );
    encrypt_machine_blob_with(&plain, kr)
        .map_err(|e| format!("không mã hoá được secret của {what} để sao lưu: {e}"))
}

/// Snapshot every Call API node's URL reference in one scenario
/// into a machine blob (B2-D02): the node config holds a `kr:`
/// reference, and the pre-import backup must restore the URL the
/// scenario had when backed up — not whatever the entry holds
/// after an import overwrites it. Only the `url_ref` field is
/// rewritten, in place, so no other node config is touched. A blob
/// is a valid stored form for `url_ref` (see `ApiCallConfig`:
/// "`kr:` ref or encrypted blob").
fn snapshot_scenario_api_urls(s: &mut Scenario, kr: &dyn Keyring) -> Result<(), String> {
    use crate::scenario::{ApiCallConfig, NodeKind};
    for node in s.nodes.iter_mut() {
        if node.kind != NodeKind::UtilityCallApi {
            continue;
        }
        let url_ref = ApiCallConfig::from_node(node).url_ref;
        if url_ref.trim().is_empty() {
            continue;
        }
        let blob = local_snapshot(&url_ref, kr, &format!("bước lấy dữ liệu '{}'", node.id))?;
        if let Some(obj) = node.config.as_object_mut() {
            obj.insert("url_ref".to_string(), serde_json::Value::String(blob));
        }
    }
    Ok(())
}

/// Serialize an export file to pretty JSON.
pub fn export_to_json(file: &ExportFile) -> Result<String, String> {
    serde_json::to_string_pretty(file).map_err(|e| e.to_string())
}

/// Write a local-mode export of the current state to `path`
/// (machine-bound: only restorable on this machine), with
/// owner-only permissions on Unix. Returns the export warnings.
/// Shared by the pre-import backup and the scheduled automatic
/// backups so both write the same bytes the same way.
pub fn write_local_backup(
    store: &Store,
    config: &AppConfig,
    path: &std::path::Path,
) -> Result<Vec<String>, String> {
    let (file, warnings) = build_export(store, config, ExportMode::Local, "")?;
    let json = export_to_json(&file)?;
    std::fs::write(path, json).map_err(|e| e.to_string())?;
    crate::store::restrict_permissions(path);
    Ok(warnings)
}

/// Directory for scheduled automatic backups:
/// `<config_dir>/backups/`.
pub fn auto_backup_dir() -> std::path::PathBuf {
    crate::store::config_dir().join("backups")
}

/// Whether a scheduled backup is due: never run, an unparseable
/// timestamp, or the last run is at least `interval_days` old.
/// `interval_days == 0` means "due" (defensive: the UI clamps
/// the value to >= 1, but a hand-edited config must not wedge
/// the schedule silently).
pub fn auto_backup_due(
    last_at: &str,
    interval_days: u32,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    if interval_days == 0 {
        return true;
    }
    let last = match chrono::DateTime::parse_from_rfc3339(last_at) {
        Ok(t) => t.with_timezone(&chrono::Utc),
        Err(_) => return true,
    };
    now - last >= chrono::Duration::days(i64::from(interval_days))
}

/// Write one scheduled backup and prune the directory to the
/// newest `keep` files (keep is clamped to >= 1). Returns the
/// written path. Pruning is best-effort: a failed listing or a
/// failed removal never fails the backup itself.
pub fn run_auto_backup(
    store: &Store,
    config: &AppConfig,
    keep: u32,
) -> Result<std::path::PathBuf, String> {
    let dir = auto_backup_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let path = dir.join(format!("nicord-backup-{ts}.json"));
    write_local_backup(store, config, &path)?;
    prune_auto_backups(&dir, keep.max(1) as usize);
    Ok(path)
}

/// Keep the newest `keep` `nicord-backup-*.json` files in `dir`
/// (filenames sort chronologically), removing the rest.
/// Best-effort: every failure is ignored.
fn prune_auto_backups(dir: &std::path::Path, keep: usize) {
    let mut names: Vec<std::path::PathBuf> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .map(|n| {
                        n.to_string_lossy().starts_with("nicord-backup-")
                            && n.to_string_lossy().ends_with(".json")
                    })
                    .unwrap_or(false)
            })
            .collect(),
        Err(_) => return,
    };
    names.sort();
    if names.len() > keep {
        for old in &names[..names.len() - keep] {
            let _ = std::fs::remove_file(old);
        }
    }
}

/// Parse and validate an export file's envelope (format/version).
/// Returns the parsed file; secret decryption happens in `apply_import`.
pub fn parse_export(text: &str) -> Result<ExportFile, String> {
    let file: ExportFile = serde_json::from_str(text)
        .map_err(|e| format!("không phải file xuất Nicord hợp lệ: {e}"))?;
    if file.format != EXPORT_FORMAT {
        return Err(format!(
            "định dạng xuất '{}' không rõ (cần '{EXPORT_FORMAT}')",
            file.format
        ));
    }
    if file.version != EXPORT_VERSION {
        return Err(format!(
            "phiên bản xuất {} không được hỗ trợ (app này đọc phiên bản {EXPORT_VERSION})",
            file.version
        ));
    }
    Ok(file)
}

/// Apply an import, REPLACING the current config/destinations/
/// scenarios/templates. The caller must have taken a backup first
/// and obtained the user's confirmation. `passphrase` is required
/// for portable mode. Returns the new AppConfig + a report.
/// The caller saves the config and reloads its scenario list.
pub fn apply_import(
    store: &Store,
    file: &ExportFile,
    passphrase: &str,
) -> Result<(AppConfig, ImportReport), String> {
    apply_import_with(store, file, passphrase, &OsKeyring)
}

/// Where a pending portable secret belongs, for the phase-3
/// keyring upgrade.
enum SecretSlot {
    ConfigToken,
    ConfigWebhook,
    Destination(String),
}

/// Import with an injectable keyring (tests use a mock).
///
/// Ordering is the safety property here, in three phases:
///
/// 1. Pure validation + decryption to memory. Every fallible check
///    (KDF, passphrase, destination/scenario/template validation,
///    the destination ceiling) runs BEFORE any write, and portable
///    secrets are decrypted to plaintext in memory only, then held
///    as machine blobs. Blob forms go through the injected keyring
///    only (T2-PR9-09): forming a blob may create the machine-KEK
///    entry there, but no secret entry is written and the database
///    is untouched, so a failure here leaves no user secret behind.
/// 2. Atomic database replacement: one transaction replaces all
///    three tables plus the counters (B2-D04, see
///    `Store::replace_all`).
/// 3. Best-effort keyring upgrade (portable mode only): each secret
///    is stored under its keyring entry and the row/config field is
///    updated to the returned form. A failure here keeps the blob
///    form with a warning — it can never fail the import, because
///    the database already holds valid stored forms.
/// 4. Best-effort keyring cleanup (B2-D14): keyring entries the old
///    state referenced but the new state does not are deleted, so an
///    import cannot leave replaced secrets lingering in the OS
///    keyring forever. A failure to list the old state only warns
///    and skips the cleanup — it never fails the import.
///
/// The previous code stored config secrets into the keyring BEFORE
/// the ceiling check and the database replacement, so a rejected
/// import silently swapped the live credentials while reporting
/// failure — and the pre-import backup (which stores only `kr:`
/// references) could not restore them.
fn apply_import_with(
    store: &Store,
    file: &ExportFile,
    passphrase: &str,
    kr: &dyn Keyring,
) -> Result<(AppConfig, ImportReport), String> {
    let mut report = ImportReport::default();
    let mut config = file.app_config.clone();

    // Phase 0: key derivation. No side effects; the iteration count
    // comes from the file, bounded to reject denial-of-service
    // values (a hostile file asking for billions of iterations must
    // not hang the app).
    let portable_key: Option<Zeroizing<[u8; 32]>> = if file.mode == ExportMode::Portable {
        let secrets = file
            .secrets
            .as_ref()
            .ok_or("file xuất portable thiếu khối secret")?;
        if secrets.kdf != "pbkdf2-hmac-sha256" {
            return Err(format!("KDF '{}' không được hỗ trợ", secrets.kdf));
        }
        if !(1..=2_000_000).contains(&secrets.iterations) {
            return Err(format!(
                "số vòng lặp KDF {} không được hỗ trợ",
                secrets.iterations
            ));
        }
        if passphrase.is_empty() {
            return Err("cần mật khẩu để nhập file xuất portable".into());
        }
        let salt = B64
            .decode(&secrets.salt_b64)
            .map_err(|_| "file xuất portable có salt không hợp lệ".to_string())?;
        Some(export_key(passphrase, &salt, secrets.iterations)?)
    } else {
        None
    };

    // Secrets decrypted in phase 1, awaiting the phase-3 upgrade:
    // (keyring entry, plaintext, slot). Plaintexts are `Zeroizing`
    // (B2-D13): phase 3 drains this list, so every plaintext is
    // wiped from RAM as soon as it has been stored — and on any
    // early return the drop of the list wipes what is left.
    let mut pending_secrets: Vec<(String, Zeroizing<String>, SecretSlot)> = Vec::new();

    // Phase 1a: config secrets -> plaintext in memory (+ blob forms).
    match file.mode {
        ExportMode::Safe => {
            config.encrypted_token.clear();
            config.encrypted_webhook_url.clear();
            // Stale metadata must not survive: health "good" for a
            // webhook with no credential would be a lie.
            config.webhook_id.clear();
            config.webhook_name.clear();
            config.webhook_health = WebhookHealth::default();
            config.webhook_last_checked_at.clear();
        }
        ExportMode::Local => {
            // Values are already stored for this machine (keyring
            // references or machine blobs). Keep them as-is (they
            // came from `app_config`).
        }
        ExportMode::Portable => {
            let (Some(secrets), Some(key)) = (file.secrets.as_ref(), portable_key.as_ref()) else {
                return Err("file xuất portable thiếu khối secret".into());
            };
            let token_plain = portable_decrypt(&secrets.token, key, "token tài khoản")?;
            if !token_plain.is_empty() {
                pending_secrets.push((
                    ENTRY_ACCOUNT_TOKEN.to_string(),
                    token_plain.clone(),
                    SecretSlot::ConfigToken,
                ));
            }
            config.encrypted_token = blob_form(&token_plain, kr)?;
            let url_plain = portable_decrypt(&secrets.webhook_url, key, "webhook URL")?;
            if !url_plain.is_empty() {
                pending_secrets.push((
                    ENTRY_LEGACY_WEBHOOK.to_string(),
                    url_plain.clone(),
                    SecretSlot::ConfigWebhook,
                ));
            }
            config.encrypted_webhook_url = blob_form(&url_plain, kr)?;
        }
    }

    // Phase 1b: destinations. Validate each; skip invalid ones with
    // warnings. Duplicate ids keep the first entry (last-write-wins
    // would silently miscount the report).
    let mut imported_dests: Vec<Destination> = Vec::new();
    let mut seen_dest_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for mut d in file.destinations.clone() {
        if !seen_dest_ids.insert(d.id.clone()) {
            report.destinations_skipped += 1;
            report.warnings.push(format!(
                "Đích đến '{}' bị bỏ qua: id trùng trong file xuất.",
                d.display_name()
            ));
            continue;
        }
        // Portable: decrypt the URL to plaintext in memory (per-URL
        // failure skips only that destination); the blob form goes
        // into the row, the plaintext waits for phase 3.
        if file.mode == ExportMode::Portable && !d.encrypted_url.trim().is_empty() {
            let Some(key) = portable_key.as_ref() else {
                return Err("file xuất portable thiếu khối secret".into());
            };
            match portable_decrypt(&d.encrypted_url, key, &d.display_name()) {
                Ok(plain) => {
                    if !plain.is_empty() {
                        pending_secrets.push((
                            destination_entry(&d.id),
                            plain.clone(),
                            SecretSlot::Destination(d.id.clone()),
                        ));
                    }
                    d.encrypted_url = blob_form(&plain, kr)?;
                }
                Err(e) => {
                    report.destinations_skipped += 1;
                    report
                        .warnings
                        .push(format!("Đích đến '{}' bị bỏ qua: {e}", d.display_name()));
                    continue;
                }
            }
        }
        if file.mode == ExportMode::Safe {
            d.encrypted_url.clear();
            d.enabled = false;
        }
        if let Err(e) = d.validate() {
            report.destinations_skipped += 1;
            report
                .warnings
                .push(format!("Đích đến '{}' bị bỏ qua: {e}", d.display_name()));
            continue;
        }
        // A destination without a URL can never be enabled.
        if d.encrypted_url.trim().is_empty() {
            d.enabled = false;
        }
        imported_dests.push(d);
    }
    if imported_dests.len() > crate::destination::MAX_DESTINATIONS_HARD {
        return Err(format!(
            "file xuất chứa {} đích đến, vượt trần cứng {}",
            imported_dests.len(),
            crate::destination::MAX_DESTINATIONS_HARD
        ));
    }

    // Phase 1c: scenarios. Validate each (destination requirement
    // relaxed — the user picks destinations after import, and ids
    // from the export are preserved so references usually stay
    // valid). Validation uses the user-mode rules for structure +
    // the webhook rules minus the destination requirement; the
    // simplest correct check is: name/timezone/schedule/nodes
    // valid AND (if it has commands, it is a user-mode scenario).
    // Reuse `validate()` for structure, but allow empty channels
    // (webhook scenarios have none): validate a clone with a
    // placeholder channel when the original has none. References to
    // destinations that were not imported are cleared with a
    // warning — after replacement those destinations are gone, so
    // the scenario would silently never fire.
    let dest_ids: std::collections::HashSet<&str> =
        imported_dests.iter().map(|d| d.id.as_str()).collect();
    let mut imported_scenarios: Vec<Scenario> = Vec::new();
    let mut seen_scenario_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for mut s in file.scenarios.clone() {
        if !seen_scenario_ids.insert(s.id.clone()) {
            report.scenarios_skipped += 1;
            report.warnings.push(format!(
                "Kịch bản '{}' bị bỏ qua: id trùng trong file xuất.",
                s.name
            ));
            continue;
        }
        let mut probe = s.clone();
        if probe.channel_id.trim().is_empty() {
            probe.channel_id = "import-placeholder".to_string();
        }
        if let Err(e) = probe.validate() {
            report.scenarios_skipped += 1;
            report
                .warnings
                .push(format!("Kịch bản '{}' bị bỏ qua: {e}", s.name));
            continue;
        }
        // Drop destination ids that were not imported (broadcast
        // lists keep the ids that did arrive); warn so the user
        // can re-pick the missing ones.
        let before = s.destination_ids.len();
        s.destination_ids
            .retain(|id| dest_ids.contains(id.as_str()));
        let dropped = before - s.destination_ids.len();
        if dropped > 0 {
            report.warnings.push(format!(
                "Kịch bản '{}' dùng tới {dropped} đích đến không được nhập; các đích đến đó đã bị xóa khỏi kịch bản.",
                s.name
            ));
        }
        // Call API URLs (idea #5) are per-machine secrets: the
        // exported node carries only a reference, which will not
        // resolve on this machine. The scenario still imports —
        // the node fails closed at send time — but warn so the
        // user re-enters the URL before relying on it. Disabled
        // steps never fetch, so they need no URL re-entry.
        let api_nodes = s
            .nodes
            .iter()
            .filter(|n| n.enabled && n.kind == crate::scenario::NodeKind::UtilityCallApi)
            .filter(|n| {
                !crate::scenario::ApiCallConfig::from_node(n)
                    .url_ref
                    .trim()
                    .is_empty()
            })
            .count();
        if api_nodes > 0 {
            report.warnings.push(format!(
                "Kịch bản '{}' có {api_nodes} bước lấy dữ liệu: địa chỉ của chúng là bí mật gắn với máy đã xuất — nhập lại từng địa chỉ trên máy này.",
                s.name
            ));
        }
        imported_scenarios.push(s);
    }

    // Phase 1d: templates. Name + content only; content limit
    // enforced.
    let mut imported_templates: Vec<TemplateEntry> = Vec::new();
    for t in &file.templates {
        if t.name.trim().is_empty() {
            report
                .warnings
                .push("Mẫu không có tên đã bị bỏ qua.".to_string());
            continue;
        }
        if crate::preview::over_limit(&t.content) {
            report.warnings.push(format!(
                "Mẫu '{}' bị bỏ qua: vượt giới hạn 2000 ký tự.",
                t.name
            ));
            continue;
        }
        imported_templates.push(t.clone());
    }

    // Phase 2: atomic replacement. One transaction replaces all
    // three tables plus the counters, so a failure mid-way cannot
    // leave a half-replaced database. Deletion is table-wide, not
    // load-then-delete: rows too corrupt to parse must not survive
    // a "replace everything" import. The old keyring entries are
    // listed BEFORE the replacement (B2-D14): after it, the old
    // rows are gone and there is nothing left to list.
    let old_entries = match list_import_replaced_entries(store) {
        Ok(entries) => Some(entries),
        Err(e) => {
            // Best-effort hygiene only: the import itself does not
            // depend on the cleanup, so warn and carry on without it.
            report.warnings.push(format!(
                "Không liệt kê được secret cũ để dọn sau khi nhập ({e}) — các mục khóa cũ có thể còn sót lại trong khóa hệ thống."
            ));
            None
        }
    };
    store.replace_all(
        &imported_dests,
        &imported_scenarios,
        &imported_templates,
        &file.counters,
    )?;
    report.destinations_imported = imported_dests.len();
    report.scenarios_imported = imported_scenarios.len();
    report.templates_imported = imported_templates.len();

    // Phase 3: keyring upgrade (portable only; the pending list is
    // empty for other modes). Best-effort: a failure keeps the blob
    // form with a warning — the database already holds valid stored
    // forms, so this can never fail the import. The list is
    // drained, not borrowed: each plaintext is wiped from RAM
    // (`Zeroizing` drop) as soon as it has been stored, and the
    // list is empty when the loop ends (B2-D13).
    for (entry, plain, slot) in pending_secrets.drain(..) {
        // A destination dropped by validation must not leave an
        // orphaned keyring entry: its secret was queued in phase 1b
        // before `validate()` ran, so skip it here, before any
        // keyring write. The dropped plaintext is wiped by the
        // `Zeroizing` drop on `continue` (T2-PR9-08).
        if let SecretSlot::Destination(id) = &slot {
            if !imported_dests.iter().any(|d| d.id == *id) {
                continue;
            }
        }
        let stored = match store_secret_with(&entry, &plain, kr) {
            Ok(stored) => stored,
            Err(e) => {
                report.warnings.push(format!(
                    "Secret của '{entry}' giữ nguyên dạng blob mã hóa theo máy: {e}"
                ));
                continue;
            }
        };
        match slot {
            SecretSlot::ConfigToken => config.encrypted_token = stored,
            SecretSlot::ConfigWebhook => config.encrypted_webhook_url = stored,
            SecretSlot::Destination(id) => {
                if let Some(d) = imported_dests.iter_mut().find(|d| d.id == id) {
                    d.encrypted_url = stored;
                    if let Err(e) = store.save_destination(d) {
                        report.warnings.push(format!(
                            "Đích đến '{}' giữ nguyên URL mã hóa theo máy: {e}",
                            d.display_name()
                        ));
                    }
                }
            }
        }
    }

    // Phase 4: keyring cleanup (B2-D14). The import replaced the
    // whole setup, so any keyring entry the OLD state referenced
    // but the NEW state does not is orphaned: delete it, so a
    // replaced secret does not linger in the OS keyring forever.
    // Runs after phase 3, against the final stored forms — a
    // portable secret upgraded to a `kr:` reference in phase 3
    // still counts as referenced. Best-effort: `delete_secret`
    // ignores errors, and a missing entry is a no-op. The machine
    // KEK entry is never listed here, so blobs are never orphaned
    // by this cleanup.
    if let Some(old) = old_entries {
        let referenced = referenced_keyring_entries(&config, &imported_dests, &imported_scenarios);
        for stored in old {
            if !referenced.contains(&stored) {
                crate::secret_store::delete_secret_with(&stored, kr);
            }
        }
    }

    // Mark migration done: the imported state IS the destination
    // state (no legacy migration should run over it).
    config.destinations_migrated = true;
    Ok((config, report))
}

/// Keyring entries (as stored forms, e.g. `kr:destination:<id>`)
/// the CURRENT state may reference, listed before an import
/// replaces it (B2-D14): one per destination row, one per Call API
/// node's URL reference, plus the two fixed config entries. The
/// machine KEK entry is deliberately NOT listed: it backs every
/// machine blob, old and new, and must never be deleted here.
/// Rows too corrupt to parse cannot be listed — their entries are
/// left alone (the import still replaces the rows).
fn list_import_replaced_entries(store: &Store) -> Result<Vec<String>, String> {
    let mut entries = Vec::new();
    let (dests, _) = store.load_destinations_with_warnings()?;
    for d in &dests {
        entries.push(format!("kr:{}", destination_entry(&d.id)));
    }
    let (scenarios, _) = store.load_scenarios_with_warnings()?;
    for s in &scenarios {
        for n in &s.nodes {
            if n.kind != crate::scenario::NodeKind::UtilityCallApi {
                continue;
            }
            let url_ref = crate::scenario::ApiCallConfig::from_node(n).url_ref;
            if url_ref.starts_with("kr:") && url_ref.len() > 3 {
                entries.push(url_ref);
            }
        }
    }
    entries.push(format!("kr:{ENTRY_ACCOUNT_TOKEN}"));
    entries.push(format!("kr:{ENTRY_LEGACY_WEBHOOK}"));
    Ok(entries)
}

/// Keyring entries (as stored forms) the IMPORTED state still
/// references, from the stored forms that survived phase 3: a
/// `kr:` reference names its entry; a blob or an empty value
/// references nothing.
fn referenced_keyring_entries(
    config: &AppConfig,
    dests: &[Destination],
    scenarios: &[Scenario],
) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let mut add = |stored: &str| {
        if stored.starts_with("kr:") && stored.len() > 3 {
            out.insert(stored.to_string());
        }
    };
    add(&config.encrypted_token);
    add(&config.encrypted_webhook_url);
    for d in dests {
        add(&d.encrypted_url);
    }
    for s in scenarios {
        for n in &s.nodes {
            if n.kind != crate::scenario::NodeKind::UtilityCallApi {
                continue;
            }
            add(&crate::scenario::ApiCallConfig::from_node(n).url_ref);
        }
    }
    out
}

/// Decrypt a portable-encrypted value to plaintext. Empty input
/// stays empty. A wrong passphrase fails here with a clear,
/// secret-free error. Pure: no keyring, no database. The plaintext
/// is `Zeroizing` (B2-D13): it is wiped when the caller drops it.
fn portable_decrypt(blob: &str, key: &[u8; 32], what: &str) -> Result<Zeroizing<String>, String> {
    if blob.trim().is_empty() {
        return Ok(Zeroizing::new(String::new()));
    }
    decrypt_with_key(key, blob)
        .map(Zeroizing::new)
        .map_err(|_| format!("không giải mã được {what} — sai mật khẩu hoặc file xuất bị hỏng"))
}

/// Blob form of a plaintext secret: empty stays empty, else a
/// machine-encrypted blob (always a valid stored form; the phase-3
/// upgrade replaces it with a keyring reference when available).
/// Blobs use the KEK-backed machine encryption (B2-D01) through the
/// injected keyring (T2-PR9-09): phase 1 must not reach the real OS
/// keyring, so a rejected import can never create a KEK entry there.
fn blob_form(plain: &str, kr: &dyn Keyring) -> Result<String, String> {
    if plain.is_empty() {
        Ok(String::new())
    } else {
        encrypt_machine_blob_with(plain, kr)
    }
}

/// Maximum import-file size. Exports are JSON config; anything
/// larger is a mistake or hostile, and reading it unbounded spikes
/// memory before serde rejects it.
pub const MAX_IMPORT_BYTES: usize = 16 * 1024 * 1024;

/// Read an import file with a size bound. Used for both config
/// imports and single-scenario imports.
pub fn read_import_file(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    file.take((MAX_IMPORT_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > MAX_IMPORT_BYTES {
        return Err(format!(
            "file nhập lớn hơn giới hạn {} MiB",
            MAX_IMPORT_BYTES / (1024 * 1024)
        ));
    }
    String::from_utf8(buf).map_err(|_| "file nhập không phải UTF-8 hợp lệ".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::encrypt_token;
    use crate::secret_store::{api_url_entry, load_secret};

    fn test_store() -> Store {
        Store::open_memory().unwrap()
    }

    #[test]
    fn safe_export_strips_secrets() {
        let store = test_store();
        let cfg = AppConfig {
            encrypted_token: encrypt_token("tok-123").unwrap(),
            ..AppConfig::default()
        };
        let mut d = Destination::new("D1");
        d.encrypted_url = encrypt_token("https://discord.com/api/webhooks/1/abc").unwrap();
        store.save_destination(&d).unwrap();
        let (file, warnings) = build_export(&store, &cfg, ExportMode::Safe, "").unwrap();
        assert!(warnings.is_empty());
        assert!(file.app_config.encrypted_token.is_empty());
        assert!(file.secrets.is_none());
        assert!(file.destinations[0].encrypted_url.is_empty());
        // The secret values never appear in the serialized file.
        let json = export_to_json(&file).unwrap();
        assert!(!json.contains("tok-123"));
        assert!(!json.contains("webhooks/1/abc"));
    }

    #[test]
    fn portable_roundtrip_restores_secrets() {
        let store = test_store();
        let cfg = AppConfig {
            encrypted_token: encrypt_token("tok-abc").unwrap(),
            ..AppConfig::default()
        };
        let mut d = Destination::new("D1");
        d.encrypted_url = encrypt_token("https://discord.com/api/webhooks/9/xyz").unwrap();
        store.save_destination(&d).unwrap();
        // Low iteration count for test speed; import honors the
        // count recorded in the file.
        let (file, warnings) =
            build_export_with_iterations(&store, &cfg, ExportMode::Portable, "correct horse", 1000)
                .unwrap();
        assert!(warnings.is_empty());
        assert!(file.secrets.is_some());
        // Wrong passphrase fails cleanly, changing nothing.
        assert!(apply_import(&store, &file, "wrong").is_err());
        // Right passphrase restores machine-encrypted values.
        let (imported, report) = apply_import(&store, &file, "correct horse").unwrap();
        assert_eq!(report.destinations_imported, 1);
        assert_eq!(load_secret(&imported.encrypted_token).unwrap(), "tok-abc");
        let dests = store.load_destinations().unwrap();
        assert_eq!(
            load_secret(&dests[0].encrypted_url).unwrap(),
            "https://discord.com/api/webhooks/9/xyz"
        );
    }

    #[test]
    fn import_skips_invalid_entries_with_warnings() {
        let store = test_store();
        let cfg = AppConfig::default();
        let mut bad = Destination::new("");
        bad.name = String::new();
        let (mut file, _) = build_export(&store, &cfg, ExportMode::Safe, "").unwrap();
        file.destinations = vec![bad];
        let mut bad_scenario = Scenario::new("");
        bad_scenario.name = String::new();
        file.scenarios = vec![bad_scenario];
        let (_, report) = apply_import(&store, &file, "").unwrap();
        assert_eq!(report.destinations_skipped, 1);
        assert_eq!(report.scenarios_skipped, 1);
        assert_eq!(report.warnings.len(), 2);
        assert!(store.load_destinations().unwrap().is_empty());
    }

    #[test]
    fn parse_export_rejects_wrong_format_and_version() {
        assert!(parse_export("{}").is_err());
        let (mut file, _) =
            build_export(&test_store(), &AppConfig::default(), ExportMode::Safe, "").unwrap();
        file.version = 99;
        let json = export_to_json(&file).unwrap();
        assert!(parse_export(&json).is_err());
    }

    #[test]
    fn failed_import_changes_nothing_on_keyring_or_db() {
        use crate::secret_store::{Keyring, MockKeyring};
        let store = test_store();
        // Existing state that must survive a failed import.
        let existing = Destination::new("Existing");
        store.save_destination(&existing).unwrap();
        let mut scenario = Scenario::new("Existing scenario");
        scenario.channel_id = "111".to_string();
        store.save_scenario(&scenario).unwrap();
        store.save_template("t1", "hello").unwrap();
        // Live keyring entries that must not be overwritten.
        let kr = MockKeyring::new(true);
        kr.set(ENTRY_ACCOUNT_TOKEN, "OLD-TOKEN").unwrap();
        kr.set(ENTRY_LEGACY_WEBHOOK, "OLD-URL").unwrap();
        // A portable export whose config secrets decrypt fine but
        // which fails the destination ceiling: the old code stored
        // the config secrets into the keyring before this check.
        let cfg = AppConfig {
            encrypted_token: encrypt_token("NEW-TOKEN").unwrap(),
            encrypted_webhook_url: encrypt_token("https://discord.com/api/webhooks/1/new").unwrap(),
            ..AppConfig::default()
        };
        let (mut file, _) =
            build_export_with_iterations(&store, &cfg, ExportMode::Portable, "correct horse", 1000)
                .unwrap();
        for i in 0..20 {
            file.destinations
                .push(Destination::new(&format!("Extra {i}")));
        }
        assert_eq!(file.destinations.len(), 21);
        let err = apply_import_with(&store, &file, "correct horse", &kr).unwrap_err();
        assert!(err.contains("trần cứng"), "unexpected error: {err}");
        // Keyring untouched.
        assert_eq!(kr.get(ENTRY_ACCOUNT_TOKEN).unwrap(), "OLD-TOKEN");
        assert_eq!(kr.get(ENTRY_LEGACY_WEBHOOK).unwrap(), "OLD-URL");
        // Database untouched.
        assert_eq!(store.load_destinations().unwrap().len(), 1);
        assert_eq!(store.load_scenarios().unwrap().len(), 1);
        assert_eq!(store.load_templates().unwrap().len(), 1);
    }

    #[test]
    fn successful_portable_import_upgrades_secrets_to_keyring() {
        use crate::secret_store::{load_secret_with, Keyring, MockKeyring};
        let store = test_store();
        let cfg = AppConfig {
            encrypted_token: encrypt_token("tok-abc").unwrap(),
            encrypted_webhook_url: encrypt_token("https://discord.com/api/webhooks/1/abc").unwrap(),
            ..AppConfig::default()
        };
        let mut d = Destination::new("D1");
        d.encrypted_url = encrypt_token("https://discord.com/api/webhooks/9/xyz").unwrap();
        store.save_destination(&d).unwrap();
        let (file, _) =
            build_export_with_iterations(&store, &cfg, ExportMode::Portable, "correct horse", 1000)
                .unwrap();
        let kr = MockKeyring::new(true);
        let (imported, report) = apply_import_with(&store, &file, "correct horse", &kr).unwrap();
        assert!(report.warnings.is_empty());
        // Keyring now holds the imported secrets under the fixed entries.
        assert_eq!(kr.get(ENTRY_ACCOUNT_TOKEN).unwrap(), "tok-abc");
        assert_eq!(
            kr.get(ENTRY_LEGACY_WEBHOOK).unwrap(),
            "https://discord.com/api/webhooks/1/abc"
        );
        // The returned config + rows resolve through the keyring.
        assert_eq!(
            load_secret_with(&imported.encrypted_token, &kr).unwrap(),
            "tok-abc"
        );
        let dests = store.load_destinations().unwrap();
        assert_eq!(dests.len(), 1);
        assert_eq!(
            load_secret_with(&dests[0].encrypted_url, &kr).unwrap(),
            "https://discord.com/api/webhooks/9/xyz"
        );
        assert_eq!(
            kr.get(&destination_entry(&dests[0].id)).unwrap(),
            "https://discord.com/api/webhooks/9/xyz"
        );
    }

    #[test]
    fn skipped_destination_leaves_no_orphan_keyring_entry() {
        use crate::secret_store::{Keyring, MockKeyring};
        let store = test_store();
        let cfg = AppConfig {
            encrypted_token: encrypt_token("tok-abc").unwrap(),
            ..AppConfig::default()
        };
        let mut d = Destination::new("D1");
        d.encrypted_url = encrypt_token("https://discord.com/api/webhooks/9/xyz").unwrap();
        store.save_destination(&d).unwrap();
        let (mut file, _) =
            build_export_with_iterations(&store, &cfg, ExportMode::Portable, "correct horse", 1000)
                .unwrap();
        // Break validation after the URL decrypts: an empty name
        // fails `validate()`, but the portable URL itself decrypts
        // fine, so phase 1b queues the secret before the
        // destination is dropped (T2-PR9-08).
        file.destinations[0].name = String::new();
        let dest_id = file.destinations[0].id.clone();
        let kr = MockKeyring::new(true);
        let (_, report) = apply_import_with(&store, &file, "correct horse", &kr).unwrap();
        assert_eq!(report.destinations_skipped, 1);
        assert_eq!(report.destinations_imported, 0);
        assert!(store.load_destinations().unwrap().is_empty());
        // No orphan: phase 3 must not have written the skipped
        // destination's URL into the keyring.
        assert!(kr.get(&destination_entry(&dest_id)).is_err());
    }

    #[test]
    fn portable_import_without_keyring_keeps_blobs() {
        use crate::secret_store::{load_secret_with, MockKeyring};
        let store = test_store();
        let cfg = AppConfig {
            encrypted_token: encrypt_token("tok-abc").unwrap(),
            ..AppConfig::default()
        };
        let (file, _) =
            build_export_with_iterations(&store, &cfg, ExportMode::Portable, "correct horse", 1000)
                .unwrap();
        let kr = MockKeyring::new(false);
        let (imported, _) = apply_import_with(&store, &file, "correct horse", &kr).unwrap();
        assert!(!imported.encrypted_token.starts_with("kr:"));
        assert_eq!(
            load_secret_with(&imported.encrypted_token, &kr).unwrap(),
            "tok-abc"
        );
    }

    #[test]
    fn phase1_blob_form_uses_the_injected_keyring() {
        use crate::secret_store::{load_secret_with, MockKeyring, ENTRY_MACHINE_KEK};
        let store = test_store();
        let cfg = AppConfig {
            encrypted_token: encrypt_token("tok-abc").unwrap(),
            ..AppConfig::default()
        };
        let mut d = Destination::new("D1");
        d.encrypted_url = encrypt_token("https://discord.com/api/webhooks/9/xyz").unwrap();
        store.save_destination(&d).unwrap();
        let (file, _) =
            build_export_with_iterations(&store, &cfg, ExportMode::Portable, "correct horse", 1000)
                .unwrap();
        let kr = MockKeyring::new(true);
        let (imported, _) = apply_import_with(&store, &file, "correct horse", &kr).unwrap();
        // Phase 1 forms the machine blobs, so the machine KEK must
        // have been created in the INJECTED keyring (T2-PR9-09).
        // Before the fix `blob_form` used the real `OsKeyring`, so
        // phase 1 could create a KEK entry in the real OS keyring
        // even when a later validation step rejected the import.
        // Phase 3 never creates a KEK here — every secret is stored
        // as a `kr:` reference — so this entry can only come from
        // phase 1.
        assert!(kr.contains(ENTRY_MACHINE_KEK));
        // And the import itself still restores the secrets.
        assert_eq!(
            load_secret_with(&imported.encrypted_token, &kr).unwrap(),
            "tok-abc"
        );
        let dests = store.load_destinations().unwrap();
        assert_eq!(
            load_secret_with(&dests[0].encrypted_url, &kr).unwrap(),
            "https://discord.com/api/webhooks/9/xyz"
        );
    }

    #[test]
    fn import_clears_dangling_destination_ids() {
        let store = test_store();
        let (mut file, _) =
            build_export(&store, &AppConfig::default(), ExportMode::Safe, "").unwrap();
        let mut s = Scenario::new("Orphaned");
        s.channel_id = "111".to_string();
        s.destination_ids = vec!["no-such-destination".to_string()];
        file.scenarios = vec![s];
        let (_, report) = apply_import(&store, &file, "").unwrap();
        let loaded = store.load_scenarios().unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(loaded[0].destination_ids.is_empty());
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("không được nhập")));
    }

    #[test]
    fn safe_import_clears_webhook_metadata() {
        let store = test_store();
        let (mut file, _) =
            build_export(&store, &AppConfig::default(), ExportMode::Safe, "").unwrap();
        file.app_config.webhook_id = "123".to_string();
        file.app_config.webhook_name = "Hook".to_string();
        file.app_config.webhook_health = WebhookHealth::Ok;
        file.app_config.webhook_last_checked_at = "2026-01-01".to_string();
        let (imported, _) = apply_import(&store, &file, "").unwrap();
        assert!(imported.webhook_id.is_empty());
        assert!(imported.webhook_name.is_empty());
        assert!(matches!(imported.webhook_health, WebhookHealth::Unknown));
        assert!(imported.webhook_last_checked_at.is_empty());
    }

    #[test]
    fn import_dedupes_duplicate_ids() {
        let store = test_store();
        let (mut file, _) =
            build_export(&store, &AppConfig::default(), ExportMode::Safe, "").unwrap();
        let d = Destination::new("Dup");
        file.destinations = vec![d.clone(), d];
        let mut s = Scenario::new("Dup scenario");
        s.channel_id = "111".to_string();
        file.scenarios = vec![s.clone(), s];
        let (_, report) = apply_import(&store, &file, "").unwrap();
        assert_eq!(report.destinations_imported, 1);
        assert_eq!(report.scenarios_imported, 1);
        assert_eq!(report.destinations_skipped, 1);
        assert_eq!(report.scenarios_skipped, 1);
    }

    #[test]
    fn export_import_carries_counters_and_old_files_still_parse() {
        let store = test_store();
        let mut counters = std::collections::HashMap::new();
        counters.insert("day".to_string(), 7);
        store.save_counters(&counters).unwrap();
        let cfg = AppConfig::default();
        let (file, _) = build_export(&store, &cfg, ExportMode::Local, "").unwrap();
        assert_eq!(file.counters.get("day"), Some(&7));
        // Import into a fresh store replaces the counter set.
        let fresh = test_store();
        fresh
            .save_counters(&{
                let mut old = std::collections::HashMap::new();
                old.insert("stale".to_string(), 99);
                old
            })
            .unwrap();
        apply_import(&fresh, &file, "").unwrap();
        assert_eq!(fresh.get_counter("day"), 7);
        assert_eq!(fresh.get_counter("stale"), 1);
        // An export file without the counters field (older version)
        // still parses, with an empty counter set.
        let json = serde_json::json!({
            "format": EXPORT_FORMAT,
            "version": EXPORT_VERSION,
            "exported_at": "2026-01-01T00:00:00+00:00",
            "mode": "local",
            "app_config": AppConfig::default(),
            "destinations": [],
            "scenarios": [],
            "templates": []
        });
        let file = parse_export(&serde_json::to_string(&json).unwrap()).unwrap();
        assert!(file.counters.is_empty());
    }

    #[test]
    fn auto_backup_due_covers_never_recent_old_and_garbage() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-18T00:00:00+00:00")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(auto_backup_due("", 1, now));
        assert!(auto_backup_due("not a timestamp", 1, now));
        assert!(!auto_backup_due("2026-11-17T12:00:00+00:00", 1, now));
        assert!(auto_backup_due("2026-11-17T00:00:00+00:00", 1, now));
        assert!(!auto_backup_due("2026-11-17T00:00:00+00:00", 7, now));
        assert!(auto_backup_due("2026-11-17T12:00:00+00:00", 0, now));
    }

    #[test]
    fn prune_auto_backups_keeps_newest_and_ignores_other_files() {
        let dir = std::env::temp_dir().join(format!("nicord-prune-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "nicord-backup-20260101-000000.json",
            "nicord-backup-20260102-000000.json",
            "nicord-backup-20260103-000000.json",
            "keep-me.txt",
        ] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        prune_auto_backups(&dir, 2);
        assert!(!dir.join("nicord-backup-20260101-000000.json").exists());
        assert!(dir.join("nicord-backup-20260102-000000.json").exists());
        assert!(dir.join("nicord-backup-20260103-000000.json").exists());
        assert!(dir.join("keep-me.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_local_backup_roundtrips_through_parse_export() {
        let store = test_store();
        let cfg = AppConfig::default();
        let path =
            std::env::temp_dir().join(format!("nicord-local-backup-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let warnings = write_local_backup(&store, &cfg, &path).unwrap();
        assert!(warnings.is_empty());
        let text = std::fs::read_to_string(&path).unwrap();
        let file = parse_export(&text).unwrap();
        assert_eq!(file.format, EXPORT_FORMAT);
        assert_eq!(file.version, EXPORT_VERSION);
        let _ = std::fs::remove_file(&path);
    }

    /// Shared setup for the B2-D02 / B2-D14 tests: a store whose
    /// secrets all live in the (mock) keyring as `kr:` references —
    /// the state the old code backed up as dangling references.
    /// Returns (store, config, destination id, api node id).
    fn keyring_backed_state(
        kr: &crate::secret_store::MockKeyring,
    ) -> (Store, AppConfig, String, String) {
        let store = test_store();
        let cfg = AppConfig {
            encrypted_token: store_secret_with(ENTRY_ACCOUNT_TOKEN, "tok-old", kr).unwrap(),
            encrypted_webhook_url: store_secret_with(
                ENTRY_LEGACY_WEBHOOK,
                "https://discord.com/api/webhooks/1/old",
                kr,
            )
            .unwrap(),
            ..AppConfig::default()
        };
        let mut d = Destination::new("D1");
        d.encrypted_url = store_secret_with(
            &destination_entry(&d.id),
            "https://discord.com/api/webhooks/9/old",
            kr,
        )
        .unwrap();
        let dest_id = d.id.clone();
        store.save_destination(&d).unwrap();
        let mut node = crate::scenario::Node::new(crate::scenario::NodeKind::UtilityCallApi);
        let node_id = node.id.clone();
        node.config = serde_json::json!({
            "url_ref": store_secret_with(&api_url_entry(&node_id), "https://api.example.com/old?k=1", kr).unwrap(),
            "variable": "temp",
            "field_path": "weather.temp",
            "timeout_secs": 10
        });
        let mut s = Scenario::new("S1");
        s.channel_id = "111".to_string();
        s.nodes.push(node);
        store.save_scenario(&s).unwrap();
        (store, cfg, dest_id, node_id)
    }

    #[test]
    fn local_export_snapshots_keyring_secrets_as_blobs() {
        use crate::secret_store::{load_secret_with, MockKeyring};
        let kr = MockKeyring::new(true);
        let (store, cfg, dest_id, node_id) = keyring_backed_state(&kr);
        let (file, warnings) =
            build_export_with_iterations_with(&store, &cfg, ExportMode::Local, "", 1000, &kr)
                .unwrap();
        assert!(warnings.is_empty());
        // No bare `kr:` reference anywhere in the file: every secret
        // is a machine blob now.
        let json = export_to_json(&file).unwrap();
        assert!(
            !json.contains("kr:"),
            "backup still holds a keyring reference: {json}"
        );
        // ...but each blob still resolves to the old secret.
        assert_eq!(
            load_secret_with(&file.app_config.encrypted_token, &kr).unwrap(),
            "tok-old"
        );
        assert_eq!(
            load_secret_with(&file.app_config.encrypted_webhook_url, &kr).unwrap(),
            "https://discord.com/api/webhooks/1/old"
        );
        assert_eq!(file.destinations.len(), 1);
        assert_eq!(file.destinations[0].id, dest_id);
        assert_eq!(
            load_secret_with(&file.destinations[0].encrypted_url, &kr).unwrap(),
            "https://discord.com/api/webhooks/9/old"
        );
        let api = file.scenarios[0]
            .nodes
            .iter()
            .find(|n| n.kind == crate::scenario::NodeKind::UtilityCallApi)
            .expect("api node");
        assert_eq!(api.id, node_id);
        assert_eq!(
            load_secret_with(&crate::scenario::ApiCallConfig::from_node(api).url_ref, &kr).unwrap(),
            "https://api.example.com/old?k=1"
        );
    }

    #[test]
    fn pre_import_backup_restores_old_secrets_after_import() {
        use crate::secret_store::{load_secret_with, Keyring, MockKeyring};
        let kr = MockKeyring::new(true);
        let (store, cfg, dest_id, node_id) = keyring_backed_state(&kr);
        // The pre-import backup, taken while the old secrets are live.
        let (backup, _) =
            build_export_with_iterations_with(&store, &cfg, ExportMode::Local, "", 1000, &kr)
                .unwrap();
        // A portable import of NEW secrets overwrites the keyring
        // entries (phase 3 stores them under the same names).
        let new_cfg = AppConfig {
            encrypted_token: encrypt_token("tok-new").unwrap(),
            encrypted_webhook_url: encrypt_token("https://discord.com/api/webhooks/1/new").unwrap(),
            ..AppConfig::default()
        };
        let mut new_dest = Destination::new("D1");
        new_dest.id = dest_id.clone();
        new_dest.encrypted_url = encrypt_token("https://discord.com/api/webhooks/9/new").unwrap();
        let new_store = test_store();
        new_store.save_destination(&new_dest).unwrap();
        let (new_file, _) = build_export_with_iterations(
            &new_store,
            &new_cfg,
            ExportMode::Portable,
            "correct horse",
            1000,
        )
        .unwrap();
        let (imported, _) = apply_import_with(&store, &new_file, "correct horse", &kr).unwrap();
        assert_eq!(
            load_secret_with(&imported.encrypted_token, &kr).unwrap(),
            "tok-new"
        );
        assert_eq!(kr.get(ENTRY_ACCOUNT_TOKEN).unwrap(), "tok-new");
        // The API URL entry is overwritten the way the UI does it
        // when the user re-enters a URL (an import never writes
        // api-url entries itself).
        kr.set(&api_url_entry(&node_id), "https://api.example.com/new?k=2")
            .unwrap();
        // Restoring the pre-import backup brings the OLD secrets back
        // — with the old code the backup held only `kr:` references,
        // so this restore resolved them to the NEW secrets instead.
        let (restored, _) = apply_import_with(&store, &backup, "", &kr).unwrap();
        assert_eq!(
            load_secret_with(&restored.encrypted_token, &kr).unwrap(),
            "tok-old"
        );
        assert_eq!(
            load_secret_with(&restored.encrypted_webhook_url, &kr).unwrap(),
            "https://discord.com/api/webhooks/1/old"
        );
        let dests = store.load_destinations().unwrap();
        assert_eq!(dests.len(), 1);
        assert_eq!(
            load_secret_with(&dests[0].encrypted_url, &kr).unwrap(),
            "https://discord.com/api/webhooks/9/old"
        );
        let scenarios = store.load_scenarios().unwrap();
        assert_eq!(scenarios.len(), 1);
        let api = scenarios[0]
            .nodes
            .iter()
            .find(|n| n.kind == crate::scenario::NodeKind::UtilityCallApi)
            .expect("api node");
        assert_eq!(
            load_secret_with(&crate::scenario::ApiCallConfig::from_node(api).url_ref, &kr).unwrap(),
            "https://api.example.com/old?k=1"
        );
    }

    #[test]
    fn import_deletes_orphaned_keyring_entries() {
        use crate::secret_store::MockKeyring;
        let kr = MockKeyring::new(true);
        let (store, _cfg, dest_id, node_id) = keyring_backed_state(&kr);
        assert!(kr.contains(ENTRY_ACCOUNT_TOKEN));
        assert!(kr.contains(ENTRY_LEGACY_WEBHOOK));
        assert!(kr.contains(&destination_entry(&dest_id)));
        assert!(kr.contains(&api_url_entry(&node_id)));
        // The machine KEK must survive any cleanup: every blob
        // depends on it.
        let _ = crate::secret_store::encrypt_machine_blob_with("probe", &kr);
        assert!(kr.contains(crate::secret_store::ENTRY_MACHINE_KEK));
        // Import a file that drops everything: no destinations, no
        // scenarios, no config secrets.
        let empty = test_store();
        let (file, _) = build_export(&empty, &AppConfig::default(), ExportMode::Safe, "").unwrap();
        let (_, report) = apply_import_with(&store, &file, "", &kr).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(!kr.contains(ENTRY_ACCOUNT_TOKEN));
        assert!(!kr.contains(ENTRY_LEGACY_WEBHOOK));
        assert!(!kr.contains(&destination_entry(&dest_id)));
        assert!(!kr.contains(&api_url_entry(&node_id)));
        assert!(kr.contains(crate::secret_store::ENTRY_MACHINE_KEK));
        assert!(store.load_destinations().unwrap().is_empty());
        assert!(store.load_scenarios().unwrap().is_empty());
    }

    #[test]
    fn import_keeps_keyring_entries_still_referenced() {
        use crate::secret_store::{load_secret_with, MockKeyring};
        let kr = MockKeyring::new(true);
        let (store, cfg, dest_id, node_id) = keyring_backed_state(&kr);
        // An old-format file that still references the same entries:
        // the destination keeps its `kr:` URL and the config keeps
        // its `kr:` token, so those entries must survive the import.
        let (mut file, _) =
            build_export_with_iterations_with(&store, &cfg, ExportMode::Local, "", 1000, &kr)
                .unwrap();
        file.destinations[0].encrypted_url = format!("kr:{}", destination_entry(&dest_id));
        file.app_config.encrypted_token = format!("kr:{ENTRY_ACCOUNT_TOKEN}");
        let (imported, _) = apply_import_with(&store, &file, "", &kr).unwrap();
        assert_eq!(
            imported.encrypted_token,
            format!("kr:{ENTRY_ACCOUNT_TOKEN}")
        );
        assert!(kr.contains(ENTRY_ACCOUNT_TOKEN));
        assert!(kr.contains(&destination_entry(&dest_id)));
        assert_eq!(
            load_secret_with(&imported.encrypted_token, &kr).unwrap(),
            "tok-old"
        );
        // The webhook and api-url entries are NOT referenced by the
        // file (the local export snapshotted them to blobs), so they
        // are deleted; the KEK entry survives.
        assert!(!kr.contains(ENTRY_LEGACY_WEBHOOK));
        assert!(!kr.contains(&api_url_entry(&node_id)));
        assert!(kr.contains(crate::secret_store::ENTRY_MACHINE_KEK));
    }
}
