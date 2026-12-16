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

mod builder;
mod dashboard;
mod destinations;
mod helpers;
mod logs;
mod onboarding;
mod settings;

pub(crate) use helpers::*;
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
    pub(super) fn error_pause_label(&self) -> Option<String> {
        self.engine
            .error_pause_remaining()
            .map(|d| format!("{}:{:02}", d.as_secs() / 60, d.as_secs() % 60))
    }

    /// "m:ss" left in the global 429 pause, if the pause is in
    /// effect (A56-PR14-05). Same countdown format as
    /// `error_pause_label`.
    pub(super) fn global_pause_label(&self) -> Option<String> {
        self.engine
            .global_pause_remaining()
            .map(|d| format!("{}:{:02}", d.as_secs() / 60, d.as_secs() % 60))
    }

    /// "m:ss" left in whichever engine pause has longer remaining
    /// (3-error pause, F-GUI-4; global 429 pause, A56-PR14-05),
    /// if either is in effect. The Dashboard engine card reads
    /// this fresh every frame, so a global pause no longer looks
    /// like the engine is still running.
    pub(super) fn engine_pause_label(&self) -> Option<String> {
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

    pub(super) fn refresh_health(&mut self) {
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
    pub(super) fn lang(&self) -> Lang {
        Lang::from_code(&self.config.language)
    }

    pub(super) fn set_status(&self, msg: &str) {
        self.set_status_with_kind(msg, crate::theme::BannerKind::Info);
    }

    /// Set the status banner text WITH an explicit semantic kind.
    /// Phase-3 review fix (cubic P2 / Sourcery): the banner colour
    /// used to be inferred from substrings of free-form text, which
    /// misclassified many messages. The kind is now stored next to
    /// the message by the caller that KNOWS the outcome — no keyword
    /// matching in the render path. `set_status` (compat) keeps
    /// Info as the neutral default.
    pub(super) fn set_status_with_kind(&self, msg: &str, kind: crate::theme::BannerKind) {
        if let Ok(mut s) = self.status.lock() {
            *s = msg.to_string();
        }
        if let Ok(mut k) = self.status_kind.lock() {
            *k = kind;
        }
    }

    pub(super) fn status_text(&self) -> String {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// The semantic banner kind stored with the last status message
    /// (see `set_status_with_kind`). Falls back to Warning when the
    /// kind was never set.
    pub(super) fn status_banner_kind(&self) -> crate::theme::BannerKind {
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
    pub(super) fn save_scenarios(&self) -> Result<(), String> {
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
    pub(super) fn save_scenarios_or_report(&self) -> bool {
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
    pub(super) fn save_config_or_report(&self) -> bool {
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
    pub(super) fn persist_or_report(&self, action: &str, result: Result<(), String>) -> bool {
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
    pub(super) fn create_scenario(&mut self) {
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
    pub(super) fn test_send_target(&self) -> Option<Scenario> {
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
    pub(super) fn test_send(&self) {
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
    pub(super) fn save_token_from_settings(&mut self) {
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
    pub(super) fn check_token(&self) {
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
    pub(super) fn check_webhook(&self, url: String) {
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
    pub(super) fn upsert_destination_from_legacy(&self) -> bool {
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
    pub(super) fn recheck_stored_webhook(&self) {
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
    pub(super) fn test_command(&self, i: usize, node_id: &str) {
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
    pub(super) fn check_updates(&self, manual: bool) {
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
    pub(super) fn update_status_line(&self) -> String {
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
    pub(super) fn start_download(&self) {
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
    pub(super) fn install_update(&self) {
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
    pub(super) fn sync_tray(&mut self) {
        if self.config.tray_enabled && self.tray.is_none() {
            self.tray = crate::tray::Tray::new();
            if self.tray.is_none() {
                self.set_status("Không tạo được biểu tượng khay.");
            }
        } else if !self.config.tray_enabled {
            self.tray = None;
        }
    }

    pub(super) fn start_engine(&self) {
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
    pub(super) fn load_guilds(&self) {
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
    pub(super) fn load_channels(&self, guild_id: String) {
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
    pub(super) fn handle_shortcuts(&mut self, ctx: &egui::Context) {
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
    pub(super) fn capture_window_rect(&mut self, ctx: &egui::Context) {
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
    pub(super) fn persist_window_geometry(&mut self) {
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
