//! Native egui UI (eframe, immediate-mode — no React / WebView).
//! Screens: Onboarding (ToS warning → Token) → Dashboard →
//! Builder (list-based, add/remove/move up-down) → Logs → Settings.
//! Light by design: simple widgets, no canvas, no animations.
//!
//! Layout: left sidebar navigation (brand, nav, today status, Emergency
//! Stop) + central content with a header and a status banner. Discord-like
//! dark theme lives in `crate::theme`.
//!
//! One simple app for everyone: 1 channel, 300 messages/day
//! (cap resets 00:00 UTC). No tiers.

use crate::i18n::{t, Lang};
use crate::{
    crypto::mask_token,
    destination::Destination,
    discord::{Channel, DiscordClient, DiscordError, Guild, Me},
    preview::{char_count, expand_shortcodes, over_limit, parse_markdown},
    scenario::{
        analyze_import, slash_option_kind_label, ApiCallConfig, CommandConfig, Node, NodeKind,
        Scenario, Schedule, SlashOption, SLASH_LEAF_OPTION_KINDS, SLASH_OPTION_KINDS,
    },
    scheduler::{channels_violation, format_bytes, Engine},
    secret_store::{
        api_url_entry, delete_secret, destination_entry, load_secret, migrate_secret, store_secret,
        ENTRY_ACCOUNT_TOKEN, ENTRY_LEGACY_WEBHOOK,
    },
    store::{
        config_dir, csv_escape, load_config, load_config_status, restrict_permissions, save_config,
        scrub_secrets, AppConfig, ConfigLoad, SendMode, Store, WebhookHealth,
    },
    theme,
    updater::{self, CheckResult, UpdateState},
    webhook::{parse_webhook_url, MessageSender, WebhookClient, WebhookInfo},
};
use egui::RichText;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Onboarding,
    Dashboard,
    Builder,
    Destinations,
    Logs,
    Settings,
}

pub struct NicordApp {
    pub store: Arc<Store>,
    pub engine: Arc<Engine>,
    pub scenarios: Arc<Mutex<Vec<Scenario>>>,
    pub config: AppConfig,
    pub screen: Screen,
    pub status: Arc<Mutex<String>>,
    /// Semantic kind for the global status banner, stored with the
    /// message by `set_status_with_kind` (Phase-3 review fix: no
    /// keyword matching in the render path).
    pub status_kind: Arc<Mutex<crate::theme::BannerKind>>,
    pub tos_checked: bool,
    pub token_input: String,
    /// Onboarding mode choice (new users default to Webhook).
    pub onboarding_mode: SendMode,
    /// Webhook URL being typed (never stored in plaintext).
    pub webhook_url_input: String,
    /// Result of the last "Kiểm tra webhook".
    pub webhook_info: Arc<Mutex<Option<WebhookInfo>>>,
    /// Status text for the webhook check (shared with its thread).
    pub webhook_check_status: Arc<Mutex<String>>,
    pub new_scenario_name: String,
    pub new_message: String,
    /// Builder: message being edited, as (scenario id, message
    /// index). The text lives in `new_message` while editing; the
    /// add button becomes "Lưu tin nhắn". Session-only: indices
    /// shift on any message mutation, so edits are cleared then.
    pub edit_message: Option<(String, usize)>,
    /// Builder: message awaiting delete confirmation, as
    /// (scenario id, message index). Session-only.
    pub pending_delete_message: Option<(String, usize)>,
    /// Builder: workflow step id awaiting delete confirmation.
    /// Session-only.
    pub pending_delete_node: Option<String>,
    /// Builder: scenario id awaiting delete confirmation in the
    /// list. Session-only.
    pub pending_delete_scenario: Option<String>,
    /// File path being typed for a new attachment (idea #4).
    pub new_attachment_path: String,
    /// API URL being typed for a data-fetch step (idea #5; never
    /// stored in plaintext — saved via the secret store on click).
    pub api_url_input: String,
    /// Builder list search query. Session-only: a search is
    /// transient, nobody expects it to survive a restart.
    pub builder_search: String,
    /// Last sane (non-minimized, non-maximized) window rect, for
    /// the geometry memory saved on exit / hide-to-tray.
    pub last_window_rect: Option<egui::Rect>,
    /// The start-minimized command is sent once, on the first frame.
    pub did_initial_minimize: bool,
    pub selected: Option<usize>,
    /// Builder: node selected for editing (command nodes have an
    /// editor panel; other kinds show no editor yet).
    pub selected_node: Option<String>,
    /// Builder: which editor tab is open. Session-only: which tab
    /// is open is transient UI state, nobody expects it to survive
    /// a restart (same as the selected node).
    pub builder_tab: BuilderTab,
    /// Builder: whether the template-variables popup is open.
    /// Session-only.
    pub show_variables_popup: bool,
    /// Builder schedule editor: last-used value per mode, so
    /// switching modes keeps what the user already typed (e.g.
    /// "Mỗi 30 phút" -> "Tùy chỉnh" fills 1800 seconds).
    /// Session-only: the schedule itself is the persisted state.
    pub sched_last_minutes: u32,
    pub sched_last_hours: u32,
    pub sched_last_seconds: u32,
    pub sched_last_time: chrono::NaiveTime,
    pub sched_last_weekdays: Vec<u8>,
    /// Builder schedule editor: whether the "Nâng cao (Cron)"
    /// section is open. None = auto (open exactly when the draft
    /// schedule is a Cron schedule, so an old cron is never hidden
    /// silently). Session-only.
    pub sched_cron_open: Option<bool>,
    /// Builder schedule editor: in-progress draft (schedule +
    /// timezone) for the scenario being edited, keyed by (list
    /// index, scenario id). Session-only: the editor used to
    /// re-clone the schedule from storage every frame and only
    /// write back when valid, so a half-typed value (a fresh cron
    /// expression, a new time) was reverted on the very next frame
    /// and could never be typed. The scenario itself is only
    /// updated on a valid write-back.
    pub sched_draft_for: Option<(usize, String)>,
    pub sched_draft: Option<(Option<Schedule>, String)>,
    pub sent_today: u32,
    pub failed_today: u32,
    pub last_send_time_cache: Option<String>,
    pub sent_by_dest_cache: std::collections::HashMap<String, u32>,
    pub week_counts_cache: Vec<(String, u32, u32)>,
    /// When `sent_today` (and sibling Dashboard stats) was last
    /// re-read from the database. Refreshed at most every 5 seconds
    /// (see `update()`).
    pub sent_today_updated: std::time::Instant,
    /// Cached destinations list (refreshed at most every 5 s or on
    /// destination mutation), avoiding per-frame SQLite + JSON
    /// deserialization on Dashboard, Destinations, and Logs.
    pub destinations_cache: Vec<Destination>,
    pub destinations_updated: std::time::Instant,
    /// Cached Logs screen query (refreshed every 5 s or when filters
    /// change / logs mutate).
    pub logs_cache: Result<Vec<crate::store::LogRow>, String>,
    pub logs_cache_key: (String, String, String, String),
    pub logs_cache_updated: std::time::Instant,
    pub logs_dirty: Arc<std::sync::atomic::AtomicBool>,
    /// Display-only cache of next-run times (see `NextRunCache`).
    /// Session-only: recomputed from the schedules, never saved.
    pub next_run_cache: NextRunCache,
    /// Dashboard timeline (see `timeline::upcoming_runs`), refreshed
    /// at most every 30 s. Session-only: recomputed, never saved.
    pub timeline_cache: Vec<crate::timeline::UpcomingRun>,
    pub timeline_updated: std::time::Instant,
    /// Dashboard "Hoạt động gần đây": the 5 newest log rows,
    /// refreshed at most every 30 s (same cadence as the
    /// timeline). Session-only: recomputed, never saved.
    pub activity_cache: Vec<crate::store::LogRow>,
    pub activity_updated: std::time::Instant,
    /// Builder schedule simulation, keyed by the draft schedule +
    /// timezone + destination so it recomputes only when the draft
    /// changes. Session-only.
    pub sim_cache: Option<(String, Vec<crate::timeline::SimulatedRun>)>,
    pub guilds: Arc<Mutex<Vec<Guild>>>,
    pub channels: Arc<Mutex<Vec<Channel>>>,
    pub picker_guild_id: String,
    pub log_filter: String,
    /// Logs status filter ("" = all, else "sent"/"edited"/"failed"/"deleted").
    pub log_status_filter: String,
    /// Logs scenario filter ("" = all, else a scenario id).
    pub log_scenario_filter: String,
    /// Logs destination filter ("" = all, else a channel id).
    pub log_channel_filter: String,
    /// Log row awaiting delete confirmation (Q13). Session-only.
    pub pending_delete_log: Option<i64>,
    /// Log row shown in the detail view (Group 3). Session-only.
    pub selected_log: Option<i64>,
    /// When the scheduled auto-backup was last checked (Group 3).
    /// Checked at most every 60 s from `update()`; the check
    /// itself is a timestamp comparison, the backup is a small
    /// local export. Initialized in the past so the first frame
    /// checks (and backs up on first run, when no backup exists).
    pub auto_backup_checked: std::time::Instant,
    pub import_path: String,
    /// Warnings from the last import analysis (QoL, shown in Builder).
    pub import_warnings: Vec<String>,
    /// Live webhook health, shared with the check thread; synced
    /// into `config` (and saved) from `update()`.
    pub webhook_health_shared: Arc<Mutex<WebhookHealth>>,
    /// Live last-checked timestamp (RFC 3339 UTC), same sharing.
    pub webhook_last_checked_shared: Arc<Mutex<String>>,
    /// Destination editor: selected id (None = creating new) + the
    /// working copy being edited (None = no editor open).
    pub dest_selected_id: Option<String>,
    pub dest_draft: Option<Destination>,
    /// Pasted URL for the destination editor (never prefilled).
    pub dest_url_input: String,
    /// New default message being composed in the editor.
    pub dest_new_message: String,
    /// Destination id awaiting delete confirmation (None = none).
    pub dest_delete_confirm: Option<String>,
    /// Reassignment target on delete ("" = disable the scenarios).
    pub dest_delete_target: String,
    /// Name for a new template saved from the compose field (Q6).
    pub template_name: String,
    /// Whether the emoji picker grid is open (Q10).
    pub show_emoji_picker: bool,
    /// Custom emoji markup/URL being composed (Q10).
    pub custom_emoji_input: String,
    /// Backup/export UI state.
    pub backup_export_mode_portable: bool,
    pub backup_passphrase: String,
    pub backup_passphrase_confirm: String,
    pub backup_export_path: String,
    pub backup_import_path: String,
    pub backup_import_passphrase: String,
    pub backup_import_confirm: bool,
    pub backup_warnings: Vec<String>,
    /// Startup health report (Q15). Computed once at startup and on
    /// demand; dismissing is session-only.
    pub health_issues: Vec<crate::health::HealthIssue>,
    pub health_dismissed: bool,
    /// Database rows too corrupt to parse, found at startup. Kept
    /// for the health report so they are visible instead of silently
    /// dropped (see `load_*_with_warnings`).
    pub load_warnings: Vec<String>,
    /// Result of the last "Kiểm tra token" (Token Validator).
    pub token_info: Arc<Mutex<Option<Me>>>,
    /// Whether the stored account token actually resolves
    /// (`load_secret` succeeds). Session-only derived state,
    /// recomputed in `refresh_health()` (startup, Settings save,
    /// token save): a `kr:` read can block up to 10 s on a hung
    /// platform store, so it must never run in the render path.
    /// The Settings "Token đã lưu" line shows only when this is
    /// true, so a corrupt leftover blob (or stale `token_last4`)
    /// reads as "no token" instead of a saved one.
    pub token_valid: bool,
    /// Auto-update state, shared with the background check/download
    /// threads (see `crate::updater`).
    pub update_status: Arc<Mutex<updater::UpdateStatus>>,
    /// System tray icon (Windows only, when enabled in Settings).
    #[cfg(target_os = "windows")]
    pub tray: Option<crate::tray::Tray>,
    /// Set by the tray "Thoát" menu item: the next close is a real quit.
    #[cfg(target_os = "windows")]
    pub allow_quit: bool,
}

/// Builder editor tab (audit H1). Which tab is open is
/// session-only state on `NicordApp` — see `builder_tab`.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum BuilderTab {
    /// Message list, compose field, preview, templates, file actions.
    #[default]
    Messages,
    /// Workflow steps + step inspector + schedule + run preview.
    Schedule,
    /// All send options (embed, poll, silent, edit-in-place,
    /// attachments) in one card.
    Advanced,
}

/// Schedule editor modes (plain language). The mode is derived
/// from the draft schedule; Cron is a mode too, but its editor
/// lives in the collapsed "Nâng cao" section.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SchedMode {
    Minutes,
    Hours,
    Daily,
    Weekly,
    Once,
    Custom,
    Cron,
}

fn sched_mode(schedule: &Option<Schedule>) -> SchedMode {
    match schedule {
        Some(Schedule::EveryMinutes { .. }) => SchedMode::Minutes,
        Some(Schedule::EveryHours { .. }) => SchedMode::Hours,
        Some(Schedule::Daily { .. }) => SchedMode::Daily,
        Some(Schedule::Weekly { .. }) => SchedMode::Weekly,
        Some(Schedule::Once { .. }) => SchedMode::Once,
        Some(Schedule::EverySeconds { .. }) => SchedMode::Custom,
        Some(Schedule::Cron { .. }) => SchedMode::Cron,
        None => SchedMode::Daily,
    }
}

/// Builder list search: case-insensitive substring match against
/// the scenario name or channel id. An empty query matches all.
fn scenario_matches_query(s: &Scenario, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    s.name.to_lowercase().contains(&q) || s.channel_id.to_lowercase().contains(&q)
}

/// Display-only cache of next-run times. Cron `next_after` walks
/// forward minute-by-minute and costs ~38 ms per call for sparse
/// schedules (measured; `0 0 29 2 *`), and the UI asks up to 4×
/// per scenario per frame (sidebar, next-run line, destination
/// cards, scenario rows) — one sparse cron could eat ~153 ms per
/// frame. Results are minute-granular, so a 60 s TTL is exact to
/// the displayed precision, and a cached value that already passed
/// is recomputed immediately (the UI never shows a stale past
/// time). Keyed by scenario id + the schedule's Debug form +
/// timezone, so any schedule or timezone edit invalidates
/// automatically. Display ONLY: the engine fires via `due_time`
/// and never reads this cache, so caching cannot affect sending.
#[derive(Default)]
pub struct NextRunCache {
    entries: std::collections::HashMap<
        String,
        (String, chrono::DateTime<chrono::Local>, std::time::Instant),
    >,
}

impl NextRunCache {
    /// Next run for one scenario, cached. `None` when the scenario
    /// has no schedule.
    pub fn next_run(
        &mut self,
        scenario: &Scenario,
        now: chrono::DateTime<chrono::Local>,
    ) -> Option<chrono::DateTime<chrono::Local>> {
        let sched = scenario.schedule.as_ref()?;
        let key = format!("{:?}|{}", sched, scenario.timezone);
        if let Some((k, v, at)) = self.entries.get(&scenario.id) {
            if k == &key && at.elapsed() < std::time::Duration::from_secs(60) && *v > now {
                return Some(*v);
            }
        }
        let v = sched.next_after(now, &scenario.timezone);
        self.entries
            .insert(scenario.id.clone(), (key, v, std::time::Instant::now()));
        // Deleted scenarios leave one stale entry each; prune when
        // the map grows past what the live list can justify.
        if self.entries.len() > 512 {
            self.entries
                .retain(|_, (_, _, at)| at.elapsed() < std::time::Duration::from_secs(60));
        }
        Some(v)
    }

    /// Next runs for a whole scenario list, in one pass: the
    /// per-screen call sites build this map once per frame and
    /// look up from it, instead of calling `next_after` per row.
    pub fn next_runs(
        &mut self,
        scenarios: &[Scenario],
        now: chrono::DateTime<chrono::Local>,
    ) -> std::collections::HashMap<String, chrono::DateTime<chrono::Local>> {
        scenarios
            .iter()
            .filter_map(|s| self.next_run(s, now).map(|v| (s.id.clone(), v)))
            .collect()
    }
}

/// Enable one scenario with the same validation the Builder's
/// Enable button applies. Returns an error message when the
/// scenario must stay disabled (invalid, or — user-token mode
/// only — a second distinct channel). `None` means enabled.
/// Already-enabled scenarios are a silent no-op.
fn try_enable_scenario(list: &mut [Scenario], i: usize, is_webhook: bool) -> Option<String> {
    let s = list.get(i)?;
    if s.enabled {
        return None;
    }
    let valid = if is_webhook {
        s.validate_for_webhook()
    } else {
        s.validate()
    };
    if let Err(e) = valid {
        return Some(format!("Không bật được: {e}"));
    }
    if !is_webhook {
        // Hypothetical list with this scenario enabled: only 1
        // distinct channel is allowed across enabled scenarios
        // (user mode; webhook mode ignores channel_id).
        let mut hypo = list.to_vec();
        if let Some(s) = hypo.get_mut(i) {
            s.enabled = true;
        }
        if let Some(v) = channels_violation(&hypo) {
            return Some(v);
        }
    }
    if let Some(s) = list.get_mut(i) {
        s.enabled = true;
        // A fired `Once` scenario keeps its last_run_at, so due_time
        // would never fire it again — re-enabling would silently do
        // nothing. Re-enabling is the user's explicit "run it
        // again": clear the anchor so the Once fires (immediately
        // when its time already passed).
        if matches!(s.schedule, Some(Schedule::Once { .. })) {
            s.last_run_at = None;
        }
    }
    None
}

/// Attachment path status for the Builder (idea #4): metadata
/// only, contents are never read for display.
enum AttachmentStatus {
    Ok(u64),
    Missing,
    Oversize(u64),
    NotAFile,
    Empty,
}

fn attachment_status(path: &str) -> AttachmentStatus {
    if path.is_empty() {
        return AttachmentStatus::Empty;
    }
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return AttachmentStatus::Missing,
    };
    if !meta.is_file() {
        return AttachmentStatus::NotAFile;
    }
    if meta.len() > crate::discord::MAX_ATTACHMENT_BYTES {
        return AttachmentStatus::Oversize(meta.len());
    }
    AttachmentStatus::Ok(meta.len())
}

/// Build a sender from a config snapshot, following its send mode.
/// None when the active mode has no usable credential.
/// User-token mode only in practice for the engine: webhook mode
/// resolves per-scenario destinations (see below).
fn sender_for_config(config: &AppConfig) -> Option<MessageSender> {
    match config.send_mode {
        SendMode::UserToken => load_secret(&config.encrypted_token)
            .ok()
            .and_then(|t| DiscordClient::new(&t).map(MessageSender::User)),
        SendMode::Webhook => {
            let url = load_secret(&config.encrypted_webhook_url).ok()?;
            let parsed = parse_webhook_url(&url).ok()?;
            WebhookClient::new(parsed, &config.webhook_username).map(MessageSender::Webhook)
        }
    }
}

/// Resolve a scenario's send targets from a config snapshot.
/// Webhook mode: one (sender, destination) pair per destination id
/// in the scenario (broadcast, idea #1); the sender is built from
/// that destination's own encrypted URL and username override. An
/// id that cannot be resolved (missing destination, undecryptable
/// or unparsable URL, unbuildable client) is skipped with a
/// warning — one bad destination must not silence the others.
/// User-token mode: the single account sender, no destination.
/// Empty when nothing resolves — the engine skips such scenarios
/// instead of silently sending to a different channel.
/// Display label for a `send_logs` status value. The stored values
/// ("sent", "edited", "failed", "deleted") stay English — they are
/// data, matched by the store and the filters — but the user only
/// ever sees the Vietnamese label.
fn log_status_label(status: &str) -> &'static str {
    match status {
        "sent" => "Đã gửi",
        "edited" => "Đã sửa",
        "failed" => "Thất bại",
        "deleted" => "Đã xóa",
        _ => "Tất cả trạng thái",
    }
}

/// Display-truncate user content to `max` chars with an ellipsis, so a
/// long name can never widen its row past the viewport (ScrollArea
/// content-width feedback loop). The full value stays in tooltips,
/// detail views, and popup lists.
fn truncate_display(value: &str, max: usize) -> String {
    if value.chars().count() > max {
        let mut s: String = value.chars().take(max).collect();
        s.push('…');
        s
    } else {
        value.to_string()
    }
}

/// Scenario files exported by "Lưu kịch bản ra file": they land in
/// the config dir as `nicord-export-<id>.json`. Listed so importing
/// one needs no typed path (see the import picker in
/// `show_builder_actions`). Sorted by name; unreadable dirs yield
/// an empty list instead of an error.
fn exported_scenario_files() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(config_dir()) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("nicord-export-") && name.ends_with(".json") {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    names.sort();
    names
}

fn resolve_senders_for_scenario(
    store: &Store,
    config: &AppConfig,
    scenario: &Scenario,
) -> Vec<(MessageSender, Option<Destination>)> {
    match config.send_mode {
        SendMode::UserToken => sender_for_config(config)
            .map(|s| vec![(s, None)])
            .unwrap_or_default(),
        SendMode::Webhook => {
            let mut out = Vec::new();
            for dest_id in &scenario.destination_ids {
                let dest_id = dest_id.trim();
                if dest_id.is_empty() {
                    continue;
                }
                let Ok(Some(dest)) = store.load_destination(dest_id) else {
                    tracing::warn!(
                        "scenario '{}' references missing destination '{dest_id}' — skipped",
                        scenario.name
                    );
                    continue;
                };
                let Ok(url) = load_secret(&dest.encrypted_url) else {
                    tracing::warn!(
                        "destination '{}' URL cannot be decrypted — skipped",
                        dest.display_name()
                    );
                    continue;
                };
                let Ok(parsed) = parse_webhook_url(&url) else {
                    tracing::warn!(
                        "destination '{}' URL cannot be parsed — skipped",
                        dest.display_name()
                    );
                    continue;
                };
                let Some(client) = WebhookClient::new(parsed, &dest.username_override).map(|c| {
                    c.with_avatar_url(&dest.avatar_url_override)
                        .with_thread_id(&dest.thread_id)
                }) else {
                    tracing::warn!(
                        "destination '{}' client cannot be built — skipped",
                        dest.display_name()
                    );
                    continue;
                };
                out.push((MessageSender::Webhook(client), Some(dest)));
            }
            out
        }
    }
}

/// Build a sender for one destination (Destinations "Gửi thử").
/// None when the destination has no usable URL.
fn sender_for_destination(dest: &Destination) -> Option<MessageSender> {
    let url = load_secret(&dest.encrypted_url).ok()?;
    let parsed = parse_webhook_url(&url).ok()?;
    let client = WebhookClient::new(parsed, &dest.username_override)?
        .with_avatar_url(&dest.avatar_url_override)
        .with_thread_id(&dest.thread_id);
    Some(MessageSender::Webhook(client))
}

/// Simulation collapse (audit M7): when every simulated run is
/// blocked for the same reason, showing all ten identical warnings
/// buries the signal. Returns (rows to show, shared reason) — the
/// caller renders the first rows plus one summary line.
fn collapse_sim_runs(runs: &[crate::timeline::SimulatedRun]) -> (usize, Option<&str>) {
    let shared = runs
        .first()
        .and_then(|r| r.blocked.as_deref())
        .filter(|reason| runs.iter().all(|r| r.blocked.as_deref() == Some(reason)));
    let shown = if shared.is_some() {
        runs.len().min(3)
    } else {
        runs.len()
    };
    (shown, shared)
}

impl NicordApp {
    pub fn new(store: Arc<Store>) -> Self {
        let (mut config, config_load) = load_config_status();
        // An unreadable config must never be overwritten by startup
        // saves: a transient read failure would destroy the user's
        // real settings. Defaults run in memory; the file on disk
        // is left alone and the health report warns about it.
        let config_unreadable = config_load == ConfigLoad::Unreadable;
        // The autostart toggle shows the real OS state, not just the
        // last saved flag (the user may have changed it outside Nicord).
        config.autostart = crate::autostart::is_enabled();
        // One-time migration: legacy single webhook -> destinations
        // table. Idempotent; the config is saved below when it changed.
        // B3-D01: a failed migration save is recorded for the health
        // report instead of swallowed — the migration is retried next
        // launch, but the user should see that it did not stick.
        let mut migration_warnings: Vec<String> = Vec::new();
        let migrated = store
            .ensure_destinations_migrated(&mut config)
            .unwrap_or(false);
        if migrated && !config_unreadable {
            if let Err(e) = save_config(&config) {
                migration_warnings.push(format!(
                    "Không lưu được cấu hình sau khi di chuyển webhook cũ sang đích đến: {e}"
                ));
            }
        }
        // One-time secret migration: move machine-encrypted blobs
        // into the OS keyring when it is available. Best-effort and
        // idempotent — anything that cannot migrate stays a blob
        // and keeps working (see `secret_store::migrate_secret`).
        let mut secrets_migrated = false;
        if let Some(m) = migrate_secret(&config.encrypted_token, ENTRY_ACCOUNT_TOKEN) {
            config.encrypted_token = m;
            secrets_migrated = true;
        }
        if let Some(m) = migrate_secret(&config.encrypted_webhook_url, ENTRY_LEGACY_WEBHOOK) {
            config.encrypted_webhook_url = m;
            secrets_migrated = true;
        }
        if secrets_migrated && !config_unreadable {
            if let Err(e) = save_config(&config) {
                migration_warnings.push(format!(
                    "Không lưu được cấu hình sau khi di chuyển secret vào keyring: {e}"
                ));
            }
        }
        if let Ok(dests) = store.load_destinations() {
            for mut d in dests {
                let entry = destination_entry(&d.id);
                if let Some(m) = migrate_secret(&d.encrypted_url, &entry) {
                    d.encrypted_url = m;
                    if let Err(e) = store.save_destination(&d) {
                        migration_warnings.push(format!(
                            "Không lưu được đích đến '{}' sau khi di chuyển secret vào keyring: {e}",
                            d.name
                        ));
                    }
                }
            }
        }
        // Read before the struct literal below moves `config`.
        #[cfg(target_os = "windows")]
        let tray_enabled = config.tray_enabled;
        let (scenarios, mut load_warnings) =
            store.load_scenarios_with_warnings().unwrap_or_default();
        load_warnings.extend(migration_warnings);
        let (_, dest_warnings) = store.load_destinations_with_warnings().unwrap_or_default();
        load_warnings.extend(dest_warnings);
        if config_unreadable {
            load_warnings.push(
                "Không đọc được file cấu hình (config.json) — đang dùng cấu hình mặc định. File gốc được giữ nguyên; hãy kiểm tra ổ đĩa và quyền truy cập trước khi lưu cài đặt."
                    .to_string(),
            );
        }
        for w in &load_warnings {
            tracing::warn!("{w}");
        }
        // Log retention (Group 3): prune once at startup.
        // Best-effort — a failure must never block startup; it
        // is logged and the manual button in Settings stays
        // available. Retention 0 means "keep forever".
        if config.log_retention_days > 0 {
            match store.prune_logs(config.log_retention_days) {
                Ok(n) if n > 0 => {
                    tracing::info!("pruned {n} old send-log rows at startup");
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("startup log prune failed: {e}"),
            }
        }
        // Read before the struct literal below moves `config`.
        let webhook_health_init = config.webhook_health;
        let webhook_last_checked_init = config.webhook_last_checked_at.clone();
        // Onboarding is skipped when the self-bot ToS was accepted OR a
        // webhook is already saved (webhook users never accept the
        // self-bot warning — it does not apply to them).
        let screen = if !config.tos_accepted && config.encrypted_webhook_url.is_empty() {
            Screen::Onboarding
        } else {
            Screen::Dashboard
        };
        let engine = Arc::new(Engine::new(
            store.clone(),
            config.antiban.clone(),
            config.global_daily_cap,
            config.consecutive_error_limit,
        ));
        // The engine starts with an empty allowlist; mirror the
        // saved one so Call API fetches are fenced from the first
        // run (idea #5).
        engine.set_api_allowlist(config.api_allowed_hosts.clone());
        let has_enabled = scenarios.iter().any(|s| s.enabled);
        // First "sent today" value, so the Dashboard is correct from
        // the first frame (the 5 s cache in update() takes over after).
        let sent_today_init = store.count_sends_today();
        let mut app = Self {
            store,
            engine,
            scenarios: Arc::new(Mutex::new(scenarios)),
            config,
            screen,
            status: Arc::new(Mutex::new(String::new())),
            status_kind: Arc::new(Mutex::new(crate::theme::BannerKind::Warning)),
            tos_checked: false,
            token_input: String::new(),
            onboarding_mode: SendMode::Webhook,
            webhook_url_input: String::new(),
            webhook_info: Arc::new(Mutex::new(None)),
            webhook_check_status: Arc::new(Mutex::new(String::new())),
            new_scenario_name: String::new(),
            new_message: String::new(),
            edit_message: None,
            pending_delete_message: None,
            pending_delete_node: None,
            pending_delete_scenario: None,
            new_attachment_path: String::new(),
            api_url_input: String::new(),
            builder_search: String::new(),
            last_window_rect: None,
            did_initial_minimize: false,
            selected: None,
            selected_node: None,
            builder_tab: BuilderTab::default(),
            show_variables_popup: false,
            sched_last_minutes: 30,
            sched_last_hours: 1,
            sched_last_seconds: 3600,
            sched_last_time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap_or_default(),
            sched_last_weekdays: vec![0],
            sched_cron_open: None,
            sched_draft_for: None,
            sched_draft: None,
            sent_today: sent_today_init,
            failed_today: 0,
            last_send_time_cache: None,
            sent_by_dest_cache: std::collections::HashMap::new(),
            week_counts_cache: Vec::new(),
            // Ancient: the first frame populates all Dashboard stats.
            sent_today_updated: std::time::Instant::now() - std::time::Duration::from_secs(3600),
            destinations_cache: Vec::new(),
            destinations_updated: std::time::Instant::now() - std::time::Duration::from_secs(3600),
            logs_cache: Ok(Vec::new()),
            logs_cache_key: (String::new(), String::new(), String::new(), String::new()),
            logs_cache_updated: std::time::Instant::now() - std::time::Duration::from_secs(3600),
            logs_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            next_run_cache: NextRunCache::default(),
            timeline_cache: Vec::new(),
            // Ancient: the first Dashboard frame computes it.
            timeline_updated: std::time::Instant::now() - std::time::Duration::from_secs(3600),
            activity_cache: Vec::new(),
            activity_updated: std::time::Instant::now() - std::time::Duration::from_secs(3600),
            sim_cache: None,
            guilds: Arc::new(Mutex::new(Vec::new())),
            channels: Arc::new(Mutex::new(Vec::new())),
            picker_guild_id: String::new(),
            log_filter: String::new(),
            log_status_filter: String::new(),
            log_scenario_filter: String::new(),
            log_channel_filter: String::new(),
            pending_delete_log: None,
            selected_log: None,
            auto_backup_checked: std::time::Instant::now() - std::time::Duration::from_secs(3600),
            import_path: String::new(),
            import_warnings: Vec::new(),
            webhook_health_shared: Arc::new(Mutex::new(webhook_health_init)),
            webhook_last_checked_shared: Arc::new(Mutex::new(webhook_last_checked_init)),
            dest_selected_id: None,
            dest_draft: None,
            dest_url_input: String::new(),
            dest_new_message: String::new(),
            dest_delete_confirm: None,
            dest_delete_target: String::new(),
            template_name: String::new(),
            show_emoji_picker: false,
            custom_emoji_input: String::new(),
            backup_export_mode_portable: true,
            backup_passphrase: String::new(),
            backup_passphrase_confirm: String::new(),
            backup_export_path: String::new(),
            backup_import_path: String::new(),
            backup_import_passphrase: String::new(),
            backup_import_confirm: false,
            backup_warnings: Vec::new(),
            health_issues: Vec::new(),
            health_dismissed: false,
            load_warnings,
            token_info: Arc::new(Mutex::new(None)),
            token_valid: false,
            update_status: Arc::new(Mutex::new(updater::UpdateStatus::default())),
            #[cfg(target_os = "windows")]
            tray: if tray_enabled {
                crate::tray::Tray::new()
            } else {
                None
            },
            #[cfg(target_os = "windows")]
            allow_quit: false,
        };
        // Auto-resume: enabled scenarios keep running across restarts.
        // The engine is started here (not only from the Dashboard button)
        // when there is anything enabled and the active mode has a
        // credential (user-token mode additionally requires ToS acceptance).
        let can_start = match app.config.send_mode {
            SendMode::UserToken => {
                app.config.tos_accepted && !app.config.encrypted_token.is_empty()
            }
            SendMode::Webhook => {
                // Any destination with a URL (or the legacy URL, kept
                // as a fallback until migration is confirmed stable).
                !app.config.encrypted_webhook_url.is_empty()
                    || app
                        .store
                        .load_destinations()
                        .map(|ds| ds.iter().any(|d| !d.encrypted_url.trim().is_empty()))
                        .unwrap_or(false)
            }
        };
        if has_enabled && can_start {
            app.start_engine();
            app.set_status("Đã khôi phục các kịch bản đang bật từ phiên trước.");
        }
        // Auto-update: one quiet check on startup (never on Onboarding,
        // so the dialog cannot appear before setup is done). A failed
        // check or "no releases yet" stays silent; only a newer release
        // opens the dialog.
        if app.config.auto_check_updates && app.screen != Screen::Onboarding {
            app.check_updates(false);
        }
        // Startup health report (Q15): offline checks, shown on the
        // Dashboard until dismissed.
        app.refresh_health();
        app
    }

    /// Recompute the startup health report from the current state.
    /// "m:ss" left in the 3-consecutive-errors engine pause, if
    /// the pause is in effect (F-GUI-4). Read fresh every frame
    /// by the sidebar and the Dashboard engine card.
    fn error_pause_label(&self) -> Option<String> {
        self.engine
            .error_pause_remaining()
            .map(|d| format!("{}:{:02}", d.as_secs() / 60, d.as_secs() % 60))
    }

    /// "m:ss" left in the global 429 pause, if the pause is in
    /// effect (A56-PR14-05). Same countdown format as
    /// `error_pause_label`.
    fn global_pause_label(&self) -> Option<String> {
        self.engine
            .global_pause_remaining()
            .map(|d| format!("{}:{:02}", d.as_secs() / 60, d.as_secs() % 60))
    }

    /// "m:ss" left in whichever engine pause has longer remaining
    /// (3-error pause, F-GUI-4; global 429 pause, A56-PR14-05),
    /// if either is in effect. The Dashboard engine card reads
    /// this fresh every frame, so a global pause no longer looks
    /// like the engine is still running.
    fn engine_pause_label(&self) -> Option<String> {
        // Pick the longer pause by remaining duration, then format
        // it with the matching label fn (both count down "m:ss").
        match (
            self.engine.error_pause_remaining(),
            self.engine.global_pause_remaining(),
        ) {
            (Some(e), Some(g)) if g > e => self.global_pause_label(),
            (Some(_), Some(_)) => self.error_pause_label(),
            (Some(_), None) => self.error_pause_label(),
            (None, Some(_)) => self.global_pause_label(),
            (None, None) => None,
        }
    }

    fn refresh_health(&mut self) {
        // Token validity for the Settings account card (see the
        // `token_valid` field docs). Runs here on demand, never
        // per frame: a `kr:` read can block on the platform store.
        self.token_valid = load_secret(&self.config.encrypted_token).is_ok();
        let destinations = self.store.load_destinations().unwrap_or_default();
        let scenarios = self.scenarios.lock().map(|l| l.clone()).unwrap_or_default();
        // T2-PR9-05: blobs backed by a readable KEK are protected
        // by the keyring and must not trigger the fallback warning.
        // Only probe the keyring when there is a blob to classify
        // — with `kr:` references only, the answer cannot change
        // the report, and a probe on a hung platform store can
        // block for up to the keyring timeout. A3-PR9-05/A4-PR9-02:
        // this uses the same definition `startup_checks` counts
        // with (`health::has_machine_blob`) instead of restating
        // the condition — the old copy missed scenario API URL
        // blobs, so an API-only blob skipped the probe and was
        // reported as fallback-encrypted even when its KEK was
        // readable.
        let has_blob = crate::health::has_machine_blob(&self.config, &destinations, &scenarios);
        let kek_accessible = has_blob && crate::secret_store::machine_kek_available();
        self.health_issues =
            crate::health::startup_checks(&self.config, &destinations, &scenarios, kek_accessible);
        // Corrupt rows found at startup: visible here (max 5, then a
        // collapse line, matching the health module's convention).
        for w in self.load_warnings.iter().take(5) {
            self.health_issues.push(crate::health::HealthIssue {
                severity: crate::health::Severity::Warning,
                message: w.clone(),
                target: None,
            });
        }
        if self.load_warnings.len() > 5 {
            self.health_issues.push(crate::health::HealthIssue {
                severity: crate::health::Severity::Warning,
                message: format!(
                    "... và thêm {} hàng lỗi khác.",
                    self.load_warnings.len() - 5
                ),
                target: None,
            });
        }
    }

    /// Current UI language (from config, applied instantly).
    fn lang(&self) -> Lang {
        Lang::from_code(&self.config.language)
    }

    fn set_status(&self, msg: &str) {
        self.set_status_with_kind(msg, crate::theme::BannerKind::Info);
    }

    /// Set the status banner text WITH an explicit semantic kind.
    /// Phase-3 review fix (cubic P2 / Sourcery): the banner colour
    /// used to be inferred from substrings of free-form text, which
    /// misclassified many messages. The kind is now stored next to
    /// the message by the caller that KNOWS the outcome — no keyword
    /// matching in the render path. `set_status` (compat) keeps
    /// Info as the neutral default.
    fn set_status_with_kind(&self, msg: &str, kind: crate::theme::BannerKind) {
        if let Ok(mut s) = self.status.lock() {
            *s = msg.to_string();
        }
        if let Ok(mut k) = self.status_kind.lock() {
            *k = kind;
        }
    }

    fn status_text(&self) -> String {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// The semantic banner kind stored with the last status message
    /// (see `set_status_with_kind`). Falls back to Warning when the
    /// kind was never set.
    fn status_banner_kind(&self) -> crate::theme::BannerKind {
        self.status_kind
            .lock()
            .map(|k| *k)
            .unwrap_or(crate::theme::BannerKind::Warning)
    }

    /// Save every scenario, returning the first failure instead
    /// of swallowing it (B3-D01, B2-D07): a partial save must not
    /// look like a success. Saves continue past a failure so one
    /// bad row does not block the rest; the first error is what
    /// the UI reports. A poisoned scenarios lock is an error too.
    fn save_scenarios(&self) -> Result<(), String> {
        let list = self
            .scenarios
            .lock()
            .map_err(|e| format!("không khóa được danh sách kịch bản: {e}"))?;
        let mut first_err: Option<String> = None;
        for s in list.iter() {
            if let Err(e) = self.store.save_scenario(s) {
                if first_err.is_none() {
                    first_err = Some(format!("kịch bản '{}': {e}", s.name));
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Save all scenarios, reporting the first failure in the
    /// status bar instead of swallowing it (B3-D01). Returns true
    /// on success; callers that show a success message must only
    /// show it when this returns true.
    fn save_scenarios_or_report(&self) -> bool {
        match self.save_scenarios() {
            Ok(()) => true,
            Err(e) => {
                self.set_status(&format!("Không lưu được {e}"));
                false
            }
        }
    }

    /// Save the config, reporting a failure in the status bar
    /// (B3-D01). Returns true on success.
    fn save_config_or_report(&self) -> bool {
        match save_config(&self.config) {
            Ok(()) => true,
            Err(e) => {
                self.set_status(&format!("Không lưu được cấu hình: {e}"));
                false
            }
        }
    }

    /// Run one persist operation, reporting a failure in the
    /// status bar instead of swallowing it (B3-D01). `action`
    /// reads like "lưu được kịch bản" / "xóa được mẫu".
    /// Returns true on success.
    fn persist_or_report(&self, action: &str, result: Result<(), String>) -> bool {
        match result {
            Ok(()) => true,
            Err(e) => {
                self.set_status(&format!("Không {action}: {e}"));
                false
            }
        }
    }

    /// Create a scenario from the "Tên kịch bản mới" field (or
    /// "Kịch bản chưa đặt tên" when it is empty), pre-selecting the
    /// first sendable destination in webhook mode. Shared by the
    /// "+ Kịch bản mới" button and the Ctrl+N shortcut.
    fn create_scenario(&mut self) {
        // No scenario-count limit: the only limit is 1 distinct
        // channel, enforced when a scenario is enabled.
        let name = if self.new_scenario_name.trim().is_empty() {
            "Kịch bản chưa đặt tên".to_string()
        } else {
            self.new_scenario_name.trim().to_string()
        };
        let mut s = Scenario::new(&name);
        // Webhook mode: pre-select the first enabled destination
        // so the scenario can be enabled without an extra step
        // (user can change it).
        if self.config.send_mode == SendMode::Webhook {
            if let Ok(dests) = self.store.load_destinations() {
                if let Some(first) = dests.iter().find(|d| d.is_sendable()) {
                    s.destination_ids = vec![first.id.clone()];
                }
            }
        }
        if let Ok(mut list) = self.scenarios.lock() {
            list.push(s);
        }
        // B3-D01: keep the typed name when the save fails — the
        // scenario only exists in memory then, and clearing the
        // field would hide that it never reached the disk.
        if self.save_scenarios_or_report() {
            self.new_scenario_name.clear();
        }
    }

    /// The scenario a Dashboard "Test send" would send: the
    /// Builder-selected one when set and in range, else the first.
    /// The Dashboard button names this scenario so the user always
    /// sees the target before a REAL message goes out.
    fn test_send_target(&self) -> Option<Scenario> {
        let list = self.scenarios.lock().ok()?;
        if let Some(idx) = self.selected {
            if let Some(s) = list.get(idx) {
                return Some(s.clone());
            }
        }
        list.first().cloned()
    }

    /// Spawn a background thread that sends one test message for the
    /// selected-or-first scenario (see `test_send_target`), using
    /// the current send mode's stored credential. In webhook mode
    /// the scenario's own destinations are used (broadcast: every
    /// checked destination gets the test, like a real firing).
    fn test_send(&self) {
        let Some(scenario) = self.test_send_target() else {
            self.set_status("Chưa có kịch bản nào — tạo một cái trước.");
            return;
        };
        let targets = resolve_senders_for_scenario(&self.store, &self.config, &scenario);
        if targets.is_empty() {
            self.set_status(
                "Không có thông tin đăng nhập/đích đến hợp lệ cho kịch bản này ở chế độ gửi hiện tại.",
            );
            return;
        }
        let engine = self.engine.clone();
        let status = self.status.clone();
        std::thread::spawn(move || {
            let rt = match shared_runtime() {
                Ok(rt) => rt,
                Err(e) => {
                    if let Ok(mut s) = status.lock() {
                        *s = format!("không khởi động được tiến trình chạy nền: {e}");
                    }
                    return;
                }
            };
            let total = targets.len();
            let mut sent_ids: Vec<String> = Vec::new();
            let mut failures: Vec<String> = Vec::new();
            for (sender, destination) in &targets {
                // Template identity: per-destination in webhook mode
                // (stored name, no network), account identity in user mode.
                let (username, server_name) = if let Some(dest) = destination {
                    (dest.effective_username(), String::new())
                } else if engine.global_pause_remaining().is_some() {
                    // A56-PR14-03: no identity lookup while a
                    // global 429 pause is in effect — the template
                    // vars simply fall back to "you"/"server";
                    // `send_once` below defers.
                    ("you".to_string(), "server".to_string())
                } else {
                    rt.block_on(async {
                        match sender {
                            MessageSender::User(client) => {
                                let u = client
                                    .get_me_typed()
                                    .await
                                    .map(|m| m.display_name())
                                    .unwrap_or_else(|_| "you".to_string());
                                let s = client
                                    .list_guilds()
                                    .await
                                    .ok()
                                    .and_then(|g| g.first().map(|x| x.name.clone()))
                                    .unwrap_or_else(|| "server".to_string());
                                (u, s)
                            }
                            MessageSender::Webhook(_) => ("you".to_string(), String::new()),
                        }
                    })
                };
                match rt.block_on(engine.send_once(
                    &scenario,
                    sender,
                    destination.as_ref(),
                    &username,
                    &server_name,
                    true,
                    &crate::discord::make_nonce(),
                )) {
                    Ok(outcome) => sent_ids.push(outcome.message_id),
                    Err(e) => failures.push(format!(
                        "{}: {e}",
                        destination
                            .as_ref()
                            .map(|d| d.display_name())
                            .unwrap_or_else(|| "tài khoản".to_string())
                    )),
                }
            }
            // The engine already beeps on success; beep here too for
            // failures (test sends bypass the run loop's failure log).
            // The throttle keeps a success from beeping twice.
            if sent_ids.is_empty() {
                crate::notify::play(crate::notify::SoundEvent::SendFailure);
            } else {
                crate::notify::play(crate::notify::SoundEvent::SendSuccess);
            }
            if let Ok(mut s) = status.lock() {
                *s = if failures.is_empty() {
                    if total == 1 {
                        match sent_ids.into_iter().next().unwrap_or_default() {
                            id if id.is_empty() => {
                                "Đã gửi thử! (webhook, không trả về id)".to_string()
                            }
                            id => format!("Đã gửi thử! id tin nhắn {id}"),
                        }
                    } else {
                        format!("Đã gửi thử tới tất cả {total} đích đến!")
                    }
                } else if sent_ids.is_empty() {
                    format!("Gửi thử thất bại: {}", failures.join("; "))
                } else {
                    format!(
                        "Đã gửi thử tới {}/{} đích đến; thất bại: {}",
                        sent_ids.len(),
                        total,
                        failures.join("; ")
                    )
                };
            }
        });
    }

    /// Save the token typed in Settings — the same save the
    /// onboarding screen does, minus the first-run steps (no ToS
    /// flip, no mode/screen change). Saves immediately on click,
    /// not with the page's "Lưu cài đặt": a token is sensitive,
    /// saving it at once is unambiguous. Refreshes health so the
    /// stale banner and the health error clear right away.
    fn save_token_from_settings(&mut self) {
        if self.token_input.trim().is_empty() {
            self.set_status("Token đang trống.");
            return;
        }
        match store_secret(ENTRY_ACCOUNT_TOKEN, self.token_input.trim()) {
            Ok(enc) => {
                // SECURITY: store ONLY the last 4 chars for display.
                // The full token must never be written to config.json
                // in plaintext (Spec §9).
                let tok = self.token_input.trim();
                self.config.token_last4 = tok
                    .chars()
                    .rev()
                    .take(4)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                self.config.encrypted_token = enc;
                if let Err(e) = save_config(&self.config) {
                    self.set_status(&format!("Không lưu được cấu hình: {e}"));
                } else {
                    self.token_input.clear();
                    self.refresh_health();
                    self.set_status_with_kind(
                        "Đã lưu token (mã hóa, chỉ trên máy này).",
                        crate::theme::BannerKind::Success,
                    );
                }
            }
            Err(e) => self.set_status(&format!("Không mã hóa được token: {e}")),
        }
    }

    /// Token Validator: check the stored token with
    /// `GET /users/@me` in a background thread and show the account
    /// (username, id, email, 2FA, Nitro). The token itself is never shown.
    fn check_token(&self) {
        let token = match load_secret(&self.config.encrypted_token) {
            Ok(t) => t,
            Err(e) => {
                self.set_status(&format!("Không có token hợp lệ đã lưu: {e}"));
                return;
            }
        };
        let info = self.token_info.clone();
        let status = self.status.clone();
        std::thread::spawn(move || {
            let rt = match shared_runtime() {
                Ok(rt) => rt,
                Err(e) => {
                    if let Ok(mut s) = status.lock() {
                        *s = format!("không khởi động được tiến trình chạy nền: {e}");
                    }
                    return;
                }
            };
            let Some(client) = DiscordClient::new(&token) else {
                if let Ok(mut s) = status.lock() {
                    *s = "Không tạo được HTTP client (lỗi khởi tạo TLS/DNS).".to_string();
                }
                return;
            };
            match rt.block_on(client.get_me_typed()) {
                Ok(me) => {
                    if let Ok(mut i) = info.lock() {
                        *i = Some(me);
                    }
                    if let Ok(mut s) = status.lock() {
                        *s = "Token hợp lệ.".to_string();
                    }
                }
                Err(e) => {
                    if let Ok(mut i) = info.lock() {
                        *i = None;
                    }
                    if let Ok(mut s) = status.lock() {
                        *s = match e {
                            DiscordError::Unauthorized(_) => {
                                "Token không hợp lệ hoặc đã hết hạn.".to_string()
                            }
                            _ => format!("Không kiểm tra được token: {e}"),
                        };
                    }
                }
            }
        });
    }

    /// Webhook check: GET the webhook from a pasted URL (not yet saved)
    /// in a background thread and show its name + channel. The URL
    /// itself is never shown or logged. `url` is the raw pasted text.
    fn check_webhook(&self, url: String) {
        let parsed = match parse_webhook_url(&url) {
            Ok(p) => p,
            Err(e) => {
                self.set_status(&e);
                if let Ok(mut i) = self.webhook_info.lock() {
                    *i = None;
                }
                return;
            }
        };
        let info = self.webhook_info.clone();
        let check_status = self.webhook_check_status.clone();
        let status = self.status.clone();
        let health_shared = self.webhook_health_shared.clone();
        let checked_shared = self.webhook_last_checked_shared.clone();
        let engine = self.engine.clone();
        std::thread::spawn(move || {
            let rt = match shared_runtime() {
                Ok(rt) => rt,
                Err(e) => {
                    if let Ok(mut s) = status.lock() {
                        *s = format!("không khởi động được tiến trình chạy nền: {e}");
                    }
                    return;
                }
            };
            let Some(client) = WebhookClient::new(parsed, "") else {
                if let Ok(mut s) = status.lock() {
                    *s = "Không tạo được HTTP client (lỗi khởi tạo TLS/DNS).".to_string();
                }
                return;
            };
            let now = chrono::Utc::now().to_rfc3339();
            match rt.block_on(client.get_webhook()) {
                Ok(w) => {
                    let msg = format!(
                        "Webhook hợp lệ: {} (kênh {})",
                        w.display_name(),
                        w.channel_id.clone().unwrap_or_default()
                    );
                    let checked_id = w.id.clone();
                    if let Ok(mut i) = info.lock() {
                        *i = Some(w);
                    }
                    if let Ok(mut h) = health_shared.lock() {
                        *h = WebhookHealth::Ok;
                    }
                    if let Ok(mut c) = checked_shared.lock() {
                        *c = now;
                    }
                    // A good check clears the pause of any destination
                    // backed by this webhook (B1-D11: through the
                    // engine helper, so a failed clear is recorded
                    // instead of swallowed).
                    if let Ok(dests) = engine.store.load_destinations() {
                        for d in dests {
                            if d.webhook_id == checked_id {
                                engine.persist_destination_failure(
                                    &d.id,
                                    crate::destination::FailureState::Ok,
                                    "",
                                );
                            }
                        }
                    }
                    if let Ok(mut s) = check_status.lock() {
                        *s = msg.clone();
                    }
                    if let Ok(mut s) = status.lock() {
                        *s = msg;
                    }
                }
                Err(e) => {
                    if let Ok(mut i) = info.lock() {
                        *i = None;
                    }
                    // Rate limits are transient: keep the previous
                    // health instead of crying wolf.
                    let (health, msg) = match &e {
                        DiscordError::NotFound(_) => (
                            Some(WebhookHealth::NotFound),
                            "Webhook không tồn tại (đã xóa hoặc URL sai).".to_string(),
                        ),
                        DiscordError::Forbidden(_) | DiscordError::Unauthorized(_) => (
                            Some(WebhookHealth::Forbidden),
                            format!("Không kiểm tra được webhook: {e}"),
                        ),
                        DiscordError::RateLimited { .. } => (
                            None,
                            "Discord đang giới hạn (429) — thử kiểm tra lại sau.".to_string(),
                        ),
                        DiscordError::Other(_) => (
                            Some(WebhookHealth::NetworkError),
                            format!("Không kiểm tra được webhook: {e}"),
                        ),
                    };
                    if let Some(h) = health {
                        if let Ok(mut hs) = health_shared.lock() {
                            *hs = h;
                        }
                        if let Ok(mut c) = checked_shared.lock() {
                            *c = now;
                        }
                    }
                    if let Ok(mut s) = check_status.lock() {
                        *s = msg.clone();
                    }
                    if let Ok(mut s) = status.lock() {
                        *s = msg;
                    }
                }
            }
        });
    }

    /// Dual-write: after a legacy webhook URL is saved (onboarding
    /// or Settings), mirror it into the destinations table so the
    /// engine — which sends via destinations — can use it. Updates
    /// the destination with the same webhook id, or creates one.
    /// Returns false (with the status already set) when the mirror
    /// save fails, so the caller does not claim the webhook is
    /// saved while the engine cannot see it (B3-D01). The config
    /// save itself already succeeded by then.
    fn upsert_destination_from_legacy(&self) -> bool {
        if self.config.encrypted_webhook_url.trim().is_empty() {
            return true;
        }
        let mut dests = match self.store.load_destinations() {
            Ok(d) => d,
            Err(e) => {
                self.set_status(&format!("Không đọc được danh sách đích đến: {e}"));
                return false;
            }
        };
        let name = if !self.config.webhook_friendly_name.trim().is_empty() {
            self.config.webhook_friendly_name.trim().to_string()
        } else if !self.config.webhook_name.trim().is_empty() {
            self.config.webhook_name.trim().to_string()
        } else {
            "Webhook chính".to_string()
        };
        if let Some(existing) = dests
            .iter_mut()
            .find(|d| !self.config.webhook_id.is_empty() && d.webhook_id == self.config.webhook_id)
        {
            // Resolve + re-store under the destination's own keyring
            // entry: copying the config's stored value would copy a
            // keyring reference bound to the config slot. If the
            // stored URL cannot be resolved, leave the destination's
            // existing URL alone instead of propagating breakage.
            if let Ok(plain) = load_secret(&self.config.encrypted_webhook_url) {
                if let Ok(stored) = store_secret(&destination_entry(&existing.id), &plain) {
                    existing.encrypted_url = stored;
                    // Only a successfully resolved + re-stored URL
                    // clears a persisted pause: clearing it when the
                    // URL could not be resolved would un-pause a
                    // destination whose URL is still broken.
                    existing.failure_state = crate::destination::FailureState::Ok;
                    existing.last_error.clear();
                    existing.paused_at = None;
                }
            }
            existing.webhook_name = self.config.webhook_name.clone();
            existing.username_override = self.config.webhook_username.clone();
            self.persist_or_report("lưu được đích đến", self.store.save_destination(existing))
        } else {
            let mut dest = Destination::new(&name);
            // Same resolve + re-store as above: the new destination
            // gets its own keyring entry, never the config slot's
            // reference. Unresolvable input leaves the URL empty.
            if let Ok(plain) = load_secret(&self.config.encrypted_webhook_url) {
                if let Ok(stored) = store_secret(&destination_entry(&dest.id), &plain) {
                    dest.encrypted_url = stored;
                }
            }
            dest.webhook_id = self.config.webhook_id.clone();
            dest.webhook_name = self.config.webhook_name.clone();
            dest.username_override = self.config.webhook_username.clone();
            // Fill channel/guild from the last matching check.
            if let Ok(info) = self.webhook_info.lock() {
                if let Some(w) = info.as_ref() {
                    if w.id == self.config.webhook_id {
                        dest.channel_id = w.channel_id.clone().unwrap_or_default();
                        dest.guild_id = w.guild_id.clone().unwrap_or_default();
                    }
                }
            }
            self.persist_or_report("lưu được đích đến", self.store.save_destination(&dest))
        }
    }

    /// Re-check the STORED webhook URL (Settings "Kiểm tra lại").
    /// Decrypts the saved URL and runs the same check as a paste.
    fn recheck_stored_webhook(&self) {
        match load_secret(&self.config.encrypted_webhook_url) {
            Ok(url) => self.check_webhook(url),
            Err(e) => self.set_status(&format!("Không có webhook URL hợp lệ đã lưu: {e}")),
        }
    }

    /// Send one command node once, right now (Builder "Test lệnh").
    /// Builds a minimal scenario (trigger + that command node only)
    /// and runs it through the normal send pipeline (daily cap, slot,
    /// typing for prefix; gateway + interaction for slash).
    /// User-token mode only: webhooks cannot send commands.
    fn test_command(&self, i: usize, node_id: &str) {
        if self.config.send_mode == SendMode::Webhook {
            self.set_status("Chế độ Webhook không gửi được lệnh.");
            return;
        }
        let token = match load_secret(&self.config.encrypted_token) {
            Ok(t) => t,
            Err(e) => {
                self.set_status(&format!("Không có token hợp lệ đã lưu: {e}"));
                return;
            }
        };
        let (scenario, name) = {
            let Ok(list) = self.scenarios.lock() else {
                self.set_status("Không đọc được kịch bản.");
                return;
            };
            let Some(s) = list.get(i) else {
                self.set_status("Chưa chọn kịch bản nào.");
                return;
            };
            let Some(n) = s.nodes.iter().find(|n| n.id == node_id).cloned() else {
                self.set_status("Không tìm thấy bước.");
                return;
            };
            let display = CommandConfig::from_node(&n).display_name();
            let mut test = s.clone();
            test.nodes = vec![Node::new(NodeKind::TriggerSchedule), n];
            test.enabled = true;
            (test, display)
        };
        let engine = self.engine.clone();
        let status = self.status.clone();
        std::thread::spawn(move || {
            let rt = match shared_runtime() {
                Ok(rt) => rt,
                Err(e) => {
                    if let Ok(mut s) = status.lock() {
                        *s = format!("không khởi động được tiến trình chạy nền: {e}");
                    }
                    return;
                }
            };
            let Some(client) = DiscordClient::new(&token) else {
                return;
            };
            // A56-PR14-03: no identity lookup while a global 429
            // pause is in effect — the template vars simply fall
            // back to "you"/"server"; `send_once` below defers.
            let (username, server_name) = if engine.global_pause_remaining().is_some() {
                ("you".to_string(), "server".to_string())
            } else {
                rt.block_on(async {
                    let u = client
                        .get_me_typed()
                        .await
                        .map(|m| m.display_name())
                        .unwrap_or_else(|_| "you".to_string());
                    let s = client
                        .list_guilds()
                        .await
                        .ok()
                        .and_then(|g| g.first().map(|x| x.name.clone()))
                        .unwrap_or_else(|| "server".to_string());
                    (u, s)
                })
            };
            let sender = MessageSender::User(client);
            let result = rt.block_on(engine.send_once(
                &scenario,
                &sender,
                None,
                &username,
                &server_name,
                true,
                &crate::discord::make_nonce(),
            ));
            if let Ok(mut s) = status.lock() {
                *s = match result {
                    Ok(outcome) => format!("Lệnh {name} đã gửi! ({})", outcome.message_id),
                    Err(e) => format!("Test lệnh thất bại: {e}"),
                };
            }
        });
    }

    /// Check GitHub Releases for a newer version, on a background
    /// thread (never blocks the UI). `manual` is the Settings button:
    /// it reports the result in the status banner, while the startup
    /// auto-check stays silent unless a newer release exists.
    fn check_updates(&self, manual: bool) {
        let shared = self.update_status.clone();
        let status = self.status.clone();
        if let Ok(mut u) = shared.lock() {
            u.state = UpdateState::Checking;
            u.dialog = false;
        }
        if manual {
            self.set_status("Đang kiểm tra cập nhật…");
        }
        std::thread::spawn(move || {
            let rt = match shared_runtime() {
                Ok(rt) => rt,
                Err(e) => {
                    if let Ok(mut u) = shared.lock() {
                        u.state = UpdateState::Failed(format!(
                            "không khởi động được tiến trình chạy nền: {e}"
                        ));
                    }
                    return;
                }
            };
            let result = rt.block_on(updater::check_for_update());
            tracing::info!(
                "update check: {}",
                match &result {
                    CheckResult::Available(info) => format!("new release {}", info.tag),
                    CheckResult::UpToDate => "up to date".to_string(),
                    CheckResult::NoRelease => "no releases".to_string(),
                    CheckResult::Failed(e) => format!("failed: {e}"),
                }
            );
            let mut text: Option<String> = None;
            if let Ok(mut u) = shared.lock() {
                match &result {
                    CheckResult::Available(info) => {
                        u.state = UpdateState::Available(info.clone());
                        // The one case that opens the dialog — and only
                        // the dialog asks; nothing installs silently.
                        u.dialog = true;
                        text = Some(format!("Có bản mới {}!", info.tag));
                    }
                    CheckResult::UpToDate => {
                        u.state = UpdateState::UpToDate;
                        text = Some("Bạn đang dùng bản mới nhất.".to_string());
                    }
                    CheckResult::NoRelease => {
                        u.state = UpdateState::NoRelease;
                        text = Some("Chưa có bản phát hành.".to_string());
                    }
                    CheckResult::Failed(e) => {
                        // Quiet by design (auto-check): no error dialog.
                        u.state = UpdateState::Failed(e.clone());
                        text = Some(format!("Kiểm tra cập nhật thất bại: {e}"));
                    }
                }
            }
            // Manual checks report in the banner; the startup check
            // only speaks up when there is actually a newer release.
            if manual {
                if let (Some(t), Ok(mut s)) = (text, status.lock()) {
                    *s = t;
                }
            } else if let CheckResult::Available(info) = &result {
                if let Ok(mut s) = status.lock() {
                    *s = format!("Có bản mới {} — xem hộp thoại cập nhật.", info.tag);
                }
            }
        });
    }

    /// One-line Settings status for the updater (read once per frame).
    fn update_status_line(&self) -> String {
        let Ok(u) = self.update_status.lock() else {
            return String::new();
        };
        match &u.state {
            UpdateState::Idle => "Chưa kiểm tra.".to_string(),
            UpdateState::Checking => "Đang kiểm tra…".to_string(),
            UpdateState::Available(info) => format!("Có bản mới {} — xem hộp thoại.", info.tag),
            UpdateState::UpToDate => "Bạn đang dùng bản mới nhất.".to_string(),
            UpdateState::NoRelease => "Chưa có bản phát hành.".to_string(),
            UpdateState::Downloading => {
                let total = u
                    .total
                    .map(|t| format!(" / {}", updater::fmt_bytes(t)))
                    .unwrap_or_default();
                format!("Đang tải… {}{}", updater::fmt_bytes(u.downloaded), total)
            }
            UpdateState::ReadyToInstall => "Đã tải xong, sẵn sàng cập nhật.".to_string(),
            UpdateState::Failed(e) => format!("Kiểm tra thất bại: {e}"),
        }
    }

    /// Download the release zip for the available update, on a
    /// background thread with progress. Extracts it into a temp
    /// staging dir; nothing in the install folder is touched yet.
    fn start_download(&self) {
        let info = {
            let Ok(u) = self.update_status.lock() else {
                return;
            };
            match &u.state {
                UpdateState::Available(info) => info.clone(),
                _ => return,
            }
        };
        let shared = self.update_status.clone();
        let status = self.status.clone();
        if let Ok(mut u) = shared.lock() {
            u.state = UpdateState::Downloading;
            u.downloaded = 0;
            u.total = info.asset.size;
            u.plan = None;
        }
        std::thread::spawn(move || {
            let rt = match shared_runtime() {
                Ok(rt) => rt,
                Err(e) => {
                    if let Ok(mut u) = shared.lock() {
                        u.state = UpdateState::Failed(format!(
                            "không khởi động được tiến trình chạy nền: {e}"
                        ));
                        u.dialog = true;
                    }
                    return;
                }
            };
            let stage_dir =
                std::env::temp_dir().join(format!("nicord-update-{}", uuid::Uuid::new_v4()));
            if let Err(e) = std::fs::create_dir_all(&stage_dir) {
                if let Ok(mut u) = shared.lock() {
                    u.state = UpdateState::Failed(format!("không tạo được thư mục tạm: {e}"));
                    u.dialog = true;
                }
                return;
            }
            let zip_path = stage_dir.join(&info.asset.name);
            let progress = Arc::new(Mutex::new(updater::DownloadProgress {
                downloaded: 0,
                total: info.asset.size,
            }));
            let progress_reader = progress.clone();
            // Pump progress into the shared UI state while downloading.
            let shared_pump = shared.clone();
            let pump = std::thread::spawn(move || loop {
                let (d, t) = match progress_reader.lock() {
                    Ok(p) => (p.downloaded, p.total),
                    Err(_) => break,
                };
                let done = if let Ok(mut u) = shared_pump.lock() {
                    u.downloaded = d;
                    u.total = t;
                    matches!(u.state, UpdateState::Downloading)
                } else {
                    false
                };
                if !done {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            });
            let result = rt.block_on(updater::download_asset(
                &info.asset.url,
                &zip_path,
                progress,
                updater::MAX_DOWNLOAD_BYTES,
            ));
            let _ = pump.join();
            // Verify the download against the release checksums
            // BEFORE anything is extracted or executed. A release
            // without a checksum file fails closed here.
            let result = result.and_then(|()| {
                rt.block_on(updater::download_and_verify_checksums(
                    &info, &zip_path, &stage_dir,
                ))
            });
            match result {
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    if let Ok(mut u) = shared.lock() {
                        u.state = UpdateState::Failed(format!("Tải bản mới thất bại ({e})"));
                        u.dialog = true;
                    }
                    if let Ok(mut s) = status.lock() {
                        *s = "Tải bản mới thất bại.".to_string();
                    }
                }
                Ok(()) => match updater::prepare_install(&zip_path) {
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&stage_dir);
                        if let Ok(mut u) = shared.lock() {
                            u.state = UpdateState::Failed(e);
                            u.dialog = true;
                        }
                    }
                    Ok(plan) => {
                        if let Ok(mut u) = shared.lock() {
                            u.state = UpdateState::ReadyToInstall;
                            u.plan = Some(plan);
                        }
                    }
                },
            }
        });
    }

    /// Install the staged update: write the helper script, stop the
    /// engine cleanly, then launch the helper (detached) and quit.
    /// The helper waits for this process to exit, swaps the files,
    /// and relaunches Nicord. Runs on a thread so the UI stays alive
    /// until the process actually exits.
    fn install_update(&self) {
        let plan = {
            let Ok(u) = self.update_status.lock() else {
                return;
            };
            match &u.plan {
                Some(p) => p.clone(),
                None => return,
            }
        };
        let shared = self.update_status.clone();
        let engine = self.engine.clone();
        std::thread::spawn(move || {
            let helper = match updater::write_helper(&plan) {
                Ok(h) => h,
                Err(e) => {
                    if let Ok(mut u) = shared.lock() {
                        u.state = UpdateState::Failed(e);
                        u.dialog = true;
                    }
                    return;
                }
            };
            // Stop the engine first: no more sends go out, the
            // gateway task exits too. The helper additionally waits
            // for this PID to disappear before touching any file.
            engine.stop_all();
            std::thread::sleep(std::time::Duration::from_millis(500));
            if let Err(e) = updater::launch_helper_and_exit(&helper) {
                // The helper never started: report it and keep
                // running instead of quitting with no update.
                if let Ok(mut u) = shared.lock() {
                    u.state = UpdateState::Failed(e);
                    u.dialog = true;
                }
            }
        });
    }

    /// Build or drop the tray icon to match the Settings toggle
    /// (Windows only).
    #[cfg(target_os = "windows")]
    fn sync_tray(&mut self) {
        if self.config.tray_enabled && self.tray.is_none() {
            self.tray = crate::tray::Tray::new();
            if self.tray.is_none() {
                self.set_status("Không tạo được biểu tượng khay.");
            }
        } else if !self.config.tray_enabled {
            self.tray = None;
        }
    }

    fn start_engine(&self) {
        // Do not spawn a second loop while one is active (including
        // wind-down after Stop). The atomic claim in `run_loop` is the
        // correctness guard; this avoids spawning a wasted thread.
        if self.engine.is_loop_active() {
            self.set_status("Đang chạy rồi.");
            return;
        }
        self.engine.resume();
        let engine = self.engine.clone();
        let scenarios = self.scenarios.clone();
        let store = self.store.clone();
        std::thread::spawn(move || {
            let rt = match shared_runtime() {
                Ok(rt) => rt,
                Err(_) => return,
            };
            let engine2 = engine.clone();
            let scenarios2 = scenarios.clone();
            rt.block_on(async move {
                // Per-scenario sender resolution: destinations in
                // webhook mode, the account sender in user mode.
                // Both the config and the destinations are read fresh
                // on every resolution, so credential and destination
                // edits in Settings apply without an engine restart.
                // (Capturing a config clone here used to freeze the
                // credentials until restart.)
                let store2 = store.clone();
                let resolve_sender = move |scenario: &Scenario| {
                    let cfg = load_config();
                    resolve_senders_for_scenario(&store2, &cfg, scenario)
                };
                let scenarios_fn = move || scenarios2.lock().map(|l| l.clone()).unwrap_or_default();
                engine2.run_loop(resolve_sender, scenarios_fn).await;
            });
        });
        self.set_status_with_kind(
            "Đã bắt đầu — đang chạy nền.",
            crate::theme::BannerKind::Success,
        );
    }

    /// Load the account's servers in a background thread (channel picker).
    fn load_guilds(&self) {
        let token = match load_secret(&self.config.encrypted_token) {
            Ok(t) => t,
            Err(e) => {
                self.set_status(&format!("Không có token hợp lệ đã lưu: {e}"));
                return;
            }
        };
        let guilds = self.guilds.clone();
        let status = self.status.clone();
        std::thread::spawn(move || {
            let rt = match shared_runtime() {
                Ok(rt) => rt,
                Err(_) => return,
            };
            let Some(client) = DiscordClient::new(&token) else {
                return;
            };
            match rt.block_on(client.list_guilds()) {
                Ok(list) => {
                    let n = list.len();
                    if let Ok(mut g) = guilds.lock() {
                        *g = list;
                    }
                    if let Ok(mut s) = status.lock() {
                        *s = format!("Đã tải {n} server — chọn một cái ở dưới.");
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = status.lock() {
                        *s = format!("Không liệt kê được server: {e}");
                    }
                }
            }
        });
    }

    /// Load text channels of one server in a background thread.
    fn load_channels(&self, guild_id: String) {
        let token = match load_secret(&self.config.encrypted_token) {
            Ok(t) => t,
            Err(e) => {
                self.set_status(&format!("Không có token hợp lệ đã lưu: {e}"));
                return;
            }
        };
        let channels = self.channels.clone();
        let status = self.status.clone();
        std::thread::spawn(move || {
            let rt = match shared_runtime() {
                Ok(rt) => rt,
                Err(_) => return,
            };
            let Some(client) = DiscordClient::new(&token) else {
                return;
            };
            match rt.block_on(client.list_channels(&guild_id)) {
                Ok(list) => {
                    let text: Vec<Channel> = list.into_iter().filter(|c| c.is_text()).collect();
                    let n = text.len();
                    if let Ok(mut c) = channels.lock() {
                        *c = text;
                    }
                    if let Ok(mut s) = status.lock() {
                        *s = format!("Đã tải {n} kênh chat — chọn một cái ở dưới.");
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = status.lock() {
                        *s = format!("Không liệt kê được kênh: {e}");
                    }
                }
            }
        });
    }

    /// Keyboard shortcuts (listed in Settings). Ignored on the
    /// Onboarding screen so no shortcut can bypass the ToS gate.
    /// `command` is Ctrl on Windows/Linux, Cmd on macOS.
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.screen == Screen::Onboarding {
            return;
        }
        let (save, new_scenario, screen, dismiss) = ctx.input(|i| {
            let cmd = i.modifiers.command;
            let save = cmd && i.key_pressed(egui::Key::S);
            let new_scenario = cmd && i.key_pressed(egui::Key::N);
            let screen = if cmd {
                if i.key_pressed(egui::Key::Num1) {
                    Some(Screen::Dashboard)
                } else if i.key_pressed(egui::Key::Num2) {
                    Some(Screen::Builder)
                } else if i.key_pressed(egui::Key::Num3) {
                    Some(Screen::Destinations)
                } else if i.key_pressed(egui::Key::Num4) {
                    Some(Screen::Logs)
                } else if i.key_pressed(egui::Key::Num5) {
                    Some(Screen::Settings)
                } else {
                    None
                }
            } else {
                None
            };
            // Plain Escape dismisses inline confirmations and the
            // emoji picker; with modifiers it does nothing.
            let dismiss = i.key_pressed(egui::Key::Escape) && i.modifiers.is_none();
            (save, new_scenario, screen, dismiss)
        });
        if save {
            // B3-D01: "Đã lưu." only when BOTH saves landed — a
            // swallowed failure used to report success while the
            // disk still held the old data.
            if let Err(e) = self.save_scenarios() {
                self.set_status(&format!("Không lưu được {e}"));
            } else if self.save_config_or_report() {
                self.set_status_with_kind("Đã lưu.", crate::theme::BannerKind::Success);
            }
        }
        if new_scenario {
            self.screen = Screen::Builder;
            self.create_scenario();
        }
        if let Some(screen) = screen {
            self.screen = screen;
        }
        if dismiss {
            self.pending_delete_log = None;
            self.selected_log = None;
            self.dest_delete_confirm = None;
            self.show_emoji_picker = false;
        }
    }

    /// Remember the current window rect when it is a "normal" rect:
    /// not minimized, not maximized, sane size. Maximized and
    /// minimized rects would restore the wrong geometry, so the
    /// last normal rect is kept instead.
    fn capture_window_rect(&mut self, ctx: &egui::Context) {
        let rect = ctx.input(|i| {
            let v = i.viewport();
            if v.minimized == Some(true) || v.maximized == Some(true) {
                return None;
            }
            v.inner_rect.filter(|r| {
                r.width() >= 100.0
                    && r.height() >= 100.0
                    && r.min.x.is_finite()
                    && r.min.y.is_finite()
            })
        });
        if let Some(rect) = rect {
            if self.last_window_rect != Some(rect) {
                self.last_window_rect = Some(rect);
            }
        }
    }

    /// Write the remembered rect into the config (only when it
    /// changed). Called on exit and on hide-to-tray — never
    /// per-frame, so resizing costs no disk writes.
    fn persist_window_geometry(&mut self) {
        if let Some(rect) = self.last_window_rect {
            let (w, h, x, y) = (rect.width(), rect.height(), rect.min.x, rect.min.y);
            if (self.config.window_width - w).abs() > f32::EPSILON
                || (self.config.window_height - h).abs() > f32::EPSILON
                || (self.config.window_x - x).abs() > f32::EPSILON
                || (self.config.window_y - y).abs() > f32::EPSILON
            {
                self.config.window_width = w;
                self.config.window_height = h;
                self.config.window_x = x;
                self.config.window_y = y;
                // Exit/hide path: no status bar to show, but the
                // failure must not vanish silently (B3-D01).
                if let Err(e) = save_config(&self.config) {
                    tracing::warn!("could not save window geometry: {e}");
                }
            }
        }
    }
}

impl eframe::App for NicordApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Keyboard shortcuts, window geometry memory, start-minimized.
        self.handle_shortcuts(ctx);
        self.capture_window_rect(ctx);
        if self.config.start_minimized && !self.did_initial_minimize {
            self.did_initial_minimize = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        // Mirror sound settings for engine threads (cheap, idempotent).
        crate::notify::sync_settings(self.config.sound_enabled, self.config.sound_on_success);
        if self
            .logs_dirty
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            self.invalidate_logs_cache();
        }
        // Dashboard persisted stats, refreshed at most every 5 s:
        // avoids running multiple SQLite scans/aggregations per frame
        // at 60 fps while keeping the Dashboard fresh. Preserve prior
        // cached values on transient DB errors rather than clobbering
        // the UI with zeroes.
        if self.sent_today_updated.elapsed() >= std::time::Duration::from_secs(5) {
            if let Ok(n) = self.store.try_count_sends_today() {
                self.sent_today = n;
            }
            if let Ok(n) = self.store.try_count_status_today("failed") {
                self.failed_today = n;
            }
            if let Ok(last) = self.store.try_last_send_time() {
                self.last_send_time_cache = last;
            }
            if let Ok(by_dest) = self.store.count_sends_today_by_destination() {
                self.sent_by_dest_cache = by_dest;
            }
            if let Ok(counts) = self.store.counts_by_day(7) {
                self.week_counts_cache = counts;
            }
            self.sent_today_updated = std::time::Instant::now();
        }
        // Scheduled automatic backups (Group 3): the due check
        // runs at most every 60 s; the backup itself is a small
        // local export (milliseconds) and runs inline.
        if self.auto_backup_checked.elapsed() >= std::time::Duration::from_secs(60) {
            self.auto_backup_checked = std::time::Instant::now();
            self.maybe_auto_backup();
        }
        // Sync webhook health from the check thread into the config
        // (persisted). Runs at most once per change: after syncing,
        // shared and config agree, so no save happens next frame.
        {
            let health = self
                .webhook_health_shared
                .lock()
                .map(|h| *h)
                .unwrap_or(WebhookHealth::Unknown);
            let checked = self
                .webhook_last_checked_shared
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default();
            if health != self.config.webhook_health
                || checked != self.config.webhook_last_checked_at
            {
                self.config.webhook_health = health;
                self.config.webhook_last_checked_at = checked;
                // Background sync: no user action to report to, but
                // the failure must not vanish silently (B3-D01).
                // The next health change retries the save.
                if let Err(e) = save_config(&self.config) {
                    tracing::warn!("could not save webhook health: {e}");
                }
            }
        }

        // System tray (Windows only): closing the window hides Nicord
        // to the tray instead of quitting; the tray menu can show it
        // again or quit for real.
        #[cfg(target_os = "windows")]
        {
            if ctx.input(|i| i.viewport().close_requested())
                && self.tray.is_some()
                && !self.allow_quit
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                // The window is about to hide: remember its geometry
                // now, while the last normal rect is still valid.
                self.persist_window_geometry();
            }
            if let Some(tray) = &self.tray {
                // Keep the engine menu label truthful (it only
                // touches the menu when the state changed).
                tray.set_engine_running(self.engine.is_loop_active());
                match tray.poll() {
                    crate::tray::TrayAction::Show => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                    crate::tray::TrayAction::ShowDashboard => {
                        self.screen = Screen::Dashboard;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                    crate::tray::TrayAction::ToggleEngine => {
                        if self.engine.is_loop_active() {
                            self.engine.stop_all();
                            self.set_status_with_kind("Đã dừng.", crate::theme::BannerKind::Info);
                        } else {
                            self.start_engine();
                        }
                    }
                    crate::tray::TrayAction::Quit => {
                        self.allow_quit = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    crate::tray::TrayAction::None => {}
                }
                // Keep polling the tray while the window is hidden:
                // hidden windows get no repaint on their own.
                ctx.request_repaint_after(std::time::Duration::from_millis(500));
            }
        }

        // Left sidebar: brand, navigation, today status, Emergency Stop.
        // It is on every screen, so Emergency Stop is always one click away.
        egui::SidePanel::left("sidebar")
            .exact_width(208.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::palette().sidebar_bg)
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ctx, |ui| {
                self.show_sidebar(ui);
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::palette().bg)
                    .inner_margin(egui::Margin {
                        left: 18,
                        right: 18,
                        top: 14,
                        bottom: 14,
                    }),
            )
            .show(ctx, |ui| {
                // Header: screen title + the always-visible limit.
                if self.screen != Screen::Onboarding {
                    let (title, subtitle) = match self.screen {
                        Screen::Onboarding => ("", ""),
                        Screen::Dashboard => (
                            t(self.lang(), "title.dashboard"),
                            t(self.lang(), "subtitle.dashboard"),
                        ),
                        Screen::Builder => (
                            t(self.lang(), "title.builder"),
                            t(self.lang(), "subtitle.builder"),
                        ),
                        Screen::Destinations => (
                            t(self.lang(), "title.destinations"),
                            t(self.lang(), "subtitle.destinations"),
                        ),
                        Screen::Logs => (
                            t(self.lang(), "title.logs"),
                            t(self.lang(), "subtitle.logs"),
                        ),
                        Screen::Settings => (
                            t(self.lang(), "title.settings"),
                            t(self.lang(), "subtitle.settings"),
                        ),
                    };
                    // Audit H4: the "1 kênh • 300 tin/ngày • đặt lại
                    // lúc 00:00 UTC" meta used to repeat at the right
                    // of every screen header, in the sidebar, on the
                    // Dashboard and in Settings. It now lives in one
                    // place only (the limits card in Settings).
                    ui.vertical(|ui| {
                        ui.heading(title);
                        ui.label(
                            RichText::new(subtitle)
                                .small()
                                .color(theme::palette().text_muted),
                        );
                    });
                    ui.add_space(6.0);
                }
                // Status banner — dùng info_banner với màu semantic.
                // Phase-3 review fix: loại bỏ keyword matching (nó
                // misclassify nhiều message) — kind được lưu cùng
                // message bởi set_status_with_kind; set_status mặc
                // định Info (trung tính).
                let status = self.status_text();
                if !status.is_empty() {
                    theme::info_banner(ui, &status, self.status_banner_kind());
                    ui.add_space(10.0);
                }
                // F-GUI-5: Dashboard and Destinations have no
                // ScrollArea of their own, so at the default 1100x700
                // window their lower content (timeline, lower cards)
                // was unreachable without resizing. Wrap those two
                // here; Builder, Logs, and Settings scroll
                // internally (Settings owns its scroll so its save
                // bar stays pinned), and Onboarding centers from
                // available_height (a ScrollArea would break its
                // layout). Distinct id_salts keep each screen's
                // scroll state separate.
                match self.screen {
                    Screen::Onboarding => self.show_onboarding(ui),
                    Screen::Dashboard => {
                        egui::ScrollArea::vertical()
                            .id_salt("scroll_dashboard")
                            .show(ui, |ui| self.show_dashboard(ui));
                    }
                    Screen::Builder => self.show_builder(ui),
                    Screen::Destinations => {
                        egui::ScrollArea::vertical()
                            .id_salt("scroll_destinations")
                            .show(ui, |ui| self.show_destinations(ui));
                    }
                    Screen::Logs => self.show_logs(ui),
                    Screen::Settings => self.show_settings(ui),
                }
            });
        // Auto-update dialog (only when a newer release was found, or
        // a download/install step needs the user's attention).
        self.show_update_dialog(ctx);
        // Keep the engine ticking / status fresh.
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Last chance to remember the window geometry. Hide-to-tray
        // does not reach here (the app keeps running), so this only
        // fires on a real quit.
        self.persist_window_geometry();
    }
}

impl NicordApp {
    /// Left sidebar: brand, nav, today status card, Emergency Stop.
    /// Next-run times for all scenarios, via the display cache.
    /// Each screen calls this once per frame and looks up from the
    /// map, instead of running the (potentially ~38 ms) cron scan
    /// once per row per call site.
    fn cached_next_runs(
        &mut self,
    ) -> std::collections::HashMap<String, chrono::DateTime<chrono::Local>> {
        let scenarios = self
            .scenarios
            .lock()
            .map(|l| l.to_vec())
            .unwrap_or_default();
        self.next_run_cache
            .next_runs(&scenarios, chrono::Local::now())
    }

    /// Cached destinations list (5 s TTL, invalidated on writes).
    /// Retains the previous cached list on transient DB errors and
    /// backs off for the TTL instead of retrying every frame.
    fn cached_destinations(&mut self) -> Vec<Destination> {
        if self.destinations_updated.elapsed() >= std::time::Duration::from_secs(5) {
            if let Ok(dests) = self.store.load_destinations() {
                self.destinations_cache = dests;
            }
            self.destinations_updated = std::time::Instant::now();
        }
        self.destinations_cache.clone()
    }

    fn invalidate_destinations_cache(&mut self) {
        self.destinations_updated =
            std::time::Instant::now() - std::time::Duration::from_secs(3600);
        self.timeline_updated = std::time::Instant::now() - std::time::Duration::from_secs(3600);
    }

    fn invalidate_logs_cache(&mut self) {
        self.logs_cache_updated = std::time::Instant::now() - std::time::Duration::from_secs(3600);
        self.sent_today_updated = std::time::Instant::now() - std::time::Duration::from_secs(3600);
        self.activity_updated = std::time::Instant::now() - std::time::Duration::from_secs(3600);
    }

    /// Recompute the Dashboard timeline at most every 30 s. The
    /// computation walks each enabled scenario's schedule forward
    /// (a sparse cron costs ~38 ms per step), so it must not run
    /// every frame; 30 s staleness is invisible on a 7-day view.
    fn refresh_timeline(&mut self) {
        if self.timeline_updated.elapsed() < std::time::Duration::from_secs(30) {
            return;
        }
        let scenarios = self
            .scenarios
            .lock()
            .map(|l| l.to_vec())
            .unwrap_or_default();
        let destinations = self.cached_destinations();
        let sent_by_dest = self.sent_by_dest_cache.clone();
        let is_webhook = self.config.send_mode == SendMode::Webhook;
        let global_cap = self.config.global_daily_cap;
        self.timeline_cache = crate::timeline::upcoming_runs(
            &scenarios,
            &destinations,
            is_webhook,
            &sent_by_dest,
            global_cap,
            chrono::Local::now(),
            7,
            10,
            20,
        );
        self.timeline_updated = std::time::Instant::now();
    }

    /// Recompute the Dashboard "recent activity" list at most
    /// every 30 s (same cadence as the timeline): one small
    /// indexed query (`ORDER BY id DESC LIMIT 5`), never per frame.
    fn refresh_activity(&mut self) {
        if self.activity_updated.elapsed() < std::time::Duration::from_secs(30) {
            return;
        }
        self.activity_cache = self
            .store
            .query_logs(5, "", None, None, None)
            .unwrap_or_default();
        self.activity_updated = std::time::Instant::now();
    }

    /// 7-day sent/failed bar chart, hand-drawn with the egui
    /// painter (no chart dependency). Days with no history show
    /// no bars; the value labels show exact counts.
    fn show_week_chart(&self, ui: &mut egui::Ui) {
        let counts = &self.week_counts_cache;
        let today = chrono::Utc::now().date_naive();
        let mut days: Vec<(String, u32, u32)> = Vec::new();
        for back in (0..7).rev() {
            let d = today - chrono::Duration::days(back);
            let key = d.format("%Y-%m-%d").to_string();
            let (s, f) = counts
                .iter()
                .find(|(k, _, _)| *k == key)
                .map(|(_, s, f)| (*s, *f))
                .unwrap_or((0, 0));
            days.push((d.format("%d/%m").to_string(), s, f));
        }
        let max = days.iter().map(|(_, s, f)| (*s).max(*f)).max().unwrap_or(0);
        if max == 0 {
            theme::muted(ui, "Chưa có lịch sử gửi trong 7 ngày qua.");
            return;
        }
        let height = 110.0;
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), height),
            egui::Sense::hover(),
        );
        let painter = ui.painter_at(rect);
        let palette = theme::palette();
        let small = egui::TextStyle::Small.resolve(ui.style());
        let slot = rect.width() / 7.0;
        let label_h = 16.0;
        let top_pad = 14.0;
        let plot_h = height - label_h - top_pad;
        let base = rect.top() + top_pad + plot_h;
        for (i, (label, sent, failed)) in days.iter().enumerate() {
            let cx = rect.left() + (i as f32 + 0.5) * slot;
            let bar_w = (slot * 0.32).min(22.0);
            let gap = 3.0;
            let sent_h = plot_h * (*sent as f32 / max as f32);
            let failed_h = plot_h * (*failed as f32 / max as f32);
            painter.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(cx - bar_w - gap / 2.0, base - sent_h),
                    egui::vec2(bar_w, sent_h),
                ),
                2.0,
                palette.success,
            );
            painter.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(cx + gap / 2.0, base - failed_h),
                    egui::vec2(bar_w, failed_h),
                ),
                2.0,
                palette.danger,
            );
            if *sent > 0 {
                painter.text(
                    egui::pos2(cx - bar_w / 2.0 - gap / 2.0, base - sent_h - 2.0),
                    egui::Align2::CENTER_BOTTOM,
                    sent.to_string(),
                    small.clone(),
                    palette.text,
                );
            }
            if *failed > 0 {
                painter.text(
                    egui::pos2(cx + bar_w / 2.0 + gap / 2.0, base - failed_h - 2.0),
                    egui::Align2::CENTER_BOTTOM,
                    failed.to_string(),
                    small.clone(),
                    palette.text,
                );
            }
            painter.text(
                egui::pos2(cx, rect.bottom() - 2.0),
                egui::Align2::CENTER_BOTTOM,
                label,
                small.clone(),
                palette.text_muted,
            );
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new("■").color(palette.success));
            ui.label("Đã gửi");
            ui.add_space(12.0);
            ui.label(RichText::new("■").color(palette.danger));
            ui.label("Thất bại");
        });
    }

    fn show_sidebar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(theme::semibold("Nicord", 22.0).color(theme::palette().text));
            ui.label(RichText::new("•").size(22.0).color(theme::ACCENT_LIGHT));
        });
        ui.label(
            RichText::new("Gửi tin nhắn Discord tự động")
                .small()
                .color(theme::palette().text_muted),
        );
        ui.add_space(12.0);
        // The navigation block scrolls within the space left after
        // reserving the footer: at a 600 px window the brand + nav
        // + footer exceed the panel height and the bottom-up
        // footer pushed Emergency Stop below the window edge
        // (verified by screenshot). The reserve (140 px) covers
        // the one-line today card + gap + 40 px button with margin;
        // at normal heights the nav fits and nothing scrolls.
        let nav_max_height = (ui.available_height() - 140.0).max(120.0);
        egui::ScrollArea::vertical()
            .id_salt("scroll_sidebar_nav")
            .max_height(nav_max_height)
            .show(ui, |ui| {
                if self.screen != Screen::Onboarding {
                    // Navigation groups: the daily workspace first, system
                    // settings separated below — the information
                    // architecture from the redesign audit.
                    theme::nav_section_label(ui, "KHÔNG GIAN LÀM VIỆC");
                    ui.add_space(4.0);
                    for (label, screen) in [
                        (t(self.lang(), "nav.dashboard"), Screen::Dashboard),
                        (t(self.lang(), "nav.builder"), Screen::Builder),
                        (t(self.lang(), "nav.destinations"), Screen::Destinations),
                        (t(self.lang(), "nav.logs"), Screen::Logs),
                    ] {
                        if theme::nav_button_v2(ui, label, self.screen == screen).clicked() {
                            self.screen = screen;
                        }
                        ui.add_space(4.0);
                    }
                    theme::nav_separator(ui);
                    theme::nav_section_label(ui, "HỆ THỐNG");
                    ui.add_space(4.0);
                    if theme::nav_button_v2(
                        ui,
                        t(self.lang(), "nav.settings"),
                        self.screen == Screen::Settings,
                    )
                    .clicked()
                    {
                        self.screen = Screen::Settings;
                    }
                } else {
                    ui.label(
                        RichText::new("Hoàn tất thiết lập để tiếp tục")
                            .small()
                            .color(theme::palette().text_muted),
                    );
                }
            });
        // Bottom of the sidebar: today status, then Emergency Stop last.
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            if ui
                .add_sized(
                    [ui.available_width(), 40.0],
                    egui::Button::new(RichText::new("Dừng khẩn cấp").color(theme::WHITE))
                        .fill(theme::palette().danger),
                )
                .clicked()
            {
                self.engine.stop_all();
                self.set_status_with_kind(
                    "DỪNG KHẨN CẤP — mọi hàng đợi đã dừng.",
                    crate::theme::BannerKind::Danger,
                );
            }
            ui.add_space(8.0);
            theme::card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                // The footer uses a bottom-up layout, so force the card's
                // own contents back to top-down (otherwise "Hôm nay" would
                // render at the bottom of the card).
                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                    // Audit M5/H4: the card used to hold the title, a
                    // progress bar, the reset line, the engine status,
                    // the scenario count and the next run — taller than
                    // the footer reserve, so the 5th nav item hid below
                    // the sidebar fold at 900x600. One line now; the
                    // status and next run live on the Dashboard, and
                    // the sent-today count lives here only.
                    ui.label(theme::semibold("Hôm nay", 14.0));
                    ui.label(
                        RichText::new(format!("Đã gửi hôm nay: {} / 300", self.sent_today)).small(),
                    );
                });
            });
        });
    }

    fn show_onboarding(&mut self, ui: &mut egui::Ui) {
        // Center the card vertically, and scroll when it does not
        // fit: the token path (comparison + ToS warning + form) is
        // taller than a 700 px window, and a fixed spacer estimate
        // cannot cover every UI scale. The ScrollArea only scrolls
        // when the content overflows, so the webhook path looks
        // exactly as before.
        let est = if self.onboarding_mode == SendMode::Webhook {
            540.0
        } else {
            640.0
        };
        let top = ((ui.available_height() - est) / 2.0).max(8.0);
        ui.add_space(top);
        egui::ScrollArea::vertical()
            .id_salt("scroll_onboarding")
            .max_height((ui.available_height() - 8.0).max(140.0))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    theme::card_frame().show(ui, |ui| {
                        ui.set_max_width(620.0);
                        ui.heading("Chào mừng bạn đến với Nicord");
                        theme::muted(ui, "Gửi tin nhắn Discord tự động, theo lịch của bạn");
                        ui.add_space(6.0);
                        // Step indicator: both steps live on this one screen
                        // (pick a mode, then connect below) — the indicator
                        // describes the flow, not a wizard page.
                        ui.horizontal(|ui| {
                            ui.label(theme::semibold("1 · Chọn cách gửi", 13.0));
                            ui.label(RichText::new("->").color(theme::palette().text_muted));
                            ui.label(
                                RichText::new("2 · Kết nối")
                                    .size(13.0)
                                    .color(theme::palette().text_muted),
                            );
                        });
                        ui.add_space(10.0);
                        theme::section_title(ui, "Chọn cách gửi");
                        // Mode toggle as selectable labels, NOT radio_value:
                        // the labels are a larger click target with a
                        // clear selected state, and the GUI session
                        // verified the toggle works on the first click
                        // at the painted position. (An earlier
                        // radio_value version was replaced during QA:
                        // its small targets were repeatedly missed in
                        // GUI testing. No egui bug is claimed — the
                        // misses traced to imprecise click coordinates
                        // in the test harness, and the checkbox in this
                        // same card was verified working.)
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(
                                    self.onboarding_mode == SendMode::Webhook,
                                    "Webhook",
                                )
                                .clicked()
                            {
                                self.onboarding_mode = SendMode::Webhook;
                            }
                            theme::badge(ui, "Khuyến nghị", theme::BadgeKind::Success);
                            ui.add_space(16.0);
                            if ui
                                .selectable_label(
                                    self.onboarding_mode == SendMode::UserToken,
                                    "Tài khoản Discord",
                                )
                                .clicked()
                            {
                                self.onboarding_mode = SendMode::UserToken;
                            }
                        });
                        ui.add_space(4.0);
                        // Mode comparison: the trade-off in plain language,
                        // so the choice is informed. Labels only.
                        ui.columns(2, |cols| {
                            cols[0].vertical(|ui| {
                                theme::muted(ui, "• Cách chính thức của Discord");
                                theme::muted(ui, "• Không lo bị khóa vì self-bot");
                                theme::muted(ui, "• Chỉ gửi tin nhắn, không gửi lệnh");
                            });
                            cols[1].vertical(|ui| {
                                theme::muted(ui, "• Gửi như chính bạn, kèm lệnh Discord");
                                theme::muted(ui, "• Cần token tài khoản");
                                theme::muted(
                                    ui,
                                    "• Có nguy cơ khóa vĩnh viễn (xem cảnh báo bên dưới)",
                                );
                            });
                        });
                        ui.add_space(10.0);
                        if self.onboarding_mode == SendMode::Webhook {
                            self.show_onboarding_webhook(ui);
                        } else {
                            self.show_onboarding_token(ui);
                        }
                        ui.add_space(10.0);
                        if theme::ghost_button(ui, "Để sau -> Tổng quan").clicked() {
                            self.config.tos_accepted = self.tos_checked;
                            self.save_config_or_report();
                            // F-GUI-1: the health card was computed at startup
                            // (before this choice); refresh so Dashboard does
                            // not show stale issues for the other mode.
                            self.refresh_health();
                            self.screen = Screen::Dashboard;
                        }
                    });
                });
            });
    }

    /// Onboarding — Webhook path (official, recommended). The URL is
    /// the credential: it is validated, checked against Discord, then
    /// stored encrypted. It is never shown in full.
    fn show_onboarding_webhook(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Webhook là cách chính thức của Discord để gửi tin nhắn tự động \
             tới 1 kênh. Tạo webhook trong Cài đặt kênh -> Tích hợp -> Webhook, \
             rồi dán URL vào đây. URL webhook là mật khẩu — đừng chia sẻ. \
             Webhook chỉ gửi tin nhắn, không gửi được lệnh.",
        );
        ui.add_space(8.0);
        if !self.config.webhook_id.is_empty() {
            ui.label(format!(
                "Webhook đã lưu: {} (ID {})",
                self.config.webhook_display_name(),
                self.config.webhook_id
            ));
        }
        ui.add_space(4.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.webhook_url_input)
                .password(true)
                .hint_text("dán webhook URL vào đây"),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if theme::ghost_button(ui, "Kiểm tra webhook").clicked() {
                let url = self.webhook_url_input.clone();
                self.check_webhook(url);
            }
            if theme::primary_button(ui, "Lưu webhook").clicked() {
                let input = self.webhook_url_input.trim().to_string();
                if input.is_empty() {
                    self.set_status("Webhook URL đang trống.");
                } else {
                    // Set the mode before saving so the helper's
                    // save_config persists it; restore on failure.
                    let prev_mode = self.config.send_mode;
                    self.config.send_mode = SendMode::Webhook;
                    if self.save_pasted_webhook() {
                        // F-GUI-1: refresh so the health card
                        // reflects webhook mode, not the
                        // startup-time token-mode warning.
                        self.refresh_health();
                        self.screen = Screen::Dashboard;
                    } else {
                        self.config.send_mode = prev_mode;
                    }
                }
            }
        });
        let check_msg = self
            .webhook_check_status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        if !check_msg.is_empty() {
            ui.add_space(4.0);
            ui.label(check_msg);
        }
    }

    /// Onboarding — user-token (self-bot) path. Kept verbatim, including
    /// the ToS warning: this mode carries a ban risk.
    fn show_onboarding_token(&mut self, ui: &mut egui::Ui) {
        // Red ToS warning (kept verbatim, now in a red-bordered card).
        theme::danger_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("CẢNH BÁO — ĐỌC TRƯỚC")
                    .color(theme::palette().danger)
                    .text_style(egui::TextStyle::Name("SectionTitle".into())),
            );
            ui.label(
                "Tự động hóa tài khoản Discord thường (self-bot) bị cấm bởi \
                 Điều khoản Dịch vụ của Discord và có thể dẫn tới KHÓA VĨNH VIỄN \
                 tài khoản. Nicord không đảm bảo bạn sẽ không bao giờ bị khóa. \
                 Hãy dùng tài khoản PHỤ, không bao giờ dùng tài khoản chính.",
            );
        });
        ui.add_space(10.0);
        ui.checkbox(
            &mut self.tos_checked,
            "Tôi hiểu rủi ro và tự chịu trách nhiệm cho tài khoản của mình.",
        );
        ui.add_space(10.0);
        theme::section_title(ui, "Bước 1 — Token Discord của bạn");
        ui.label("Dán một lần, lưu mã hóa trên máy.");
        ui.label("Tự lấy từ Discord như token dành cho nhà phát triển. Không bao giờ chia sẻ với bất kỳ ai — kể cả hỗ trợ của Nicord.");
        if !self.config.token_last4.is_empty() {
            // token_last4 holds ONLY the last 4 chars (never the full token);
            // mask_token shows at most those 4, so even an old config that
            // still contains a full token can never leak it on screen.
            ui.label(format!(
                "Token đã lưu: {}",
                mask_token(&self.config.token_last4)
            ));
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.token_input)
                    .password(true)
                    .hint_text("dán token Discord vào đây"),
            );
            if theme::primary_button(ui, "Lưu token").clicked() {
                if self.token_input.trim().is_empty() {
                    self.set_status("Token đang trống.");
                } else {
                    match store_secret(ENTRY_ACCOUNT_TOKEN, self.token_input.trim()) {
                        Ok(enc) => {
                            // SECURITY: store ONLY the last 4 chars for display.
                            // The full token must never be written to config.json
                            // in plaintext (Spec §9).
                            let tok = self.token_input.trim();
                            self.config.token_last4 = tok
                                .chars()
                                .rev()
                                .take(4)
                                .collect::<Vec<_>>()
                                .into_iter()
                                .rev()
                                .collect();
                            self.config.encrypted_token = enc;
                            self.config.tos_accepted = self.tos_checked;
                            self.config.send_mode = SendMode::UserToken;
                            if let Err(e) = save_config(&self.config) {
                                self.set_status(&format!("Không lưu được cấu hình: {e}"));
                            } else {
                                self.token_input.clear();
                                // F-GUI-1: same staleness as the webhook
                                // path — refresh before showing Dashboard.
                                self.refresh_health();
                                self.screen = Screen::Dashboard;
                                self.set_status_with_kind(
                                    "Đã lưu token (mã hóa, chỉ trên máy này).",
                                    crate::theme::BannerKind::Success,
                                );
                            }
                        }
                        Err(e) => self.set_status(&format!("Không mã hóa được token: {e}")),
                    }
                }
            }
        });
    }

    /// Destination card (QoL Q2/Q4): one card for the active
    /// destination — health + last check (webhook mode), last send,
    /// persisted failures today, and the next scheduled run.
    fn show_destination_card(
        &mut self,
        ui: &mut egui::Ui,
        next_text: &str,
        next_runs: &std::collections::HashMap<String, chrono::DateTime<chrono::Local>>,
    ) {
        let is_webhook = self.config.send_mode == SendMode::Webhook;
        let failed_today = self.failed_today;
        let last_send = self
            .last_send_time_cache
            .clone()
            .unwrap_or_else(|| "Chưa gửi lần nào".to_string());
        if self.engine.is_globally_paused() {
            theme::card(ui, |ui| {
                ui.label(
                    RichText::new(
                        "Discord yêu cầu chờ toàn cục (429) — mọi đích đến đang tạm chờ, sẽ tự tiếp tục.",
                    )
                    .color(theme::palette().danger),
                );
            });
            ui.add_space(8.0);
        }
        let dests = if is_webhook {
            self.cached_destinations()
        } else {
            Vec::new()
        };
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "dash.destination"));
            if is_webhook {
                if dests.is_empty() {
                    theme::muted(
                        ui,
                        "Chưa có đích đến nào — thêm một webhook trong Đích đến.",
                    );
                }
                for dest in &dests {
                    let sent = self.sent_by_dest_cache.get(&dest.id).copied().unwrap_or(0);
                    let state_color = if !dest.enabled {
                        theme::palette().text_secondary
                    } else if dest.failure_state.is_paused() {
                        theme::palette().danger
                    } else {
                        theme::palette().success
                    };
                    let state_text = if !dest.enabled {
                        "Đã tắt"
                    } else {
                        dest.failure_state.label()
                    };
                    ui.horizontal(|ui| {
                        ui.label(theme::semibold(&dest.display_name(), 15.0));
                        ui.label(RichText::new(state_text).color(state_color));
                        theme::muted(ui, &format!("đã gửi hôm nay: {sent}"));
                    });
                    // Next run for this destination (Q7), with the
                    // scenario's timezone shown.
                    let next_for_dest = self.scenarios.lock().map(|l| {
                        l.iter()
                            .filter(|s| {
                                s.enabled && s.destination_ids.iter().any(|id| id == &dest.id)
                            })
                            .filter_map(|s| next_runs.get(&s.id).map(|t| (*t, s.timezone.clone())))
                            .min_by_key(|(t, _)| *t)
                    });
                    if let Ok(Some((t, tz))) = next_for_dest {
                        theme::muted(
                            ui,
                            &format!("Lịch tới: {} ({})", t.format("%d/%m %H:%M"), tz),
                        );
                    }
                    if dest.failure_state.is_paused() && !dest.last_error.is_empty() {
                        theme::muted(ui, &format!("Lỗi: {}", dest.last_error));
                    }
                }
            } else {
                ui.label(format!(
                    "Tài khoản: {}",
                    mask_token(&self.config.token_last4)
                ));
            }
            theme::muted(ui, &format!("Gửi gần nhất: {last_send}"));
            theme::muted(ui, &format!("Thất bại hôm nay: {failed_today}"));
            theme::muted(ui, &format!("Lịch tới: {next_text}"));
        });
    }

    fn show_dashboard(&mut self, ui: &mut egui::Ui) {
        let next_runs = self.cached_next_runs();
        // Dashboard figures, computed once up front: the engine
        // card, the metric row, and the export action all read
        // these. (count_status_today is one indexed scan.)
        let count = self.scenarios.lock().map(|l| l.len()).unwrap_or(0);
        let running = self
            .engine
            .running
            .load(std::sync::atomic::Ordering::SeqCst);
        // `.ok().flatten()` drops the lock guard (and the
        // poison-error carrier) immediately: holding the `Result`
        // would keep `self.scenarios` borrowed until the end of
        // this function and block later `&mut self` calls.
        // Next run across ENABLED scenarios only (a disabled
        // scenario never fires, so its time must not show here),
        // with the scenario's timezone labelled — the time alone
        // misled the audit into reading a UTC render as a wrong
        // time (the value was correct; the zone was unstated).
        let next_text = self
            .scenarios
            .lock()
            .map(|l| {
                l.iter()
                    .filter(|s| s.enabled)
                    .filter_map(|s| {
                        next_runs
                            .get(&s.id)
                            .copied()
                            .map(|t| (t, s.timezone.clone()))
                    })
                    .min_by_key(|(t, _)| *t)
            })
            .ok()
            .flatten()
            .map(|(t, tz)| format!("{} ({})", t.format("%d/%m %H:%M"), tz))
            .unwrap_or_else(|| "—".to_string());
        // Success rate uses persisted counts for both sides: sent
        // today AND failed today come from the log, so restarting the
        // app cannot reset the rate to 100%. (The session-only
        // failure counter still exists on the engine for live
        // status; the "Deleted" card below is honestly labeled
        // session-only.)
        let failed = self.failed_today;
        let deleted = self.engine.deleted_count();
        let total = self.sent_today + failed;
        let success_pct = if total == 0 {
            None
        } else {
            Some(self.sent_today as f64 * 100.0 / total as f64)
        };
        let elapsed_min = self.engine.started_at.elapsed().as_secs_f64() / 60.0;
        let rate_per_min = if elapsed_min > 0.0 {
            self.sent_today as f64 / elapsed_min
        } else {
            0.0
        };
        // F-GUI-4 + A56-PR14-05: show whichever engine pause
        // (3-error or global 429) has longer left, with countdown,
        // instead of a misleading "Running".
        let engine_status = if let Some(left) = self.engine_pause_label() {
            format!("Tạm dừng ({left})")
        } else if running {
            "Đang chạy".to_string()
        } else {
            "Đã dừng".to_string()
        };

        // Send mode + destination, so the user always knows how sends go out.
        let mode_text = match self.config.send_mode {
            SendMode::Webhook => format!(
                "Chế độ: Webhook — {} (ID {})",
                self.config.webhook_display_name(),
                self.config.webhook_id
            ),
            SendMode::UserToken => format!(
                "Chế độ: Tài khoản — {}",
                mask_token(&self.config.token_last4)
            ),
        };

        // SECTION 1 — Engine control, first on the Dashboard:
        // status, start/stop, and how sends go out. (Redesign: the
        // old "Hành động" card sat fourth, below the fold.)
        theme::card(ui, |ui| {
            theme::section_header(
                ui,
                "Điều khiển gửi tin",
                "Trạng thái hệ thống gửi tin và cách tin nhắn được gửi đi.",
            );
            ui.horizontal(|ui| {
                let kind = if self.engine_pause_label().is_some() {
                    theme::BadgeKind::Warning
                } else if running {
                    theme::BadgeKind::Success
                } else {
                    theme::BadgeKind::Muted
                };
                // Phase-2: status_chip có nền tint màu rõ hơn badge viền
                theme::status_chip(ui, &engine_status, kind);
                ui.label(
                    RichText::new(&mode_text)
                        .small()
                        .color(theme::palette().text_secondary),
                );
            });
            ui.add_space(6.0);
            // Wrapped, NOT plain horizontal: a vertical-only
            // ScrollArea follows its content's width (egui
            // auto_shrink), so one row wider than the viewport
            // widens the whole Dashboard — the metric columns
            // below then divide the widened width and the 4th
            // card slides off-screen (verified by debug probe:
            // content min_rect reached x=1233 on a 1100 px
            // window). The test-send label carries up to 24
            // chars of scenario name, so this row must wrap.
            ui.horizontal_wrapped(|ui| {
                if theme::primary_button(ui, "Chạy").clicked() {
                    self.start_engine();
                }
                if ui.button("Dừng").clicked() {
                    self.engine.stop_all();
                    self.set_status_with_kind("Đã dừng.", crate::theme::BannerKind::Info);
                }
                let test_label = match self.test_send_target() {
                    Some(s) => {
                        let name: String = s.name.chars().take(24).collect();
                        format!("Gửi thử '{name}' (gửi tin nhắn THẬT)")
                    }
                    None => "Gửi thử (gửi tin nhắn THẬT)".to_string(),
                };
                if ui.button(test_label).clicked() {
                    self.test_send();
                }
                if ui.button("Thu nhỏ (vẫn chạy nền)").clicked() {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                if ui.button("Export thống kê (.json)").clicked() {
                    let stats = serde_json::json!({
                        "sent_today": self.sent_today,
                        "failed_this_session": failed,
                        "deleted_this_session": deleted,
                        "success_rate_pct": success_pct,
                        "sends_per_min": rate_per_min,
                        "uptime_secs": self.engine.started_at.elapsed().as_secs(),
                        "generated_at_utc": chrono::Utc::now().to_rfc3339(),
                    });
                    let path = config_dir().join(format!(
                        "nicord-stats-{}.json",
                        chrono::Utc::now().format("%Y%m%d-%H%M%S")
                    ));
                    let result = serde_json::to_string_pretty(&stats)
                        .map_err(|e| e.to_string())
                        .and_then(|j| std::fs::write(&path, j).map_err(|e| e.to_string()));
                    match result {
                        Ok(()) => {
                            restrict_permissions(&path);
                            self.set_status_with_kind(
                                &format!("Đã xuất thống kê ra {}", path.display()),
                                crate::theme::BannerKind::Success,
                            )
                        }
                        Err(e) => self.set_status_with_kind(
                            &format!("Xuất thất bại: {e}"),
                            crate::theme::BannerKind::Danger,
                        ),
                    }
                }
            });
            ui.add_space(6.0);
            #[cfg(target_os = "windows")]
            let tray_note = if self.config.tray_enabled {
                "Đóng cửa sổ sẽ ẩn Nicord xuống khay — vẫn chạy nền."
            } else {
                "Lưu ý: bật “Khay hệ thống” trong Cài đặt để ẩn Nicord xuống khay khi đóng."
            };
            #[cfg(not(target_os = "windows"))]
            let tray_note = "Không có khay hệ thống — để cửa sổ mở, đóng cửa sổ sẽ dừng việc chạy.";
            theme::muted(ui, tray_note);
            theme::divider(ui);
            ui.add_space(6.0);
            theme::kv_row(ui, "Lần chạy tới", &next_text);
            if running {
                let up = self.engine.started_at.elapsed();
                let up_text = if up.as_secs() >= 3600 {
                    format!(
                        "{} giờ {} phút",
                        up.as_secs() / 3600,
                        (up.as_secs() % 3600) / 60
                    )
                } else if up.as_secs() >= 60 {
                    format!("{} phút", up.as_secs() / 60)
                } else {
                    format!("{} giây", up.as_secs())
                };
                theme::kv_row(ui, "Đang chạy được", &up_text);
            }
        });
        ui.add_space(12.0);
        // M2: a failed last-run save is surfaced live — the
        // engine remembers the last persistence error, and it
        // joins the startup issues in this card until a save
        // succeeds. (Startup issues refresh only on events;
        // this one must appear within a frame of the failure.)
        let persist_issue = self.engine.last_persist_error().map(|e| {
            crate::health::HealthIssue {
                severity: crate::health::Severity::Warning,
                message: format!(
                    "Không lưu được trạng thái gửi ({e}) — nếu app tắt đột ngột, một lịch có thể gửi lặp lại. Kiểm tra ổ đĩa và quyền ghi."
                ),
                target: None,
            }
        });
        // Startup health report (Q15): shown until dismissed.
        if !self.health_dismissed && (!self.health_issues.is_empty() || persist_issue.is_some()) {
            let mut jump_to: Option<Screen> = None;
            let mut dismiss = false;
            let mut recheck = false;
            theme::card(ui, |ui| {
                theme::section_title(ui, "Tình trạng khởi động");
                for issue in self.health_issues.iter().chain(persist_issue.iter()) {
                    let (label, kind) = match issue.severity {
                        crate::health::Severity::Error => ("Lỗi", theme::BadgeKind::Danger),
                        crate::health::Severity::Warning => ("Chú ý", theme::BadgeKind::Warning),
                        crate::health::Severity::Info => ("Gợi ý", theme::BadgeKind::Info),
                    };
                    // Badge + message on one row (the message wraps
                    // at the remaining width), the jump button on
                    // its own row below: badge + message + button in
                    // one horizontal overflowed the viewport and —
                    // via the ScrollArea content-width feedback
                    // loop — pushed the metric cards off-screen
                    // (verified by debug probe).
                    ui.horizontal(|ui| {
                        theme::badge(ui, label, kind);
                        ui.add(egui::Label::new(&issue.message).wrap());
                    });
                    if let Some(target) = issue.target {
                        let (screen, text) = match target {
                            crate::health::HealthTarget::Destinations => {
                                (Screen::Destinations, "Đi tới Đích đến")
                            }
                            crate::health::HealthTarget::Builder => {
                                (Screen::Builder, "Đi tới Soạn kịch bản")
                            }
                            crate::health::HealthTarget::Settings => {
                                (Screen::Settings, "Đi tới Cài đặt")
                            }
                        };
                        ui.horizontal(|ui| {
                            ui.add_space(52.0);
                            if theme::ghost_button(ui, text).clicked() {
                                jump_to = Some(screen);
                            }
                        });
                    }
                }
                ui.horizontal(|ui| {
                    if theme::ghost_button(ui, "Đã hiểu").clicked() {
                        dismiss = true;
                    }
                    if theme::ghost_button(ui, "Kiểm tra lại").clicked() {
                        recheck = true;
                    }
                });
            });
            ui.add_space(12.0);
            if dismiss {
                self.health_dismissed = true;
            }
            if recheck {
                self.refresh_health();
            }
            if let Some(screen) = jump_to {
                self.screen = screen;
            }
        }
        // SECTION 3 — Key metrics: the numbers that answer "how is
        // today going". (Audit H4 giữ nguyên: KHÔNG có card "Đã gửi
        // hôm nay" ở đây — số đó chỉ sống ở sidebar. Phase-3 review
        // fix cubic P2: card 1 là "Thất bại hôm nay" như bản gốc
        // trước Phase 2, không có progress bar — xem comment trong
        // cột dưới.)
        let enabled_count = self
            .scenarios
            .lock()
            .map(|l| l.iter().filter(|s| s.enabled).count())
            .unwrap_or(0);
        ui.columns(3, |cols| {
            // Phase-3: mỗi metric một màu đúng ngữ nghĩa (review
            // cubic P3) — không dùng chung ngưỡng 90% warning.
            // Card "Thất bại" không có progress bar: tỉ lệ thất bại
            // cao là XẤU, không có màu "tốt" để tô — để trống.
            theme::metric_card_with_progress(
                &mut cols[0],
                "Thất bại hôm nay",
                &failed.to_string(),
                "từ lịch sử gửi",
                None,
                theme::ProgressColor::Accent,
            );
            theme::metric_card_with_progress(
                &mut cols[1],
                "Tỉ lệ thành công",
                &success_pct
                    .map(|p| format!("{p:.0}%"))
                    .unwrap_or_else(|| "—".to_string()),
                "đã gửi / tổng số lần gửi",
                success_pct.map(|p| (p / 100.0) as f32),
                theme::ProgressColor::Success,
            );
            theme::metric_card_with_progress(
                &mut cols[2],
                "Kịch bản đang bật",
                &format!("{enabled_count} / {count}"),
                "kịch bản",
                if count > 0 {
                    Some(enabled_count as f32 / count as f32)
                } else {
                    None
                },
                theme::ProgressColor::Accent,
            );
        });
        ui.add_space(4.0);
        theme::muted(
            ui,
            &format!("Tốc độ gửi {rate_per_min:.1}/phút • Đã xóa {deleted} (phiên này)"),
        );
        ui.add_space(12.0);
        // Destination card (QoL Q2/Q4): health, last check, last send,
        // and persisted failure count for the active destination.
        self.show_destination_card(ui, &next_text, &next_runs);
        ui.add_space(12.0);
        ui.add_space(12.0);
        // Upcoming-sends timeline (Group 1): the next 20 runs
        // across enabled scenarios, with blocked-run warnings.
        self.refresh_timeline();
        let timeline = self.timeline_cache.clone();
        let mut jump_to: Option<String> = None;
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "dash.timeline"));
            if timeline.is_empty() {
                theme::muted(
                    ui,
                    "Không có lịch gửi nào trong 7 ngày tới — bật một kịch bản để xem tại đây.",
                );
            } else {
                for run in &timeline {
                    ui.horizontal(|ui| {
                        ui.label(run.at.format("%d/%m %H:%M").to_string());
                        ui.label(&run.scenario_name);
                        if !run.destination_name.is_empty() {
                            theme::muted(ui, &format!("tới {}", run.destination_name));
                        }
                        if let Some(reason) = &run.blocked {
                            ui.label(
                                RichText::new(format!("sẽ bỏ qua: {reason}"))
                                    .color(theme::palette().warning)
                                    .small(),
                            );
                        }
                        if ui
                            .small_button(t(self.lang(), "dash.timeline_edit"))
                            .clicked()
                        {
                            jump_to = Some(run.scenario_id.clone());
                        }
                    });
                }
                ui.label(
                    RichText::new("Dự đoán từ lịch và cài đặt hiện tại.")
                        .small()
                        .color(theme::palette().text_muted),
                )
                .on_hover_text(
                    "Giới hạn ngày chỉ tính cho hôm nay, cooldown 429 và giờ ngủ đêm không được tính.",
                );
            }
        });
        if let Some(id) = jump_to {
            if let Ok(list) = self.scenarios.lock() {
                if let Some(i) = list.iter().position(|s| s.id == id) {
                    self.selected = Some(i);
                    self.screen = Screen::Builder;
                }
            }
        }
        ui.add_space(12.0);
        // SECTION 5 — Recent activity: the 5 newest log rows, from
        // the 30 s activity cache. Same data as Logs, newest first;
        // details stay secret-scrubbed exactly like the Logs screen.
        self.refresh_activity();
        let activity = self.activity_cache.clone();
        theme::card(ui, |ui| {
            theme::section_header(
                ui,
                "Hoạt động gần đây",
                "5 lần gửi mới nhất. Xem đầy đủ trong Lịch sử.",
            );
            if activity.is_empty() {
                theme::empty_state_with_action(
                    ui,
                    "Chưa có hoạt động nào",
                    "Lịch sử gửi sẽ hiện ở đây sau lần gửi đầu tiên.",
                    "Bật engine và chạy lần đầu để thấy kết quả tại đây.",
                );
            } else {
                for row in &activity {
                    ui.horizontal(|ui| {
                        let kind = match row.status.as_str() {
                            "sent" | "edited" => theme::BadgeKind::Success,
                            "failed" => theme::BadgeKind::Danger,
                            "deleted" => theme::BadgeKind::Muted,
                            _ => theme::BadgeKind::Muted,
                        };
                        theme::status_chip(ui, log_status_label(&row.status), kind);
                        ui.label(
                            RichText::new(&row.created_at)
                                .small()
                                .color(theme::palette().text_muted),
                        );
                        ui.label(&row.scenario_name);
                        theme::muted(ui, &scrub_secrets(&row.detail));
                    });
                }
            }
            ui.add_space(4.0);
            if theme::ghost_button(ui, "Xem tất cả trong Lịch sử").clicked() {
                self.screen = Screen::Logs;
            }
        });
        ui.add_space(12.0);
        // Scenario list.
        theme::card(ui, |ui| {
            theme::section_title(ui, "Kịch bản");
            let rows: Vec<(usize, String, bool, String, String)> = self
                .scenarios
                .lock()
                .map(|l| {
                    l.iter()
                        .enumerate()
                        .map(|(i, s)| {
                            let next = next_runs
                                .get(&s.id)
                                .map(|t| {
                                    format!("tới {} ({})", t.format("%Y-%m-%d %H:%M"), s.timezone)
                                })
                                .unwrap_or_default();
                            (
                                i,
                                s.name.clone(),
                                s.enabled,
                                s.schedule.as_ref().map(|sc| sc.label()).unwrap_or_default(),
                                next,
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            if rows.is_empty() {
                theme::empty_state_with_action(
                    ui,
                    "Chưa có kịch bản nào",
                    "Tạo kịch bản đầu tiên để bắt đầu gửi tin tự động.",
                    "Bấm vào \"Kịch bản\" trên thanh bên để tạo mới.",
                );
                ui.add_space(4.0);
                if theme::primary_button(ui, "Tạo kịch bản").clicked() {
                    self.screen = Screen::Builder;
                }
            } else {
                let mut edit: Option<usize> = None;
                for (i, name, enabled, schedule, next) in &rows {
                    ui.horizontal(|ui| {
                        // Phase-2: status_chip có nền tint màu
                        theme::status_chip(
                            ui,
                            if *enabled {
                                "Đang bật"
                            } else {
                                "Đang tắt"
                            },
                            if *enabled {
                                theme::BadgeKind::Success
                            } else {
                                theme::BadgeKind::Muted
                            },
                        );
                        ui.label(theme::semibold(name, 15.0));
                        ui.label(
                            RichText::new(format!("{schedule}  {next}"))
                                .small()
                                .color(theme::palette().text_muted),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::ghost_button(ui, "Sửa").clicked() {
                                edit = Some(*i);
                            }
                        });
                    });
                    ui.separator();
                }
                if let Some(i) = edit {
                    self.selected = Some(i);
                    self.screen = Screen::Builder;
                }
            }
        });
        ui.add_space(12.0);
        // 7-day sent/failed chart (Group 1).
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "dash.week_chart"));
            self.show_week_chart(ui);
        });
    }

    fn show_builder(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Thêm bước, bấm vào bước để sửa chi tiết. Kiểm tra hợp lệ chỉ kiểm tra, không gửi.",
        );
        ui.add_space(12.0);
        // Responsive two columns: scenario list | editor. The old
        // `ui.columns(2, …)` split the width 50/50 with only the
        // default thin gutter, so the two cards sat pressed against
        // the centre line while the mostly-empty list took as much
        // room as the dense editor. The list now takes ~35% of the
        // content width, clamped to 240–320 px, the editor takes
        // the rest, and a clear 14 px gutter separates them. The
        // rects are allocated explicitly instead of a horizontal
        // flow, so the gutter is exact — a horizontal flow would
        // add its own item spacing on top of it. (egui
        // `allocate_new_ui` advances the parent cursor to just
        // below the rect, so no extra spacing call is needed.)
        let gap = 14.0;
        let area = ui.available_rect_before_wrap();
        let mut list_w = (area.width() * 0.35).clamp(240.0, 320.0);
        // Safety net for windows shrunk far below the tested sizes:
        // never let the editor drop under 200 px — shrink the list
        // instead of clipping the editor past the right edge.
        if area.width() - list_w - gap < 200.0 {
            list_w = (area.width() - gap - 200.0).max(160.0);
        }
        let editor_w = (area.width() - list_w - gap).max(200.0);
        let list_rect = egui::Rect::from_min_size(area.min, egui::vec2(list_w, area.height()));
        let editor_rect = egui::Rect::from_min_size(
            egui::pos2(area.min.x + list_w + gap, area.min.y),
            egui::vec2(editor_w, area.height()),
        );
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(list_rect), |ui| {
            // Distinct id_salts: two ScrollAreas in one frame must not
            // share an auto ID (egui debug-clash warnings + shared scroll
            // state).
            egui::ScrollArea::vertical()
                .id_salt("builder_list")
                .show(ui, |ui| {
                    self.show_builder_list(ui);
                });
        });
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(editor_rect), |ui| {
            let selected = self.selected;
            match selected {
                Some(i) => {
                    // Height reserved for the pinned action bar, so
                    // the editor ScrollArea stops above it. The bar
                    // is ONE row now (audit H1/M8: validate + an
                    // "add step" menu; import/export moved to the
                    // Messages tab's File menu), so 72 px covers it
                    // with margin. Too small and the bar slides past
                    // the window bottom at 900x600.
                    let action_h = 72.0;
                    let avail = ui.available_height();
                    egui::ScrollArea::vertical()
                        .id_salt("builder_editor")
                        .max_height((avail - action_h).max(140.0))
                        .show(ui, |ui| {
                            // Inset: the scroll bar overlays the
                            // content's right edge, so full-width
                            // cards hid their border and the last
                            // glyphs of wrapped lines under it
                            // (verified by screenshot).
                            ui.set_max_width((ui.available_width() - 14.0).max(200.0));
                            self.show_builder_editor(ui, i);
                        });
                    ui.add_space(8.0);
                    self.show_builder_actions(ui, i);
                }
                None => {
                    theme::card(ui, |ui| {
                        theme::section_title(ui, t(self.lang(), "builder.editor"));
                        theme::muted(
                            ui,
                            "Chọn một kịch bản bên trái để sửa, hoặc tạo mới trong danh sách.",
                        );
                    });
                }
            }
        });
    }

    /// Left column of the Builder: the scenario list.
    fn show_builder_list(&mut self, ui: &mut egui::Ui) {
        theme::card(ui, |ui| {
            // Always stacked (field above the button): a one-row
            // field + button needs the field width computed from
            // the button's width, and the fixed reserve for it
            // (132 px) was already too small at 1100x700 (button
            // 130 px + 12 px spacing = 142 px), overflowing the
            // card by ~15 px and eating the gutter. A
            // right-to-left layout was tried instead and made it
            // worse: inside this ScrollArea the RTL row is
            // vertically centered and pushes the rest of the list
            // below the fold (egui 0.31 placer quirk with a
            // full-height available rect). Stacked, the row fits
            // at any width or UI scale, and the list column has
            // empty space below anyway.
            ui.add(
                egui::TextEdit::singleline(&mut self.new_scenario_name)
                    .hint_text("Tên kịch bản mới")
                    .desired_width(ui.available_width()),
            );
            ui.add_space(4.0);
            if theme::primary_button(ui, "+ Kịch bản mới").clicked() {
                self.create_scenario();
            }
            ui.add_space(8.0);
            // Search + bulk actions. Labels are resolved before the
            // row: the search field holds a &mut borrow of the query
            // while the row is built, so no `self` calls inside.
            let search_hint = t(self.lang(), "builder.search_hint");
            let enable_all_label = t(self.lang(), "builder.enable_all");
            let disable_all_label = t(self.lang(), "builder.disable_all");
            let mut bulk_enable = false;
            let mut bulk_disable = false;
            // F-GUI-2: the search field and the two bulk buttons used
            // to share one row with a fixed 170 px reserve, which the
            // buttons overflow at the default window width (the second
            // button slid under the editor panel). Two rows: the field
            // takes the full width, the buttons sit below it — robust
            // at any width, language, or UI scale.
            ui.add(
                egui::TextEdit::singleline(&mut self.builder_search)
                    .hint_text(search_hint)
                    .desired_width(ui.available_width()),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button(enable_all_label).clicked() {
                    bulk_enable = true;
                }
                if ui.button(disable_all_label).clicked() {
                    bulk_disable = true;
                }
            });
            ui.add_space(8.0);
            theme::section_title(ui, "Kịch bản của bạn");
            let mut selected = self.selected;
            let mut to_delete: Option<usize> = None;
            let mut to_toggle: Option<usize> = None;
            let mut to_clone: Option<usize> = None;
            // Delete confirmation (Group 1): deleting a scenario
            // used to happen on one click with no way back. The
            // first click now arms the confirm state (keyed by
            // scenario id, stable across list changes); the second
            // click deletes. Read once, before the list borrow.
            let mut to_arm_delete: Option<String> = None;
            let mut cancel_delete = false;
            let pending_del = self.pending_delete_scenario.clone();
            // Indices matching the search query, in list order. Bulk
            // actions apply to exactly these (what you see is what
            // you act on); indices stay valid because the list is
            // only mutated after this scope.
            let query = self.builder_search.clone();
            let mut visible: Vec<usize> = Vec::new();
            let total: usize;
            {
                let list = self.scenarios.lock().unwrap();
                total = list.len();
                if list.is_empty() {
                    theme::muted(ui, "Chưa có kịch bản nào — tạo kịch bản đầu tiên ở trên.");
                }
                for (i, s) in list.iter().enumerate() {
                    if scenario_matches_query(s, &query) {
                        visible.push(i);
                    }
                }
                if total > 0 && visible.is_empty() {
                    theme::muted(ui, "Không có kịch bản nào khớp với tìm kiếm.");
                }
                for &i in &visible {
                    let s = &list[i];
                    // Two rows: the name alone on the first row, the
                    // actions below it. Name + right-aligned actions
                    // in one row squeezed the name text at narrow
                    // windows (verified at 900 px: "Kich ban thu"
                    // rendered as "Kich ban"); a wrapping row did not
                    // help because the right-to-left action group
                    // reserves its width first.
                    if ui
                        .selectable_label(selected == Some(i), &s.name)
                        .on_hover_text(&s.name)
                        .clicked()
                    {
                        selected = Some(i);
                    }
                    // The delete control (arm → confirm/cancel) is
                    // shared by both row layouts below.
                    let mut delete_controls = |ui: &mut egui::Ui| {
                        // Delete is destructive: red text so it can
                        // never be confused with Enable at a glance,
                        // and two clicks so one stray tap cannot wipe
                        // a scenario (destinations already confirm
                        // the same way).
                        if pending_del.as_deref() == Some(s.id.as_str()) {
                            if theme::danger_button(ui, "Xóa thật?").clicked() {
                                to_delete = Some(i);
                            }
                            if ui.button("Hủy").clicked() {
                                cancel_delete = true;
                            }
                        } else if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Xóa").color(theme::palette().danger),
                                )
                                .fill(theme::palette().btn_bg),
                            )
                            .clicked()
                        {
                            to_arm_delete = Some(s.id.clone());
                        }
                    };
                    // Narrow list column: the three action buttons
                    // ("Nhân bản" + "Bật"/"Tắt" + "Xóa" ≈ 221 px)
                    // are wider than the ~210 px inside the card, so
                    // on one row they would widen the card past its
                    // column and eat the gutter to the editor — the
                    // same overflow the new-scenario row avoids by
                    // stacking. Below 225 px the delete control
                    // drops to a second row; wider columns keep the
                    // single row.
                    let narrow_actions = ui.available_width() < 225.0;
                    ui.horizontal(|ui| {
                        if ui.button("Nhân bản").clicked() {
                            to_clone = Some(i);
                        }
                        if ui.button(if s.enabled { "Tắt" } else { "Bật" }).clicked() {
                            to_toggle = Some(i);
                        }
                        if !narrow_actions {
                            delete_controls(ui);
                        }
                    });
                    if narrow_actions {
                        ui.horizontal(|ui| {
                            delete_controls(ui);
                        });
                    }
                    if !s.channel_id.is_empty() {
                        theme::muted(ui, &format!("kênh: {}", s.channel_id));
                    }
                    ui.separator();
                }
            }
            if !query.trim().is_empty() && total > 0 {
                theme::muted(
                    ui,
                    &format!("Hiển thị {} / {} kịch bản", visible.len(), total),
                );
            }
            self.selected = selected;
            if let Some(i) = to_toggle {
                let is_webhook = self.config.send_mode == SendMode::Webhook;
                let mut msg: Option<String> = None;
                // Follow-up/pr01-review, T-PR1-07: a re-enabled
                // `Once` must fire again — its old `done` intents
                // are cleared below, or the re-created due would
                // claim-fail and be silently skipped.
                let mut reenabled_once: Option<String> = None;
                if let Ok(mut list) = self.scenarios.lock() {
                    let was_enabled = list.get(i).map(|s| s.enabled).unwrap_or(false);
                    if was_enabled {
                        if let Some(s) = list.get_mut(i) {
                            s.enabled = false;
                        }
                    } else {
                        // Same validation as before, now shared with
                        // bulk enable (see `try_enable_scenario`).
                        msg = try_enable_scenario(&mut list, i, is_webhook);
                        if msg.is_none() {
                            reenabled_once = list
                                .get(i)
                                .filter(|s| matches!(s.schedule, Some(Schedule::Once { .. })))
                                .map(|s| s.id.clone());
                        }
                    }
                }
                self.save_scenarios_or_report();
                if let Some(id) = reenabled_once {
                    if let Err(e) = self.store.delete_send_intents_for_scenario(&id) {
                        tracing::warn!(
                            "could not clear send intents after re-enabling Once scenario {id}: {e}"
                        );
                    }
                }
                if let Some(m) = msg {
                    self.set_status(&m);
                }
            }
            if bulk_enable {
                // Enable every visible scenario, validating each one
                // in turn (a failure leaves that scenario disabled
                // and is reported; the rest still go through).
                let is_webhook = self.config.send_mode == SendMode::Webhook;
                let mut enabled = 0usize;
                let mut failed = 0usize;
                let mut first_err: Option<String> = None;
                // Follow-up/pr01-review, T-PR1-07: re-enabled
                // `Once` scenarios (see the single-toggle path).
                let mut reenabled_once: Vec<String> = Vec::new();
                if let Ok(mut list) = self.scenarios.lock() {
                    for &i in &visible {
                        if list.get(i).map(|s| s.enabled).unwrap_or(true) {
                            continue;
                        }
                        match try_enable_scenario(&mut list, i, is_webhook) {
                            None => {
                                enabled += 1;
                                if let Some(s) = list.get(i) {
                                    if matches!(s.schedule, Some(Schedule::Once { .. })) {
                                        reenabled_once.push(s.id.clone());
                                    }
                                }
                            }
                            Some(e) => {
                                failed += 1;
                                if first_err.is_none() {
                                    first_err = Some(e);
                                }
                            }
                        }
                    }
                }
                self.save_scenarios_or_report();
                for id in reenabled_once {
                    if let Err(e) = self.store.delete_send_intents_for_scenario(&id) {
                        tracing::warn!(
                            "could not clear send intents after re-enabling Once scenario {id}: {e}"
                        );
                    }
                }
                if failed == 0 {
                    self.set_status_with_kind(
                        &format!("Đã bật {enabled} kịch bản."),
                        crate::theme::BannerKind::Success,
                    );
                } else if let Some(e) = first_err {
                    self.set_status_with_kind(
                        &format!("Đã bật {enabled} kịch bản, {failed} không bật được: {e}"),
                        crate::theme::BannerKind::Warning,
                    );
                }
            }
            if bulk_disable {
                let mut disabled = 0usize;
                if let Ok(mut list) = self.scenarios.lock() {
                    for &i in &visible {
                        if let Some(s) = list.get_mut(i) {
                            if s.enabled {
                                s.enabled = false;
                                disabled += 1;
                            }
                        }
                    }
                }
                if self.save_scenarios_or_report() {
                    self.set_status_with_kind(
                        &format!("Đã tắt {disabled} kịch bản."),
                        crate::theme::BannerKind::Success,
                    );
                }
            }
            if let Some(i) = to_delete {
                if let Ok(mut list) = self.scenarios.lock() {
                    if i < list.len() {
                        let id = list[i].id.clone();
                        list.remove(i);
                        self.persist_or_report(
                            "xóa được kịch bản",
                            self.store.delete_scenario(&id),
                        );
                    }
                }
                self.selected = None;
                self.pending_delete_scenario = None;
            }
            if cancel_delete {
                self.pending_delete_scenario = None;
            }
            if let Some(id) = to_arm_delete {
                self.pending_delete_scenario = Some(id);
            }
            let mut clone_saved = false;
            if let Some(i) = to_clone {
                // Clone (QoL Q5): fresh id, disabled, no run history,
                // name marked as a copy. The clone is selected so the
                // user can edit it right away.
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(orig) = list.get(i).cloned() {
                        let mut copy = orig;
                        copy.id = uuid::Uuid::new_v4().to_string();
                        copy.name = format!("{} (bản sao)", copy.name);
                        copy.enabled = false;
                        copy.last_run_at = None;
                        copy.created_at = None;
                        list.push(copy.clone());
                        let idx = list.len() - 1;
                        clone_saved = self.persist_or_report(
                            "lưu được kịch bản",
                            self.store.save_scenario(&copy),
                        );
                        selected = Some(idx);
                    }
                }
                self.selected = selected;
                if clone_saved {
                    self.set_status("Đã nhân bản kịch bản (đang tắt — kiểm tra rồi bật lại).");
                }
            }
        });
    }

    /// Right column of the Builder: edit the selected scenario in place.
    /// Messages tab: the message list (Group 1 edit/delete/move),
    /// the compose field, the emoji picker, the content source and
    /// the live preview. Extracted from `show_builder_editor` when
    /// the editor split into tabs (audit H1).
    fn show_messages_tab(
        &mut self,
        ui: &mut egui::Ui,
        i: usize,
        scenario_id: &str,
        messages: &[String],
    ) {
        theme::card(ui, |ui| {
            ui.label("Tin nhắn:").on_hover_text(
                "Mỗi lần gửi chọn ngẫu nhiên một tin. Viết {a|b} trong một tin để xoay mẫu.",
            );
            if messages.is_empty() {
                theme::muted(ui, "Chưa có tin nhắn nào — thêm ở dưới.");
            }
            // Group 1: every message can be edited, deleted, or
            // moved. Previously the list was display-only and the
            // only way to drop a message was deleting the whole
            // scenario. Scenario mutations are collected during the
            // rows and applied after the rows (same pattern
            // as the scenario list); only session state is set
            // inside the rows. Row text is truncated to the
            // available width so the editor ScrollArea content
            // width stays bounded (redesign feedback-loop rule).
            // Group 1: every message can be edited, deleted, or
            // moved. Previously the list was display-only and the
            // only way to drop a message was deleting the whole
            // scenario. Two rows per message (text, then actions),
            // like the scenario and destination rows: one row cannot
            // hold the text plus four buttons at 900 px. The
            // truncation width is read once, before the rows: a
            // vertical ScrollArea follows its content width, so
            // measuring per-row feeds back into a narrow
            // equilibrium that clipped the move buttons (verified
            // by screenshot at 900x600).
            let list_w = ui.available_width();
            let mut msg_delete: Option<usize> = None;
            let mut msg_move: Option<(usize, bool)> = None;
            let editing_idx = self.edit_message.as_ref().and_then(|(sid, idx)| {
                if sid == scenario_id {
                    Some(*idx)
                } else {
                    None
                }
            });
            // No inner ScrollArea here on purpose: a nested vertical
            // ScrollArea only gets the outer viewport's remaining
            // height (egui caps its content Ui at the outer inner
            // height), so at scroll 0 it was ~88 px tall and clipped
            // the 2nd row's buttons at its bottom edge — the "stuck"
            // look the user reported (verified live + in egui 0.31
            // ScrollArea::begin). The outer editor ScrollArea already
            // scrolls, so the list renders inline and every row is
            // fully visible.
            for (idx, m) in messages.iter().enumerate() {
                let over = over_limit(m);
                let shown = truncate_display(m, ((list_w - 24.0) / 8.0).max(8.0) as usize);
                let text = if over {
                    format!("• {shown} (quá 2000 ký tự)")
                } else {
                    format!("• {shown}")
                };
                ui.label(RichText::new(text).color(if over {
                    theme::palette().danger
                } else {
                    theme::palette().text
                }))
                .on_hover_text(m);
                ui.horizontal(|ui| {
                    if editing_idx == Some(idx) {
                        theme::muted(ui, "Đang sửa — sửa ở ô bên dưới.");
                    } else if self.pending_delete_message.as_ref()
                        == Some(&(scenario_id.to_string(), idx))
                    {
                        if theme::danger_button(ui, "Xóa thật?").clicked() {
                            msg_delete = Some(idx);
                        }
                        if ui.button("Hủy").clicked() {
                            self.pending_delete_message = None;
                        }
                    } else {
                        if ui.button("Sửa").clicked() {
                            self.edit_message = Some((scenario_id.to_string(), idx));
                            self.new_message = m.clone();
                            self.pending_delete_message = None;
                        }
                        if ui.button("Xóa").clicked() {
                            self.pending_delete_message = Some((scenario_id.to_string(), idx));
                        }
                        // Only render the move buttons that
                        // apply: a disabled button is
                        // near-invisible in this theme
                        // (noninteractive fill) but still takes
                        // its space, so an invisible "Lên"
                        // between "Xóa" and "Xuống" read as a
                        // stray 74 px gap (verified by
                        // screenshot + pixel measurement).
                        if idx > 0 && ui.button("Lên").clicked() {
                            msg_move = Some((idx, true));
                        }
                        if idx + 1 < messages.len() && ui.button("Xuống").clicked() {
                            msg_move = Some((idx, false));
                        }
                    }
                });
            }
            // Small gap between the list and the add-message field.
            ui.add_space(6.0);
            if let Some(idx) = msg_delete {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        s.remove_message(idx);
                    }
                }
                // Indices shift: any in-progress edit is stale.
                self.pending_delete_message = None;
                self.edit_message = None;
                self.save_scenarios_or_report();
            }
            if let Some((idx, up)) = msg_move {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        s.move_message(idx, up);
                    }
                }
                self.edit_message = None;
                self.save_scenarios_or_report();
            }
            // Always stacked (field above, button(s) below): the
            // old one-row layout sized the field from a fixed
            // 132 px reserve for the "+ Thêm tin nhắn" button, but
            // the button is ~150 px wide, so the row depended on a
            // hardcoded reserve that was already wrong — the same
            // bug class as the new-scenario row. (Measured: the
            // card stayed 313 px wide before and after this change,
            // so this row was NOT the widener behind the editor
            // overflow; that was the tabs row. The stacking is kept
            // as the same robustness rule, not as that fix.)
            ui.add(
                egui::TextEdit::singleline(&mut self.new_message)
                    .hint_text(if editing_idx.is_some() {
                        "Sửa tin nhắn..."
                    } else {
                        "Thêm tin nhắn..."
                    })
                    .desired_width(ui.available_width()),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                // Over the Discord limit: the button is disabled and
                // the preview below shows why (QoL Q1).
                let too_long = over_limit(self.new_message.trim());
                let save_label = if editing_idx.is_some() {
                    "Lưu tin nhắn"
                } else {
                    "+ Thêm tin nhắn"
                };
                let save_clicked = ui
                    .add_enabled(
                        !self.new_message.trim().is_empty() && !too_long,
                        egui::Button::new(save_label),
                    )
                    .clicked();
                if save_clicked {
                    if let Ok(mut list) = self.scenarios.lock() {
                        if let Some(s) = list.get_mut(i) {
                            if let Some(idx) = editing_idx {
                                if idx < s.messages.len() {
                                    s.messages[idx] = self.new_message.trim().to_string();
                                }
                            } else {
                                s.messages.push(self.new_message.trim().to_string());
                            }
                        }
                    }
                    self.new_message.clear();
                    self.edit_message = None;
                    self.save_scenarios_or_report();
                }
                if editing_idx.is_some() && ui.button("Hủy").clicked() {
                    self.new_message.clear();
                    self.edit_message = None;
                }
            });
            // Emoji picker (Q10) + content source line (Q6).
            self.show_emoji_picker(ui);
            ui.add_space(4.0);
            self.show_content_source(ui, i);
            ui.add_space(6.0);
            // Q1 preview: live Discord-style preview of the text
            // being composed, with a 2000-character counter.
            self.show_message_preview(ui);
            ui.add_space(6.0);
        });
    }

    /// Schedule tab: the workflow steps + the step inspector.
    /// Extracted from `show_builder_editor` (audit H1); the schedule
    /// editor itself is `show_schedule_editor`, called right after.
    fn show_schedule_tab(
        &mut self,
        ui: &mut egui::Ui,
        i: usize,
        nodes: &[(NodeKind, String, String, bool)],
    ) {
        // Workflow overview (redesign): the step list sits right
        // after the compose area, so the scenario's shape is visible
        // without scrolling through every section. Order is the
        // execution order. Group 1: every step can be deleted or
        // moved up/down — previously steps were add-only, so one
        // wrong step meant rebuilding the scenario.
        theme::card(ui, |ui| {
            theme::section_header(ui, "Các bước chạy", "Chạy theo thứ tự từ trên xuống.");
            // The only trigger step is protected (see
            // `Scenario::remove_node`): a scenario needs exactly
            // one trigger, and the schedule is edited in the
            // schedule section below.
            let trigger_count = nodes
                .iter()
                .filter(|(k, _, _, _)| k.group() == "Trigger")
                .count();
            let mut node_delete: Option<String> = None;
            let mut node_move: Option<(String, bool)> = None;
            let mut node_toggle: Option<(String, bool)> = None;
            for (pos, (kind, id, cmd_name, step_enabled)) in nodes.iter().enumerate() {
                // One clickable chip per step, showing the full
                // label ("Kích hoạt: Theo lịch"): the old badge +
                // separate short name read as two buttons, and the
                // selected name highlighted like an action button.
                // The group is still in the text, so nothing is
                // lost by dropping the badge here.
                let full = if kind == &NodeKind::ActionSendCommand {
                    format!("{} — {cmd_name}", kind.label())
                } else {
                    kind.label().to_string()
                };
                // A long command name must not widen the card (the
                // editor ScrollArea follows content width); the
                // full name stays on hover.
                // A disabled step must read as OFF, never as
                // selected: muted text + a "(tắt)" suffix that
                // survives truncation (the base is cut shorter so
                // the suffix always fits), while the blue selected
                // state stays the "being edited" marker.
                let full_shown = if *step_enabled {
                    truncate_display(&full, 36)
                } else {
                    format!("{} (tắt)", truncate_display(&full, 30))
                };
                // Two rows, like the scenario and destination rows:
                // name first, actions below, so names never clip at
                // narrow windows.
                ui.horizontal(|ui| {
                    let label = if *step_enabled {
                        egui::RichText::new(full_shown)
                    } else {
                        egui::RichText::new(full_shown).color(theme::palette().text_muted)
                    };
                    if ui
                        .selectable_label(self.selected_node.as_deref() == Some(id.as_str()), label)
                        .on_hover_text(full)
                        .clicked()
                    {
                        self.selected_node = Some(id.clone());
                    }
                });
                // Wrapped: four buttons (Bật/Tắt, Xóa, Lên,
                // Xuống) exceed the editor column at narrow
                // windows — a plain horizontal row would widen the
                // whole screen through the ScrollArea feedback
                // loop, so the row wraps instead.
                ui.horizontal_wrapped(|ui| {
                    let is_only_trigger = kind.group() == "Trigger" && trigger_count == 1;
                    // The trigger has no toggle at all: a scenario
                    // needs exactly one live trigger (validation
                    // rejects a disabled one too).
                    if kind.group() != "Trigger"
                        && ui
                            .button(if *step_enabled { "Tắt" } else { "Bật" })
                            .clicked()
                    {
                        node_toggle = Some((id.clone(), !*step_enabled));
                    }
                    // The only trigger has no Xóa button at all, and
                    // only the move buttons that apply are rendered:
                    // a disabled button is near-invisible in this
                    // theme but still takes its space, so an invisible
                    // button in the middle of the row read as a stray
                    // gap (same defect as the message rows). The
                    // trigger stays protected by
                    // `Scenario::remove_node` (exactly one trigger
                    // required); its schedule is edited in the
                    // schedule section below.
                    if !is_only_trigger {
                        if self.pending_delete_node.as_deref() == Some(id.as_str()) {
                            if theme::danger_button(ui, "Xóa thật?").clicked() {
                                node_delete = Some(id.clone());
                            }
                            if ui.button("Hủy").clicked() {
                                self.pending_delete_node = None;
                            }
                        } else if ui.button("Xóa").clicked() {
                            self.pending_delete_node = Some(id.clone());
                        }
                    }
                    if pos > 0 && ui.button("Lên").clicked() {
                        node_move = Some((id.clone(), true));
                    }
                    if pos + 1 < nodes.len() && ui.button("Xuống").clicked() {
                        node_move = Some((id.clone(), false));
                    }
                });
            }
            if let Some(id) = node_delete {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        // Deleting a data-fetch step must also drop
                        // its saved URL from the secret store, or
                        // the secret would linger with no step
                        // pointing at it.
                        let api_url_ref = s.nodes.iter().find(|n| n.id == id).and_then(|n| {
                            if n.kind == NodeKind::UtilityCallApi {
                                let r = ApiCallConfig::from_node(n).url_ref;
                                if r.trim().is_empty() {
                                    None
                                } else {
                                    Some(r)
                                }
                            } else {
                                None
                            }
                        });
                        match s.remove_node(&id) {
                            Ok(()) => {
                                if let Some(r) = api_url_ref {
                                    delete_secret(&r);
                                }
                                if self.selected_node.as_deref() == Some(id.as_str()) {
                                    self.selected_node = None;
                                }
                                self.pending_delete_node = None;
                                self.set_status_with_kind(
                                    "Đã xóa bước.",
                                    crate::theme::BannerKind::Success,
                                );
                            }
                            Err(e) => self.set_status(&e),
                        }
                    }
                }
                self.save_scenarios_or_report();
            }
            if let Some((id, up)) = node_move {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        s.move_node(&id, up);
                    }
                }
                self.save_scenarios_or_report();
            }
            if let Some((id, enabled)) = node_toggle {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
                            // Defense in depth: the trigger can
                            // never be disabled (validation rejects
                            // it too); the UI never offers its toggle.
                            if n.kind.group() != "Trigger" {
                                n.enabled = enabled;
                            }
                        }
                    }
                }
                self.save_scenarios_or_report();
            }
        });
        ui.add_space(6.0);
        // Context inspector: the selected command / data-fetch
        // step's editor, in the secondary surface, directly under
        // the list. Other step kinds have no editor, so no empty
        // panel shows.
        let inspector_open = nodes.iter().any(|(kind, id, _, _)| {
            self.selected_node.as_deref() == Some(id.as_str())
                && matches!(kind, NodeKind::ActionSendCommand | NodeKind::UtilityCallApi)
        });
        if inspector_open {
            theme::inspector_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                theme::section_title(ui, "Chi tiết bước");
                self.show_step_toggle(ui, i);
                self.show_command_editor(ui, i);
                self.show_api_editor(ui, i);
            });
            ui.add_space(6.0);
        }
    }

    /// Bật/Tắt toggle for the selected step, at the top of the
    /// inspector (the same control as the row button in "Các bước
    /// chạy"). The trigger never gets one: a scenario needs
    /// exactly one live trigger.
    fn show_step_toggle(&mut self, ui: &mut egui::Ui, i: usize) {
        let Some(sel_id) = self.selected_node.clone() else {
            return;
        };
        let mut state: Option<(bool, bool)> = None; // (enabled, is_trigger)
        if let Ok(list) = self.scenarios.lock() {
            if let Some(s) = list.get(i) {
                if let Some(n) = s.nodes.iter().find(|n| n.id == sel_id) {
                    state = Some((n.enabled, n.kind.group() == "Trigger"));
                }
            }
        }
        let Some((enabled, is_trigger)) = state else {
            return;
        };
        if is_trigger {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            theme::muted(
                ui,
                if enabled {
                    "Bước này đang bật."
                } else {
                    "Bước này đang tắt — các lần chạy sẽ bỏ qua nó."
                },
            );
            if ui
                .button(if enabled {
                    "Tắt bước này"
                } else {
                    "Bật lại bước này"
                })
                .clicked()
            {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == sel_id) {
                            n.enabled = !enabled;
                        }
                    }
                }
                self.save_scenarios_or_report();
            }
        });
    }

    fn show_builder_editor(&mut self, ui: &mut egui::Ui, i: usize) {
        let mut channel_id = String::new();
        let mut scenario_id = String::new();
        let mut messages: Vec<String> = Vec::new();
        // (kind, id, command display name — "" for non-command
        // nodes, whether the step is enabled).
        let mut nodes: Vec<(NodeKind, String, String, bool)> = Vec::new();
        if let Ok(list) = self.scenarios.lock() {
            if let Some(s) = list.get(i) {
                channel_id = s.channel_id.clone();
                scenario_id = s.id.clone();
                messages = s.messages.clone();
                nodes = s
                    .nodes
                    .iter()
                    .map(|n| {
                        let cmd = if n.kind == NodeKind::ActionSendCommand {
                            CommandConfig::from_node(n).display_name()
                        } else {
                            String::new()
                        };
                        (n.kind.clone(), n.id.clone(), cmd, n.enabled)
                    })
                    .collect();
            }
        }
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "builder.editor"));
            if self.config.send_mode == SendMode::Webhook {
                // Destination picker (broadcast, idea #1): each
                // firing sends to EVERY checked destination. A
                // scenario with none checked cannot be enabled
                // (validation blocks it with a clear error).
                let dests = self.store.load_destinations().unwrap_or_default();
                let selected_ids: Vec<String> = self
                    .scenarios
                    .lock()
                    .map(|l| {
                        l.get(i)
                            .map(|s| s.destination_ids.clone())
                            .unwrap_or_default()
                    })
                    .unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.label("Gửi tới:");
                    if ui.button("Sửa đích đến").clicked() {
                        self.screen = Screen::Destinations;
                    }
                });
                let mut toggled: Option<(String, bool)> = None;
                for d in &dests {
                    let mut checked = selected_ids.iter().any(|id| id == &d.id);
                    if d.enabled {
                        if ui.checkbox(&mut checked, d.display_name()).changed() {
                            toggled = Some((d.id.clone(), checked));
                        }
                    } else if checked {
                        // Selected but disabled: shown, not clickable
                        // — the id stays in the list and the engine
                        // skips it until the destination is re-enabled.
                        ui.add_enabled(
                            false,
                            egui::Checkbox::new(
                                &mut checked,
                                format!("{} (đã tắt)", d.display_name()),
                            ),
                        );
                    }
                }
                if let Some((id, checked)) = toggled {
                    if let Ok(mut list) = self.scenarios.lock() {
                        if let Some(s) = list.get_mut(i) {
                            if checked {
                                if !s.destination_ids.iter().any(|x| x == &id) {
                                    s.destination_ids.push(id);
                                }
                            } else {
                                s.destination_ids.retain(|x| x != &id);
                            }
                            self.persist_or_report(
                                "lưu được kịch bản",
                                self.store.save_scenario(s),
                            );
                        }
                    }
                }
                if dests
                    .iter()
                    .any(|d| !d.enabled && !selected_ids.iter().any(|id| id == &d.id))
                {
                    theme::muted(ui, "Đích đến đã tắt và không được chọn không hiện ở đây.");
                }
                // Same-channel warning: two webhooks in one channel
                // would post the same message twice per firing.
                let selected_dests: Vec<&Destination> = dests
                    .iter()
                    .filter(|d| selected_ids.iter().any(|id| id == &d.id))
                    .collect();
                let mut seen_channels: Vec<&str> = Vec::new();
                let mut dup_channel = false;
                for d in &selected_dests {
                    if d.channel_id.is_empty() {
                        continue;
                    }
                    if seen_channels.contains(&d.channel_id.as_str()) {
                        dup_channel = true;
                    }
                    seen_channels.push(d.channel_id.as_str());
                }
                if dup_channel {
                    ui.label(
                        RichText::new(
                            "Cảnh báo: hai đích đến cùng một kênh — mỗi lần chạy sẽ gửi trùng tin nhắn.",
                        )
                        .color(theme::palette().danger),
                    );
                }
                if selected_dests.is_empty() {
                    if dests.is_empty() {
                        theme::muted(
                            ui,
                            "Chưa có đích đến nào — thêm một webhook trong Đích đến.",
                        );
                    } else {
                        theme::muted(ui, "Chọn ít nhất một đích đến để bật kịch bản này.");
                    }
                } else {
                    theme::muted(
                        ui,
                        &format!(
                            "Sẽ gửi tới {} đích đến mỗi lần chạy, mỗi đích có giới hạn và lỗi riêng.",
                            selected_dests.len()
                        ),
                    );
                }
                theme::muted(ui, "Lệnh (bước Gửi lệnh) không hoạt động ở chế độ Webhook.");
                ui.add_space(6.0);
            } else {
                // One channel per scenario in account mode: pick
                // it above, or paste its ID below.
                theme::muted(
                    ui,
                    "Ở chế độ Tài khoản, mỗi kịch bản chỉ gửi vào 1 kênh — chọn kênh ở trên, hoặc dán ID kênh vào ô dưới.",
                );
                ui.horizontal(|ui| {
                    if ui.button("Tải server").clicked() {
                        self.load_guilds();
                    }
                });
                // Explicit labels BEFORE their dropdowns:
                // ComboBox::from_label renders the button first and
                // the label after, which read as misaligned.
                let guilds = self.guilds.lock().map(|g| g.clone()).unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.label("Máy chủ:");
                    if guilds.is_empty() {
                        theme::muted(ui, "chưa có — bấm Tải server.");
                    } else {
                        let mut picked = self.picker_guild_id.clone();
                        egui::ComboBox::from_id_salt("picker_guild")
                            .selected_text(
                                guilds
                                    .iter()
                                    .find(|g| g.id == picked)
                                    .map(|g| g.name.clone())
                                    .unwrap_or_else(|| "chọn server".to_string()),
                            )
                            .show_ui(ui, |ui| {
                                for g in &guilds {
                                    if ui
                                        .selectable_value(&mut picked, g.id.clone(), &g.name)
                                        .clicked()
                                    {
                                        self.picker_guild_id = g.id.clone();
                                        self.load_channels(g.id.clone());
                                    }
                                }
                            });
                    }
                });
                let channels = self.channels.lock().map(|c| c.clone()).unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.label("Kênh:");
                    if channels.is_empty() {
                        theme::muted(ui, "chưa có — chọn máy chủ trước.");
                    } else {
                        let mut picked = channel_id.clone();
                        egui::ComboBox::from_id_salt("picker_channel")
                            .selected_text(
                                channels
                                    .iter()
                                    .find(|c| c.id == picked)
                                    .map(|c| format!("#{}", c.name))
                                    .unwrap_or_else(|| "chọn kênh".to_string()),
                            )
                            .show_ui(ui, |ui| {
                                for c in &channels {
                                    if ui
                                        .selectable_value(
                                            &mut picked,
                                            c.id.clone(),
                                            format!("#{}", c.name),
                                        )
                                        .clicked()
                                    {
                                        channel_id = c.id.clone();
                                    }
                                }
                            });
                    }
                });
                ui.label("ID kênh đích (hoặc chọn ở trên):");
                ui.add(
                    egui::TextEdit::singleline(&mut channel_id).hint_text("vd: 123456789012345678"),
                );
            } // end user-mode channel picker
        });
        ui.add_space(6.0);
        // Builder tabs (audit H1): the editor used to stack
        // everything — messages, steps, schedule, templates,
        // embeds, polls — in one ~6-screen column. The target
        // above stays visible; the rest splits into three tabs.
        // Session-only (see `builder_tab`): which tab is open is
        // transient UI state, like the selected node.
        // Wrapped, not a single row: the three labels total
        // ~306 px, wider than the ~288 px content width at
        // 800x600, and a non-wrapping row wider than the viewport
        // widens the whole editor ScrollArea (the feedback loop),
        // so every card after the tabs — messages, templates —
        // and the pinned bar stuck out ~26 px past the window's
        // right margin (verified by debug print: available width
        // 258 px before the tabs, 284.5 px after them). Wrapped,
        // the third tab drops to a second line at narrow windows
        // and everything stays inside.
        ui.horizontal_wrapped(|ui| {
            for (tab, label) in [
                (BuilderTab::Messages, "Tin nhắn"),
                (BuilderTab::Schedule, "Bước & Lịch"),
                (BuilderTab::Advanced, "Nâng cao"),
            ] {
                if ui
                    .selectable_label(self.builder_tab == tab, label)
                    .clicked()
                {
                    self.builder_tab = tab;
                }
            }
        });
        ui.add_space(6.0);
        match self.builder_tab {
            BuilderTab::Messages => {
                // Import warnings from the last import (Q3), if any.
                if !self.import_warnings.is_empty() {
                    theme::card(ui, |ui| {
                        theme::section_title(ui, "Cảnh báo import");
                        for w in &self.import_warnings {
                            theme::muted(ui, &format!("• {w}"));
                        }
                    });
                    ui.add_space(6.0);
                }
                self.show_messages_tab(ui, i, &scenario_id, &messages);
                ui.add_space(6.0);
                // Templates are message text, so they live on the
                // Messages tab (not with the schedule, as before).
                self.show_template_library(ui, i);
                ui.add_space(6.0);
                self.show_scenario_file_menu(ui, i);
            }
            BuilderTab::Schedule => {
                self.show_schedule_tab(ui, i, &nodes);
                ui.add_space(6.0);
                self.show_schedule_editor(ui, i);
            }
            BuilderTab::Advanced => {
                self.show_send_options_card(ui, i);
            }
        }

        // Persist channel_id edits (1 distinct channel).
        if let Ok(mut list) = self.scenarios.lock() {
            let cur = list.get(i).map(|s| s.channel_id.clone());
            if cur.as_deref() != Some(channel_id.as_str()) {
                let mut hypo = list.clone();
                if let Some(h) = hypo.get_mut(i) {
                    h.channel_id = channel_id.clone();
                }
                if let Some(v) = channels_violation(&hypo) {
                    self.set_status(&v);
                } else if let Some(s) = list.get_mut(i) {
                    s.channel_id = channel_id;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// Content source line (Q6): which messages will actually send,
    /// and — when the choice is unambiguous — the exact next message.
    /// Rotation is random (never repeats the last pick), so with
    /// several candidates the UI says so honestly instead of
    /// predicting a message it cannot know.
    fn show_content_source(&mut self, ui: &mut egui::Ui, i: usize) {
        let (scenario, dest) = {
            let list = self.scenarios.lock().map(|l| l.get(i).cloned());
            let scenario = list.unwrap_or(None);
            let dest = scenario
                .as_ref()
                .and_then(|s| s.primary_destination_id().map(str::to_string))
                .and_then(|id| self.store.load_destination(&id).ok().flatten());
            (scenario, dest)
        };
        let Some(scenario) = scenario else {
            return;
        };
        // Checkbox: use destination messages outright (webhook mode).
        if self.config.send_mode == SendMode::Webhook {
            if let Some(d) = &dest {
                let mut use_dest = scenario.use_destination_messages;
                if ui
                    .checkbox(
                        &mut use_dest,
                        "Dùng bộ tin của đích đến thay cho tin của kịch bản",
                    )
                    .changed()
                {
                    if let Ok(mut list) = self.scenarios.lock() {
                        if let Some(s) = list.get_mut(i) {
                            s.use_destination_messages = use_dest;
                            self.persist_or_report(
                                "lưu được kịch bản",
                                self.store.save_scenario(s),
                            );
                        }
                    }
                }
                let _ = d;
            }
        }
        // Mention control (idea #7). Silent send moved to the
        // Advanced tab's "Tùy chọn gửi" card: it is a send option,
        // not message content.
        let mut allow_mass = scenario.allow_mass_mentions;
        if ui
            .checkbox(
                &mut allow_mass,
                "Cho phép ping hàng loạt (@everyone, @here, vai trò)",
            )
            .changed()
        {
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.allow_mass_mentions = allow_mass;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
        if !scenario.allow_mass_mentions {
            let has_mass_ping = scenario
                .messages
                .iter()
                .any(|m| m.contains("@everyone") || m.contains("@here"))
                || scenario
                    .node_message()
                    .is_some_and(|m| m.contains("@everyone") || m.contains("@here"));
            if has_mass_ping {
                ui.label(
                    RichText::new(
                        "Tin nhắn chứa @everyone/@here nhưng ping hàng loạt đang bị chặn — Discord sẽ hiển thị chữ, không ping ai. Bật ô trên nếu bạn thật sự muốn ping.",
                    )
                    .color(theme::palette().warning),
                );
            }
        }
        // Durable counters (idea #6): the counters this scenario's
        // messages reference, with their current values and a
        // reset. Values come from the store (durable), not from
        // the scenario clone.
        let mut counter_text = scenario.messages.join("\n");
        if let Some(m) = scenario.node_message() {
            counter_text.push('\n');
            counter_text.push_str(&m);
        }
        let counter_list = crate::scenario::counter_names(&counter_text);
        if !counter_list.is_empty() {
            for name in &counter_list {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "Bộ đếm '{name}': hiện tại {}",
                        self.store.get_counter(name)
                    ));
                    if theme::ghost_button(ui, "Đặt lại").clicked() {
                        self.persist_or_report("xóa được bộ đếm", self.store.delete_counter(name));
                    }
                });
            }
            theme::muted(
                ui,
                "Bộ đếm tăng 1 sau mỗi lần gửi thành công dùng tới nó; lần gửi đầu tiên hiển thị 1.",
            );
        }
        // Template variables (audit H3): the full list used to take
        // three permanent lines. It now lives behind a button; the
        // popup lists every variable.
        if ui.button("Xem biến mẫu").clicked() {
            self.show_variables_popup = true;
        }
        if self.show_variables_popup {
            egui::Window::new("Biến mẫu dùng được trong tin nhắn")
                .collapsible(false)
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    ui.label(
                        "{{username}} {{server}} {{channel}} {{date}} {{time}} {{weekday}} {{week_number}} {{days_until:YYYY-MM-DD}} {{counter:tên}}",
                    );
                    ui.add_space(6.0);
                    if ui.button("Đóng").clicked() {
                        self.show_variables_popup = false;
                    }
                });
        }
        // Source line.
        if let Some(node_msg) = scenario.node_message() {
            theme::muted(ui, &format!("Tin tiếp theo (từ bước): {node_msg}"));
        } else if scenario.use_destination_messages {
            match &dest {
                Some(d) if !d.default_messages.is_empty() => {
                    if d.default_messages.len() == 1 {
                        theme::muted(
                            ui,
                            &format!("Tin tiếp theo (bộ tin đích đến): {}", d.default_messages[0]),
                        );
                    } else {
                        theme::muted(ui, &format!(
                            "Nguồn tin: bộ tin của đích đến ({} tin, chọn ngẫu nhiên, không lặp lại tin vừa gửi)",
                            d.default_messages.len()
                        ));
                    }
                }
                _ => {
                    ui.label(
                        RichText::new(
                            "Cảnh báo: đang dùng bộ tin của đích đến nhưng đích đến chưa có tin nào — kịch bản sẽ không gửi được.",
                        )
                        .color(theme::palette().danger),
                    );
                }
            }
        } else if !scenario.messages.is_empty() {
            if scenario.messages.len() == 1 {
                theme::muted(ui, &format!("Tin tiếp theo: {}", scenario.messages[0]));
            } else {
                theme::muted(
                    ui,
                    &format!(
                    "Nguồn tin: {} tin của kịch bản (chọn ngẫu nhiên, không lặp lại tin vừa gửi)",
                    scenario.messages.len()
                ),
                );
            }
        } else if let Some(d) = &dest {
            if !d.default_messages.is_empty() {
                theme::muted(ui, &format!(
                    "Nguồn tin: bộ tin của đích đến ({} tin) — kịch bản đang trống nên dùng bộ tin này.",
                    d.default_messages.len()
                ));
            } else {
                ui.label(
                    RichText::new(
                        "Cảnh báo: kịch bản và đích đến đều chưa có tin nào — kịch bản sẽ không gửi được.",
                    )
                    .color(theme::palette().danger),
                );
            }
        } else if scenario.messages.is_empty() {
            ui.label(
                RichText::new("Cảnh báo: kịch bản chưa có tin nào.").color(theme::palette().danger),
            );
        }
    }

    /// Schedule editor (Q7): type + fields + presets + timezone.
    /// Reads a snapshot, renders controls, writes back on change.
    /// Invalid input (bad time, bad cron, unknown timezone) is shown
    /// as an error and never written (fail-closed).
    /// Convert the draft schedule to another editor mode, keeping
    /// the current values whenever they carry over (e.g. "Mỗi 30
    /// phút" -> "Tùy chỉnh" fills 1800 seconds; "Hàng ngày 9:00"
    /// -> "Một lần" keeps 9:00). Values with nowhere to go are
    /// remembered per mode (session-only) and restored when the
    /// user switches back.
    fn sched_convert(
        &mut self,
        from: &Option<Schedule>,
        to: SchedMode,
        timezone: &str,
    ) -> Schedule {
        // Remember what the current schedule holds first.
        match from {
            Some(Schedule::EveryMinutes { minutes }) => self.sched_last_minutes = *minutes,
            Some(Schedule::EveryHours { hours }) => self.sched_last_hours = *hours,
            Some(Schedule::EverySeconds { seconds }) => self.sched_last_seconds = *seconds,
            Some(Schedule::Daily { time }) => self.sched_last_time = *time,
            Some(Schedule::Weekly { weekdays, time }) => {
                self.sched_last_weekdays = weekdays.clone();
                self.sched_last_time = *time;
            }
            Some(Schedule::Once { at }) => {
                let tz = crate::scenario::tz_from_name(timezone);
                self.sched_last_time = at.with_timezone(&tz).time();
            }
            Some(Schedule::Cron { .. }) | None => {}
        }
        let tz = crate::scenario::tz_from_name(timezone);
        match to {
            SchedMode::Minutes => {
                let minutes = match from {
                    Some(Schedule::EveryMinutes { minutes }) => *minutes,
                    Some(Schedule::EveryHours { hours }) => hours.saturating_mul(60).max(1),
                    Some(Schedule::EverySeconds { seconds }) => (*seconds / 60).max(1),
                    _ => self.sched_last_minutes,
                };
                Schedule::EveryMinutes { minutes }
            }
            SchedMode::Hours => {
                let hours = match from {
                    Some(Schedule::EveryHours { hours }) => *hours,
                    Some(Schedule::EveryMinutes { minutes }) => (*minutes / 60).max(1),
                    Some(Schedule::EverySeconds { seconds }) => (*seconds / 3600).max(1),
                    _ => self.sched_last_hours,
                };
                Schedule::EveryHours { hours }
            }
            SchedMode::Daily => {
                let time = match from {
                    Some(Schedule::Daily { time }) | Some(Schedule::Weekly { time, .. }) => *time,
                    Some(Schedule::Once { at }) => at.with_timezone(&tz).time(),
                    _ => self.sched_last_time,
                };
                Schedule::Daily { time }
            }
            SchedMode::Weekly => {
                let (weekdays, time) = match from {
                    Some(Schedule::Weekly { weekdays, time }) => (weekdays.clone(), *time),
                    Some(Schedule::Daily { time }) => (self.sched_last_weekdays.clone(), *time),
                    Some(Schedule::Once { at }) => (
                        self.sched_last_weekdays.clone(),
                        at.with_timezone(&tz).time(),
                    ),
                    _ => (self.sched_last_weekdays.clone(), self.sched_last_time),
                };
                let weekdays = if weekdays.is_empty() {
                    vec![0]
                } else {
                    weekdays
                };
                Schedule::Weekly { weekdays, time }
            }
            SchedMode::Once => {
                // Tomorrow at the current wall time, in the scenario
                // timezone (today if that time has not passed yet).
                let now_tz = chrono::Local::now().with_timezone(&tz);
                let time = match from {
                    Some(Schedule::Daily { time }) | Some(Schedule::Weekly { time, .. }) => *time,
                    Some(Schedule::Once { at }) => at.with_timezone(&tz).time(),
                    _ => self.sched_last_time,
                };
                let mut date = now_tz.date_naive();
                if time <= now_tz.time() {
                    date += chrono::Duration::days(1);
                }
                let at = crate::scenario::resolve_wall_time(date, time, tz)
                    .map(|t| t.with_timezone(&chrono::Utc))
                    .unwrap_or_else(|| {
                        // Gap day (spring-forward): try the next day.
                        let d2 = date + chrono::Duration::days(1);
                        crate::scenario::resolve_wall_time(d2, time, tz)
                            .map(|t| t.with_timezone(&chrono::Utc))
                            .unwrap_or_else(|| chrono::Utc::now() + chrono::Duration::days(1))
                    });
                Schedule::Once { at }
            }
            SchedMode::Custom => {
                let seconds = match from {
                    Some(Schedule::EverySeconds { seconds }) => *seconds,
                    Some(Schedule::EveryMinutes { minutes }) => minutes.saturating_mul(60),
                    Some(Schedule::EveryHours { hours }) => hours.saturating_mul(3600),
                    _ => self.sched_last_seconds,
                };
                Schedule::EverySeconds {
                    seconds: seconds.max(crate::scenario::MIN_EVERY_SECONDS),
                }
            }
            SchedMode::Cron => match from {
                Some(Schedule::Cron { expr }) => Schedule::Cron { expr: expr.clone() },
                _ => Schedule::Cron {
                    expr: "0 9 * * *".to_string(),
                },
            },
        }
    }

    fn show_schedule_editor(&mut self, ui: &mut egui::Ui, i: usize) {
        // In-progress draft, keyed by (list index, scenario id):
        // the editor used to re-clone the schedule from storage
        // every frame and only write back when valid, so a
        // half-typed value (a fresh cron expression, a new time)
        // was reverted on the very next frame and could never be
        // typed. The draft survives invalid frames; the scenario
        // is only updated on a valid write-back below.
        let scenario_id = self
            .scenarios
            .lock()
            .map(|l| l.get(i).map(|s| s.id.clone()))
            .unwrap_or_default();
        let draft_key = scenario_id.map(|id| (i, id));
        if self.sched_draft_for != draft_key {
            let (schedule, timezone) = self
                .scenarios
                .lock()
                .map(|l| {
                    l.get(i)
                        .map(|s| (s.schedule.clone(), s.timezone.clone()))
                        .unwrap_or((None, "Asia/Ho_Chi_Minh".to_string()))
                })
                .unwrap_or((None, "Asia/Ho_Chi_Minh".to_string()));
            self.sched_draft = Some((schedule, timezone));
            self.sched_draft_for = draft_key;
        }
        let (mut schedule, mut timezone) = self
            .sched_draft
            .clone()
            .unwrap_or((None, "Asia/Ho_Chi_Minh".to_string()));
        let mut changed = false;
        let mut error: Option<String> = None;
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "builder.schedule"));
            // Presets (Q7).
            ui.label("Mẫu nhanh:");
            ui.horizontal_wrapped(|ui| {
                let presets: [(&str, Schedule); 6] = [
                    ("Mỗi 30 phút", Schedule::EveryMinutes { minutes: 30 }),
                    ("Mỗi giờ", Schedule::EveryHours { hours: 1 }),
                    (
                        "Sáng 8:00",
                        Schedule::Daily {
                            time: chrono::NaiveTime::from_hms_opt(8, 0, 0).unwrap_or_default(),
                        },
                    ),
                    (
                        "Tối 20:00",
                        Schedule::Daily {
                            time: chrono::NaiveTime::from_hms_opt(20, 0, 0).unwrap_or_default(),
                        },
                    ),
                    (
                        "T2–T6 9:00",
                        Schedule::Weekly {
                            weekdays: vec![0, 1, 2, 3, 4],
                            time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap_or_default(),
                        },
                    ),
                    (
                        "Cuối tuần 10:00",
                        Schedule::Weekly {
                            weekdays: vec![5, 6],
                            time: chrono::NaiveTime::from_hms_opt(10, 0, 0).unwrap_or_default(),
                        },
                    ),
                ];
                for (label, preset) in presets {
                    if ui.button(label).clicked() {
                        schedule = Some(preset);
                        changed = true;
                    }
                }
            });
            ui.separator();
            // Mode chips in plain language (no cron jargon on the
            // main screen). The mode is derived from the draft
            // schedule every frame, so a preset click or a loaded
            // scenario always shows the right chip.
            let mode = sched_mode(&schedule);
            ui.label("Chạy khi nào:");
            ui.horizontal_wrapped(|ui| {
                for (m, label) in [
                    (SchedMode::Minutes, "Mỗi vài phút"),
                    (SchedMode::Hours, "Mỗi vài giờ"),
                    (SchedMode::Daily, "Hàng ngày"),
                    (SchedMode::Weekly, "Hàng tuần"),
                    (SchedMode::Once, "Một lần"),
                    (SchedMode::Custom, "Tùy chỉnh (giây)"),
                    (SchedMode::Cron, "Nâng cao (Cron)"),
                ] {
                    let chip = ui.selectable_label(mode == m, label);
                    let chip = if m == SchedMode::Cron {
                        chip.on_hover_text("Biểu thức Cron cho lịch phức tạp — chỉ dùng khi cần.")
                    } else {
                        chip
                    };
                    if chip.clicked() {
                        if m == SchedMode::Cron && mode == SchedMode::Cron {
                            // Already a cron schedule: the chip
                            // toggles the advanced section.
                            let open = self.sched_cron_open.unwrap_or(true);
                            self.sched_cron_open = Some(!open);
                        } else if mode != m {
                            schedule = Some(self.sched_convert(&schedule, m, &timezone));
                            if m == SchedMode::Cron {
                                self.sched_cron_open = Some(true);
                            }
                            changed = true;
                        }
                    }
                }
            });
            // Per-mode fields (only the active mode's inputs show).
            match &mut schedule {
                Some(Schedule::EveryMinutes { minutes }) => {
                    ui.horizontal(|ui| {
                        ui.label("Cứ mỗi");
                        if ui
                            .add(egui::DragValue::new(minutes).range(1..=1440))
                            .changed()
                        {
                            self.sched_last_minutes = *minutes;
                            changed = true;
                        }
                        ui.label("phút gửi một lần.");
                    });
                }
                Some(Schedule::EveryHours { hours }) => {
                    ui.horizontal(|ui| {
                        ui.label("Cứ mỗi");
                        if ui.add(egui::DragValue::new(hours).range(1..=24)).changed() {
                            self.sched_last_hours = *hours;
                            changed = true;
                        }
                        ui.label("giờ gửi một lần.");
                    });
                }
                Some(Schedule::EverySeconds { seconds }) => {
                    ui.horizontal(|ui| {
                        ui.label("Cứ mỗi");
                        if ui
                            .add(egui::DragValue::new(seconds).range(60..=86400))
                            .changed()
                        {
                            self.sched_last_seconds = *seconds;
                            changed = true;
                        }
                        ui.label("giây gửi một lần.");
                    });
                    ui.label(
                        RichText::new(format!("= {}", crate::scenario::describe_seconds(*seconds)))
                            .small()
                            .color(theme::palette().text_muted),
                    )
                    .on_hover_text(
                        "Tối thiểu 60 giây: mỗi kênh chỉ gửi tối đa 1 lần/phút theo mặc định.",
                    );
                }
                Some(Schedule::Daily { time }) => {
                    let mut text = time.format("%H:%M").to_string();
                    ui.horizontal(|ui| {
                        ui.label("Vào lúc");
                        if ui
                            .add(egui::TextEdit::singleline(&mut text).desired_width(64.0))
                            .changed()
                        {
                            match chrono::NaiveTime::parse_from_str(&text, "%H:%M") {
                                Ok(t) => {
                                    *time = t;
                                    self.sched_last_time = t;
                                    changed = true;
                                }
                                Err(_) => error = Some("Giờ phải là HH:MM (24h).".to_string()),
                            }
                        }
                        ui.label("hàng ngày.");
                    });
                }
                Some(Schedule::Weekly { weekdays, time }) => {
                    let names = ["T2", "T3", "T4", "T5", "T6", "T7", "CN"];
                    ui.label("Vào những ngày:");
                    ui.horizontal_wrapped(|ui| {
                        for (day, name) in names.iter().enumerate() {
                            let mut on = weekdays.contains(&(day as u8));
                            if ui.checkbox(&mut on, *name).changed() {
                                if on {
                                    weekdays.push(day as u8);
                                    weekdays.sort_unstable();
                                } else {
                                    weekdays.retain(|d| *d != day as u8);
                                }
                                self.sched_last_weekdays = weekdays.clone();
                                changed = true;
                            }
                        }
                    });
                    if weekdays.is_empty() {
                        error = Some("Chọn ít nhất một ngày trong tuần.".to_string());
                    }
                    let mut text = time.format("%H:%M").to_string();
                    ui.horizontal(|ui| {
                        ui.label("Vào lúc");
                        if ui
                            .add(egui::TextEdit::singleline(&mut text).desired_width(64.0))
                            .changed()
                        {
                            match chrono::NaiveTime::parse_from_str(&text, "%H:%M") {
                                Ok(t) => {
                                    *time = t;
                                    self.sched_last_time = t;
                                    changed = true;
                                }
                                Err(_) => error = Some("Giờ phải là HH:MM (24h).".to_string()),
                            }
                        }
                        ui.label("hàng tuần.");
                    });
                }
                Some(Schedule::Once { at }) => {
                    let tz = crate::scenario::tz_from_name(&timezone);
                    let at_tz = at.with_timezone(&tz);
                    let mut date_text = at_tz.format("%d/%m/%Y").to_string();
                    let mut time_text = at_tz.format("%H:%M").to_string();
                    ui.horizontal(|ui| {
                        ui.label("Ngày (DD/MM/YYYY):");
                        if ui
                            .add(egui::TextEdit::singleline(&mut date_text).desired_width(96.0))
                            .changed()
                        {
                            match chrono::NaiveDate::parse_from_str(&date_text, "%d/%m/%Y") {
                                Ok(d) => {
                                    match crate::scenario::resolve_wall_time(d, at_tz.time(), tz) {
                                        Some(t) => {
                                            *at = t.with_timezone(&chrono::Utc);
                                            changed = true;
                                        }
                                        None => {
                                            error = Some(
                                                "Ngày/giờ này không tồn tại (đổi giờ mùa hè)."
                                                    .to_string(),
                                            )
                                        }
                                    }
                                }
                                Err(_) => error = Some("Ngày phải là DD/MM/YYYY.".to_string()),
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Giờ (HH:MM):");
                        if ui
                            .add(egui::TextEdit::singleline(&mut time_text).desired_width(64.0))
                            .changed()
                        {
                            match chrono::NaiveTime::parse_from_str(&time_text, "%H:%M") {
                                Ok(t) => {
                                    match crate::scenario::resolve_wall_time(
                                        at_tz.date_naive(),
                                        t,
                                        tz,
                                    ) {
                                        Some(res) => {
                                            *at = res.with_timezone(&chrono::Utc);
                                            changed = true;
                                        }
                                        None => {
                                            error = Some(
                                                "Ngày/giờ này không tồn tại (đổi giờ mùa hè)."
                                                    .to_string(),
                                            )
                                        }
                                    }
                                }
                                Err(_) => error = Some("Giờ phải là HH:MM (24h).".to_string()),
                            }
                        }
                    });
                }
                Some(Schedule::Cron { expr }) => {
                    // Advanced only: behind the "Nâng cao (Cron)"
                    // chip above, auto-open when the draft schedule
                    // is already Cron, so an old cron is never hidden
                    // silently. (No second toggle here: the chip
                    // already toggles it, and two identical controls
                    // stacked read as a bug.)
                    if self.sched_cron_open.unwrap_or(true) {
                        ui.horizontal(|ui| {
                            ui.label("Biểu thức Cron:");
                            if ui.text_edit_singleline(expr).changed() {
                                changed = true;
                            }
                        });
                        theme::muted(ui, "Ví dụ: 0 9 * * * = 9:00 hàng ngày.");
                    }
                    // Inline validation on every frame (not only on
                    // change): without it, a half-typed expression
                    // reaches the write-back, fails validate(), and
                    // leaves a stale "Lịch không hợp lệ — chưa lưu"
                    // status banner even after the user fixes it and
                    // the value saves.
                    if let Err(e) = crate::scenario::parse_cron(expr) {
                        error = Some(e);
                    }
                }
                None => {
                    theme::muted(ui, "Chưa có lịch — chọn một mẫu nhanh ở trên.");
                }
            }
            // Timezone (Q7: shown with the schedule, fail-closed).
            ui.horizontal(|ui| {
                ui.label("Múi giờ:");
                if ui.text_edit_singleline(&mut timezone).changed() {
                    changed = true;
                }
            });
            ui.horizontal_wrapped(|ui| {
                for tz in [
                    "Asia/Ho_Chi_Minh",
                    "Asia/Bangkok",
                    "UTC",
                    "Asia/Tokyo",
                    "Europe/London",
                    "America/New_York",
                ] {
                    if ui.small_button(tz).clicked() {
                        timezone = tz.to_string();
                        changed = true;
                    }
                }
            });
            // Next run with timezone shown. Direct call, deliberately
            // not cached: this is the DRAFT schedule being edited
            // (one call per frame for one scenario), and every
            // keystroke changes the schedule anyway.
            if let Some(sc) = &schedule {
                let next = sc.next_after(chrono::Local::now(), &timezone);
                theme::muted(
                    ui,
                    &format!("Lịch tới: {} ({})", next.format("%d/%m/%Y %H:%M"), timezone),
                );
            }
            // Simulation (Group 1): the next 10 runs of the DRAFT
            // schedule with blocked-run warnings. Cached by draft
            // key so a sparse cron is not re-walked every frame.
            ui.separator();
            ui.label(RichText::new(t(self.lang(), "builder.simulation")).strong());
            let key = format!("{i}|{schedule:?}|{timezone}");
            let cached =
                self.sim_cache
                    .as_ref()
                    .and_then(|(k, v)| if *k == key { Some(v.clone()) } else { None });
            let sim_runs = match cached {
                Some(v) => v,
                None => {
                    let draft = self
                        .scenarios
                        .lock()
                        .map(|l| l.get(i).cloned())
                        .unwrap_or_default();
                    let runs = match draft {
                        Some(mut sc) => {
                            sc.schedule = schedule.clone();
                            sc.timezone = timezone.clone();
                            let dest = sc
                                .primary_destination_id()
                                .and_then(|id| self.store.load_destination(id).ok().flatten());
                            let sent = dest
                                .as_ref()
                                .map(|d| self.store.count_sends_today_for_destination(&d.id))
                                .unwrap_or(0);
                            let is_webhook = self.config.send_mode == SendMode::Webhook;
                            let cap = self.config.global_daily_cap;
                            crate::timeline::simulate_scenario(
                                &sc,
                                dest.as_ref(),
                                is_webhook,
                                sent,
                                cap,
                                chrono::Local::now(),
                                10,
                            )
                        }
                        None => Vec::new(),
                    };
                    self.sim_cache = Some((key, runs.clone()));
                    runs
                }
            };
            if sim_runs.is_empty() {
                theme::muted(ui, "Không có lần chạy nào trong 30 ngày tới.");
            } else {
                // Audit M7: when every run is blocked for the same
                // reason, ten identical warnings bury the signal.
                // Show the first three + one summary line instead.
                let (shown, shared_reason) = collapse_sim_runs(&sim_runs);
                for run in &sim_runs[..shown] {
                    ui.horizontal(|ui| {
                        ui.label(run.at.format("%d/%m/%Y %H:%M").to_string());
                        if let Some(reason) = &run.blocked {
                            ui.label(
                                RichText::new(format!("sẽ bỏ qua: {reason}"))
                                    .color(theme::palette().warning)
                                    .small(),
                            );
                        }
                    });
                }
                if let Some(reason) = shared_reason {
                    if sim_runs.len() > shown {
                        theme::muted(
                            ui,
                            &format!(
                                "và {} lần nữa — tất cả sẽ bị bỏ qua vì {}",
                                sim_runs.len() - shown,
                                reason
                            ),
                        );
                    }
                }
            }
            if let Some(e) = &error {
                ui.label(RichText::new(e).color(theme::palette().danger));
            }
        });
        // Keep the session draft in sync with the editor, valid
        // or not, so an invalid half-typed value is kept for the
        // next frame instead of reverting to the saved schedule.
        // (Before the write-back below: its early returns must not
        // skip the sync.)
        self.sched_draft = Some((schedule.clone(), timezone.clone()));
        // Write back (only when valid: schedule validates + timezone parses).
        if changed && error.is_none() {
            if timezone.parse::<chrono_tz::Tz>().is_err() {
                self.set_status(&format!("Múi giờ '{timezone}' không rõ — chưa lưu."));
                return;
            }
            if let Some(sc) = &schedule {
                if let Err(e) = sc.validate() {
                    self.set_status(&format!("Lịch không hợp lệ — chưa lưu: {e}"));
                    return;
                }
            }
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.schedule = schedule;
                    s.timezone = timezone;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// Template library (Q6): save the composed text as a template,
    /// insert a template into this scenario's messages, delete one.
    fn show_template_library(&mut self, ui: &mut egui::Ui, i: usize) {
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "builder.templates"));
            let templates = self.store.load_templates().unwrap_or_default();
            // One row cannot hold the name field plus the long
            // save button in this narrow column (the row widened
            // the card and clipped the note below it — verified by
            // screenshot at 900x600): field above, button below.
            ui.add(egui::TextEdit::singleline(&mut self.template_name).hint_text("Tên mẫu..."));
            {
                let can_save = !self.template_name.trim().is_empty()
                    && !self.new_message.trim().is_empty()
                    && !over_limit(self.new_message.trim());
                if ui
                    .add_enabled(can_save, egui::Button::new("Lưu tin đang soạn thành mẫu"))
                    .clicked()
                {
                    match self
                        .store
                        .save_template(&self.template_name, self.new_message.trim())
                    {
                        Ok(_) => {
                            self.template_name.clear();
                            self.set_status("Đã lưu mẫu.");
                        }
                        Err(e) => self.set_status(&format!("Không lưu được mẫu: {e}")),
                    }
                }
            }
            theme::muted(
                ui,
                "Mẫu được lưu chung cho mọi kịch bản, không chứa secret.",
            );
            if templates.is_empty() {
                theme::muted(ui, "Chưa có mẫu nào.");
            }
            for (id, name, content) in &templates {
                ui.horizontal(|ui| {
                    ui.label(format!("• {name}: {content}"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Xóa").clicked() {
                            self.persist_or_report("xóa được mẫu", self.store.delete_template(id));
                        }
                        if ui.button("Chèn vào kịch bản").clicked() {
                            if let Ok(mut list) = self.scenarios.lock() {
                                if let Some(s) = list.get_mut(i) {
                                    s.messages.push(content.clone());
                                }
                            }
                            if self.save_scenarios_or_report() {
                                self.set_status("Đã chèn mẫu vào kịch bản này.");
                            }
                        }
                    });
                });
            }
        });
    }

    /// Emoji picker (Q10): offline grid from the shortcode table
    /// (inserts the real Unicode character, so the sent message
    /// contains the emoji itself) + custom emoji markup paste.
    fn show_emoji_picker(&mut self, ui: &mut egui::Ui) {
        if ui
            .button(if self.show_emoji_picker {
                "Đóng bảng emoji"
            } else {
                "Emoji"
            })
            .clicked()
        {
            self.show_emoji_picker = !self.show_emoji_picker;
        }
        if !self.show_emoji_picker {
            return;
        }
        theme::card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (_, emoji) in crate::preview::EMOJI_PICKER_LIST {
                    if ui.button(*emoji).clicked() {
                        self.new_message.push_str(emoji);
                    }
                }
            });
            ui.separator();
            ui.label("Emoji tùy chỉnh (dán <:tên:id> hoặc URL CDN):");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.custom_emoji_input)
                        .hint_text("<:name:123456789>"),
                );
                if ui.button("Chèn").clicked() && !self.custom_emoji_input.trim().is_empty() {
                    self.new_message.push_str(self.custom_emoji_input.trim());
                    self.custom_emoji_input.clear();
                }
            });
            ui.label(
                RichText::new("Chỉ hiện trong Discord nếu server có emoji đó.")
                    .small()
                    .color(theme::palette().text_muted),
            )
            .on_hover_text(
                "Webhook dùng emoji của server chứa kênh. Xem trước hiện nguyên văn markup.",
            );
        });
    }

    /// Embed composer (Q8, extended by idea #8): up to 10 rich
    /// embeds per scenario, sent with every message. Limits are
    /// shown live (per embed AND the 6000-char total across all
    /// of them); drafts save as edited, and validation gates
    /// enabling/sending instead of the editor.
    /// Advanced tab (audit H1/M10): every send option in ONE card,
    /// one row per option, with each composer expanding inline under
    /// its checkbox. Previously each option was its own large card
    /// (title + padding) for a single checkbox. The four composers
    /// below render bare into this card.
    fn show_send_options_card(&mut self, ui: &mut egui::Ui, i: usize) {
        theme::card(ui, |ui| {
            theme::section_title(ui, "Tùy chọn gửi");
            // Silent send (moved here from the message tab's content
            // source: it is a send option, not message content).
            let mut silent = self
                .scenarios
                .lock()
                .map(|l| l.get(i).map(|s| s.silent_send).unwrap_or(false))
                .unwrap_or(false);
            if ui
                .checkbox(&mut silent, "Gửi im lặng (không tạo thông báo)")
                .changed()
            {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        s.silent_send = silent;
                        self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                    }
                }
            }
            ui.separator();
            self.show_embed_composer(ui, i);
            ui.separator();
            self.show_poll_composer(ui, i);
            ui.separator();
            self.show_edit_mode_section(ui, i);
            ui.separator();
            self.show_attachments_section(ui, i);
        });
    }

    fn show_embed_composer(&mut self, ui: &mut egui::Ui, i: usize) {
        let mut embeds = self
            .scenarios
            .lock()
            .map(|l| l.get(i).map(|s| s.embeds.clone()).unwrap_or_default())
            .unwrap_or_default();
        let mut changed = false;
        let mut error: Option<String> = None;
        let mut enabled = !embeds.is_empty();
        if ui.checkbox(&mut enabled, "Gửi kèm embed").changed() {
            if enabled {
                if embeds.is_empty() {
                    embeds.push(crate::embed::Embed::default());
                }
            } else {
                embeds.clear();
            }
            changed = true;
        }
        if enabled {
            let mut to_remove: Option<usize> = None;
            for (idx, embed) in embeds.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(theme::semibold(&format!("Embed {}", idx + 1), 15.0));
                    if ui.button("Xóa embed này").clicked() {
                        to_remove = Some(idx);
                    }
                });
                Self::show_embed_editor(ui, embed, &mut changed, &mut error);
                ui.separator();
            }
            if let Some(idx) = to_remove {
                embeds.remove(idx);
                changed = true;
            }
            if embeds.len() < crate::embed::EMBED_MAX_COUNT && ui.button("+ Thêm embed").clicked()
            {
                embeds.push(crate::embed::Embed::default());
                changed = true;
            }
            let total: usize = embeds.iter().map(|e| e.total_chars()).sum();
            theme::muted(
                ui,
                &format!(
                    "Tổng tất cả embed: {total}/6000 ký tự (giới hạn của Discord, tính chung).",
                ),
            );
            if let Err(validation) = crate::embed::validate_embeds(&embeds) {
                ui.label(RichText::new(validation).color(theme::palette().danger));
            }
        }
        if let Some(e) = &error {
            ui.label(RichText::new(e).color(theme::palette().danger));
        }
        if changed && error.is_none() {
            // Drafts save unconditionally: the composer is an
            // editor, not a gate. An invalid embed set cannot be
            // ENABLED or SENT (validate_inner rejects it), but
            // the draft must persist across frames — otherwise
            // the enable checkbox unchecks itself on the next
            // frame and the composer can never be filled in.
            // (This was a latent Q8 bug: the old fail-closed
            // save made the composer un-enterable.)
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.embeds = embeds;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// The field editor + preview for ONE embed. Shared by every
    /// embed in the composer; touches no app state.
    fn show_embed_editor(
        ui: &mut egui::Ui,
        e: &mut crate::embed::Embed,
        changed: &mut bool,
        error: &mut Option<String>,
    ) {
        ui.horizontal(|ui| {
            ui.label("Tiêu đề (tối đa 256):");
            if ui.text_edit_singleline(&mut e.title).changed() {
                *changed = true;
            }
        });
        ui.label("Mô tả (tối đa 4096):");
        if ui
            .add(
                egui::TextEdit::multiline(&mut e.description)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            )
            .changed()
        {
            *changed = true;
        }
        ui.horizontal(|ui| {
            ui.label("Tác giả (tối đa 256):");
            if ui.text_edit_singleline(&mut e.author_name).changed() {
                *changed = true;
            }
        });
        ui.horizontal(|ui| {
            ui.label("Link tiêu đề (https, để trống = không link):");
            if ui.text_edit_singleline(&mut e.url).changed() {
                *changed = true;
            }
        });
        ui.horizontal(|ui| {
            ui.label("Ảnh lớn (URL https, để trống = không ảnh):");
            if ui.text_edit_singleline(&mut e.image_url).changed() {
                *changed = true;
            }
        });
        ui.horizontal(|ui| {
            ui.label("Ảnh nhỏ góc phải (URL https):");
            if ui.text_edit_singleline(&mut e.thumbnail_url).changed() {
                *changed = true;
            }
        });
        // Color: hex field + presets.
        let mut hex = e.color.map(|c| format!("{c:06X}")).unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label("Màu (hex RRGGBB, để trống = mặc định):");
            if ui.text_edit_singleline(&mut hex).changed() {
                let hex_trim = hex.trim().trim_start_matches('#');
                if hex_trim.is_empty() {
                    e.color = None;
                    *changed = true;
                } else if hex_trim.len() == 6 && u32::from_str_radix(hex_trim, 16).is_ok() {
                    e.color = u32::from_str_radix(hex_trim, 16).ok();
                    *changed = true;
                } else {
                    *error = Some("Màu phải là 6 ký tự hex (vd: 5865F2).".to_string());
                }
            }
            for (label, value) in [
                ("Tím Discord", 0x5865F2u32),
                ("Xanh", 0x57F287),
                ("Đỏ", 0xED4245),
                ("Vàng", 0xFEE75C),
                ("Tím", 0x9B59B6),
            ] {
                if ui.small_button(label).clicked() {
                    e.color = Some(value);
                    *changed = true;
                }
            }
        });
        ui.label("Các trường (tối đa 25, tên 256 / giá trị 1024):");
        let mut to_remove: Option<usize> = None;
        for (idx, field) in e.fields.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut field.name).hint_text("Tên trường"));
                ui.add(egui::TextEdit::singleline(&mut field.value).hint_text("Giá trị"));
                ui.checkbox(&mut field.inline, "Cùng hàng");
                if ui.button("Xóa").clicked() {
                    to_remove = Some(idx);
                }
            });
        }
        if let Some(idx) = to_remove {
            e.fields.remove(idx);
            *changed = true;
        }
        if e.fields.len() < crate::embed::EMBED_MAX_FIELDS && ui.button("+ Thêm trường").clicked()
        {
            e.fields.push(crate::embed::EmbedField::default());
            *changed = true;
        }
        ui.horizontal(|ui| {
            ui.label("Chân trang (tối đa 2048):");
            if ui.text_edit_singleline(&mut e.footer_text).changed() {
                *changed = true;
            }
        });
        theme::muted(ui, &format!("Embed này: {}/6000 ký tự.", e.total_chars()));
        if let Err(validation) = e.validate() {
            ui.label(RichText::new(validation).color(theme::palette().danger));
        }
        // Preview card.
        ui.add_space(4.0);
        theme::card(ui, |ui| {
            if let Some(color) = e.color {
                ui.label(
                    RichText::new(format!("■ Màu #{color:06X}"))
                        .color(theme::palette().text_secondary),
                );
            }
            if !e.author_name.trim().is_empty() {
                theme::muted(ui, &e.author_name);
            }
            if !e.title.trim().is_empty() {
                ui.label(theme::semibold(&e.title, 16.0));
            }
            if !e.url.trim().is_empty() {
                theme::muted(ui, &format!("Liên kết: {}", e.url));
            }
            if !e.description.trim().is_empty() {
                ui.label(&e.description);
            }
            for field in &e.fields {
                ui.horizontal(|ui| {
                    ui.label(theme::semibold(&field.name, 14.0));
                    ui.label(&field.value);
                });
            }
            if !e.footer_text.trim().is_empty() {
                theme::muted(ui, &e.footer_text);
            }
            if !e.thumbnail_url.trim().is_empty() {
                theme::muted(ui, &format!("Ảnh nhỏ: {}", e.thumbnail_url));
            }
            if !e.image_url.trim().is_empty() {
                theme::muted(ui, &format!("Ảnh lớn: {}", e.image_url));
            }
        });
    }

    /// Poll composer (idea #3): one poll per scenario, sent with
    /// every message. Limits are shown live; drafts save as
    /// edited, and validation gates enabling/sending instead of
    /// the editor. Results are NOT readable via webhook — the
    /// note says so.
    fn show_poll_composer(&mut self, ui: &mut egui::Ui, i: usize) {
        let mut poll = self
            .scenarios
            .lock()
            .map(|l| l.get(i).and_then(|s| s.poll.clone()))
            .unwrap_or(None);
        let mut changed = false;
        let mut enabled = poll.is_some();
        if ui
            .checkbox(&mut enabled, "Gửi kèm bình chọn")
            .on_hover_text("Bình chọn có thể gửi kèm tin nhắn trống.")
            .changed()
        {
            poll = if enabled {
                Some(crate::poll::Poll::default())
            } else {
                None
            };
            changed = true;
        }
        if let Some(p) = &mut poll {
            ui.horizontal(|ui| {
                ui.label("Câu hỏi (tối đa 300):");
                if ui.text_edit_singleline(&mut p.question).changed() {
                    changed = true;
                }
            });
            ui.label("Đáp án (2–10, mỗi đáp án tối đa 55 ký tự):");
            let mut to_remove: Option<usize> = None;
            // Length read before the mutable iteration: the
            // remove button must not borrow `p.answers` again.
            let n_answers = p.answers.len();
            for (idx, answer) in p.answers.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(format!("{}.", idx + 1));
                    if ui.text_edit_singleline(answer).changed() {
                        changed = true;
                    }
                    if n_answers > crate::poll::POLL_MIN_ANSWERS && ui.button("Xóa").clicked() {
                        to_remove = Some(idx);
                    }
                });
            }
            if let Some(idx) = to_remove {
                p.answers.remove(idx);
                changed = true;
            }
            if p.answers.len() < crate::poll::POLL_MAX_ANSWERS
                && ui.button("+ Thêm đáp án").clicked()
            {
                p.answers.push(String::new());
                changed = true;
            }
            ui.horizontal(|ui| {
                ui.label("Hết hạn sau:");
                if ui
                    .add(
                        egui::DragValue::new(&mut p.duration_hours)
                            .range(1..=168)
                            .suffix(" giờ"),
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .checkbox(&mut p.allow_multiselect, "Cho chọn nhiều đáp án")
                    .changed()
                {
                    changed = true;
                }
            });
            if let Err(validation) = p.validate() {
                ui.label(RichText::new(validation).color(theme::palette().danger));
            }
            theme::muted(
                ui,
                "Kết quả bình chọn không đọc được qua webhook — xem trên Discord.",
            );
        }
        if changed {
            // Drafts save unconditionally (same reason as the
            // embed composer): an invalid poll cannot be enabled
            // or sent, but the draft must persist across frames.
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.poll = poll;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// Edit-in-place section (idea #2): toggle + explanation + the
    /// remembered message ids + a "forget" button. Reads the
    /// scenario into locals, edits, and writes back when changed
    /// (same pattern as the composers).
    fn show_edit_mode_section(&mut self, ui: &mut egui::Ui, i: usize) {
        let (mut edit_on, remembered) = self
            .scenarios
            .lock()
            .map(|l| {
                l.get(i)
                    .map(|s| (s.edit_last_message, s.last_message_ids.len()))
                    .unwrap_or((false, 0))
            })
            .unwrap_or((false, 0));
        let mut changed = false;
        let mut forget = false;
        if ui
                .checkbox(
                    &mut edit_on,
                    "Mỗi lần chạy sửa tin nhắn cũ thay vì gửi tin mới",
                )
                .on_hover_text(
                    "Chỉ nội dung và embed được sửa — bình chọn và tệp đính kèm chỉ đi kèm tin gửi mới.",
                )
                .changed()
            {
                changed = true;
            }
        theme::muted(
            ui,
            "Lần đầu vẫn gửi tin mới; các lần sau sửa tin đó. Tin đã xóa thì gửi mới.",
        );
        if remembered > 0 {
            ui.horizontal(|ui| {
                theme::muted(ui, &format!("Đang nhớ {remembered} tin nhắn."));
                if ui.button("Quên tin nhắn cũ").clicked() {
                    forget = true;
                }
            });
            theme::muted(ui, "Quên xong, lần chạy tới sẽ gửi tin mới.");
        }
        if changed || forget {
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.edit_last_message = edit_on;
                    if forget {
                        s.last_message_ids.clear();
                    }
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// Attachments section (idea #4): editable path list with a
    /// per-file status (exists/size/missing/oversize), an add row,
    /// and remove buttons. Paths are edited in a local draft and
    /// written back when changed (same pattern as the composers).
    /// Status checks are plain `metadata` calls — cheap for a
    /// handful of files, and they never read file contents.
    fn show_attachments_section(&mut self, ui: &mut egui::Ui, i: usize) {
        let mut paths: Vec<String> = self
            .scenarios
            .lock()
            .map(|l| l.get(i).map(|s| s.attachments.clone()).unwrap_or_default())
            .unwrap_or_default();
        let mut changed = false;
        let mut remove: Option<usize> = None;
        ui.label(theme::semibold("Tệp đính kèm", 15.0))
            .on_hover_text(
                "Tệp đi kèm mỗi tin gửi mới, không đi kèm khi sửa tin cũ. File không đi kèm khi xuất cấu hình.",
            );
        theme::muted(
            ui,
            "Tối đa 10 tệp, mỗi tệp tối đa 8 MB; chỉ đường dẫn được lưu.",
        );
        for (idx, path) in paths.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::TextEdit::singleline(path)
                            .hint_text("/đường/dẫn/tới/file.png")
                            .desired_width(260.0),
                    )
                    .changed()
                {
                    changed = true;
                }
                // Per-file status, computed fresh each frame.
                let status = attachment_status(path.trim());
                match status {
                    AttachmentStatus::Ok(size) => {
                        theme::muted(ui, &format_bytes(size));
                    }
                    AttachmentStatus::Missing => {
                        ui.label(
                            RichText::new("không tìm thấy — sẽ bị bỏ qua")
                                .color(theme::palette().danger),
                        );
                    }
                    AttachmentStatus::Oversize(size) => {
                        ui.label(
                            RichText::new(format!(
                                "{} — quá 8 MB, sẽ bị bỏ qua",
                                format_bytes(size)
                            ))
                            .color(theme::palette().danger),
                        );
                    }
                    AttachmentStatus::NotAFile => {
                        ui.label(
                            RichText::new("không phải file — sẽ bị bỏ qua")
                                .color(theme::palette().danger),
                        );
                    }
                    AttachmentStatus::Empty => {}
                }
                if ui.button("x").clicked() {
                    remove = Some(idx);
                }
            });
        }
        if let Some(idx) = remove {
            paths.remove(idx);
            changed = true;
        }
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.new_attachment_path)
                    .hint_text("Đường dẫn file mới…")
                    .desired_width(260.0),
            );
            let can_add = !self.new_attachment_path.trim().is_empty() && paths.len() < 10;
            if ui
                .add_enabled(can_add, egui::Button::new("+ Thêm tệp"))
                .clicked()
            {
                paths.push(self.new_attachment_path.trim().to_string());
                self.new_attachment_path.clear();
                changed = true;
            }
            theme::muted(ui, &format!("{}/10 tệp", paths.len()));
        });
        if changed {
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.attachments = paths;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// Discord-style preview of the message being composed (QoL Q1):
    /// markdown segments, emoji shortcodes expanded for display, and
    /// a live character counter. Empty input shows nothing.
    fn show_message_preview(&self, ui: &mut egui::Ui) {
        if self.new_message.trim().is_empty() {
            return;
        }
        let raw = self.new_message.trim();
        let count = char_count(raw);
        let too_long = count > crate::preview::DISCORD_CONTENT_LIMIT;
        ui.horizontal(|ui| {
            ui.label("Xem trước:");
            let counter = format!("{count}/2000 ký tự");
            if too_long {
                ui.label(RichText::new(counter).color(theme::palette().danger));
            } else {
                theme::muted(ui, &counter);
            }
        });
        theme::card(ui, |ui| {
            // Expand shortcodes for display only; the sent text keeps
            // exactly what the user typed (see preview.rs).
            let expanded = expand_shortcodes(raw);
            ui.horizontal_wrapped(|ui| {
                for seg in parse_markdown(&expanded) {
                    let mut text = RichText::new(seg.text);
                    if seg.bold {
                        text = text.strong();
                    }
                    if seg.italic {
                        text = text.italics();
                    }
                    if seg.strike {
                        text = text.strikethrough();
                    }
                    if seg.underline {
                        text = text.underline();
                    }
                    if seg.code {
                        text = text.monospace();
                    }
                    ui.label(text);
                }
            });
        });
        theme::muted(
            ui,
            "Xem trước hiển thị emoji từ :tên:; tin gửi đi giữ nguyên văn bản đã gõ.",
        );
    }

    /// Editor panel for the selected `ActionSendCommand` node: kind,
    /// name, prefix/args or slash application/options, plus a Test
    /// button. Reads the node config into a local `CommandConfig`,
    /// edits it, and writes it back when changed (same pattern as
    /// channel_id above).
    fn show_command_editor(&mut self, ui: &mut egui::Ui, i: usize) {
        let Some(sel_id) = self.selected_node.clone() else {
            return;
        };
        let mut cfg_opt: Option<CommandConfig> = None;
        if let Ok(list) = self.scenarios.lock() {
            if let Some(s) = list.get(i) {
                if let Some(n) = s.nodes.iter().find(|n| n.id == sel_id) {
                    if n.kind == NodeKind::ActionSendCommand {
                        cfg_opt = Some(CommandConfig::from_node(n));
                    }
                }
            }
        }
        let Some(mut cfg) = cfg_opt else {
            return;
        };
        ui.separator();
        theme::section_title(ui, "Lệnh Discord");
        let mut is_slash = cfg.is_slash();
        egui::ComboBox::from_label("Loại lệnh")
            .selected_text(if is_slash {
                "Slash (/daily)"
            } else {
                "Lệnh thường (!rank)"
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut is_slash, false, "Lệnh thường (!rank)");
                ui.selectable_value(&mut is_slash, true, "Slash (/daily)");
            });
        cfg.kind = if is_slash {
            "slash".to_string()
        } else {
            "prefix".to_string()
        };
        ui.horizontal(|ui| {
            ui.label("Tên lệnh:");
            ui.add(egui::TextEdit::singleline(&mut cfg.name).hint_text("vd: daily, rank"));
        });
        if is_slash {
            ui.horizontal(|ui| {
                ui.label("Application ID:");
                ui.add(
                    egui::TextEdit::singleline(&mut cfg.application_id)
                        .hint_text("ID của bot (bắt buộc)"),
                );
            });
            ui.horizontal(|ui| {
                ui.label("Command ID:");
                ui.add(
                    egui::TextEdit::singleline(&mut cfg.command_id).hint_text("để trống để tự tìm"),
                );
            });
            ui.horizontal(|ui| {
                ui.label("Phiên bản:");
                ui.add(
                    egui::TextEdit::singleline(&mut cfg.version).hint_text("để trống để tự tìm"),
                );
            });
            ui.label("Tham số:");
            let mut opt_remove: Option<usize> = None;
            let mut child_remove: Option<(usize, usize)> = None;
            let mut child_add: Option<(usize, u8)> = None;
            for oi in 0..cfg.options.len() {
                let top_kind = cfg.options[oi].kind;
                let is_container = matches!(top_kind, 1 | 2);
                // Wrapped: name + kind + value + remove exceeds
                // the editor column at narrow windows (same
                // ScrollArea feedback-loop class).
                ui.horizontal_wrapped(|ui| {
                    let opt = &mut cfg.options[oi];
                    ui.add(
                        egui::TextEdit::singleline(&mut opt.name)
                            .hint_text(if is_container {
                                "tên lệnh con"
                            } else {
                                "tên"
                            })
                            .desired_width(90.0),
                    );
                    let mut kind = opt.kind;
                    egui::ComboBox::from_id_salt(format!("cmd_opt_kind_{oi}"))
                        .selected_text(slash_option_kind_label(kind))
                        .show_ui(ui, |ui| {
                            for (k, label) in SLASH_OPTION_KINDS {
                                ui.selectable_value(&mut kind, *k, *label);
                            }
                        });
                    // Kind switched to/from a container: drop the
                    // stale side (a container carries no value; a
                    // leaf carries no children).
                    if kind != opt.kind {
                        if matches!(kind, 1 | 2) {
                            opt.value.clear();
                        } else {
                            opt.options.clear();
                        }
                        opt.kind = kind;
                    }
                    if !matches!(opt.kind, 1 | 2) {
                        ui.add(
                            egui::TextEdit::singleline(&mut opt.value)
                                .hint_text("giá trị")
                                .desired_width(110.0),
                        );
                    }
                    if ui.button("x").clicked() {
                        opt_remove = Some(oi);
                    }
                });
                if is_container {
                    // Children, indented: leaf kinds inside a
                    // subcommand, only subcommands inside a group.
                    let child_kinds: &[(u8, &str)] = if top_kind == 2 {
                        &[(1, "Lệnh con")]
                    } else {
                        SLASH_LEAF_OPTION_KINDS
                    };
                    for ci in 0..cfg.options[oi].options.len() {
                        ui.horizontal_wrapped(|ui| {
                            ui.add_space(16.0);
                            let child = &mut cfg.options[oi].options[ci];
                            ui.add(
                                egui::TextEdit::singleline(&mut child.name)
                                    .hint_text("tên")
                                    .desired_width(90.0),
                            );
                            let mut kind = child.kind;
                            egui::ComboBox::from_id_salt(format!("cmd_opt_child_kind_{oi}_{ci}"))
                                .selected_text(slash_option_kind_label(kind))
                                .show_ui(ui, |ui| {
                                    for (k, label) in child_kinds {
                                        ui.selectable_value(&mut kind, *k, *label);
                                    }
                                });
                            if kind != child.kind {
                                if matches!(kind, 1 | 2) {
                                    child.value.clear();
                                } else {
                                    child.options.clear();
                                }
                                child.kind = kind;
                            }
                            if !matches!(child.kind, 1 | 2) {
                                ui.add(
                                    egui::TextEdit::singleline(&mut child.value)
                                        .hint_text("giá trị")
                                        .desired_width(110.0),
                                );
                            }
                            if ui.button("x").clicked() {
                                child_remove = Some((oi, ci));
                            }
                        });
                    }
                    let (add_label, add_kind) = if top_kind == 2 {
                        ("+ Thêm lệnh con", 1u8)
                    } else {
                        ("+ Thêm tham số con", 3u8)
                    };
                    if ui.button(add_label).clicked() {
                        child_add = Some((oi, add_kind));
                    }
                }
            }
            if let Some((oi, ci)) = child_remove {
                cfg.options[oi].options.remove(ci);
            }
            if let Some((oi, kind)) = child_add {
                cfg.options[oi].options.push(SlashOption {
                    kind,
                    ..Default::default()
                });
            }
            if let Some(oi) = opt_remove {
                cfg.options.remove(oi);
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("+ Thêm tham số").clicked() {
                    cfg.options.push(SlashOption::default());
                }
                if ui.button("+ Thêm lệnh con").clicked() {
                    cfg.options.push(SlashOption {
                        kind: 1,
                        ..Default::default()
                    });
                }
                if ui.button("+ Thêm nhóm lệnh con").clicked() {
                    cfg.options.push(SlashOption {
                        kind: 2,
                        ..Default::default()
                    });
                }
            });
            theme::muted(
                ui,
                "Lệnh slash cần Application ID của bot. Command ID để trống sẽ tự tìm theo tên; nếu không tìm được, hãy dán ID thủ công. Mỗi lần chạy sẽ chạy tất cả các bước Gửi lệnh theo thứ tự.",
            );
        } else {
            ui.horizontal(|ui| {
                ui.label("Tiền tố:");
                ui.add(
                    egui::TextEdit::singleline(&mut cfg.prefix)
                        .hint_text("!")
                        .desired_width(40.0),
                );
            });
            ui.label("Tham số:");
            let mut arg_remove: Option<usize> = None;
            for (ai, arg) in cfg.args.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(arg).hint_text("tham số"));
                    if ui.button("x").clicked() {
                        arg_remove = Some(ai);
                    }
                });
            }
            if let Some(ai) = arg_remove {
                cfg.args.remove(ai);
            }
            if ui.button("+ Thêm tham số").clicked() {
                cfg.args.push(String::new());
            }
            ui.label(format!("Xem trước: {}", cfg.compose_prefix()));
        }
        if self.config.send_mode == SendMode::Webhook {
            theme::muted(
                ui,
                "Chế độ Webhook không gửi được lệnh — chuyển sang chế độ Tài khoản để dùng lệnh.",
            );
        }
        ui.horizontal(|ui| {
            let enabled = self.config.send_mode != SendMode::Webhook;
            if ui
                .add_enabled(enabled, egui::Button::new("Test lệnh"))
                .clicked()
            {
                self.test_command(i, &sel_id);
            }
            theme::muted(ui, "Gửi thử lệnh này một lần ngay bây giờ.");
        });
        // Write back when changed (same pattern as channel_id).
        if let Ok(mut list) = self.scenarios.lock() {
            if let Some(s) = list.get_mut(i) {
                if let Some(n) = s.nodes.iter_mut().find(|n| n.id == sel_id) {
                    let new_cfg = serde_json::to_value(&cfg).unwrap_or_default();
                    if n.config != new_cfg {
                        n.config = new_cfg;
                        self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                    }
                }
            }
        }
    }

    /// Editor panel for the selected `UtilityCallApi` node (idea
    /// #5): HTTPS URL (saved via the secret store, never shown in
    /// plaintext after saving), variable name, JSON field path,
    /// timeout, and failure policy. Reads the node config into a
    /// local `ApiCallConfig`, edits it, and writes it back when
    /// changed (same pattern as the command editor).
    fn show_api_editor(&mut self, ui: &mut egui::Ui, i: usize) {
        let Some(sel_id) = self.selected_node.clone() else {
            return;
        };
        let mut cfg_opt: Option<ApiCallConfig> = None;
        if let Ok(list) = self.scenarios.lock() {
            if let Some(s) = list.get(i) {
                if let Some(n) = s.nodes.iter().find(|n| n.id == sel_id) {
                    if n.kind == NodeKind::UtilityCallApi {
                        cfg_opt = Some(ApiCallConfig::from_node(n));
                    }
                }
            }
        }
        let Some(mut cfg) = cfg_opt else {
            return;
        };
        ui.separator();
        theme::section_title(ui, "Lấy dữ liệu từ đường link");
        theme::muted(
            ui,
            "Mỗi lần chạy, Nicord tải JSON từ địa chỉ này và đưa một trường vào biến mẫu. Chỉ dùng https. Địa chỉ có thể chứa khóa API nên được lưu mã hóa và không bao giờ hiện lại.",
        );
        if cfg.url_ref.trim().is_empty() {
            theme::muted(ui, "Chưa có địa chỉ nào được lưu.");
        } else if cfg.url_host.trim().is_empty() {
            theme::muted(ui, "Đã lưu một địa chỉ (máy này).");
        } else {
            theme::muted(
                ui,
                &format!("Đã lưu địa chỉ cho host {}.", cfg.url_host.trim()),
            );
        }
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.api_url_input)
                    .hint_text("https://api.example.com/data?key=...")
                    .password(true)
                    .desired_width(300.0),
            );
            if ui.button("Lưu địa chỉ").clicked() {
                let input = self.api_url_input.trim().to_string();
                match crate::apidata::parse_api_url(&input) {
                    Ok(host) => {
                        match store_secret(&api_url_entry(&sel_id), &input) {
                            Ok(stored) => {
                                // Best-effort cleanup of the previous
                                // entry (a re-save replaces it).
                                if !cfg.url_ref.trim().is_empty() {
                                    delete_secret(&cfg.url_ref);
                                }
                                cfg.url_ref = stored;
                                cfg.url_host = host;
                                self.api_url_input.clear();
                                self.set_status("Đã lưu địa chỉ API (mã hóa).");
                            }
                            Err(e) => {
                                self.set_status(&format!("Không lưu được địa chỉ API: {e}"));
                            }
                        }
                    }
                    Err(e) => self.set_status(&format!("Địa chỉ API không hợp lệ: {e}")),
                }
            }
            if !cfg.url_ref.trim().is_empty() && ui.button("Xóa địa chỉ").clicked() {
                delete_secret(&cfg.url_ref);
                cfg.url_ref.clear();
                cfg.url_host.clear();
                self.set_status("Đã xóa địa chỉ API.");
            }
        });
        ui.horizontal(|ui| {
            ui.label("Biến mẫu:");
            ui.add(
                egui::TextEdit::singleline(&mut cfg.variable)
                    .hint_text("temp")
                    .desired_width(120.0),
            );
            theme::muted(ui, "dùng trong tin nhắn như {{temp}}");
        });
        ui.horizontal(|ui| {
            ui.label("Trường JSON:");
            ui.add(
                egui::TextEdit::singleline(&mut cfg.field_path)
                    .hint_text("weather.temp")
                    .desired_width(180.0),
            );
            theme::muted(ui, "đường dẫn chấm, số là vị trí trong mảng");
        });
        ui.horizontal(|ui| {
            ui.label("Chờ tối đa (giây):");
            ui.add(egui::DragValue::new(&mut cfg.timeout_secs).range(1..=60));
            theme::muted(ui, "quá thời gian coi như lỗi");
        });
        let mut policy_empty = cfg.effective_on_failure() == "empty";
        egui::ComboBox::from_label("Khi lấy dữ liệu lỗi")
            .selected_text(if policy_empty {
                "Gửi với giá trị rỗng"
            } else {
                "Bỏ lượt này"
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut policy_empty, false, "Bỏ lượt này (ghi vào lịch sử)");
                ui.selectable_value(&mut policy_empty, true, "Gửi với giá trị rỗng");
            });
        cfg.on_failure = if policy_empty {
            "empty".to_string()
        } else {
            "skip".to_string()
        };
        if let Err(e) = cfg.validate() {
            ui.label(RichText::new(e).color(theme::palette().danger));
        }
        // Write back when changed (same pattern as the command editor).
        if let Ok(mut list) = self.scenarios.lock() {
            if let Some(s) = list.get_mut(i) {
                if let Some(n) = s.nodes.iter_mut().find(|n| n.id == sel_id) {
                    let new_cfg = serde_json::to_value(&cfg).unwrap_or_default();
                    if n.config != new_cfg {
                        n.config = new_cfg;
                        self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                    }
                }
            }
        }
    }

    /// Pinned action bar under the Builder editor: Validate, node
    /// buttons, Export/Import. Kept outside the editor's ScrollArea
    /// so the key actions are always visible in the 700 px window.
    /// Pinned action bar (audit H1/M8): ONE row — validate + an
    /// "add step" menu. Import/export used to take three more rows
    /// here; they moved to the Messages tab's File menu.
    fn show_builder_actions(&mut self, ui: &mut egui::Ui, i: usize) {
        theme::slim_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                if theme::primary_button(ui, "Kiểm tra hợp lệ").clicked() {
                    let result = self
                        .scenarios
                        .lock()
                        .ok()
                        .and_then(|l| l.get(i).map(|s| s.validate()));
                    match result {
                        Some(Ok(())) => self.set_status_with_kind(
                            "Hợp lệ: kịch bản đủ điều kiện chạy, chưa gửi gì.",
                            crate::theme::BannerKind::Success,
                        ),
                        Some(Err(e)) => self.set_status_with_kind(
                            &format!("Kiểm tra thất bại: {e}"),
                            crate::theme::BannerKind::Danger,
                        ),
                        None => self.set_status("Chưa chọn kịch bản nào."),
                    }
                }
                ui.menu_button("+ Thêm bước", |ui| {
                    let mut add: Option<NodeKind> = None;
                    if ui.button("Gửi tin nhắn").clicked() {
                        add = Some(NodeKind::ActionSendMessage);
                    }
                    if ui.button("Gửi lệnh").clicked() {
                        add = Some(NodeKind::ActionSendCommand);
                    }
                    if ui.button("Chờ").clicked() {
                        add = Some(NodeKind::UtilityWait);
                    }
                    if ui.button("Lấy dữ liệu").clicked() {
                        add = Some(NodeKind::UtilityCallApi);
                    }
                    if let Some(kind) = add {
                        if let Ok(mut list) = self.scenarios.lock() {
                            if let Some(s) = list.get_mut(i) {
                                s.nodes.push(Node::new(kind));
                            }
                        }
                        self.save_scenarios_or_report();
                        ui.close_menu();
                    }
                });
            });
        });
    }

    /// Export the selected scenario to `nicord-export-<id>.json` in
    /// the config dir (Group 2 flow, moved here from the pinned
    /// action bar — audit M8).
    fn export_scenario_to_file(&mut self, i: usize) {
        let path = config_dir().join(format!(
            "nicord-export-{}.json",
            self.scenarios
                .lock()
                .ok()
                .and_then(|l| l.get(i).map(|s| s.id.clone()))
                .unwrap_or_default()
        ));
        let result = self.scenarios.lock().ok().and_then(|l| {
            l.get(i).map(|s| {
                serde_json::to_string_pretty(s)
                    .map_err(|e| e.to_string())
                    .and_then(|j| std::fs::write(&path, j).map_err(|e| e.to_string()))
            })
        });
        match result {
            Some(Ok(())) => {
                restrict_permissions(&path);
                self.set_status(&format!("Đã xuất ra {}", path.display()))
            }
            Some(Err(e)) => self.set_status(&format!("Xuất thất bại: {e}")),
            None => self.set_status("Chưa chọn kịch bản nào."),
        }
    }

    /// Import a scenario from `self.import_path` (Group 2 / QoL Q3:
    /// analyse first, import only when the file is usable).
    fn import_scenario_from_path(&mut self) {
        let path = self.import_path.trim().to_string();
        match crate::backup::read_import_file(std::path::Path::new(&path)) {
            Ok(text) => {
                let is_webhook = self.config.send_mode == SendMode::Webhook;
                // QoL Q3: analyse first (warnings + validation),
                // import only when the file is usable.
                let (scenario, warnings) = analyze_import(&text, is_webhook);
                self.import_warnings = warnings;
                let Some(mut imported) = scenario else {
                    self.set_status("Nhập bị chặn — xem cảnh báo trong phần sửa.");
                    return;
                };
                imported.id = uuid::Uuid::new_v4().to_string();
                imported.enabled = false;
                let mut ok = true;
                if !is_webhook {
                    if let Ok(list) = self.scenarios.lock() {
                        let mut hypo = list.clone();
                        // Check the violation as if enabled: a disabled
                        // import never counts, so check the enabled form.
                        let mut as_enabled = imported.clone();
                        as_enabled.enabled = true;
                        hypo.push(as_enabled);
                        if let Some(v) = channels_violation(&hypo) {
                            self.set_status(&format!("Nhập bị chặn: {v}"));
                            ok = false;
                        }
                    }
                }
                if ok {
                    if let Ok(mut list) = self.scenarios.lock() {
                        list.push(imported);
                    }
                    if self.save_scenarios_or_report() {
                        let n = self.import_warnings.len();
                        if n == 0 {
                            self.set_status("Đã nhập kịch bản (đang tắt — bật để chạy).");
                        } else {
                            self.set_status(&format!(
                                "Đã nhập kịch bản với {n} cảnh báo — xem trong phần sửa (đang tắt — bật để chạy)."
                            ));
                        }
                    }
                }
            }
            Err(e) => self.set_status(&format!("Không đọc được file nhập: {e}")),
        }
    }

    /// File menu at the end of the Messages tab (audit M8).
    /// Export/import used to take three pinned rows in the action
    /// bar. The exported-file list picks the import path; the
    /// manual path field stays as a fallback line below. A native
    /// file dialog would need a new dependency (`rfd`, whose Linux
    /// backend is GTK or a desktop portal — a CI risk on all three
    /// OSes), so the list + the manual path cover the same need
    /// with no new dependency.
    fn show_scenario_file_menu(&mut self, ui: &mut egui::Ui, i: usize) {
        let exported = exported_scenario_files();
        ui.horizontal(|ui| {
            ui.menu_button("File", |ui| {
                if ui.button("Lưu kịch bản ra file").clicked() {
                    self.export_scenario_to_file(i);
                    ui.close_menu();
                }
                if ui.button("Nhập kịch bản").clicked() {
                    self.import_scenario_from_path();
                    ui.close_menu();
                }
                if !exported.is_empty() {
                    ui.separator();
                    for name in &exported {
                        if ui.button(name).clicked() {
                            self.import_path = config_dir().join(name).display().to_string();
                        }
                    }
                }
            });
            if exported.is_empty() {
                // One line at 900 px: the longer version wrapped to
                // two lines and pushed the import field past the
                // window bottom (the path hint below already says
                // where to paste a path).
                theme::muted(ui, "Chưa có file kịch bản đã xuất.");
            }
        });
        ui.add(
            egui::TextEdit::singleline(&mut self.import_path)
                .hint_text("Hoặc dán đường dẫn file .json đã xuất"),
        );
    }

    /// Send one real test message to a destination (Destinations
    /// "Gửi thử"). Runs through the normal send pipeline, so caps,
    /// quiet window, and minimum interval all apply — there is no
    /// bypass. The message is clearly labelled as a test.
    fn test_destination(&self, dest_id: &str) {
        let Ok(Some(dest)) = self.store.load_destination(dest_id) else {
            self.set_status("Không tìm thấy đích đến.");
            return;
        };
        let Some(sender) = sender_for_destination(&dest) else {
            self.set_status("Đích đến chưa có webhook URL dùng được.");
            return;
        };
        let mut scenario = Scenario::new("Nicord gửi thử");
        scenario.messages = vec![format!(
            "Tin thử từ Nicord — đích đến '{}'. Bạn có thể xóa tin này trong Discord.",
            dest.display_name()
        )];
        scenario.destination_ids = vec![dest.id.clone()];
        let engine = self.engine.clone();
        let status = self.status.clone();
        let username = dest.effective_username();
        std::thread::spawn(move || {
            let rt = match shared_runtime() {
                Ok(rt) => rt,
                Err(e) => {
                    if let Ok(mut s) = status.lock() {
                        *s = format!("không khởi động được tiến trình chạy nền: {e}");
                    }
                    return;
                }
            };
            let result = rt.block_on(engine.send_once(
                &scenario,
                &sender,
                Some(&dest),
                &username,
                "",
                true,
                &crate::discord::make_nonce(),
            ));
            if result.is_ok() {
                crate::notify::play(crate::notify::SoundEvent::SendSuccess);
            } else {
                crate::notify::play(crate::notify::SoundEvent::SendFailure);
            }
            if let Ok(mut s) = status.lock() {
                *s = match result {
                    Ok(outcome) if outcome.message_id.is_empty() => {
                        "Đã gửi thử! (webhook, không trả về id)".to_string()
                    }
                    Ok(outcome) => {
                        format!("Đã gửi thử! id tin nhắn {}", outcome.message_id)
                    }
                    Err(e) => format!("Gửi thử thất bại: {e}"),
                };
            }
        });
    }

    /// Save the destination draft (validates first). A pasted URL in
    /// `dest_url_input` replaces the stored URL (parsed + encrypted);
    /// an empty input keeps the existing URL. A destination without a
    /// URL is saved disabled. Returns true on success.
    fn save_dest_draft(&mut self) -> bool {
        let Some(mut draft) = self.dest_draft.clone() else {
            return false;
        };
        let url_input = self.dest_url_input.trim().to_string();
        if !url_input.is_empty() {
            match parse_webhook_url(&url_input) {
                Ok(parsed) => match store_secret(&destination_entry(&draft.id), &url_input) {
                    Ok(enc) => {
                        draft.encrypted_url = enc;
                        draft.webhook_id = parsed.id.clone();
                        // Fill display metadata from the last check
                        // when it matches this webhook.
                        if let Ok(info) = self.webhook_info.lock() {
                            if let Some(w) = info.as_ref() {
                                if w.id == parsed.id {
                                    draft.webhook_name = w.display_name();
                                    draft.channel_id = w.channel_id.clone().unwrap_or_default();
                                    draft.guild_id = w.guild_id.clone().unwrap_or_default();
                                }
                            }
                        }
                        // A new URL clears any old pause.
                        draft.failure_state = crate::destination::FailureState::Ok;
                        draft.last_error.clear();
                        draft.paused_at = None;
                    }
                    Err(e) => {
                        self.set_status(&format!("Không mã hóa được webhook URL: {e}"));
                        return false;
                    }
                },
                Err(e) => {
                    self.set_status(&e);
                    return false;
                }
            }
        }
        if draft.encrypted_url.trim().is_empty() {
            draft.enabled = false;
        }
        if let Err(e) = draft.validate() {
            self.set_status(&format!("Không lưu được đích đến: {e}"));
            return false;
        }
        draft.updated_at = Some(chrono::Utc::now().to_rfc3339());
        match self.store.save_destination(&draft) {
            Ok(()) => {
                self.invalidate_destinations_cache();
                self.dest_selected_id = Some(draft.id.clone());
                self.dest_draft = Some(draft);
                self.dest_url_input.clear();
                self.set_status("Đã lưu đích đến.");
                true
            }
            Err(e) => {
                self.set_status(&format!("Không lưu được đích đến: {e}"));
                false
            }
        }
    }

    /// Destinations screen (webhook mode only). Left: list + actions.
    /// Right: editor for the selected destination (or a new one).
    /// In user-token mode this screen explains that destinations
    /// only exist in webhook mode.
    fn show_destinations(&mut self, ui: &mut egui::Ui) {
        if self.config.send_mode != SendMode::Webhook {
            theme::card(ui, |ui| {
                ui.label(
                    "Đích đến chỉ tồn tại ở chế độ Webhook. Chế độ Tài khoản giữ nguyên quy tắc 1 kênh.",
                );
                theme::muted(
                    ui,
                    "Đổi sang chế độ Webhook trong Cài đặt để dùng nhiều kênh.",
                );
            });
            return;
        }
        let dests = self.cached_destinations();
        let max_allowed = self
            .config
            .max_destinations
            .min(crate::destination::MAX_DESTINATIONS_HARD as u32)
            .max(1);
        let at_limit = dests.len() as u32 >= max_allowed;
        ui.horizontal(|ui| {
            ui.label(format!("{} / {} đích đến", dests.len(), max_allowed));
            if at_limit {
                theme::muted(
                    ui,
                    "Đã đạt giới hạn — tăng giới hạn trong Cài đặt (tối đa 20).",
                );
            }
        });
        ui.add_space(8.0);
        ui.columns(2, |cols| {
            // Left: list.
            cols[0].vertical(|ui| {
                theme::card(ui, |ui| {
                    theme::section_title(ui, t(self.lang(), "dest.list"));
                    if ui
                        .add_enabled(!at_limit, egui::Button::new("+ Thêm đích đến"))
                        .clicked()
                    {
                        self.dest_selected_id = None;
                        self.dest_draft = Some(Destination::new("Đích đến mới"));
                        self.dest_url_input.clear();
                        self.dest_new_message.clear();
                    }
                    ui.add_space(6.0);
                    if dests.is_empty() {
                        theme::empty_state_with_action(
                            ui,
                            "Chưa có đích đến nào",
                            "Thêm webhook đầu tiên để gửi tới nhiều kênh.",
                            "Bấm \"+ Thêm đích đến\" phía trên.",
                        );
                    }
                    for dest in &dests {
                        let selected = self.dest_selected_id.as_deref() == Some(dest.id.as_str());
                        let (state_text, state_kind) = if dest.encrypted_url.trim().is_empty() {
                            ("Chưa có URL", theme::BadgeKind::Warning)
                        } else if !dest.enabled {
                            ("Đã tắt", theme::BadgeKind::Muted)
                        } else {
                            match dest.failure_state {
                                crate::destination::FailureState::Ok => {
                                    ("Đang chạy", theme::BadgeKind::Success)
                                }
                                crate::destination::FailureState::Paused404
                                | crate::destination::FailureState::Paused401 => {
                                    (dest.failure_state.label(), theme::BadgeKind::Danger)
                                }
                                crate::destination::FailureState::PausedErrors => {
                                    (dest.failure_state.label(), theme::BadgeKind::Warning)
                                }
                            }
                        };
                        // Two rows, like the scenario rows: status_chip +
                        // name on the first, actions below.
                        ui.horizontal(|ui| {
                            theme::status_chip(ui, state_text, state_kind);
                            if ui
                                .selectable_label(selected, dest.display_name())
                                .on_hover_text(dest.display_name())
                                .clicked()
                            {
                                self.dest_selected_id = Some(dest.id.clone());
                                self.dest_draft = Some(dest.clone());
                                self.dest_url_input.clear();
                                self.dest_new_message.clear();
                                self.dest_delete_confirm = None;
                            }
                        });
                        ui.horizontal(|ui| {
                            if ui.button("Gửi thử").clicked() {
                                self.test_destination(&dest.id);
                            }
                            let toggle = if dest.enabled { "Tắt" } else { "Bật" };
                            if ui.button(toggle).clicked() {
                                let mut updated = dest.clone();
                                updated.enabled = !dest.enabled;
                                if updated.enabled && updated.encrypted_url.trim().is_empty() {
                                    self.set_status(
                                        "Không bật được: đích đến chưa có webhook URL.",
                                    );
                                } else if let Err(e) = updated.validate() {
                                    self.set_status(&format!("Không bật được: {e}"));
                                } else if self.persist_or_report(
                                    "lưu được đích đến",
                                    self.store.save_destination(&updated),
                                ) {
                                    // Only refresh the draft when the
                                    // toggle actually reached the disk
                                    // (B3-D01): otherwise the UI would
                                    // show the new state while the DB
                                    // still holds the old one.
                                    if self.dest_selected_id.as_deref() == Some(dest.id.as_str()) {
                                        self.dest_draft = Some(updated);
                                    }
                                    self.invalidate_destinations_cache();
                                }
                            }
                        });
                        if !dest.channel_id.is_empty() {
                            theme::muted(ui, &format!("kênh: {}", dest.channel_id));
                        }
                        ui.separator();
                    }
                });
            });
            // Right: editor.
            cols[1].vertical(|ui| {
                self.show_destination_editor(ui, &dests);
            });
        });
    }

    /// Editor panel for the selected destination draft.
    fn show_destination_editor(&mut self, ui: &mut egui::Ui, dests: &[Destination]) {
        let Some(mut draft) = self.dest_draft.clone() else {
            theme::card(ui, |ui| {
                theme::muted(ui, "Chọn một đích đến để sửa, hoặc thêm mới.");
            });
            return;
        };
        let is_new = self.dest_selected_id.is_none();
        theme::card(ui, |ui| {
            theme::section_title(
                ui,
                if is_new {
                    t(self.lang(), "dest.create")
                } else {
                    t(self.lang(), "dest.edit")
                },
            );
            theme::group_label(ui, "KẾT NỐI");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("Tên thân thiện:");
                ui.text_edit_singleline(&mut draft.name);
            });
            // URL: never prefilled, never shown in full.
            ui.horizontal(|ui| {
                ui.label("Webhook URL:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.dest_url_input)
                        .password(true)
                        .hint_text(if draft.encrypted_url.is_empty() {
                            "dán webhook URL vào đây"
                        } else {
                            "để trống để giữ URL đã lưu, dán URL mới để đổi"
                        }),
                );
            });
            if !draft.encrypted_url.is_empty() {
                theme::muted(ui, "URL đã lưu: có (không hiển thị).");
            }
            if !draft.webhook_id.is_empty() {
                // M11: no "?" placeholders for missing data — the
                // line either names what is known or says so.
                if draft.webhook_name.is_empty() && draft.channel_id.is_empty() {
                    theme::muted(ui, "Chưa có thông tin webhook.");
                } else {
                    theme::muted(
                        ui,
                        &format!(
                            "Webhook: {} (ID {}), kênh {}",
                            if draft.webhook_name.is_empty() {
                                "chưa rõ"
                            } else {
                                &draft.webhook_name
                            },
                            draft.webhook_id,
                            if draft.channel_id.is_empty() {
                                "chưa rõ"
                            } else {
                                &draft.channel_id
                            }
                        ),
                    );
                }
            }
            ui.horizontal(|ui| {
                if theme::ghost_button(ui, "Kiểm tra URL").clicked() {
                    let url = self.dest_url_input.clone();
                    if url.trim().is_empty() {
                        self.set_status("Dán webhook URL trước.");
                    } else {
                        self.check_webhook(url);
                    }
                }
                let check_msg = self
                    .webhook_check_status
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                if !check_msg.is_empty() {
                    ui.label(check_msg);
                }
            });
            theme::muted(ui, "Tạo webhook trong Discord: Cài đặt kênh -> Tích hợp -> Webhook. URL là mật khẩu — đừng chia sẻ.");
            ui.add_space(8.0);
            theme::group_label(ui, "HIỂN THỊ");
            ui.add_space(4.0);
            ui.checkbox(&mut draft.enabled, "Bật đích đến này");
            // Label above the field: the long labels squeezed the
            // fields to ~55 px in the narrow editor column.
            // M6: short labels; the "(để trống = ...)" detail is the
            // field's placeholder instead of part of the label.
            ui.label("Tên hiển thị");
            ui.add(
                egui::TextEdit::singleline(&mut draft.username_override)
                    .hint_text("để trống = tên webhook"),
            );
            crate::destination::truncate_username_override(&mut draft.username_override);
            ui.label("Avatar URL");
            ui.add(
                egui::TextEdit::singleline(&mut draft.avatar_url_override)
                    .hint_text("https, để trống = avatar webhook"),
            );
            ui.label("Thread ID");
            ui.add(
                egui::TextEdit::singleline(&mut draft.thread_id)
                    .hint_text("chỉ số, để trống = gửi vào kênh"),
            );
            ui.label(
                RichText::new("Thread phải thuộc kênh của webhook.")
                    .small()
                    .color(theme::palette().text_muted),
            )
            .on_hover_text(
                "Hành vi với thread bị khóa chưa được kiểm chứng — hãy thử trên thread thật trước khi dựa vào nó.",
            );
            ui.add_space(8.0);
            theme::group_label(ui, "GIỚI HẠN");
            ui.add_space(4.0);
            // Label above the value: label + DragValue in one
            // horizontal overflowed the narrow editor column and
            // — via the ScrollArea content-width feedback loop —
            // widened the whole screen (same class of bug as the
            // Dashboard metric clip).
            ui.label("Giới hạn tin/ngày")
                .on_hover_text("0 = dùng giới hạn toàn cục, tối đa 300");
            ui.add(egui::DragValue::new(&mut draft.daily_cap).range(0..=300));
            ui.label("Khoảng cách tối thiểu giữa 2 lần gửi (giây)")
                .on_hover_text("tối thiểu 5");
            ui.add(egui::DragValue::new(&mut draft.min_interval_secs).range(5..=3600));
            // Quiet window.
            let mut quiet_enabled = draft.quiet_start.is_some();
            ui.checkbox(
                &mut quiet_enabled,
                "Cửa sổ im lặng (không gửi trong khoảng này)",
            );
            if quiet_enabled {
                let mut start = draft
                    .quiet_start
                    .clone()
                    .unwrap_or_else(|| "22:00".to_string());
                let mut end = draft
                    .quiet_end
                    .clone()
                    .unwrap_or_else(|| "06:00".to_string());
                ui.horizontal(|ui| {
                    ui.label("Từ (HH:MM):");
                    ui.add(egui::TextEdit::singleline(&mut start).desired_width(70.0));
                    ui.label("đến (HH:MM):");
                    ui.add(egui::TextEdit::singleline(&mut end).desired_width(70.0));
                });
                theme::muted(ui, "Hỗ trợ qua đêm (vd: 22:00 -> 06:00). Giờ địa phương.");
                draft.quiet_start = Some(start);
                draft.quiet_end = Some(end);
            } else {
                draft.quiet_start = None;
                draft.quiet_end = None;
            }
            ui.add_space(8.0);
            theme::group_label(ui, "TIN MẶC ĐỊNH");
            ui.add_space(4.0);
            ui.label("Bộ tin mặc định (dùng khi kịch bản không có tin riêng):");
            let mut to_remove: Option<usize> = None;
            for (idx, msg) in draft.default_messages.iter().enumerate() {
                // Button first: a long message + button in one
                // horizontal would overflow the column (same
                // ScrollArea feedback-loop class). The message
                // wraps at the remaining width.
                ui.horizontal(|ui| {
                    if ui.button("Xóa").clicked() {
                        to_remove = Some(idx);
                    }
                    ui.add(egui::Label::new(format!("• {msg}")).wrap());
                });
            }
            if let Some(idx) = to_remove {
                draft.default_messages.remove(idx);
            }
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.dest_new_message)
                        .hint_text("Thêm tin nhắn mặc định..."),
                );
                let too_long = over_limit(self.dest_new_message.trim());
                if ui
                    .add_enabled(
                        !self.dest_new_message.trim().is_empty() && !too_long,
                        egui::Button::new("+ Thêm"),
                    )
                    .clicked()
                {
                    draft
                        .default_messages
                        .push(self.dest_new_message.trim().to_string());
                    self.dest_new_message.clear();
                }
            });
            // Failure state + resume.
            if draft.failure_state.is_paused() {
                ui.separator();
                ui.label(
                    RichText::new(format!("Đang tạm dừng: {}", draft.failure_state.label()))
                        .color(theme::palette().danger),
                );
                if !draft.last_error.is_empty() {
                    theme::muted(ui, &format!("Lỗi: {}", draft.last_error));
                }
                if ui.button("Tiếp tục (thử lại)").clicked() {
                    // B1-D11: resume through the engine helper
                    // (retry once on a DB lock, record the failure)
                    // and only clear the in-memory pause when the DB
                    // actually persisted it — otherwise the draft
                    // would show "resumed" while the DB still has
                    // it paused.
                    if self.engine.persist_destination_failure(
                        &draft.id,
                        crate::destination::FailureState::Ok,
                        "",
                    ) {
                        draft.failure_state = crate::destination::FailureState::Ok;
                        draft.last_error.clear();
                        draft.paused_at = None;
                        self.set_status("Đã tiếp tục đích đến.");
                    }
                }
                theme::muted(ui, "Nếu webhook đã bị xóa trong Discord, hãy dán URL mới và kiểm tra lại thay vì chỉ tiếp tục.");
            }
            ui.separator();
            ui.horizontal(|ui| {
                if theme::primary_button(ui, "Lưu đích đến").clicked() {
                    self.dest_draft = Some(draft.clone());
                    self.save_dest_draft();
                    // Reload the draft from the saved state.
                    if let Some(id) = &self.dest_selected_id {
                        if let Ok(Some(saved)) = self.store.load_destination(id) {
                            self.dest_draft = Some(saved);
                        }
                    }
                }
                if !is_new {
                    if ui.button("Nhân bản").clicked() {
                        // Clone (Q5): settings copied, URL starts empty,
                        // disabled until a URL is pasted + checked.
                        let mut copy = draft.clone();
                        copy.id = uuid::Uuid::new_v4().to_string();
                        copy.name = format!("{} (bản sao)", copy.name);
                        copy.encrypted_url.clear();
                        copy.webhook_id.clear();
                        copy.webhook_name.clear();
                        copy.channel_id.clear();
                        copy.guild_id.clear();
                        copy.enabled = false;
                        copy.failure_state = crate::destination::FailureState::Ok;
                        copy.last_error.clear();
                        copy.paused_at = None;
                        let now = chrono::Utc::now().to_rfc3339();
                        copy.created_at = Some(now.clone());
                        copy.updated_at = Some(now);
                        if self.store.save_destination(&copy).is_ok() {
                            self.invalidate_destinations_cache();
                            self.dest_selected_id = Some(copy.id.clone());
                            self.dest_draft = Some(copy);
                            self.dest_url_input.clear();
                            self.set_status(
                                "Đã nhân bản đích đến (chưa có URL — dán URL và kiểm tra).",
                            );
                        }
                    }
                    if theme::danger_button(ui, "Xóa").clicked() {
                        self.dest_delete_confirm = Some(draft.id.clone());
                        self.dest_delete_target = String::new();
                    }
                }
            });
            // Write the draft back (editor edits are local until Save).
            self.dest_draft = Some(draft);
        });
        // Delete confirmation + scenario reassignment.
        if let Some(confirm_id) = self.dest_delete_confirm.clone() {
            if let Ok(Some(target)) = self.store.load_destination(&confirm_id) {
                let users: Vec<String> = self
                    .scenarios
                    .lock()
                    .map(|list| {
                        list.iter()
                            .filter(|s| s.destination_ids.iter().any(|id| id == &confirm_id))
                            .map(|s| s.name.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                ui.add_space(8.0);
                theme::card(ui, |ui| {
                    theme::section_title(ui, "Xóa đích đến?");
                    ui.label(format!(
                        "Đích đến '{}' đang được {} kịch bản dùng.",
                        target.display_name(),
                        users.len()
                    ));
                    for name in &users {
                        theme::muted(ui, &format!("• {name}"));
                    }
                    if users.is_empty() {
                        theme::muted(ui, "Không có kịch bản nào dùng đích đến này.");
                    } else {
                        ui.label("Kịch bản nào không còn đích đến sẽ chuyển sang:");
                        let others: Vec<Destination> = dests
                            .iter()
                            .filter(|d| d.id != confirm_id)
                            .cloned()
                            .collect();
                        let target_label = others
                            .iter()
                            .find(|d| d.id == self.dest_delete_target)
                            .map(|d| d.display_name())
                            .unwrap_or_else(|| "Tắt các kịch bản này".to_string());
                        egui::ComboBox::from_id_salt("dest_delete_target")
                            .selected_text(target_label)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.dest_delete_target,
                                    String::new(),
                                    "Tắt các kịch bản này",
                                );
                                for d in &others {
                                    ui.selectable_value(
                                        &mut self.dest_delete_target,
                                        d.id.clone(),
                                        d.display_name(),
                                    );
                                }
                            });
                    }
                    ui.horizontal(|ui| {
                        if theme::danger_button(ui, "Xóa thật").clicked() {
                            // Remove the deleted id from every scenario;
                            // a scenario left with no destination is
                            // reassigned or disabled, as chosen.
                            if let Ok(mut list) = self.scenarios.lock() {
                                for s in list.iter_mut() {
                                    if s.destination_ids.iter().any(|id| id == &confirm_id) {
                                        s.destination_ids.retain(|id| id != &confirm_id);
                                        if s.destination_ids.is_empty() {
                                            if self.dest_delete_target.is_empty() {
                                                s.enabled = false;
                                            } else {
                                                s.destination_ids
                                                    .push(self.dest_delete_target.clone());
                                            }
                                        }
                                    }
                                }
                            }
                            let scenarios_saved = self.save_scenarios_or_report();
                            // Remove the destination's keyring entry
                            // too, so deleting a destination does not
                            // orphan a live credential.
                            if let Ok(Some(d)) = self.store.load_destination(&confirm_id) {
                                delete_secret(&d.encrypted_url);
                            }
                            let dest_deleted = self.persist_or_report(
                                "xóa được đích đến",
                                self.store.delete_destination(&confirm_id),
                            );
                            if dest_deleted {
                                self.invalidate_destinations_cache();
                            }
                            self.dest_delete_confirm = None;
                            self.dest_selected_id = None;
                            self.dest_draft = None;
                            if scenarios_saved && dest_deleted {
                                self.set_status("Đã xóa đích đến.");
                            }
                        }
                        if ui.button("Hủy").clicked() {
                            self.dest_delete_confirm = None;
                        }
                    });
                });
            }
        }
    }

    fn show_logs(&mut self, ui: &mut egui::Ui) {
        // Scenario names for the filter dropdown (read once per frame).
        let scenario_options: Vec<(String, String)> = self
            .scenarios
            .lock()
            .map(|list| {
                list.iter()
                    .map(|s| (s.id.clone(), s.name.clone()))
                    .collect()
            })
            .unwrap_or_default();
        // Destinations, loaded ONCE per frame for both the filter
        // dropdown and the manual-delete check below (two loads
        // per frame before; each parses every destination row).
        let log_dests = if self.config.send_mode == SendMode::Webhook {
            self.cached_destinations()
        } else {
            Vec::new()
        };
        theme::card(ui, |ui| {
            // Three explicit rows: a ComboBox lives in a Frame whose
            // size is fixed before the wrap check, so ComboBoxes in
            // a wrapping row do not wrap — at 900 px the scenario
            // dropdown clipped and the destination dropdown slid
            // off-screen (verified by screenshot). Row 1: search.
            ui.horizontal(|ui| {
                ui.label("Lọc:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.log_filter)
                        .hint_text("từ khóa (tên, trạng thái, chi tiết)"),
                );
            });
            ui.add_space(4.0);
            // Row 2: the filter dropdowns. Selected texts are
            // truncated: a long scenario/destination name would
            // otherwise widen its dropdown without bound.
            ui.horizontal(|ui| {
                // Status filter (QoL Q4).
                let status_label = log_status_label(&self.log_status_filter);
                egui::ComboBox::from_id_salt("log_status_filter")
                    .selected_text(status_label)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.log_status_filter,
                            String::new(),
                            "Tất cả trạng thái",
                        );
                        ui.selectable_value(
                            &mut self.log_status_filter,
                            "sent".to_string(),
                            log_status_label("sent"),
                        );
                        ui.selectable_value(
                            &mut self.log_status_filter,
                            "edited".to_string(),
                            log_status_label("edited"),
                        );
                        ui.selectable_value(
                            &mut self.log_status_filter,
                            "failed".to_string(),
                            log_status_label("failed"),
                        );
                        ui.selectable_value(
                            &mut self.log_status_filter,
                            "deleted".to_string(),
                            log_status_label("deleted"),
                        );
                    });
                // Scenario filter (QoL Q4).
                let scenario_label = scenario_options
                    .iter()
                    .find(|(id, _)| *id == self.log_scenario_filter)
                    .map(|(_, name)| truncate_display(name, 20))
                    .unwrap_or_else(|| "Tất cả kịch bản".to_string());
                egui::ComboBox::from_id_salt("log_scenario_filter")
                    .selected_text(scenario_label)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.log_scenario_filter,
                            String::new(),
                            "Tất cả kịch bản",
                        );
                        for (id, name) in &scenario_options {
                            ui.selectable_value(&mut self.log_scenario_filter, id.clone(), name);
                        }
                    });
                // Destination filter (webhook mode: by channel id).
                // Two webhooks in one channel share a filter entry;
                // the scenario filter narrows further when needed.
                if self.config.send_mode == SendMode::Webhook {
                    let dest_label = log_dests
                        .iter()
                        .find(|d| d.channel_id == self.log_channel_filter)
                        .map(|d| truncate_display(&d.display_name(), 20))
                        .unwrap_or_else(|| "Tất cả đích đến".to_string());
                    egui::ComboBox::from_id_salt("log_channel_filter")
                        .selected_text(dest_label)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.log_channel_filter,
                                String::new(),
                                "Tất cả đích đến",
                            );
                            for d in &log_dests {
                                if !d.channel_id.is_empty() {
                                    ui.selectable_value(
                                        &mut self.log_channel_filter,
                                        d.channel_id.clone(),
                                        d.display_name(),
                                    );
                                }
                            }
                        });
                }
            });
            ui.add_space(4.0);
            // Row 3: actions.
            ui.horizontal(|ui| {
                if ui.button("Xuất lịch sử (CSV)").clicked() {
                    let path = config_dir().join("nicord-logs.csv");
                    let status = if self.log_status_filter.is_empty() {
                        None
                    } else {
                        Some(self.log_status_filter.clone())
                    };
                    let scenario = if self.log_scenario_filter.is_empty() {
                        None
                    } else {
                        Some(self.log_scenario_filter.clone())
                    };
                    let channel = if self.log_channel_filter.is_empty() {
                        None
                    } else {
                        Some(self.log_channel_filter.clone())
                    };
                    let result = self
                        .store
                        .query_logs(
                            1000,
                            &self.log_filter.clone(),
                            status.as_deref(),
                            scenario.as_deref(),
                            channel.as_deref(),
                        )
                        .map(|rows| {
                            let mut csv = String::from("time,scenario,status,detail,message_id\n");
                            for row in rows {
                                // Proper CSV quoting + secret scrubbing
                                // (QoL Q4): an export can never leak a
                                // webhook URL, even if one ever reached
                                // a log detail. Message ids are not
                                // secrets and help match rows to Discord.
                                csv.push_str(&format!(
                                    "{},{},{},{},{}\n",
                                    csv_escape(&row.created_at),
                                    csv_escape(&scrub_secrets(&row.scenario_name)),
                                    csv_escape(&row.status),
                                    csv_escape(&scrub_secrets(&row.detail)),
                                    csv_escape(&row.message_id)
                                ));
                            }
                            std::fs::write(&path, csv)
                        });
                    match result {
                        Ok(Ok(())) => {
                            restrict_permissions(&path);
                            self.set_status(&format!("Đã xuất lịch sử ra {}", path.display()))
                        }
                        Ok(Err(e)) => self.set_status(&format!("Xuất thất bại: {e}")),
                        Err(e) => self.set_status(&format!("Không tải được lịch sử: {e}")),
                    }
                }
                if ui.button("Làm mới").clicked() {
                    self.invalidate_logs_cache();
                    ctx_request_repaint(ui);
                }
            });
        });
        ui.add_space(12.0);
        let cache_key = (
            self.log_filter.clone(),
            self.log_status_filter.clone(),
            self.log_scenario_filter.clone(),
            self.log_channel_filter.clone(),
        );
        if self
            .logs_dirty
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            self.invalidate_logs_cache();
        }
        if self.logs_cache_key != cache_key
            || self.logs_cache_updated.elapsed() >= std::time::Duration::from_secs(5)
        {
            let log_status = if cache_key.1.is_empty() {
                None
            } else {
                Some(cache_key.1.as_str())
            };
            let log_scenario = if cache_key.2.is_empty() {
                None
            } else {
                Some(cache_key.2.as_str())
            };
            let log_channel = if cache_key.3.is_empty() {
                None
            } else {
                Some(cache_key.3.as_str())
            };
            let res =
                self.store
                    .query_logs(100, &cache_key.0, log_status, log_scenario, log_channel);
            match res {
                Ok(rows) => {
                    self.logs_cache = Ok(rows);
                    self.logs_cache_key = cache_key;
                    self.logs_cache_updated = std::time::Instant::now();
                }
                Err(e) => {
                    // Surface the error and back off for the 5 s TTL so a
                    // persistent DB error does not hammer SQLite every frame.
                    self.logs_cache = Err(e);
                    self.logs_cache_key = cache_key;
                    self.logs_cache_updated = std::time::Instant::now();
                }
            }
        }
        match self.logs_cache.clone() {
            Ok(rows) => {
                // Detail view (Group 3): the full detail text is
                // selectable (copyable), plus the metadata the rows
                // do not show (message id, destination id, channel).
                // Scrubbed on display like the rows, for the same
                // reason: rows written before the scheduler scrub
                // boundary may hold a leaked URL.
                if let Some(selected) = self.selected_log {
                    if let Some(row) = rows.iter().find(|r| r.id == selected) {
                        // Labels resolved before the card: the card
                        // closure mutates `self.selected_log`.
                        let detail_title = t(self.lang(), "logs.detail_title");
                        let close_label = t(self.lang(), "logs.close");
                        theme::card(ui, |ui| {
                            ui.horizontal(|ui| {
                                theme::section_title(ui, detail_title);
                                if theme::ghost_button(ui, close_label).clicked() {
                                    self.selected_log = None;
                                }
                            });
                            ui.label(format!("Thời gian: {}", row.created_at));
                            ui.label(format!("Kịch bản: {}", row.scenario_name));
                            ui.label(format!("Trạng thái: {}", log_status_label(&row.status)));
                            if !row.channel_id.is_empty() {
                                ui.label(format!("Kênh: {}", row.channel_id));
                            }
                            if !row.message_id.is_empty() {
                                ui.label(format!("ID tin nhắn: {}", row.message_id));
                            }
                            if !row.destination_id.is_empty() {
                                ui.label(format!("Đích đến: {}", row.destination_id));
                            }
                            ui.add(egui::Label::new(scrub_secrets(&row.detail)).selectable(true));
                        });
                        ui.add_space(12.0);
                    }
                }
                if rows.is_empty() {
                    theme::card(ui, |ui| {
                        theme::empty_state_with_action(
                            ui,
                            "Chưa có lịch sử",
                            "Lịch sử gửi sẽ hiện ở đây sau lần gửi đầu tiên.",
                            "Bật engine và gửi thử để thấy kết quả tại đây.",
                        );
                    });
                } else {
                    // Destinations for manual delete (Q13): a row is
                    // deletable only when its destination still exists
                    // with a URL, so the delete goes to the exact
                    // webhook that sent it.
                    let deletable: std::collections::HashSet<String> = log_dests
                        .iter()
                        .filter(|d| !d.encrypted_url.trim().is_empty())
                        .map(|d| d.id.clone())
                        .collect();
                    theme::muted(
                        ui,
                        &format!("Hiển thị {} dòng (mới nhất trước).", rows.len()),
                    );
                    ui.add_space(4.0);
                    theme::card(ui, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            for row in rows {
                                let status_kind = if row.status == "sent" || row.status == "edited"
                                {
                                    theme::BadgeKind::Success
                                } else if row.status.contains("fail")
                                    || row.status.contains("error")
                                {
                                    theme::BadgeKind::Danger
                                } else {
                                    theme::BadgeKind::Muted
                                };
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&row.created_at)
                                            .monospace()
                                            .color(theme::palette().text_muted),
                                    );
                                    // Truncated: a long scenario name in
                                    // this row overflowed narrow windows
                                    // (same feedback-loop class); the
                                    // full name is on hover + in the
                                    // detail view.
                                    ui.label(theme::semibold(
                                        &truncate_display(&row.scenario_name, 30),
                                        15.0,
                                    ))
                                    .on_hover_text(&row.scenario_name);
                                    // Phase-2: status_chip có nền tint màu
                                    theme::status_chip(
                                        ui,
                                        log_status_label(&row.status),
                                        status_kind,
                                    );
                                    if theme::ghost_button(ui, t(self.lang(), "logs.detail_btn"))
                                        .clicked()
                                    {
                                        self.selected_log = Some(row.id);
                                    }
                                    // Manual delete (Q13): webhook mode
                                    // only, one message at a time, with
                                    // confirmation. Never automatic.
                                    let can_delete = row.status == "sent"
                                        && !row.message_id.is_empty()
                                        && deletable.contains(&row.destination_id);
                                    if can_delete
                                        && self.pending_delete_log != Some(row.id)
                                        && theme::ghost_button(ui, "Xóa tin").clicked()
                                    {
                                        self.pending_delete_log = Some(row.id);
                                    }
                                });
                                // The delete confirmation lives on its
                                // own row: label + two buttons in the
                                // row above overflowed narrow windows.
                                if self.pending_delete_log == Some(row.id) {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(
                                                "Xóa tin này khỏi Discord? Không hoàn tác được.",
                                            )
                                            .color(theme::palette().danger),
                                        );
                                        if theme::danger_button(ui, "Xóa").clicked() {
                                            self.pending_delete_log = None;
                                            self.delete_log_message(row.clone());
                                        }
                                        if theme::ghost_button(ui, "Hủy").clicked() {
                                            self.pending_delete_log = None;
                                        }
                                    });
                                }
                                // Scrub on display: rows written before
                                // the scheduler scrub boundary may still
                                // hold a leaked URL.
                                theme::muted(ui, &scrub_secrets(&row.detail));
                                ui.separator();
                            }
                        });
                    });
                }
            }
            Err(e) => {
                ui.label(format!("Không tải được lịch sử: {e}"));
            }
        }
    }

    /// Delete one sent Discord message (Q13), after the Logs UI
    /// confirmation. Runs on a background thread: resolve the exact
    /// destination that sent it, delete via its webhook, then write
    /// an audit row (status "deleted") so the deletion itself is in
    /// the history. A 404 means the message was already gone and is
    /// reported honestly, with an audit row saying so. Nothing
    /// automatic ever calls this: no engine, schedule, or bulk path.
    fn delete_log_message(&mut self, row: crate::store::LogRow) {
        let store = self.store.clone();
        let status = self.status.clone();
        let logs_dirty = self.logs_dirty.clone();
        std::thread::spawn(move || {
            let fail = |msg: String| {
                if let Ok(mut s) = status.lock() {
                    *s = msg;
                }
            };
            let dest = match store.load_destination(&row.destination_id) {
                Ok(Some(d)) => d,
                _ => {
                    fail("Không xóa được: đích đến không còn tồn tại.".to_string());
                    return;
                }
            };
            let url = match load_secret(&dest.encrypted_url)
                .ok()
                .and_then(|u| crate::webhook::parse_webhook_url(&u).ok())
            {
                Some(u) => u,
                None => {
                    fail("Không xóa được: không đọc được URL của đích đến.".to_string());
                    return;
                }
            };
            let Some(client) = crate::webhook::WebhookClient::new(url, "") else {
                fail("Không xóa được: không tạo được HTTP client.".to_string());
                return;
            };
            let client = client.with_thread_id(&dest.thread_id);
            let rt = match shared_runtime() {
                Ok(rt) => rt,
                Err(e) => {
                    fail(format!("không khởi động được tiến trình chạy nền: {e}"));
                    return;
                }
            };
            let message_id = row.message_id.clone();
            let result = rt.block_on(client.delete_message(&message_id));
            let audit = |detail: String| {
                if let Err(e) = store.log_send(&crate::scheduler::SendLogEntry {
                    scenario_id: row.scenario_id.clone(),
                    scenario_name: row.scenario_name.clone(),
                    channel_id: row.channel_id.clone(),
                    status: "deleted".into(),
                    detail,
                    message_id: message_id.clone(),
                    destination_id: row.destination_id.clone(),
                }) {
                    // Same rule as the scheduler's write_log: a lost
                    // audit row hides history, so it is logged loudly
                    // instead of swallowed (B3-D01).
                    tracing::error!("could not write delete audit log: {e}");
                } else {
                    logs_dirty.store(true, std::sync::atomic::Ordering::Release);
                }
            };
            match result {
                Ok(()) => {
                    audit(format!(
                        "Người dùng đã xóa tin nhắn Discord {message_id} (lịch sử #{})",
                        row.id
                    ));
                    fail(format!("Đã xóa tin nhắn {message_id} khỏi Discord."));
                }
                Err(crate::discord::DiscordError::NotFound(_)) => {
                    audit(format!(
                        "Đã yêu cầu xóa tin nhắn {message_id} (lịch sử #{}): đã mất rồi (404)",
                        row.id
                    ));
                    fail(format!("Tin nhắn {message_id} đã bị xóa trên Discord rồi."));
                }
                Err(e) => {
                    fail(format!("Xóa thất bại: {e}"));
                }
            }
        });
    }

    /// Backup card (Settings): export/import the whole config for
    /// another machine. Export writes a versioned JSON file; import
    /// REPLACES the current config (after an automatic local backup)
    /// and requires the engine to be stopped + explicit confirmation.
    fn show_backup_card(&mut self, ui: &mut egui::Ui) {
        theme::card(ui, |ui| {
            theme::section_title(ui, "Sao lưu & khôi phục cấu hình");
            ui.label(
                RichText::new(
                    "Xuất toàn bộ cấu hình (cài đặt, đích đến, kịch bản, mẫu) để dùng trên máy khác.",
                )
                .small()
                .color(theme::palette().text_muted),
            )
            .on_hover_text(
                "Lịch sử gửi không được xuất. Copy trực tiếp file cấu hình sang máy khác sẽ KHÔNG dùng được secret, vì secret mã hóa theo máy — hãy dùng xuất portable dưới đây.",
            );
            ui.separator();
            // ---- Export ----
            ui.label("Xuất cấu hình:");
            // Two-line radios (audit M12): the one-line labels
            // clipped at the card edge at 900 px.
            ui.vertical(|ui| {
                ui.radio_value(&mut self.backup_export_mode_portable, true, "Portable");
                theme::muted(ui, "Có secret, bảo vệ bằng mật khẩu.");
                ui.radio_value(&mut self.backup_export_mode_portable, false, "An toàn");
                theme::muted(ui, "Không secret, nhập lại trên máy mới.");
            });
            if self.backup_export_mode_portable {
                ui.horizontal(|ui| {
                    ui.label("Mật khẩu bảo vệ file xuất:");
                    ui.add(egui::TextEdit::singleline(&mut self.backup_passphrase).password(true));
                });
                ui.horizontal(|ui| {
                    ui.label("Nhập lại mật khẩu:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.backup_passphrase_confirm)
                            .password(true),
                    );
                });
                theme::muted(ui, "Mật khẩu càng mạnh càng tốt — file xuất là một két chứa secret. Quên mật khẩu = không mở được file.");
            }
            ui.horizontal(|ui| {
                ui.label("Đường dẫn file xuất:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.backup_export_path)
                        .hint_text("để trống = tự đặt tên"),
                );
            });
            if theme::primary_button(ui, "Xuất cấu hình").clicked() {
                let mode = if self.backup_export_mode_portable {
                    crate::backup::ExportMode::Portable
                } else {
                    crate::backup::ExportMode::Safe
                };
                if mode == crate::backup::ExportMode::Portable
                    && self.backup_passphrase != self.backup_passphrase_confirm
                {
                    self.set_status("Hai mật khẩu không khớp.");
                } else if mode == crate::backup::ExportMode::Portable
                    && self.backup_passphrase.len() < 8
                {
                    self.set_status("Mật khẩu phải dài ít nhất 8 ký tự.");
                } else {
                    match crate::backup::build_export(
                        &self.store,
                        &self.config,
                        mode,
                        &self.backup_passphrase,
                    )
                    .and_then(|(f, warnings)| {
                        crate::backup::export_to_json(&f).map(|json| (json, warnings))
                    }) {
                        Ok((json, warnings)) => {
                            let path = if self.backup_export_path.trim().is_empty() {
                                let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
                                config_dir().join(format!("nicord-config-{ts}.json"))
                            } else {
                                std::path::PathBuf::from(self.backup_export_path.trim())
                            };
                            match std::fs::write(&path, json) {
                                Ok(()) => {
                                    restrict_permissions(&path);
                                    // Record the export for the startup
                                    // health report's backup reminder.
                                    self.config.last_export_at = chrono::Utc::now().to_rfc3339();
                                    // B3-D01: the export file is on disk either
                                    // way; only claim success when the reminder
                                    // timestamp landed too.
                                    let stamped = self.save_config_or_report();
                                    if stamped && warnings.is_empty() {
                                        self.set_status(&format!(
                                            "Đã xuất cấu hình ra {}",
                                            path.display()
                                        ));
                                    } else if stamped {
                                        // The export is incomplete:
                                        // corrupt rows were left out.
                                        // Name the first one; the rest
                                        // are in the startup health
                                        // report.
                                        self.set_status(&format!(
                                            "Đã xuất cấu hình ra {} — CẢNH BÁO: đã bỏ qua {} hàng không đọc được: {}",
                                            path.display(),
                                            warnings.len(),
                                            warnings[0]
                                        ));
                                    }
                                    self.backup_passphrase.clear();
                                    self.backup_passphrase_confirm.clear();
                                }
                                Err(e) => self.set_status(&format!("Xuất thất bại: {e}")),
                            }
                        }
                        Err(e) => self.set_status(&format!("Xuất thất bại: {e}")),
                    }
                }
            }
            ui.separator();
            // ---- Import ----
            ui.label("Nhập cấu hình:");
            let engine_active = self.engine.is_loop_active();
            if engine_active {
                ui.label(
                    RichText::new(
                        "Dừng engine trước khi nhập (import thay thế cấu hình engine đang dùng).",
                    )
                    .color(theme::palette().danger),
                );
            }
            ui.horizontal(|ui| {
                ui.label("Đường dẫn file nhập:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.backup_import_path)
                        .hint_text("đường dẫn tới file nicord-config-*.json"),
                );
            });
            ui.horizontal(|ui| {
                ui.label("Mật khẩu (chỉ file portable):");
                ui.add(
                    egui::TextEdit::singleline(&mut self.backup_import_passphrase).password(true),
                );
            });
            ui.checkbox(
                &mut self.backup_import_confirm,
                "Tôi hiểu: nhập sẽ THAY THẾ toàn bộ cấu hình, đích đến, kịch bản và mẫu hiện tại (một bản sao lưu tự động sẽ được tạo trước).",
            );
            theme::muted(
                ui,
                "Bản sao lưu tự động chỉ khôi phục được trên máy này (secret mã hóa theo máy).",
            );
            if ui
                .add_enabled(
                    !engine_active && self.backup_import_confirm,
                    egui::Button::new("Nhập & thay thế cấu hình"),
                )
                .clicked()
            {
                self.do_import();
            }
            if !self.backup_warnings.is_empty() {
                ui.add_space(6.0);
                theme::section_title(ui, "Cảnh báo nhập");
                for w in &self.backup_warnings {
                    theme::muted(ui, &format!("• {w}"));
                }
            }
        });
    }

    /// Run an import: read + parse the file, take an automatic local
    /// backup, apply the replacement, reload UI state. Errors leave
    /// the current config untouched (the backup is written first,
    /// Run a scheduled automatic backup when one is due (Group 3).
    /// Failures are logged, not shown in the status line: a backup
    /// that fails every 60 s must not spam the user. The Settings
    /// card shows the last successful backup time, so a stale
    /// timestamp is the visible signal.
    fn maybe_auto_backup(&mut self) {
        if !self.config.auto_backup_enabled {
            return;
        }
        let now = chrono::Utc::now();
        if !crate::backup::auto_backup_due(
            &self.config.last_auto_backup_at,
            self.config.auto_backup_interval_days,
            now,
        ) {
            return;
        }
        match crate::backup::run_auto_backup(
            &self.store,
            &self.config,
            self.config.auto_backup_keep,
        ) {
            Ok(path) => {
                self.config.last_auto_backup_at = now.to_rfc3339();
                // Background backup: no user action to report to,
                // but the failure must not vanish silently (B3-D01).
                if let Err(e) = save_config(&self.config) {
                    tracing::warn!("could not save last auto-backup time: {e}");
                }
                tracing::info!("automatic backup written to {}", path.display());
            }
            Err(e) => tracing::warn!("automatic backup failed: {e}"),
        }
    }

    /// Scheduled backups + log retention (Group 3). The settings
    /// are saved via Save settings, like the limits card; the two
    /// action buttons run immediately and report in the status line.
    fn show_maintenance_card(&mut self, ui: &mut egui::Ui) {
        // Labels resolved before the card: the card closure
        // mutates `self.config` (checkbox, drag values, combo).
        let maintenance_title = t(self.lang(), "settings.maintenance");
        let auto_backup_label = t(self.lang(), "settings.auto_backup");
        let every_label = t(self.lang(), "settings.every");
        let days_label = t(self.lang(), "settings.days");
        let keep_label = t(self.lang(), "settings.keep");
        let copies_label = t(self.lang(), "settings.copies");
        let backup_now_label = t(self.lang(), "settings.backup_now");
        let retention_label = t(self.lang(), "settings.retention");
        let forever_label = t(self.lang(), "settings.forever");
        let prune_now_label = t(self.lang(), "settings.prune_now");
        theme::card(ui, |ui| {
            theme::section_title(ui, maintenance_title);
            ui.checkbox(&mut self.config.auto_backup_enabled, auto_backup_label);
            ui.horizontal(|ui| {
                ui.label(every_label);
                ui.add(
                    egui::DragValue::new(&mut self.config.auto_backup_interval_days)
                        .range(1..=30)
                        .suffix(format!(" {days_label}")),
                );
                ui.label(keep_label);
                ui.add(
                    egui::DragValue::new(&mut self.config.auto_backup_keep)
                        .range(1..=30)
                        .suffix(format!(" {copies_label}")),
                );
            });
            if self.config.last_auto_backup_at.is_empty() {
                theme::muted(ui, "Chưa từng sao lưu tự động.");
            } else {
                theme::muted(
                    ui,
                    &format!("Sao lưu gần nhất: {}", self.config.last_auto_backup_at),
                );
            }
            theme::muted(
                ui,
                "Bản sao lưu nằm trong thư mục backups cạnh config.json và chỉ khôi phục được trên máy này (giống bản sao lưu trước khi import). Lưu cùng nút Lưu cài đặt ở dưới.",
            );
            if theme::primary_button(ui, backup_now_label).clicked() {
                match crate::backup::run_auto_backup(
                    &self.store,
                    &self.config,
                    self.config.auto_backup_keep,
                ) {
                    Ok(path) => {
                        self.config.last_auto_backup_at = chrono::Utc::now().to_rfc3339();
                        if self.save_config_or_report() {
                            self.set_status(&format!("Đã sao lưu: {}", path.display()));
                        }
                    }
                    Err(e) => self.set_status(&format!("Sao lưu thất bại: {e}")),
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(retention_label);
                let selected = match self.config.log_retention_days {
                    0 => forever_label.to_string(),
                    d => format!("{d} {days_label}"),
                };
                egui::ComboBox::from_id_salt("log_retention")
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        for (value, label) in [
                            (7u32, format!("7 {days_label}")),
                            (30, format!("30 {days_label}")),
                            (90, format!("90 {days_label}")),
                            (365, format!("365 {days_label}")),
                            (0, forever_label.to_string()),
                        ] {
                            ui.selectable_value(&mut self.config.log_retention_days, value, label);
                        }
                    });
            });
            theme::muted(
                ui,
                "Lịch sử cũ hơn số ngày này sẽ bị xóa khi mở app. Xóa lịch sử không ảnh hưởng lịch gửi hay thống kê hôm nay.",
            );
            if theme::ghost_button(ui, prune_now_label).clicked() {
                match self.store.prune_logs(self.config.log_retention_days) {
                    Ok(0) => self.set_status("Không có lịch sử cũ cần xóa."),
                    Ok(n) => {
                        self.invalidate_logs_cache();
                        self.set_status(&format!("Đã xóa {n} dòng lịch sử cũ."));
                    }
                    Err(e) => self.set_status(&format!("Dọn dẹp thất bại: {e}")),
                }
            }
        });
    }

    /// and `apply_import` validates before deleting anything it
    /// cannot replace — a failure after deletion is reported with
    /// the backup path so the user can restore manually).
    fn do_import(&mut self) {
        let path = self.backup_import_path.trim().to_string();
        if path.is_empty() {
            self.set_status("Nhập đường dẫn file nhập trước.");
            return;
        }
        let text = match crate::backup::read_import_file(std::path::Path::new(&path)) {
            Ok(t) => t,
            Err(e) => {
                self.set_status(&format!("Không đọc được file nhập: {e}"));
                return;
            }
        };
        let file = match crate::backup::parse_export(&text) {
            Ok(f) => f,
            Err(e) => {
                self.set_status(&format!("Nhập bị từ chối: {e}"));
                return;
            }
        };
        // Automatic local backup of the CURRENT state first.
        let backup_path = {
            let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
            config_dir().join(format!("nicord-backup-{ts}.json"))
        };
        let backup_note = match crate::backup::write_local_backup(
            &self.store,
            &self.config,
            &backup_path,
        ) {
            Ok(warnings) => {
                if warnings.is_empty() {
                    format!("Đã lưu bản sao lưu vào {}.", backup_path.display())
                } else {
                    // The safety net itself is incomplete: say so
                    // before the replace happens.
                    format!(
                        "Đã lưu bản sao lưu vào {} — CẢNH BÁO: {} hàng không đọc được đã bị bỏ qua khỏi bản sao lưu.",
                        backup_path.display(),
                        warnings.len()
                    )
                }
            }
            Err(e) => {
                self.set_status(&format!(
                    "Đã hủy nhập: không ghi được bản sao lưu tự động ({e}). Không có gì thay đổi."
                ));
                return;
            }
        };
        let passphrase = self.backup_import_passphrase.clone();
        match crate::backup::apply_import(&self.store, &file, &passphrase) {
            Ok((new_config, report)) => {
                self.config = new_config;
                // B3-D01: the import is live in memory, but the
                // success message must wait until the config
                // actually reached the disk.
                let config_saved = self.save_config_or_report();
                // Reload scenarios + live-apply caps to the engine.
                // Import replaced the whole database, so the startup
                // load warnings are stale: refresh them (and the
                // health report) from the new state.
                if let Ok((list, warnings)) = self.store.load_scenarios_with_warnings() {
                    if let Ok(mut mine) = self.scenarios.lock() {
                        *mine = list;
                    }
                    self.load_warnings = warnings;
                    let (_, dest_warnings) = self
                        .store
                        .load_destinations_with_warnings()
                        .unwrap_or_default();
                    self.load_warnings.extend(dest_warnings);
                    self.refresh_health();
                }
                self.invalidate_destinations_cache();
                self.invalidate_logs_cache();
                self.engine
                    .set_global_daily_cap(self.config.global_daily_cap);
                self.engine
                    .set_dest_error_limit(self.config.consecutive_error_limit);
                self.engine.set_antiban(self.config.antiban.clone());
                self.engine
                    .set_api_allowlist(self.config.api_allowed_hosts.clone());
                self.backup_warnings = report.warnings;
                self.backup_import_confirm = false;
                self.backup_import_passphrase.clear();
                self.selected = None;
                self.dest_selected_id = None;
                self.dest_draft = None;
                if config_saved {
                    self.set_status(&format!(
                        "Nhập xong: {} kịch bản, {} đích đến, {} mẫu. {backup_note}",
                        report.scenarios_imported,
                        report.destinations_imported,
                        report.templates_imported
                    ));
                }
            }
            Err(e) => {
                self.set_status(&format!(
                    "Nhập thất bại: {e} Không có gì thay đổi. {backup_note}"
                ));
            }
        }
    }

    /// Save every Settings change and live-apply it (engine
    /// anti-ban / allowlist / caps, autostart hook, tray). Called
    /// from the pinned save bar at the bottom of Settings.
    /// Save a pasted legacy webhook URL: parse + encrypt + store
    /// + mirror into the destinations table.
    ///
    /// Returns false (with the status already set) when the URL is
    /// invalid or cannot be stored, so the caller can abort the
    /// surrounding save. Empty input means "nothing pasted" and is
    /// not an error.
    fn save_pasted_webhook(&mut self) -> bool {
        let input = self.webhook_url_input.trim().to_string();
        if input.is_empty() {
            return true;
        }
        match parse_webhook_url(&input) {
            Ok(parsed) => match store_secret(ENTRY_LEGACY_WEBHOOK, &input) {
                Ok(enc) => {
                    self.config.encrypted_webhook_url = enc;
                    self.config.webhook_id = parsed.id.clone();
                    if let Ok(info) = self.webhook_info.lock() {
                        if let Some(w) = info.as_ref() {
                            if w.id == parsed.id {
                                self.config.webhook_name = w.display_name();
                            }
                        }
                    }
                    match save_config(&self.config) {
                        Ok(()) => {
                            if self.upsert_destination_from_legacy() {
                                self.invalidate_destinations_cache();
                                self.webhook_url_input.clear();
                                self.set_status("Đã lưu webhook (mã hóa, chỉ trên máy này).");
                                true
                            } else {
                                // Status already names the destination
                                // failure; do not claim the webhook
                                // is saved while the engine cannot
                                // see it.
                                false
                            }
                        }
                        Err(e) => {
                            self.set_status(&format!("Không lưu được cấu hình: {e}"));
                            false
                        }
                    }
                }
                Err(e) => {
                    self.set_status(&format!("Không mã hóa được webhook URL: {e}"));
                    false
                }
            },
            Err(e) => {
                self.set_status(&e);
                false
            }
        }
    }

    fn save_settings(&mut self) {
        // M2: the page has one Save button. A pasted webhook URL in
        // the webhook card is saved here too; an invalid URL aborts
        // the save so the user fixes it instead of losing the edit.
        if !self.save_pasted_webhook() {
            return;
        }
        // Clamp destination limits to their documented bounds.
        self.config.max_destinations = self
            .config
            .max_destinations
            .clamp(1, crate::destination::MAX_DESTINATIONS_HARD as u32);
        self.config.consecutive_error_limit = self.config.consecutive_error_limit.clamp(3, 10);
        let config_saved = self.save_config_or_report();
        // Live-apply the anti-ban settings to the running engine.
        self.engine.set_antiban(self.config.antiban.clone());
        // Live-apply the API host allowlist (no restart needed).
        self.engine
            .set_api_allowlist(self.config.api_allowed_hosts.clone());
        // Live-apply the destination caps (no restart needed).
        self.engine
            .set_global_daily_cap(self.config.global_daily_cap);
        self.engine
            .set_dest_error_limit(self.config.consecutive_error_limit);
        // Apply the real OS autostart hook.
        // B3-D01: never claim "Đã lưu cài đặt." when the config
        // never reached the disk — and do not apply the OS hook
        // either, or it would diverge from the un-saved config.
        if !config_saved {
            return;
        }
        match crate::autostart::set_enabled(self.config.autostart) {
            Ok(()) => self.set_status("Đã lưu cài đặt."),
            Err(e) => self.set_status(&format!(
                "Đã lưu cài đặt, nhưng không bật được khởi động cùng máy: {e}"
            )),
        }
        #[cfg(target_os = "windows")]
        self.sync_tray();
    }

    fn show_settings(&mut self, ui: &mut egui::Ui) {
        // Settings owns its scroll area plus a pinned save bar
        // (same pattern as the Builder's pinned action bar): the
        // save button used to sit mid-page and required scrolling
        // to find at the default window size.
        let bar_h = 64.0;
        let avail = ui.available_height();
        egui::ScrollArea::vertical()
            .id_salt("scroll_settings")
            .max_height((avail - bar_h).max(140.0))
            .show(ui, |ui| {
                self.show_settings_cards(ui);
            });
        ui.add_space(8.0);
        theme::slim_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                if theme::primary_button(ui, t(self.lang(), "btn.save_settings")).clicked() {
                    self.save_settings();
                }
                theme::muted(
                    ui,
                    "Lưu mọi thay đổi trên trang này, áp dụng ngay mà không cần khởi động lại.",
                );
            });
        });
    }

    fn show_settings_cards(&mut self, ui: &mut egui::Ui) {
        // Send mode: Webhook (official, recommended) or user-token
        // account mode. Switching never deletes the other credential.
        theme::group_label(ui, "GỬI TIN");
        ui.add_space(4.0);
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "settings.send_mode"));
            ui.horizontal(|ui| {
                ui.radio_value(
                    &mut self.config.send_mode,
                    SendMode::Webhook,
                    "Webhook (khuyến nghị)",
                );
                ui.radio_value(
                    &mut self.config.send_mode,
                    SendMode::UserToken,
                    "Tài khoản Discord",
                );
            });
            ui.label(
                RichText::new(
                    "Webhook là cách chính thức, chỉ gửi tin nhắn; Tài khoản có nguy cơ bị khóa.",
                )
                .small()
                .color(theme::palette().text_muted),
            )
            .on_hover_text(
                "Đổi chế độ không xóa thông tin đã lưu của chế độ kia. Webhook không gửi được lệnh, không có typing.",
            );
            // M4: the legacy webhook URL slot is empty for users who
            // configured via Destinations — say so instead of
            // claiming no webhook exists at all.
            let has_destination = self
                .store
                .load_destinations()
                .map(|ds| ds.iter().any(|d| !d.encrypted_url.trim().is_empty()))
                .unwrap_or(false);
            if self.config.send_mode == SendMode::Webhook
                && self.config.encrypted_webhook_url.is_empty()
            {
                if has_destination {
                    theme::muted(
                        ui,
                        "Đang dùng Đích đến — URL webhook quản lý ở màn Đích đến.",
                    );
                } else {
                    ui.label("Chưa có webhook URL — dán URL ở dưới và lưu lại.");
                }
            }
            if self.config.send_mode == SendMode::UserToken && !self.token_valid {
                ui.label("Chưa có token — dán token mới ở dưới, hoặc chọn Webhook.");
            }
        });
        ui.add_space(12.0);
        if self.config.send_mode == SendMode::Webhook {
            theme::card(ui, |ui| {
                theme::section_title(ui, t(self.lang(), "settings.webhook"));
                if !self.config.webhook_id.is_empty() {
                    ui.label(format!(
                        "Webhook đã lưu: {} (ID {})",
                        self.config.webhook_display_name(),
                        self.config.webhook_id
                    ));
                    // Health + last check (QoL Q2).
                    let health = self
                        .webhook_health_shared
                        .lock()
                        .map(|h| *h)
                        .unwrap_or(WebhookHealth::Unknown);
                    let checked = self
                        .webhook_last_checked_shared
                        .lock()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    let health_color = match health {
                        WebhookHealth::Ok => theme::palette().success,
                        WebhookHealth::Unknown => theme::palette().text_secondary,
                        _ => theme::palette().danger,
                    };
                    ui.label(
                        RichText::new(format!("Trạng thái: {}", health.label()))
                            .color(health_color),
                    );
                    if !checked.is_empty() {
                        theme::muted(ui, &format!("Kiểm tra gần nhất: {checked}"));
                    }
                    if health == WebhookHealth::NotFound {
                        ui.label(
                            RichText::new(
                                "Webhook đã bị xóa hoặc URL đã đổi. Tạo webhook mới trong Discord (Cài đặt kênh → Tích hợp → Webhook), dán URL mới bên dưới và lưu lại.",
                            )
                            .color(theme::palette().danger),
                        );
                    }
                    // Paused destinations (if any) are listed in the
                    // Destinations screen; a successful re-check here
                    // also clears their pause.
                    if ui.button("Kiểm tra lại webhook đã lưu").clicked() {
                        self.recheck_stored_webhook();
                    }
                }
                ui.label("Đổi webhook URL (URL mới sẽ được mã hóa khi lưu):");
                ui.add(
                    egui::TextEdit::singleline(&mut self.webhook_url_input)
                        .password(true)
                        .hint_text("dán webhook URL mới vào đây"),
                );
                // M2: one Save button for the whole page — the
                // pasted URL below is saved by "Lưu cài đặt" (see
                // `save_settings` -> `save_pasted_webhook`). Checking
                // stays separate: it never writes anything.
                if theme::ghost_button(ui, "Kiểm tra webhook").clicked() {
                    let url = self.webhook_url_input.clone();
                    self.check_webhook(url);
                }
                let check_msg = self
                    .webhook_check_status
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                if !check_msg.is_empty() {
                    ui.label(check_msg);
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Tên hiển thị khi gửi (để trống = tên webhook):");
                    ui.text_edit_singleline(&mut self.config.webhook_username);
                    crate::destination::truncate_username_override(
                        &mut self.config.webhook_username,
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Tên thân thiện cho đích đến (để trống = tên webhook):");
                    ui.text_edit_singleline(&mut self.config.webhook_friendly_name);
                });
            });
            ui.add_space(12.0);
        }
        // Destination limits (webhook mode). Saved via Save settings.
        if self.config.send_mode == SendMode::Webhook {
            theme::card(ui, |ui| {
                theme::section_title(ui, t(self.lang(), "settings.limits"));
                ui.horizontal(|ui| {
                    ui.label("Giới hạn tin/ngày toàn cục (mọi đích đến cộng lại):");
                    ui.add(egui::DragValue::new(&mut self.config.global_daily_cap).range(1..=1000));
                });
                ui.label(
                    RichText::new("Lưới an toàn chống chạy nhầm/chạy lặp.")
                        .small()
                        .color(theme::palette().text_muted),
                )
                .on_hover_text(
                    "Đặt cao sẽ hiện cảnh báo khi vượt quá 300 — giới hạn thật của Discord (429) luôn được tôn trọng khi chặt hơn. Số đếm đặt lại lúc 00:00 UTC.",
                );
                ui.horizontal(|ui| {
                    ui.label("Số đích đến tối đa (1–20):");
                    ui.add(egui::DragValue::new(&mut self.config.max_destinations).range(1..=20));
                });
                ui.horizontal(|ui| {
                    ui.label("Lỗi liên tiếp thì tạm dừng đích đến (3–10):");
                    ui.add(
                        egui::DragValue::new(&mut self.config.consecutive_error_limit)
                            .range(3..=10),
                    );
                });
            });
            ui.add_space(12.0);
        }
        // Token Validator: check the stored token and
        // show the account behind it. The token itself is never shown.
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "settings.account"));
            // Token entry lives here now, not only in onboarding:
            // without it there was no way to (re-)enter a token
            // once Settings was reached (the only way back to
            // onboarding was wiping all local data). Shown only
            // in UserToken mode; the card itself is shared with
            // Webhook mode, where the button below still checks
            // whatever token is stored.
            if self.config.send_mode == SendMode::UserToken {
                // Show the saved tail only when the stored value
                // actually resolves — a corrupt blob or a stale
                // `token_last4` must read as "no token".
                if self.token_valid && !self.config.token_last4.is_empty() {
                    ui.label(format!(
                        "Token đã lưu: {}",
                        mask_token(&self.config.token_last4)
                    ));
                }
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.token_input)
                            .password(true)
                            .hint_text("dán token mới vào đây"),
                    );
                    if theme::primary_button(ui, "Lưu token").clicked() {
                        self.save_token_from_settings();
                    }
                });
            }
            ui.horizontal(|ui| {
                if theme::primary_button(ui, "Kiểm tra token").clicked() {
                    self.check_token();
                }
                theme::muted(ui, "Kiểm tra token đã lưu: tên, ID, email, 2FA, Nitro.");
            });
            if let Ok(info) = self.token_info.lock() {
                if let Some(me) = info.as_ref() {
                    ui.add_space(6.0);
                    ui.label(format!("Tên: {} (@{})", me.display_name(), me.username));
                    ui.label(format!(
                        "ID: {}",
                        if me.id.is_empty() {
                            "—"
                        } else {
                            me.id.as_str()
                        }
                    ));
                    ui.label(format!("Email: {}", me.email.as_deref().unwrap_or("—")));
                    ui.label(format!(
                        "Đã xác minh email: {}",
                        if me.verified { "Có" } else { "Không" }
                    ));
                    ui.label(format!(
                        "2FA: {}",
                        if me.mfa_enabled { "Bật" } else { "Tắt" }
                    ));
                    ui.label(format!("Nitro: {}", me.nitro_label()));
                }
            }
        });
        ui.add_space(12.0);
        // Anti-ban: Smart Templates, Auto Typing,
        // Auto Break, Auto Delete. Saved to config.json and applied to
        // the running engine on Save. Audit M3: the whole card is
        // dead in Webhook mode, so it hides there behind one line.
        if self.config.send_mode == SendMode::Webhook {
            theme::card(ui, |ui| {
                theme::section_title(ui, "Chống ban");
                theme::muted(
                    ui,
                    "Tùy chọn chống ban chỉ áp dụng ở chế độ Tài khoản Discord.",
                );
            });
            ui.add_space(12.0);
        } else {
            theme::card(ui, |ui| {
                theme::section_title(ui, "Chống ban");
                ui.checkbox(
                    &mut self.config.antiban.smart_templates,
                    "Mẫu thông minh: Spintax {a|b} + biến thể tin nhắn ngẫu nhiên",
                )
                .on_hover_text(
                    "Áp dụng sau khi thay biến {{username}}/{{server}} — tin nhắn không lặp y hệt.",
                );
                ui.checkbox(
                    &mut self.config.antiban.auto_typing,
                    "Tự gõ: hiện “đang gõ...” trước khi gửi",
                );
                ui.horizontal(|ui| {
                    ui.label("Thời gian gõ (giây):");
                    ui.add(
                        egui::DragValue::new(&mut self.config.antiban.typing_min_sec)
                            .range(0..=30)
                            .speed(1),
                    );
                    ui.label("–");
                    ui.add(
                        egui::DragValue::new(&mut self.config.antiban.typing_max_sec)
                            .range(0..=30)
                            .speed(1),
                    );
                });
                ui.checkbox(
                    &mut self.config.antiban.auto_break,
                    "Nghỉ tự động: nghỉ dài định kỳ sau một số tin",
                );
                ui.horizontal(|ui| {
                    ui.label("Nghỉ sau (tin):");
                    ui.add(
                        egui::DragValue::new(&mut self.config.antiban.break_after_min)
                            .range(1..=500)
                            .speed(1),
                    );
                    ui.label("–");
                    ui.add(
                        egui::DragValue::new(&mut self.config.antiban.break_after_max)
                            .range(1..=500)
                            .speed(1),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Nghỉ trong (phút):");
                    ui.add(
                        egui::DragValue::new(&mut self.config.antiban.break_duration_min)
                            .range(1..=180)
                            .speed(1),
                    );
                    ui.label("–");
                    ui.add(
                        egui::DragValue::new(&mut self.config.antiban.break_duration_max)
                            .range(1..=180)
                            .speed(1),
                    );
                });
                ui.checkbox(
                    &mut self.config.antiban.auto_delete,
                    "Tự xóa: tự xóa tin sau khi gửi",
                );
                ui.horizontal(|ui| {
                    ui.label("Xóa sau (ms, 0 = ngay lập tức):");
                    ui.add(
                        egui::DragValue::new(&mut self.config.antiban.delete_delay_ms)
                            .range(0..=3_600_000)
                            .speed(100),
                    );
                });
                theme::muted(ui, "Tự xóa chỉ xóa tin Nicord vừa gửi, không xóa tin cũ.");
            });
            ui.add_space(12.0);
        }
        // API host allowlist (idea #5): edited in a local draft,
        // written back on change; persisted + live-applied by the
        // Save button below (same as the other settings here).
        theme::card(ui, |ui| {
            theme::section_title(ui, "Lấy dữ liệu — Máy chủ được phép");
            ui.label(
                RichText::new("Để trống: lấy từ bất kỳ địa chỉ https nào. Mỗi dòng một máy chủ.")
                    .small()
                    .color(theme::palette().text_muted),
            )
            .on_hover_text("'.example.com' cho phép mọi tên miền con.");
            let mut hosts = self.config.api_allowed_hosts.clone();
            let mut changed = false;
            let mut remove: Option<usize> = None;
            for (idx, host) in hosts.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::TextEdit::singleline(host).desired_width(240.0))
                        .changed()
                    {
                        changed = true;
                    }
                    if ui.button("x").clicked() {
                        remove = Some(idx);
                    }
                });
            }
            if let Some(idx) = remove {
                hosts.remove(idx);
                changed = true;
            }
            if ui.button("+ Thêm host").clicked() {
                hosts.push(String::new());
                changed = true;
            }
            if changed {
                // Empty rows are kept (so clearing a row to retype
                // does not delete it); matching ignores blanks.
                self.config.api_allowed_hosts = hosts;
            }
        });
        ui.add_space(12.0);
        theme::group_label(ui, "GIAO DIỆN & HÀNH VI");
        ui.add_space(4.0);
        theme::card(ui, |ui| {
            theme::section_title(ui, "Giới hạn");
            ui.checkbox(&mut self.config.autostart, "Khởi động cùng máy tính");
            #[cfg(target_os = "windows")]
            ui.checkbox(
                &mut self.config.tray_enabled,
                "Thu nhỏ xuống khay hệ thống khi đóng cửa sổ (X)",
            );
            #[cfg(not(target_os = "windows"))]
            theme::muted(ui, "Khay hệ thống: chỉ có trên Windows.");
            // Start minimized: instant toggle, saved immediately.
            // Label resolved first: the checkbox holds a &mut
            // borrow of the config while it is built.
            let start_minimized_label = t(self.lang(), "settings.start_minimized");
            if ui
                .checkbox(&mut self.config.start_minimized, start_minimized_label)
                .changed()
            {
                self.save_config_or_report();
            }
            ui.label(
                RichText::new("Khởi động cùng máy được ghi thật vào hệ thống.")
                    .small()
                    .color(theme::palette().text_muted),
            )
            .on_hover_text(
                "Khi bật khay hệ thống, đóng cửa sổ sẽ ẩn Nicord xuống khay thay vì thoát — bấm chuột phải vào icon khay để thoát hẳn.",
            );
            // The UI is Vietnamese-only (see i18n.rs): no language switch.
            // Theme (Q12): instant switch, saved immediately.
            ui.horizontal(|ui| {
                ui.label("Giao diện:");
                let mut choice = crate::theme::ThemeChoice::from_code(&self.config.theme);
                egui::ComboBox::from_id_salt("ui_theme")
                    .selected_text(match choice {
                        crate::theme::ThemeChoice::Dark => "Tối",
                        crate::theme::ThemeChoice::Light => "Sáng",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut choice, crate::theme::ThemeChoice::Dark, "Tối");
                        ui.selectable_value(&mut choice, crate::theme::ThemeChoice::Light, "Sáng");
                    });
                if choice.code() != self.config.theme {
                    self.config.theme = choice.code().to_string();
                    self.save_config_or_report();
                    crate::theme::apply_theme(
                        ui.ctx(),
                        choice,
                        crate::theme::UiScale::from_code(&self.config.ui_scale),
                    );
                    self.set_status("Đã đổi giao diện.");
                }
            });
            // Font size: instant switch, saved immediately.
            ui.horizontal(|ui| {
                ui.label(t(self.lang(), "settings.font_size"));
                let mut scale = crate::theme::UiScale::from_code(&self.config.ui_scale);
                egui::ComboBox::from_id_salt("ui_scale")
                    .selected_text(match scale {
                        crate::theme::UiScale::Small => t(self.lang(), "settings.font_small"),
                        crate::theme::UiScale::Medium => t(self.lang(), "settings.font_medium"),
                        crate::theme::UiScale::Large => t(self.lang(), "settings.font_large"),
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut scale,
                            crate::theme::UiScale::Small,
                            t(self.lang(), "settings.font_small"),
                        );
                        ui.selectable_value(
                            &mut scale,
                            crate::theme::UiScale::Medium,
                            t(self.lang(), "settings.font_medium"),
                        );
                        ui.selectable_value(
                            &mut scale,
                            crate::theme::UiScale::Large,
                            t(self.lang(), "settings.font_large"),
                        );
                    });
                if scale.code() != self.config.ui_scale {
                    self.config.ui_scale = scale.code().to_string();
                    self.save_config_or_report();
                    crate::theme::apply_theme(
                        ui.ctx(),
                        crate::theme::ThemeChoice::from_code(&self.config.theme),
                        scale,
                    );
                    self.set_status("Đã đổi cỡ chữ.");
                }
            });
            // Notification sounds (Q11): instant toggles, saved immediately.
            let sound_changed = ui
                .checkbox(
                    &mut self.config.sound_enabled,
                    "Âm báo khi gửi lỗi hoặc kênh bị tạm dừng",
                )
                .changed()
                | ui.checkbox(
                    &mut self.config.sound_on_success,
                    "Âm báo cả khi gửi thành công",
                )
                .changed();
            if sound_changed {
                self.save_config_or_report();
            }
            ui.horizontal(|ui| {
                if theme::ghost_button(ui, "Thử âm thanh").clicked() {
                    crate::notify::play_preview();
                }
                theme::muted(ui, "Âm báo không bao giờ chặn việc gửi tin.");
            });
            // Window geometry is remembered automatically; the reset
            // brings a lost/off-screen window back to the default.
            ui.horizontal(|ui| {
                if theme::ghost_button(ui, t(self.lang(), "settings.reset_window")).clicked() {
                    self.config.window_width = 0.0;
                    self.config.window_height = 0.0;
                    self.config.window_x = 0.0;
                    self.config.window_y = 0.0;
                    self.save_config_or_report();
                    self.last_window_rect = None;
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                            1100.0, 700.0,
                        )));
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                            100.0, 100.0,
                        )));
                    self.set_status("Đã đặt lại kích thước cửa sổ.");
                }
                theme::muted(
                    ui,
                    "Kích thước/vị trí cửa sổ được ghi nhớ tự động khi thoát.",
                );
            });
            // Keyboard shortcuts (reference only; see `handle_shortcuts`).
            theme::muted(
                ui,
                &format!(
                    "{}: Ctrl+S lưu · Ctrl+N kịch bản mới · Ctrl+1..5 chuyển màn hình · Esc đóng xác nhận",
                    t(self.lang(), "settings.shortcuts")
                ),
            );
        });
        ui.add_space(12.0);
        theme::group_label(ui, "HỆ THỐNG");
        ui.add_space(4.0);
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "settings.updates"));
            ui.checkbox(
                &mut self.config.auto_check_updates,
                "Tự động kiểm tra cập nhật khi mở app",
            );
            // Button and status on separate rows: button + the
            // unbounded status line (it can carry a full error
            // URL) in one horizontal overflowed the viewport and
            // — via the ScrollArea content-width feedback loop —
            // widened the whole Settings screen, clipping every
            // wrapped description (verified by screenshot).
            if theme::primary_button(ui, "Kiểm tra cập nhật").clicked() {
                self.check_updates(true);
            }
            let status = self.update_status_line();
            if !status.is_empty() {
                ui.add(egui::Label::new(status).wrap());
            }
            ui.label(
                RichText::new("Nicord chỉ hỏi bản phát hành công khai trên GitHub, không gửi dữ liệu cá nhân.")
                    .small()
                    .color(theme::palette().text_muted),
            )
            .on_hover_text(
                "Cập nhật chỉ diễn ra khi bạn đồng ý — file cài đặt được thay, còn token, kịch bản và lịch sử gửi vẫn nguyên.",
            );
        });
        ui.add_space(12.0);
        theme::group_label(ui, "DỮ LIỆU");
        ui.add_space(4.0);
        self.show_backup_card(ui);
        ui.add_space(12.0);
        self.show_maintenance_card(ui);
        ui.add_space(12.0);
        theme::danger_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Vùng nguy hiểm")
                    .color(theme::palette().danger)
                    .text_style(egui::TextStyle::Name("SectionTitle".into())),
            );
            if theme::danger_button(ui, "Xóa toàn bộ dữ liệu cục bộ (token, kịch bản)").clicked()
            {
                // Actually delete the scenarios too: resetting the config
                // alone left them in the DB (and in the UI), despite the
                // button promising to delete them.
                let mut delete_err: Option<String> = None;
                if let Ok(list) = self.scenarios.lock() {
                    for s in list.iter() {
                        if let Err(e) = self.store.delete_scenario(&s.id) {
                            if delete_err.is_none() {
                                delete_err = Some(format!("kịch bản '{}': {e}", s.name));
                            }
                        }
                    }
                }
                if let Ok(mut list) = self.scenarios.lock() {
                    list.clear();
                }
                self.selected = None;
                self.config = AppConfig::default();
                let config_saved = self.save_config_or_report();
                // Apply the reset theme at once (A28-PR13-06): the
                // default config is Light now, but without this the
                // palette/style stay Dark until restart, so the
                // Onboarding screen after reset would still be dark.
                crate::theme::apply_theme(
                    ui.ctx(),
                    crate::theme::ThemeChoice::from_code(&self.config.theme),
                    crate::theme::UiScale::from_code(&self.config.ui_scale),
                );
                self.screen = Screen::Onboarding;
                if let Some(e) = delete_err {
                    self.set_status(&format!("Không xóa được {e}"));
                } else if config_saved {
                    self.set_status("Đã xóa dữ liệu cục bộ.");
                }
            }
        });
    }

    /// Auto-update dialog: only opens when a newer release was found
    /// (or a download/install step failed after the user asked for
    /// it). "Để sau" dismisses until the next launch — nothing ever
    /// installs without the user pressing "Cập nhật ngay".
    fn show_update_dialog(&self, ctx: &egui::Context) {
        let (open, state, downloaded, total) = match self.update_status.lock() {
            Ok(u) => (u.dialog, u.state.clone(), u.downloaded, u.total),
            Err(_) => return,
        };
        if !open {
            return;
        }
        let current = updater::current_version();
        let mut close = false;
        egui::Window::new("Cập nhật Nicord")
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_width(380.0);
                match &state {
                    UpdateState::Available(info) => {
                        ui.label(format!(
                            "Có bản mới {} (bạn đang dùng v{}).",
                            info.tag, current
                        ));
                        theme::muted(
                            ui,
                            "Bản mới sẽ thay thế Nicord.exe, README.txt, LICENSE và icon.ico. Cài đặt, token và kịch bản của bạn không bị đụng tới.",
                        );
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if theme::primary_button(ui, "Cập nhật ngay").clicked() {
                                self.start_download();
                            }
                            if ui.button("Để sau").clicked() {
                                close = true;
                            }
                        });
                    }
                    UpdateState::Downloading => {
                        ui.label("Đang tải bản mới…");
                        if let Some(total) = total.filter(|t| *t > 0) {
                            ui.add(
                                egui::ProgressBar::new(downloaded as f32 / total as f32)
                                    .show_percentage(),
                            );
                        } else {
                            ui.spinner();
                        }
                        ui.label(format!(
                            "Đã tải {} / {}",
                            updater::fmt_bytes(downloaded),
                            total.map(updater::fmt_bytes).unwrap_or_else(|| "?".to_string())
                        ));
                    }
                    UpdateState::ReadyToInstall => {
                        ui.label("Đã tải xong. App sẽ tắt để cập nhật rồi tự mở lại.");
                        theme::muted(ui, "File cũ được giữ lại thành Nicord.exe.bak trong cùng thư mục.");
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if theme::primary_button(ui, "Cập nhật và khởi động lại").clicked() {
                                self.install_update();
                            }
                            if ui.button("Để sau").clicked() {
                                close = true;
                            }
                        });
                    }
                    UpdateState::Failed(e) => {
                        ui.label(format!("Cập nhật thất bại: {e}"));
                        ui.add_space(8.0);
                        if ui.button("Đóng").clicked() {
                            close = true;
                        }
                    }
                    // Checking / UpToDate / NoRelease / Idle never open
                    // the dialog; if the state moved on, close it.
                    _ => {
                        close = true;
                    }
                }
            });
        if close {
            if let Ok(mut u) = self.update_status.lock() {
                u.dialog = false;
                u.state = UpdateState::Idle;
            }
        }
    }
}

fn ctx_request_repaint(ui: &mut egui::Ui) {
    ui.ctx().request_repaint();
}

/// Process-wide shared tokio runtime for UI-triggered blocking calls
/// (token checks, webhook checks, test sends, deletes). Every call
/// site used to build a fresh multi-thread runtime per click; the
/// shared one is built once and reused. Safe because no call site
/// ever blocks nested inside another `block_on` on this runtime:
/// each handler blocks at most once, on the UI thread or on a
/// spawned thread that does one call. See the perf notes in
/// `docs/TECHNICAL.md` for the measured difference.
fn shared_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static RT: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Runtime::new().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| e.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapse_sim_runs_shows_three_plus_summary_when_all_blocked_same() {
        let now = chrono::Local::now();
        let run = |blocked: Option<&str>| crate::timeline::SimulatedRun {
            at: now,
            blocked: blocked.map(str::to_string),
        };
        let ten_same: Vec<_> = (0..10).map(|_| run(Some("chưa gắn đích đến"))).collect();
        assert_eq!(collapse_sim_runs(&ten_same), (3, Some("chưa gắn đích đến")));
        let mixed: Vec<_> = vec![
            run(Some("chưa gắn đích đến")),
            run(Some("vượt giới hạn ngày")),
            run(None),
        ];
        assert_eq!(collapse_sim_runs(&mixed), (3, None));
        let two_same: Vec<_> = (0..2).map(|_| run(Some("chưa gắn đích đến"))).collect();
        assert_eq!(collapse_sim_runs(&two_same), (2, Some("chưa gắn đích đến")));
        assert_eq!(collapse_sim_runs(&[]), (0, None));
    }

    #[test]
    fn builder_search_matches_name_and_channel_case_insensitively() {
        let mut s = Scenario::new("Morning Greeting");
        s.channel_id = "123456789".to_string();
        assert!(scenario_matches_query(&s, ""));
        assert!(scenario_matches_query(&s, "   "));
        assert!(scenario_matches_query(&s, "morning"));
        assert!(scenario_matches_query(&s, "GREET"));
        assert!(scenario_matches_query(&s, "3456"));
        assert!(!scenario_matches_query(&s, "evening"));
        assert!(!scenario_matches_query(&s, "999"));
    }

    #[test]
    fn try_enable_validates_and_enables() {
        // Webhook mode, no destination: stays disabled with a message.
        let mut list = vec![Scenario::new("No dest")];
        let msg = try_enable_scenario(&mut list, 0, true);
        assert!(msg.is_some());
        assert!(!list[0].enabled);

        // With a destination the fresh scenario is valid: enabled.
        list[0].destination_ids = vec!["dest-1".to_string()];
        let msg = try_enable_scenario(&mut list, 0, true);
        assert_eq!(msg, None);
        assert!(list[0].enabled);

        // Already enabled: silent no-op.
        let msg = try_enable_scenario(&mut list, 0, true);
        assert_eq!(msg, None);
        assert!(list[0].enabled);
    }

    #[test]
    fn next_run_cache_reuses_invalidates_and_recomputes_past_values() {
        use chrono::TimeZone;
        let mut cache = NextRunCache::default();
        let mut s = Scenario::new("t");
        s.schedule = Some(Schedule::Daily {
            time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
        });
        s.timezone = "UTC".to_string();
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 11, 17, 8, 0, 0)
            .unwrap()
            .with_timezone(&chrono::Local);
        let v1 = cache.next_run(&s, now).unwrap();
        // Second call reuses the cached value.
        assert_eq!(cache.next_run(&s, now).unwrap(), v1);
        // Schedule edit invalidates via the cache key.
        s.schedule = Some(Schedule::Daily {
            time: chrono::NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        });
        let v3 = cache.next_run(&s, now).unwrap();
        assert_ne!(v3, v1);
        // A cached value that already passed is recomputed at once.
        let later = chrono::Utc
            .with_ymd_and_hms(2026, 11, 17, 11, 0, 0)
            .unwrap()
            .with_timezone(&chrono::Local);
        let v4 = cache.next_run(&s, later).unwrap();
        assert!(v4 > v3);
        // Timezone edit invalidates too.
        s.timezone = "America/New_York".to_string();
        let v5 = cache.next_run(&s, later).unwrap();
        assert_ne!(v5, v4);
        // No schedule → None; the batch helper covers the list.
        s.schedule = None;
        assert!(cache.next_run(&s, now).is_none());
        let mut s2 = Scenario::new("u");
        s2.schedule = Some(Schedule::Daily {
            time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
        });
        s2.timezone = "UTC".to_string();
        let map = cache.next_runs(&[s, s2.clone()], now);
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(&s2.id));
    }

    #[test]
    fn try_enable_clears_last_run_for_once_scenarios() {
        use chrono::TimeZone;
        let mut s = Scenario::new("Once fired");
        s.destination_ids = vec!["dest-1".to_string()];
        s.schedule = Some(Schedule::Once {
            at: chrono::Utc.with_ymd_and_hms(2026, 11, 17, 9, 0, 0).unwrap(),
        });
        s.last_run_at = Some(chrono::Utc.with_ymd_and_hms(2026, 11, 17, 9, 0, 5).unwrap());
        let mut list = vec![s];
        assert_eq!(try_enable_scenario(&mut list, 0, true), None);
        assert!(list[0].enabled);
        assert_eq!(list[0].last_run_at, None);

        // Recurring schedules keep their anchor: re-enabling must
        // not replay already-fired runs.
        let mut s = Scenario::new("Daily");
        s.destination_ids = vec!["dest-1".to_string()];
        let fired = chrono::Utc.with_ymd_and_hms(2026, 11, 17, 9, 0, 5).unwrap();
        s.last_run_at = Some(fired);
        let mut list = vec![s];
        assert_eq!(try_enable_scenario(&mut list, 0, true), None);
        assert_eq!(list[0].last_run_at, Some(fired));
    }

    #[test]
    fn try_enable_user_mode_enforces_one_channel() {
        // Two valid user-mode scenarios on different channels: the
        // second enable must fail the 1-channel rule.
        let mut a = Scenario::new("A");
        a.channel_id = "111".to_string();
        let mut b = Scenario::new("B");
        b.channel_id = "222".to_string();
        let mut list = vec![a, b];
        assert_eq!(try_enable_scenario(&mut list, 0, false), None);
        assert!(list[0].enabled);
        let msg = try_enable_scenario(&mut list, 1, false);
        assert!(msg.is_some());
        assert!(!list[1].enabled);
    }

    /// Perf harness (ignored: run with `cargo test -- --ignored`).
    /// Compares building a fresh runtime per call against the shared
    /// runtime. Prints, never asserts on timing.
    #[test]
    #[ignore]
    fn bench_runtime_new_vs_shared() {
        let _ = shared_runtime(); // warm up, excluded from timing
        let n = 50u32;
        let start = std::time::Instant::now();
        for _ in 0..n {
            let _rt = tokio::runtime::Runtime::new().unwrap();
        }
        let new_avg_us = start.elapsed().as_micros() as f64 / n as f64;
        let start = std::time::Instant::now();
        for _ in 0..n {
            let _ = shared_runtime().unwrap();
        }
        let shared_avg_us = start.elapsed().as_micros() as f64 / n as f64;
        eprintln!("Runtime::new: {new_avg_us:.1} µs/call; shared_runtime: {shared_avg_us:.1} µs/call ({n} calls each)");
    }

    /// Tests that build a full `NicordApp` must never touch the
    /// user's real config: `NicordApp::new` may save the migrated
    /// config, and `save_config` writes to `config_dir()`. Point
    /// the test-only `NICORD_TEST_CONFIG_DIR` override (see
    /// `store::config_dir`) at a throwaway dir first — `dirs`
    /// only honours `XDG_CONFIG_HOME` on Linux, so XDG alone
    /// would write to the real OS config dir on macOS/Windows.
    /// Process-global — serialized by `CONFIG_TEST_LOCK` with
    /// the other config tests.
    static CONFIG_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Take the config-test lock, recovering from a poisoned lock:
    /// a failing test must not cascade into the others.
    fn config_test_lock() -> std::sync::MutexGuard<'static, ()> {
        CONFIG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn test_config_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nicord-test-config-{}", std::process::id()));
        // Create it up front: the blocker test writes a file into
        // it, and on macOS/Windows nothing else creates it first
        // (on Linux `save_config` used to create it implicitly).
        std::fs::create_dir_all(&dir).expect("create test config dir");
        std::env::set_var("NICORD_TEST_CONFIG_DIR", &dir);
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        dir
    }

    /// Poison the scenarios mutex of a test app, so the next
    /// `save_scenarios` hits the lock-error path.
    fn poison_scenarios(app: &NicordApp) {
        let scenarios = app.scenarios.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = scenarios.lock().unwrap();
            panic!("poison the scenarios mutex for this test");
        }));
    }

    #[test]
    fn save_scenarios_persists_every_scenario() {
        let _guard = config_test_lock();
        test_config_dir();
        let store = Arc::new(Store::open_memory().unwrap());
        let app = NicordApp::new(store.clone());
        {
            let mut list = app.scenarios.lock().unwrap();
            list.push(Scenario::new("Buổi sáng"));
        }
        assert!(app.save_scenarios().is_ok());
        assert!(app.save_scenarios_or_report());
        let loaded = store.load_scenarios().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Buổi sáng");
    }

    #[test]
    fn save_scenarios_reports_lock_failure_instead_of_swallowing_it() {
        let _guard = config_test_lock();
        test_config_dir();
        let app = NicordApp::new(Arc::new(Store::open_memory().unwrap()));
        poison_scenarios(&app);
        let err = app.save_scenarios().unwrap_err();
        assert!(err.contains("không khóa được"), "{err}");
        assert!(!app.save_scenarios_or_report());
        assert!(
            app.status_text().contains("Không lưu được"),
            "{}",
            app.status_text()
        );
    }

    #[test]
    fn create_scenario_keeps_the_name_when_the_save_fails() {
        let _guard = config_test_lock();
        test_config_dir();
        let mut app = NicordApp::new(Arc::new(Store::open_memory().unwrap()));
        poison_scenarios(&app);
        app.new_scenario_name = "Tên test".to_string();
        app.create_scenario();
        assert_eq!(app.new_scenario_name, "Tên test");
        assert!(
            app.status_text().contains("Không lưu được"),
            "{}",
            app.status_text()
        );
    }

    #[test]
    fn create_scenario_clears_the_name_when_the_save_succeeds() {
        let _guard = config_test_lock();
        test_config_dir();
        let mut app = NicordApp::new(Arc::new(Store::open_memory().unwrap()));
        app.new_scenario_name = "Tên test".to_string();
        app.create_scenario();
        assert!(app.new_scenario_name.is_empty());
        assert_eq!(app.scenarios.lock().unwrap().len(), 1);
    }

    #[test]
    fn save_config_or_report_persists_the_config() {
        let _guard = config_test_lock();
        let dir = test_config_dir();
        let app = NicordApp::new(Arc::new(Store::open_memory().unwrap()));
        assert!(app.save_config_or_report());
        let text = std::fs::read_to_string(dir.join("nicord").join("config.json")).unwrap();
        assert!(serde_json::from_str::<AppConfig>(&text).is_ok(), "{text}");
    }

    #[test]
    fn save_config_or_report_reports_a_failed_save() {
        let _guard = config_test_lock();
        let dir = test_config_dir();
        // Point the config dir at a regular file: create_dir_all
        // fails, so save_config fails without touching the real
        // config — or the writable test dir.
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        std::env::set_var("NICORD_TEST_CONFIG_DIR", &blocker);
        std::env::set_var("XDG_CONFIG_HOME", &blocker);
        let app = NicordApp::new(Arc::new(Store::open_memory().unwrap()));
        // Assert while the override still points at the blocker —
        // restoring it first would make the save succeed against
        // the writable test dir.
        assert!(!app.save_config_or_report());
        assert!(
            app.status_text().contains("Không lưu được cấu hình"),
            "{}",
            app.status_text()
        );
        // Restore the writable dir for the rest of the process.
        std::env::set_var("NICORD_TEST_CONFIG_DIR", &dir);
        std::env::set_var("XDG_CONFIG_HOME", &dir);
    }
}
