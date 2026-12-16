use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SchedMode {
    Minutes,
    Hours,
    Daily,
    Weekly,
    Once,
    Custom,
    Cron,
}

pub(super) fn sched_mode(schedule: &Option<Schedule>) -> SchedMode {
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
pub(super) fn scenario_matches_query(s: &Scenario, query: &str) -> bool {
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
pub(super) fn try_enable_scenario(
    list: &mut [Scenario],
    i: usize,
    is_webhook: bool,
) -> Option<String> {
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
pub(super) enum AttachmentStatus {
    Ok(u64),
    Missing,
    Oversize(u64),
    NotAFile,
    Empty,
}

pub(super) fn attachment_status(path: &str) -> AttachmentStatus {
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
pub(super) fn sender_for_config(config: &AppConfig) -> Option<MessageSender> {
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
pub(super) fn log_status_label(status: &str) -> &'static str {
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
pub(super) fn truncate_display(value: &str, max: usize) -> String {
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
pub(super) fn exported_scenario_files() -> Vec<String> {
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

pub(super) fn resolve_senders_for_scenario(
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
pub(super) fn sender_for_destination(dest: &Destination) -> Option<MessageSender> {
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
pub(super) fn collapse_sim_runs(runs: &[crate::timeline::SimulatedRun]) -> (usize, Option<&str>) {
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

pub(super) fn ctx_request_repaint(ui: &mut egui::Ui) {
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
pub(super) fn shared_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static RT: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> =
        std::sync::OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Runtime::new().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| e.clone())
}
