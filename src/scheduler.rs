//! Scheduler + send engine (Spec §6).
//! One queue per channel, never two sends to the same channel in parallel.
//! Missed runs while the machine is off are NOT bulk-sent on restart —
//! only the next scheduled run fires, and the miss is logged.
//!
//! Firing rule (see `scenario::due_time`): a scenario fires once per
//! scheduled time. `last_run_at` (the last *scheduled* time that fired)
//! is persisted to SQLite on every successful send, so a restart can
//! never re-fire or duplicate a run. `Once` fires exactly once and is
//! then disabled.

use crate::{
    antiban::{sanitize_content, AntiBanConfig},
    destination::{Destination, FailureState},
    discord::{build_interaction_payload, make_nonce, DiscordClient, DiscordError},
    gateway::{Gateway, SESSION_WAIT_SECS},
    scenario::{
        due_time, render_template_with_vars, ApiCallConfig, CommandConfig, Node, NodeKind,
        Scenario, Schedule,
    },
    spintax::{apply_spintax, vary_message},
    store::Store,
    webhook::MessageSender,
};
use chrono::{DateTime, Local, NaiveDate, Timelike, Utc};
use rand::{rngs::StdRng, SeedableRng};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
pub struct SendLogEntry {
    pub scenario_id: String,
    pub scenario_name: String,
    pub channel_id: String,
    pub status: String,
    pub detail: String,
    /// Discord message id of the sent message ("" when unknown, e.g.
    /// a webhook 204 or a failure). Used by manual delete (Q13).
    pub message_id: String,
    /// Destination the send went through ("" in user-token mode).
    pub destination_id: String,
}

/// Single-product rule: at most 1 distinct channel across all *enabled*
/// scenarios. Returns the offending description, if any.
pub fn channels_violation(scenarios: &[Scenario]) -> Option<String> {
    let mut channels: Vec<&str> = scenarios
        .iter()
        .filter(|s| s.enabled)
        .map(|s| s.channel_id.as_str())
        .filter(|c| !c.is_empty())
        .collect();
    channels.sort_unstable();
    channels.dedup();
    if channels.len() > 1 {
        Some(format!(
            "Nicord cho phép 1 kênh, nhưng các kịch bản đang bật dùng {} kênh khác nhau",
            channels.len()
        ))
    } else {
        None
    }
}

/// Has the UTC-day bucket rolled over since `last_day`?
/// Pure over its inputs: callers pass a UTC instant, so the result never
/// depends on the machine timezone. In particular, local midnight does
/// NOT reset the daily cap — only 00:00 UTC does.
pub fn utc_day_rolled_over(last_day: NaiveDate, now_utc: DateTime<Utc>) -> bool {
    last_day != now_utc.date_naive()
}

/// Auto Break state: sends since the last break and the send count
/// that triggers the next one (drawn fresh after every break).
#[derive(Debug, Clone, Copy)]
struct BreakState {
    sent_since_break: u32,
    next_break_at: u32,
}

pub struct Engine {
    pub store: Arc<Store>,
    /// Anti-ban settings, live-editable from Settings: the UI writes a
    /// new config while the engine reads a clone per send, so a toggle
    /// takes effect without restarting the engine.
    pub antiban: std::sync::RwLock<AntiBanConfig>,
    /// API host allowlist (idea #5), live-editable the same way:
    /// the UI writes the list, the engine reads a clone per fetch.
    /// Empty = any HTTPS host.
    pub api_allowed_hosts: std::sync::RwLock<Vec<String>>,
    /// Last send time per channel (enforces the per-channel interval).
    last_sent: Mutex<HashMap<String, Instant>>,
    /// Last message index sent per scenario (rotation never repeats).
    last_msg_index: Mutex<HashMap<String, usize>>,
    /// Messages sent today per account (daily cap). Initialised from the
    /// persisted send log, so a restart does not reset the count.
    /// The bucket is the UTC date (`last_day`): the cap resets at 00:00
    /// UTC, never at local midnight.
    sent_today: Mutex<u32>,
    last_day: Mutex<chrono::NaiveDate>,
    pub emergency_stop: Arc<AtomicBool>,
    pub running: Arc<AtomicBool>,
    /// True while a `run_loop` task holds the single-loop claim,
    /// including wind-down after Emergency Stop. Distinct from
    /// `running`: `stop_all()` clears `running` immediately, but the
    /// old loop may still be finishing a send, so a new loop must not
    /// start until this claim is released.
    loop_active: Arc<AtomicBool>,
    /// Per-destination 429 cooldowns (destination id -> resume time).
    /// std Mutex: short critical sections, no await while held, and
    /// the UI never needs to read them.
    cooldowns: std::sync::Mutex<HashMap<String, Instant>>,
    /// Global 429 pause (all destinations) until this instant.
    global_pause_until: std::sync::Mutex<Option<Instant>>,
    /// Consecutive errors per destination id (auto-pause tracking).
    dest_errors: std::sync::Mutex<HashMap<String, u32>>,
    /// Global daily cap (webhook mode, live-editable from Settings).
    global_daily_cap: AtomicU32,
    /// Consecutive-error limit before auto-pause (live-editable).
    dest_error_limit: AtomicU32,
    /// Real identity for template vars, fetched once at engine start
    /// (`get_me` + first guild). Falls back to ("you", "server") only
    /// when that call fails, and the failure is logged.
    identity: Mutex<(String, String)>,
    identity_last_try: Mutex<Option<Instant>>,
    /// Auto Break progress.
    break_state: Mutex<BreakState>,
    /// Gateway client for slash commands (lazy: connects only when a
    /// slash command actually fires).
    gateway: Arc<Gateway>,
    /// Guild id per channel, resolved from `GET /channels/{id}` the
    /// first time a slash command fires in that channel. Session-only
    /// (a restart re-resolves): a failed channel read falls back to
    /// the cached value, and only fails the send when both are
    /// missing. None = a DM channel (no guild).
    guild_cache: std::sync::Mutex<HashMap<String, Option<String>>>,
    /// Failed sends this session (dashboard success rate). Skips
    /// ("skip: ...") are not failures and are never counted here.
    /// Messages deleted by Auto Delete this session.
    deleted_today: std::sync::Mutex<u32>,
    /// When this engine was created (dashboard send rate / uptime).
    pub started_at: Instant,
    /// Last run-state persistence failure (M2): a failed
    /// last-run save means a restart re-fires the run, so the
    /// error is remembered for the Dashboard health card until a
    /// later save succeeds. None = no failure recorded.
    last_persist_error: std::sync::Mutex<Option<String>>,
    /// End of the 10-minute engine pause after 3 consecutive
    /// errors (F-GUI-4). Runtime-only on purpose: a restart
    /// resets the circuit breaker, like a fresh engine. None =
    /// not paused. The UI reads it so the pause is visible
    /// instead of silently looking like "Running".
    error_pause_until: std::sync::Mutex<Option<Instant>>,
    /// Test-only counter (A49-PR14-06 fix round 1): how many due
    /// scenarios the run loop has reached (incremented immediately
    /// before `claim_send_intent`). Lets the regression test
    /// observe the tick-skip directly — the claim/defer/release
    /// churn the skip removes leaves no other trace, because
    /// `send_once` defers before any HTTP during a global pause
    /// and `release_send_intent` DELETEs the intent row.
    #[cfg(test)]
    due_scenarios_reached: AtomicUsize,
}

/// Human-readable byte size ("340 B", "2.1 KB", "9.0 MB") for
/// attachment status lines. Shared with the Builder UI.
pub(crate) fn format_bytes(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

/// Read attachment files for one send (idea #4). Returns
/// (files, skipped): a missing/unreadable/oversize/non-file path
/// is skipped with its reason — never fatal, never a crash. Only
/// the file NAME (never the full path) is reported, to keep local
/// paths out of logs. At most MAX_ATTACHMENTS files are read
/// (validation enforces the same cap; this clamps defensively for
/// hand-built scenarios). Synchronous reads: files are local and
/// capped at 8 MiB each, so the block is short.
fn load_attachments(paths: &[String]) -> (Vec<crate::discord::AttachedFile>, Vec<String>) {
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for raw in paths.iter().take(crate::discord::MAX_ATTACHMENTS) {
        let path = raw.trim();
        if path.is_empty() {
            continue;
        }
        let name = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "(file chưa đặt tên)".to_string());
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(_) => {
                skipped.push(format!("{name} (không tìm thấy)"));
                continue;
            }
        };
        if !meta.is_file() {
            skipped.push(format!("{name} (không phải file)"));
            continue;
        }
        if meta.len() > crate::discord::MAX_ATTACHMENT_BYTES {
            skipped.push(format!(
                "{name} (vượt giới hạn 8 MB: {})",
                format_bytes(meta.len())
            ));
            continue;
        }
        match std::fs::read(path) {
            Ok(bytes) => {
                // Re-check after the read: the file may have grown
                // between the metadata check and the read.
                if bytes.len() as u64 > crate::discord::MAX_ATTACHMENT_BYTES {
                    skipped.push(format!(
                        "{name} (vượt giới hạn 8 MB: {})",
                        format_bytes(bytes.len() as u64)
                    ));
                    continue;
                }
                files.push(crate::discord::AttachedFile {
                    filename: name.clone(),
                    content_type: crate::discord::guess_content_type(&name).to_string(),
                    bytes,
                });
            }
            Err(e) => skipped.push(format!("{name} (không đọc được: {e})")),
        }
    }
    (files, skipped)
}

/// Storage key for a scenario's last message id (idea #2): the
/// destination id in webhook mode, the channel id in user-token
/// mode. One entry per target, so broadcast + edit mode track
/// each destination's living message separately.
fn edit_key(destination: Option<&Destination>, channel_id: &str) -> String {
    destination
        .map(|d| d.id.clone())
        .unwrap_or_else(|| channel_id.to_string())
}

/// What one `send_once` call produced, for the run loop to
/// consume atomically (follow-up/pr01-review, T-PR1-04/T-PR1-08):
/// the Discord message id, the counter names of the content that
/// was actually rendered (not every template in the scenario),
/// and the send-log rows the send produced. The run loop persists
/// the log rows in the same `record_send_with_logs` transaction, so a
/// crash cannot leave a "sent" log without its recorded run.
#[derive(Debug, Clone)]
pub struct SendOutcome {
    pub message_id: String,
    pub counter_names: Vec<String>,
    pub log_entries: Vec<SendLogEntry>,
}

/// One target's result inside a broadcast firing (idea #1).
struct TargetResult {
    /// Display label for error detail ("account" in user-token
    /// mode, the destination's display name in webhook mode).
    label: String,
    /// Destination id ("" in user-token mode) for the log row.
    destination_id: String,
    /// Channel id for the log row (destination channel in webhook
    /// mode, scenario channel in user-token mode).
    channel_id: String,
    /// Edit-in-place storage key (idea #2).
    edit_key: String,
    result: Result<SendOutcome, String>,
}

/// Outcome of one broadcast firing: per-target results folded into
/// the run loop's existing error taxonomy, so one firing consumes
/// exactly one run and one destination's failure never blocks the
/// others.
enum BroadcastOutcome {
    /// At least one target accepted the send.
    Success,
    /// No target succeeded, but at least one send may already have
    /// been accepted by Discord (ambiguous failure after the
    /// request was sent, e.g. timeout/5xx after 3 attempts). The
    /// run is consumed as uncertain, never retried: a duplicate is
    /// worse than a skip (follow-up/pr01-review, T-PR1-02).
    Uncertain(String),
    /// Every attempted target deferred (429 cooldown / min interval).
    Deferred(String),
    /// Every attempted target skipped (cap / quiet window / disabled).
    Skipped(String),
    /// The scenario itself is invalid.
    Invalid(String),
    /// Every attempted target failed with a hard error. Carries the
    /// combined detail naming every target.
    Failed(String),
}

/// Whether an error is a hard failure (counts toward error
/// limits), as opposed to the run loop's defer/skip/invalid
/// taxonomy.
fn is_hard_broadcast_error(e: &str) -> bool {
    !(e.starts_with("defer:") || e.starts_with("skip:") || e.starts_with("invalid scenario:"))
}

/// Derive a distinct, stable nonce for one command node from the
/// firing's intent nonce: the intent nonce identifies the due run,
/// the node index identifies the logical send within it. Two distinct
/// commands in one firing go to the same channel and must never share
/// a nonce, or Discord's dedup would treat the second as a retry of
/// the first; and a re-fire of the same run must reuse the same
/// per-node nonce, so a retried node is still deduped against its
/// own first attempt. `make_nonce()` values are decimal snowflakes,
/// so adding the small index keeps a valid decimal nonce.
fn command_node_nonce(intent_nonce: &str, node_index: usize) -> String {
    match intent_nonce.parse::<u64>() {
        Ok(base) => (base.saturating_add(node_index as u64)).to_string(),
        // Cannot happen: the intent nonce always comes from
        // `make_nonce()` (or a fresh one for manual sends).
        Err(_) => intent_nonce.to_string(),
    }
}

/// Make an error after a partial run non-retryable: once earlier
/// commands already ran in this firing, the run must be consumed,
/// never re-fired, or the next tick would send those commands
/// again. The error becomes `uncertain:` — the run loop's
/// consuming outcome for "something may already have gone out"
/// (it marks the intent uncertain and advances past the run).
/// A bare hard error is NOT enough: the `Failed` branch releases
/// the intent and the next tick re-fires the same due run. With
/// nothing run yet, the error passes through so the run retries
/// later as before (see `Engine::send_commands`). Errors that
/// already consume the run (`uncertain:`, `skip:`,
/// `invalid scenario:`) pass through unchanged.
fn demote_defer_after_partial(ran: usize, e: String) -> String {
    if ran == 0 {
        return e;
    }
    if e.starts_with("uncertain:") || e.starts_with("skip:") || e.starts_with("invalid scenario:") {
        return e;
    }
    // Follow-up/pr02-review, T-PR2-05: ANY error after commands
    // already ran — a `defer:`, an Emergency Stop on the next
    // command, a hard failure — is non-retryable. (The auto-break
    // interruption itself is already warn-only since PR-02; the
    // real trigger is the next command failing the Emergency Stop
    // check.)
    let detail = e
        .strip_prefix("defer:")
        .map(str::trim)
        .unwrap_or(e.as_str());
    format!(
        "uncertain: đã chạy {ran} lệnh rồi, lệnh tiếp theo lỗi nên không chạy lại được: {detail}"
    )
}

/// Fold per-target results into one outcome. Precedence: any
/// success wins; otherwise an uncertain send wins over a defer (a
/// possibly-accepted send must never be retried, even to let
/// another target retry); otherwise a defer wins (a retryable
/// target must never be consumed as failed); otherwise a hard
/// failure wins (it must surface and count); skip and invalid
/// consume quietly.
/// `results` must be non-empty (the caller skips the firing when
/// nothing was attempted).
fn aggregate_broadcast(results: &[TargetResult]) -> BroadcastOutcome {
    if results.iter().any(|r| r.result.is_ok()) {
        return BroadcastOutcome::Success;
    }
    let first_with = |prefix: &str| {
        results
            .iter()
            .filter_map(|r| r.result.as_ref().err())
            .find(|e| e.starts_with(prefix))
            .cloned()
    };
    if let Some(e) = first_with("uncertain:") {
        return BroadcastOutcome::Uncertain(e);
    }
    if let Some(e) = first_with("defer:") {
        return BroadcastOutcome::Deferred(e);
    }
    if results
        .iter()
        .filter_map(|r| r.result.as_ref().err())
        .any(|e| is_hard_broadcast_error(e))
    {
        let combined = results
            .iter()
            .filter_map(|r| r.result.as_ref().err().map(|e| format!("{}: {e}", r.label)))
            .collect::<Vec<_>>()
            .join("; ");
        return BroadcastOutcome::Failed(format!(
            "gửi tới nhiều đích đến thất bại cho {} đích: {combined}",
            results.len()
        ));
    }
    if let Some(e) = first_with("skip:") {
        return BroadcastOutcome::Skipped(e);
    }
    if let Some(e) = first_with("invalid scenario:") {
        return BroadcastOutcome::Invalid(e);
    }
    // Unreachable: every result is Err, and any Err is either
    // defer/skip/invalid or hard. Kept as a defensive fallback so a
    // future error prefix can never silently consume a run.
    BroadcastOutcome::Failed("gửi tới nhiều đích đến thất bại: lỗi không rõ".to_string())
}

impl Engine {
    pub fn new(
        store: Arc<Store>,
        antiban: AntiBanConfig,
        global_daily_cap: u32,
        dest_error_limit: u32,
    ) -> Self {
        let sent = store.count_sends_today();
        Self {
            store,
            antiban: std::sync::RwLock::new(antiban),
            api_allowed_hosts: std::sync::RwLock::new(Vec::new()),
            last_sent: Mutex::new(HashMap::new()),
            last_msg_index: Mutex::new(HashMap::new()),
            sent_today: Mutex::new(sent),
            last_day: Mutex::new(Utc::now().date_naive()),
            emergency_stop: Arc::new(AtomicBool::new(false)),
            running: Arc::new(AtomicBool::new(false)),
            loop_active: Arc::new(AtomicBool::new(false)),
            cooldowns: std::sync::Mutex::new(HashMap::new()),
            global_pause_until: std::sync::Mutex::new(None),
            dest_errors: std::sync::Mutex::new(HashMap::new()),
            global_daily_cap: AtomicU32::new(global_daily_cap),
            dest_error_limit: AtomicU32::new(dest_error_limit),
            identity: Mutex::new(("you".to_string(), "server".to_string())),
            identity_last_try: Mutex::new(None),
            break_state: Mutex::new(BreakState {
                sent_since_break: 0,
                next_break_at: 0,
            }),
            gateway: Arc::new(Gateway::new()),
            guild_cache: std::sync::Mutex::new(HashMap::new()),
            deleted_today: std::sync::Mutex::new(0),
            started_at: Instant::now(),
            last_persist_error: std::sync::Mutex::new(None),
            error_pause_until: std::sync::Mutex::new(None),
            #[cfg(test)]
            due_scenarios_reached: AtomicUsize::new(0),
        }
    }

    /// Test-only getter (A49-PR14-06 fix round 1): how many due
    /// scenarios the run loop has reached so far.
    #[cfg(test)]
    pub(crate) fn due_scenarios_reached(&self) -> usize {
        self.due_scenarios_reached.load(Ordering::SeqCst)
    }

    /// Remember a persistence failure (M2): logged loudly and
    /// surfaced in the Dashboard health card until a later save
    /// succeeds. The last error wins.
    fn record_persist_error(&self, what: &str, err: &str) {
        tracing::error!("persistence failure ({what}): {err}");
        if let Ok(mut slot) = self.last_persist_error.lock() {
            *slot = Some(format!("{what}: {err}"));
        }
    }

    fn clear_persist_error(&self) {
        if let Ok(mut slot) = self.last_persist_error.lock() {
            *slot = None;
        }
    }

    /// The last recorded persistence failure, if any (M2). Read
    /// by the Dashboard health card. Cleared by the next
    /// successful persist (run-state save or destination-pause
    /// save).
    pub fn last_persist_error(&self) -> Option<String> {
        self.last_persist_error.lock().ok().and_then(|s| s.clone())
    }

    /// Time left in the 3-consecutive-errors engine pause, if
    /// the pause is still in effect (F-GUI-4). Read by the
    /// Dashboard and sidebar so the pause is visible. Expires
    /// by time comparison; no clearing needed.
    pub fn error_pause_remaining(&self) -> Option<Duration> {
        self.error_pause_until
            .lock()
            .ok()
            .and_then(|g| (*g).and_then(|t| t.checked_duration_since(Instant::now())))
    }

    fn set_error_pause(&self, secs: u64) {
        if let Ok(mut slot) = self.error_pause_until.lock() {
            *slot = Some(Instant::now() + Duration::from_secs(secs.max(1)));
        }
    }

    /// True when a persist error string is a SQLite lock failure
    /// ("database is locked" / "database is busy", including the
    /// table-locked variant). Only lock errors are transient
    /// enough to retry (B1-D11).
    fn is_db_lock_error(err: &str) -> bool {
        let lower = err.to_lowercase();
        lower.contains("database is locked")
            || lower.contains("database is busy")
            || lower.contains("database table is locked")
    }

    /// Run `op`, retrying once (25 ms apart) when it fails with a
    /// SQLite lock error (B1-D11). Other errors return
    /// immediately: retrying them cannot help.
    fn retry_once_on_db_lock<T>(mut op: impl FnMut() -> Result<T, String>) -> Result<T, String> {
        match op() {
            Ok(v) => Ok(v),
            Err(e) => {
                if Self::is_db_lock_error(&e) {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    op()
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Save a scenario's run state, recording failures (M2)
    /// instead of ignoring them: a failed save means a restart
    /// re-fires the run (a duplicate send), so it must be
    /// visible — in the logs immediately, and in the Dashboard
    /// health card until a save succeeds. Retried (PR-01):
    /// a transient SQLite lock must not be the reason a sent
    /// run is re-fired — 3 attempts, 25 ms apart, before
    /// giving up and recording the error.
    fn save_run_state(&self, scenario: &Scenario, what: &str) {
        for attempt in 0..3 {
            match self.store.save_scenario(scenario) {
                Ok(()) => {
                    self.clear_persist_error();
                    return;
                }
                Err(e) => {
                    if attempt == 2 {
                        self.record_persist_error(what, &e);
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                }
            }
        }
    }

    /// Persist a destination failure-state change (pause or
    /// resume), retrying once on a DB lock (B1-D11) and recording
    /// the failure like `save_run_state` when it still fails: a
    /// swallowed failure leaves the destination unpaused, so the
    /// next run 404/401s again and the pause is lost on restart
    /// (and a swallowed resume leaves the UI showing "resumed"
    /// while the DB still has it paused). The pause is visible in
    /// the Dashboard health card via `last_persist_error`.
    /// Returns true when the new state reached the disk; callers
    /// must only update in-memory state on true.
    pub(crate) fn persist_destination_failure(
        &self,
        dest_id: &str,
        state: FailureState,
        detail: &str,
    ) -> bool {
        match Self::retry_once_on_db_lock(|| {
            self.store.set_destination_failure(dest_id, state, detail)
        }) {
            Ok(()) => {
                self.clear_persist_error();
                true
            }
            Err(e) => {
                self.record_persist_error("destination pause", &e);
                false
            }
        }
    }

    /// Atomically consume a claimed run (PR-01): intent `done` +
    /// scenario persist + counter increments + the run's send-log
    /// rows in one transaction. On failure the persist error is
    /// recorded (health card) and the intent stays `in_flight`,
    /// so a restart marks it `uncertain` instead of silently
    /// re-sending. Retried (follow-up/pr01-review, T-PR1-05):
    /// a transient SQLite failure must not lose the run's counter
    /// advances — 3 attempts, 25 ms apart, like `save_run_state`.
    /// Idempotent: if an earlier attempt already committed, the
    /// intent is `done` and the retry is a success, not an error
    /// (see the `changed != 1` check in `record_send_with_logs`, T-PR1-03).
    fn finish_run(
        &self,
        scenario: &Scenario,
        intent_id: &str,
        counter_names: &[String],
        log_entries: &[SendLogEntry],
    ) {
        for attempt in 0..3 {
            match self
                .store
                .record_send_with_logs(scenario, intent_id, counter_names, log_entries)
            {
                Ok(()) => {
                    self.clear_persist_error();
                    return;
                }
                Err(e) => {
                    // An earlier attempt may already have committed
                    // (then the intent is `done` and re-running the
                    // UPDATE finds nothing claimable): that is a
                    // success, not a failure.
                    if self.store.send_intent_status(intent_id).as_deref() == Some("done") {
                        self.clear_persist_error();
                        return;
                    }
                    if attempt == 2 {
                        self.record_persist_error(
                            "record send (intent + last-run + counters + logs)",
                            &e,
                        );
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                }
            }
        }
    }

    /// Write a send-log row, logging failures instead of
    /// ignoring them (M2's sibling: a lost log row hides
    /// history, though it cannot cause a duplicate send, so it
    /// is not surfaced in the health card).
    fn write_log(&self, entry: &SendLogEntry) {
        if let Err(e) = self.store.log_send(entry) {
            tracing::error!("could not write send log: {e}");
        }
    }

    /// Current anti-ban config (clone, so the engine never holds the
    /// lock across an await).
    pub fn antiban(&self) -> AntiBanConfig {
        self.antiban.read().map(|c| c.clone()).unwrap_or_default()
    }

    /// Current API host allowlist (clone per fetch).
    pub fn api_allowlist(&self) -> Vec<String> {
        self.api_allowed_hosts
            .read()
            .map(|c| c.clone())
            .unwrap_or_default()
    }

    /// Replace the API host allowlist live (Settings Save). Takes
    /// effect on the next fetch — no engine restart needed.
    pub fn set_api_allowlist(&self, hosts: Vec<String>) {
        if let Ok(mut c) = self.api_allowed_hosts.write() {
            *c = hosts;
        }
    }

    /// Replace the anti-ban config live (Settings Save). Takes effect
    /// on the next send — no engine restart needed.
    pub fn set_antiban(&self, cfg: AntiBanConfig) {
        if let Ok(mut c) = self.antiban.write() {
            *c = cfg;
        }
    }

    /// Atomically claim the single engine loop. False means a loop is
    /// already active (including wind-down) and the caller must not
    /// start a second one: two loops hold separate last-run state and
    /// can fire the same scheduled time twice.
    pub fn try_claim_loop(&self) -> bool {
        self.loop_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    fn release_loop(&self) {
        self.loop_active.store(false, Ordering::SeqCst);
    }

    /// True while a `run_loop` task holds the claim (including
    /// wind-down). The UI checks this before spawning a new loop; the
    /// atomic claim in `run_loop` is the correctness guard.
    pub fn is_loop_active(&self) -> bool {
        self.loop_active.load(Ordering::SeqCst)
    }

    /// Live-update the global daily cap (Settings save).
    pub fn set_global_daily_cap(&self, cap: u32) {
        self.global_daily_cap.store(cap, Ordering::SeqCst);
    }

    /// Live-update the consecutive-error limit (Settings save).
    pub fn set_dest_error_limit(&self, limit: u32) {
        self.dest_error_limit.store(limit, Ordering::SeqCst);
    }

    /// True while a global 429 pause is in effect.
    pub fn is_globally_paused(&self) -> bool {
        self.global_pause_until
            .lock()
            .map(|g| g.map(|t| t > Instant::now()).unwrap_or(false))
            .unwrap_or(false)
    }

    /// Time left in a global 429 pause, if the pause is still
    /// in effect (B1-D04). Mirrors `error_pause_remaining()`.
    /// Expires by time comparison; no clearing needed.
    pub fn global_pause_remaining(&self) -> Option<Duration> {
        self.global_pause_until
            .lock()
            .ok()
            .and_then(|g| (*g).and_then(|t| t.checked_duration_since(Instant::now())))
    }

    fn set_global_pause(&self, secs: u64) {
        if let Ok(mut g) = self.global_pause_until.lock() {
            let now = Instant::now();
            let new_deadline = now + Duration::from_secs(secs.clamp(1, 3600));
            // Giữ deadline muộn hơn: 429 ngắn đến sau không được rút
            // ngắn pause dài đang còn hiệu lực (A49-PR14-05).
            // Deadline hiện tại đã hết hạn thì coi như không có.
            let keep = (*g).filter(|t| *t > now).unwrap_or(new_deadline);
            *g = Some(new_deadline.max(keep));
        }
    }

    /// Seconds of global pause left, rounded up, for `defer:`
    /// errors (A56-PR14-06): the number must match the pause
    /// Discord will actually wait out — `set_global_pause`
    /// clamps to 1–3600s and keeps a later deadline already in
    /// effect, so the raw `retry_after` can under- or overstate
    /// it. Rounded up so a pause of 4.99s still reports 5s.
    fn global_pause_remaining_ceil_secs(&self) -> u64 {
        self.global_pause_remaining()
            .map(|d| d.as_millis().div_ceil(1000) as u64)
            .unwrap_or(0)
    }

    fn set_cooldown(&self, dest_id: &str, secs: u64) {
        if let Ok(mut map) = self.cooldowns.lock() {
            map.insert(
                dest_id.to_string(),
                Instant::now() + Duration::from_secs(secs.max(1)),
            );
        }
    }

    fn cooldown_remaining(&self, dest_id: &str) -> Option<Duration> {
        self.cooldowns.lock().ok().and_then(|map| {
            map.get(dest_id)
                .and_then(|t| t.checked_duration_since(Instant::now()))
        })
    }

    /// Record a destination error. Returns true when the destination
    /// just crossed the auto-pause limit (caller persists the pause).
    fn record_dest_error(&self, dest_id: &str) -> bool {
        let limit = self.dest_error_limit.load(Ordering::SeqCst).max(1);
        self.dest_errors
            .lock()
            .map(|mut map| {
                let count = map.entry(dest_id.to_string()).or_insert(0);
                *count += 1;
                *count >= limit
            })
            .unwrap_or(false)
    }

    fn reset_dest_errors(&self, dest_id: &str) {
        if let Ok(mut map) = self.dest_errors.lock() {
            map.remove(dest_id);
        }
    }

    /// Write one failure row per hard-failed broadcast target and
    /// run per-destination error escalation for each. Shared by the
    /// partial-success and total-failure arms of the run loop, so
    /// Logs shows every destination's failure in both cases.
    /// Details are scrubbed before truncating so a URL straddling
    /// the cut cannot survive in part.
    fn log_broadcast_failures(&self, scenario: &Scenario, results: &[TargetResult]) {
        for r in results {
            let Err(e) = &r.result else {
                continue;
            };
            if !is_hard_broadcast_error(e) {
                continue;
            }
            let safe_err = crate::store::scrub_secrets(e);
            // An ambiguous send is not a failure: the message may
            // already be out, so it gets an "uncertain" row and no
            // destination-error escalation (T-PR1-02).
            let (status, detail) = if let Some(rest) = e.strip_prefix("uncertain:") {
                (
                    "uncertain",
                    format!(
                        "gửi không rõ kết quả, không gửi lại tự động: {}",
                        rest.trim()
                    ),
                )
            } else {
                ("failed", safe_err.chars().take(1000).collect())
            };
            let detail: String = detail.chars().take(1000).collect();
            self.write_log(&SendLogEntry {
                scenario_id: scenario.id.clone(),
                scenario_name: scenario.name.clone(),
                channel_id: r.channel_id.clone(),
                status: status.into(),
                detail,
                message_id: String::new(),
                destination_id: r.destination_id.clone(),
            });
            if status == "failed" && !r.destination_id.is_empty() {
                self.escalate_dest_errors(&r.destination_id, &safe_err);
            }
        }
    }

    /// Per-destination consecutive-error escalation: pause only that
    /// destination when it crosses the limit. Never overwrite a
    /// 404/401 pause set by the send path itself.
    fn escalate_dest_errors(&self, dest_id: &str, safe_err: &str) {
        if self.record_dest_error(dest_id) {
            if let Ok(Some(current)) = self.store.load_destination(dest_id) {
                if current.failure_state == FailureState::Ok {
                    self.persist_destination_failure(dest_id, FailureState::PausedErrors, safe_err);
                    crate::notify::play(crate::notify::SoundEvent::DestinationPaused);
                }
            }
        }
    }

    /// Messages deleted by Auto Delete this session (dashboard).
    pub fn deleted_count(&self) -> u32 {
        self.deleted_today.lock().map(|c| *c).unwrap_or(0)
    }

    /// Sleep that aborts early when Emergency Stop is pressed.
    /// Returns true when the sleep was interrupted.
    async fn sleep_interruptible(&self, dur: Duration) -> bool {
        if dur.is_zero() {
            return self.emergency_stop.load(Ordering::SeqCst);
        }
        let deadline = Instant::now() + dur;
        loop {
            if self.emergency_stop.load(Ordering::SeqCst) {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            tokio::time::sleep(left.min(Duration::from_millis(200))).await;
        }
    }

    pub fn stop_all(&self) {
        self.emergency_stop.store(true, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
        // The gateway task exits too (a later slash send reconnects).
        self.gateway.stop();
    }

    pub fn resume(&self) {
        self.emergency_stop.store(false, Ordering::SeqCst);
    }

    /// Real identity for templates. Falls back to ("you", "server").
    pub async fn identity(&self) -> (String, String) {
        self.identity.lock().await.clone()
    }

    /// Fetch the real username / first server name once (retry at most
    /// once a minute while it keeps failing). Never fails the engine.
    pub async fn refresh_identity(&self, client: &DiscordClient) {
        // A49-PR14-01: no identity fetch during a global 429 pause —
        // the request would be wasted and could extend the pause.
        if self.global_pause_remaining().is_some() {
            return;
        }
        {
            let mut last = self.identity_last_try.lock().await;
            if let Some(t) = *last {
                if t.elapsed() < Duration::from_secs(60) {
                    return;
                }
            }
            *last = Some(Instant::now());
        }
        match client.get_me_typed().await {
            Ok(me) => {
                let username = me.display_name();
                // A56-PR14-03: no second lookup while a global 429
                // pause is in effect — the pause may have started
                // during get_me, after the top-of-function check.
                // The server name simply falls back to "server".
                let server = if self.is_globally_paused() {
                    "server".to_string()
                } else {
                    match client.list_guilds().await {
                        Ok(gs) => gs
                            .first()
                            .map(|g| g.name.clone())
                            .unwrap_or_else(|| "server".to_string()),
                        Err(e) => {
                            // A56-PR14-04: a global 429 from this
                            // lookup opens the pause, like the slash
                            // lookups do — other requests must stop
                            // while Discord is globally limiting.
                            if let DiscordError::RateLimited {
                                retry_after_secs,
                                global: true,
                            } = &e
                            {
                                self.set_global_pause(*retry_after_secs);
                            }
                            tracing::warn!("cannot list guilds for server name: {e}");
                            "server".to_string()
                        }
                    }
                };
                *self.identity.lock().await = (username, server);
            }
            Err(e) => {
                // A56-PR14-04: same as above — a global 429 from
                // the identity lookup itself opens the pause.
                if let DiscordError::RateLimited {
                    retry_after_secs,
                    global: true,
                } = &e
                {
                    self.set_global_pause(*retry_after_secs);
                }
                tracing::warn!(
                    "cannot fetch account identity ({e}); template vars fall back to you/server"
                );
            }
        }
    }

    /// Wait until the per-channel interval + jitter has elapsed.
    async fn wait_for_slot(&self, channel_id: &str) {
        let antiban = self.antiban();
        let interval = Duration::from_secs(antiban.effective_interval_secs());
        let mut rng = StdRng::from_os_rng();
        let jitter = Duration::from_secs(antiban.jitter_secs(&mut rng));
        let wait = {
            let mut last = self.last_sent.lock().await;
            let now = Instant::now();
            let elapsed = last
                .get(channel_id)
                .map(|t| now.duration_since(*t))
                .unwrap_or(interval + jitter);
            let need = interval.saturating_sub(elapsed) + jitter;
            last.insert(channel_id.to_string(), now + need);
            need
        };
        if !wait.is_zero() {
            // Abort early on Emergency Stop; callers re-check the flag
            // right after this returns.
            let _ = self.sleep_interruptible(wait).await;
        }
    }

    /// Send one scenario's next message, applying all anti-ban layers.
    /// Returns Ok(message_id) or Err(reason). Errors starting with
    /// `skip: ` are intentional skips (sleep window, daily cap, time
    /// window, paused destination) — the caller consumes the run but
    /// must not count them as failures. Errors starting with `defer: `
    /// are short waits (minimum interval, 429 cooldown, global pause)
    /// — the caller must NOT consume the run, count an error, or log
    /// a failure; the run retries on a later tick, slightly late.
    /// `destination` is Some in webhook mode (per-destination checks),
    /// None in user-token mode. Never panics on Discord errors.
    /// Execute the scenario's Call API nodes (idea #5), in node
    /// order, returning variable name → fetched value. Runs before
    /// template rendering so `{{variable}}` resolves to fetched
    /// data. On failure: the "skip" policy (default) writes a
    /// failure row — so a dying API is visible in Logs — and
    /// returns a "skip:" error (the turn is consumed, with no
    /// engine-pause escalation); the "empty" policy binds "" and
    /// lets the send proceed. The URL is resolved from the secret
    /// store here and never logged; errors name the host at most.
    async fn fetch_api_vars(
        &self,
        scenario: &Scenario,
        destination: Option<&Destination>,
    ) -> Result<HashMap<String, String>, String> {
        let mut out: HashMap<String, String> = HashMap::new();
        let allowlist = self.api_allowlist();
        let log_channel = destination
            .map(|d| d.channel_id.clone())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| scenario.channel_id.clone());
        for node in &scenario.nodes {
            // Disabled data-fetch steps never fetch (validation
            // already skips them; this guards direct callers and
            // config edits between validation and fetch).
            if !node.enabled {
                continue;
            }
            if node.kind != NodeKind::UtilityCallApi {
                continue;
            }
            let cfg = ApiCallConfig::from_node(node);
            // Structural validation, fail-closed: a node that
            // cannot validate must not fetch. (send_once already
            // validated the scenario; this guards direct callers
            // and config edits between validation and fetch.)
            if let Err(e) = cfg.validate() {
                return Err(format!(
                    "invalid scenario: bước lấy dữ liệu {}: {e}",
                    node.id
                ));
            }
            let host = if cfg.url_host.trim().is_empty() {
                "host đã cấu hình".to_string()
            } else {
                cfg.url_host.trim().to_string()
            };
            let fetched = match crate::secret_store::load_secret(&cfg.url_ref) {
                Ok(url) => {
                    crate::apidata::fetch_api_value(
                        &url,
                        cfg.field_path.trim(),
                        cfg.timeout_secs,
                        crate::apidata::API_MAX_BYTES,
                        &allowlist,
                    )
                    .await
                }
                Err(e) => Err(format!("không tải được địa chỉ đã lưu ({e})")),
            };
            match fetched {
                Ok(value) => {
                    out.insert(cfg.variable.trim().to_string(), value);
                }
                Err(e) => {
                    if cfg.effective_on_failure() == "empty" {
                        tracing::warn!(
                            "kịch bản '{}': lấy dữ liệu API cho {{{}}} (host {host}) thất bại: {e} — gửi với giá trị rỗng",
                            scenario.name,
                            cfg.variable.trim()
                        );
                        out.insert(cfg.variable.trim().to_string(), String::new());
                    } else {
                        let detail = format!(
                            "lấy dữ liệu API cho {{{}}} (host {host}) thất bại: {e}",
                            cfg.variable.trim()
                        );
                        self.write_log(&SendLogEntry {
                            scenario_id: scenario.id.clone(),
                            scenario_name: scenario.name.clone(),
                            channel_id: log_channel.clone(),
                            status: "failed".into(),
                            detail: detail.chars().take(1000).collect(),
                            message_id: String::new(),
                            destination_id: destination.map(|d| d.id.clone()).unwrap_or_default(),
                        });
                        return Err(format!("skip: {detail}"));
                    }
                }
            }
        }
        Ok(out)
    }

    /// `nonce` is the Discord-format nonce for this logical send:
    /// the stored intent nonce for scheduled runs (T-PR2-01), so
    /// every retry of the same due run reuses it, or a fresh nonce
    /// for manual/test sends.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_once(
        &self,
        scenario: &Scenario,
        sender: &MessageSender,
        destination: Option<&Destination>,
        username: &str,
        server_name: &str,
        advance_counters: bool,
        nonce: &str,
    ) -> Result<SendOutcome, String> {
        if self.emergency_stop.load(Ordering::SeqCst) {
            return Err("dừng khẩn cấp đang bật".into());
        }
        // Global 429 pause blocks every send until it expires.
        if self.is_globally_paused() {
            return Err("defer: Discord đang tạm dừng toàn cục do giới hạn (429)".into());
        }
        // Destination pre-checks (webhook mode only).
        if let Some(dest) = destination {
            if !dest.enabled {
                return Err(format!("skip: đích đến '{}' đang tắt", dest.display_name()));
            }
            if dest.failure_state.is_paused() {
                return Err(format!(
                    "skip: đích đến '{}' đang tạm dừng ({}) — tiếp tục trong màn hình Đích đến",
                    dest.display_name(),
                    dest.failure_state.label()
                ));
            }
            if dest.encrypted_url.trim().is_empty() {
                return Err(format!(
                    "skip: đích đến '{}' chưa có webhook URL",
                    dest.display_name()
                ));
            }
            // Quiet window (fail-closed on a broken window).
            let now_local = Local::now();
            let minutes = now_local.hour() * 60 + now_local.minute();
            if dest.is_quiet_at(minutes) {
                return Err(format!(
                    "skip: đích đến '{}' đang trong giờ yên tĩnh",
                    dest.display_name()
                ));
            }
            // Per-destination 429 cooldown: defer, do not consume.
            if let Some(remaining) = self.cooldown_remaining(&dest.id) {
                return Err(format!(
                    "defer: đích đến '{}' đang chờ hết giới hạn {}s (429)",
                    dest.display_name(),
                    remaining.as_secs()
                ));
            }
            // Per-destination daily cap (DB count, UTC date), counted
            // by destination id: unconditional — the old channel-id
            // count silently skipped the cap when the channel id was
            // empty or stale.
            let effective_cap = if dest.daily_cap == 0 {
                self.global_daily_cap.load(Ordering::SeqCst)
            } else {
                dest.daily_cap
            };
            let sent = self.store.count_sends_today_for_destination(&dest.id);
            if sent >= effective_cap {
                return Err(format!(
                    "skip: đích đến '{}' đã đạt giới hạn ngày ({sent}/{effective_cap})",
                    dest.display_name()
                ));
            }
        }
        // Live anti-ban config for this send (Settings edits apply
        // without restarting the engine).
        let antiban = self.antiban();
        // Layer 5: sleep window.
        if antiban.in_sleep_window(Local::now()) {
            return Err("skip: đang trong khung giờ ngủ đêm".into());
        }
        // Mode-aware validation: webhook scenarios need no channel,
        // but command nodes are rejected (webhooks cannot send them).
        if sender.is_webhook() {
            scenario
                .validate_for_webhook()
                .map_err(|e| format!("invalid scenario: {e}"))?;
        } else {
            scenario
                .validate()
                .map_err(|e| format!("invalid scenario: {e}"))?;
        }
        // ConditionTimeWindow nodes: outside the window = skip, not error.
        if let Err(e) = scenario.check_time_windows(Local::now()) {
            return Err(format!("skip: {e}"));
        }
        // Daily cap. User mode: 300/day with warm-up, additionally
        // capped by the per-scenario limit. Webhook mode: the global
        // daily cap from Settings (no warm-up — webhooks are official
        // API usage, not an account warming up), plus the per-scenario
        // limit. The persisted send count is the source of truth.
        {
            // The bucket is the UTC date: the cap resets at 00:00 UTC,
            // never at local midnight, so changing the machine timezone
            // cannot grant extra messages.
            let now_utc = Utc::now();
            let mut day = self.last_day.lock().await;
            if utc_day_rolled_over(*day, now_utc) {
                *day = now_utc.date_naive();
                *self.sent_today.lock().await = self.store.count_sends_today();
            }
            let sent = *self.sent_today.lock().await;
            let scenario_cap = if scenario.limits.daily_cap == 0 {
                u32::MAX
            } else {
                scenario.limits.daily_cap
            };
            if destination.is_some() {
                let eff = self
                    .global_daily_cap
                    .load(Ordering::SeqCst)
                    .min(scenario_cap);
                if sent >= eff {
                    return Err(format!(
                        "skip: đã đạt giới hạn ngày toàn cục ({sent}/{eff})"
                    ));
                }
            } else {
                let base_cap = antiban.daily_cap;
                let age = self.store.account_age_days();
                let account_eff = antiban.effective_daily_cap(base_cap, age);
                let eff = account_eff.min(scenario_cap);
                if sent >= eff {
                    return Err(format!(
                        "skip: đã đạt giới hạn ngày ({sent}/{eff}, tài khoản đã làm quen {age} ngày)"
                    ));
                }
            }
        }

        // Send Command nodes take precedence over message nodes: one
        // scheduled firing runs ALL command nodes in node order (see
        // `send_commands` for the retry-safety rule). Webhook mode
        // rejects commands defensively here too, even though
        // validation above already rejects them.
        let cmd_nodes = scenario.command_nodes();
        if !cmd_nodes.is_empty() {
            if sender.is_webhook() {
                return Err(
                    "chế độ Webhook không gửi được lệnh — dùng kịch bản tin nhắn hoặc chuyển lại chế độ Tài khoản"
                        .into(),
                );
            }
            return self
                .send_commands(
                    scenario,
                    &cmd_nodes,
                    sender,
                    username,
                    server_name,
                    &antiban,
                    nonce,
                )
                .await;
        }
        // Node execution (in node order): a Send Message / Send Embed node
        // with non-empty content wins over the plain message list.
        // UtilityWait nodes add an explicit delay before sending.
        let wait_secs = scenario.wait_seconds();
        let mut rng = StdRng::from_os_rng();
        // Content fallback chain (Q6): node message → scenario
        // messages → destination default messages → error. When
        // `use_destination_messages` is set, the destination
        // defaults replace the scenario list outright. Never an
        // empty send, never invented content.
        let use_dest_first = scenario.use_destination_messages && destination.is_some();
        // Rotation index picked for this send (PR-01 / B1-D12):
        // only recorded AFTER the send succeeds, below. A failed
        // or deferred send must not advance the rotation, or that
        // message is skipped forever.
        let mut picked_idx: Option<usize> = None;
        let raw = if let Some(node_msg) = scenario.node_message() {
            node_msg
        } else if !use_dest_first && !scenario.messages.is_empty() {
            let last_idx = self.last_msg_index.lock().await.get(&scenario.id).copied();
            let (idx, msg) = scenario
                .pick_message_with_index(last_idx, &mut rng)
                .ok_or_else(|| "kịch bản không có tin nhắn".to_string())?;
            picked_idx = Some(idx);
            msg
        } else if let Some(dest) = destination {
            // Rotate through the destination defaults without
            // repeating the last pick (same rule as scenarios;
            // empty entries are never picked). When the
            // destination has no usable messages but the
            // scenario carries a poll, the content is empty —
            // Discord accepts a poll-only message.
            let last_idx = self.last_msg_index.lock().await.get(&scenario.id).copied();
            match dest.pick_default_message(last_idx, &mut rng) {
                Some((idx, msg)) => {
                    picked_idx = Some(idx);
                    msg
                }
                None if scenario.poll.is_some() => String::new(),
                None => {
                    return Err(
                            "kịch bản không có tin nhắn và đích đến không có tin nhắn mặc định dùng được"
                                .to_string(),
                        );
                }
            }
        } else if scenario.poll.is_some() {
            String::new()
        } else {
            return Err("kịch bản không có tin nhắn".to_string());
        };
        let mut vars: HashMap<String, String> = scenario
            .variables
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect();
        vars.extend(scenario.set_variable_overrides());
        // External data (idea #5): fetched values override
        // same-named scenario variables — fresher data wins.
        // A "skip" failure returns here, before any send.
        let api_vars = self.fetch_api_vars(scenario, destination).await?;
        vars.extend(api_vars);
        // Durable counters (idea #6): resolve the values the
        // template references BEFORE rendering; the increment
        // happens after a successful send, at the end of this fn.
        let counter_list = crate::scenario::counter_names(&raw);
        let counters: HashMap<String, u64> = counter_list
            .iter()
            .map(|n| (n.clone(), self.store.get_counter(n)))
            .collect();
        let rendered = render_template_with_vars(
            &raw,
            username,
            server_name,
            &scenario.channel_id,
            &vars,
            &counters,
        );
        // Smart Templates: Spintax + variation are applied
        // AFTER template vars are resolved — so `{{username}}` is never
        // mangled — and only when the toggle is on. Webhook mode never
        // varies content: webhook sends are plain scheduled messages.
        let final_text = if antiban.smart_templates && !sender.is_webhook() {
            vary_message(&apply_spintax(&rendered, &mut rng), &mut rng)
        } else {
            rendered
        };
        // Layer 4: content checks. Empty content is allowed when an
        // embed is attached (Discord requires content OR embeds).
        // F-GUI-3: in webhook mode the scenario's own mass-mention
        // setting governs (idea #7, via Discord's official
        // allowed_mentions); the text defang must not silently
        // override an explicit opt-in. User-token mode unchanged.
        let defang = !(sender.is_webhook() && scenario.allow_mass_mentions);
        let (clean, warnings) = sanitize_content(&final_text, &antiban, defang);
        for w in &warnings {
            tracing::warn!("anti-ban: {w}");
        }
        let has_embed = scenario.embeds.iter().any(|e| !e.is_empty());
        if clean.trim().is_empty() && !has_embed && scenario.poll.is_none() {
            return Err("tin nhắn rỗng sau khi làm sạch".into());
        }

        if wait_secs > 0 {
            let _ = self
                .sleep_interruptible(Duration::from_secs(wait_secs))
                .await;
            if self.emergency_stop.load(Ordering::SeqCst) {
                return Err("đã bấm dừng khẩn cấp trong lúc chờ".into());
            }
        }
        // Minimum interval. User mode: sleep until the slot opens
        // (existing behaviour). Webhook mode: defer without consuming
        // the run, so other destinations keep running on this tick.
        if let Some(dest) = destination {
            let interval = Duration::from_secs(u64::from(dest.min_interval_secs));
            let too_soon = {
                let last = self.last_sent.lock().await;
                last.get(&dest.id)
                    .map(|t| t.elapsed() < interval)
                    .unwrap_or(false)
            };
            if too_soon {
                return Err(format!(
                    "defer: đích đến '{}' chưa đủ khoảng cách tối thiểu",
                    dest.display_name()
                ));
            }
        } else {
            self.wait_for_slot(&scenario.channel_id).await;
        }
        if self.emergency_stop.load(Ordering::SeqCst) {
            return Err("đã bấm dừng khẩn cấp trong lúc chờ".into());
        }

        // Auto Typing: show "typing..." for a random
        // 2–5s before sending. A typing failure never blocks the send.
        // Webhooks have no typing endpoint, so this is skipped entirely
        // in webhook mode. A56-PR14-03: no typing request while a
        // global 429 pause is in effect — the pause may have started
        // during the slot wait, after the top-of-function gate.
        // The retry loop's recheck defers right after this.
        if antiban.auto_typing && !sender.is_webhook() && !self.is_globally_paused() {
            if let MessageSender::User(client) = sender {
                let _ = client.send_typing(&scenario.channel_id).await;
            }
            let typing = Duration::from_secs(antiban.typing_secs(&mut rng));
            if self.sleep_interruptible(typing).await {
                return Err("đã bấm dừng khẩn cấp trong lúc đang gõ".into());
            }
        }

        // Retry: network errors up to 3x with backoff; 429 waits retry_after;
        // 401/403/404 stop immediately (Spec §6).
        let embeds: Vec<crate::embed::Embed> = scenario.active_embeds();
        // Edit-in-place (idea #2): when enabled and a previous
        // message id is known for this target, PATCH it instead of
        // posting new. A gone target (404) falls back to a fresh
        // send below; the new id is recorded by the caller (the
        // run loop), never here — send_once stays side-effect free
        // on the scenario, so test sends cannot rewrite it.
        let edit_target = if scenario.edit_last_message {
            scenario
                .last_message_ids
                .get(&edit_key(destination, &scenario.channel_id))
                .filter(|id| !id.trim().is_empty())
                .cloned()
        } else {
            None
        };
        let result: Result<(String, Vec<SendLogEntry>), String> = if let Some(mid) = edit_target {
            match self
                .edit_message_with_retry(
                    scenario,
                    sender,
                    destination,
                    &mid,
                    &clean,
                    &embeds,
                    &antiban,
                    &mut rng,
                )
                .await
            {
                Ok((Some(id), entry)) => Ok((id, entry.into_iter().collect())),
                Ok((None, _)) => {
                    tracing::info!(
                        "scenario '{}': edited message {mid} is gone — sending a new message",
                        scenario.name
                    );
                    self.send_message_with_retry(
                        scenario,
                        sender,
                        destination,
                        &clean,
                        &embeds,
                        &antiban,
                        &mut rng,
                        nonce,
                    )
                    .await
                    .map(|(id, entry)| (id, entry.into_iter().collect()))
                }
                Err(e) => Err(e),
            }
        } else {
            self.send_message_with_retry(
                scenario,
                sender,
                destination,
                &clean,
                &embeds,
                &antiban,
                &mut rng,
                nonce,
            )
            .await
            .map(|(id, entry)| (id, entry.into_iter().collect()))
        };
        // Counters increment ONLY on a successful send: a failed
        // or deferred run must not advance the series. A failed
        // persist is logged, never fatal — the message went out.
        // PR-01: the scheduled run loop passes `advance_counters =
        // false` and advances counters inside the `record_send_with_logs`
        // transaction instead, so a crash cannot increment without
        // persisting `last_run_at` (B1-D12). Manual/test sends keep
        // the old behaviour (`true`). The rotation index is also
        // only recorded on success (same defect).
        // Follow-up/pr01-review, T-PR1-04/T-PR1-08: the outcome
        // carries the counter names of the content actually
        // rendered (`counter_list`, from the selected `raw` —
        // including a destination default — not every template in
        // the scenario) and the send-log rows, so the run loop can
        // persist both atomically with the run consumption.
        // Manual/test sends have no run-loop transaction: their
        // log rows and counters are written here, immediately, as
        // before — but in ONE transaction (PR-07, B2-D07), so a
        // crash cannot advance a counter without its log row.
        if let Ok((_, log_entries)) = &result {
            if let Some(idx) = picked_idx {
                self.last_msg_index
                    .lock()
                    .await
                    .insert(scenario.id.clone(), idx);
            }
            if advance_counters {
                if let Err(e) = self
                    .store
                    .record_manual_send(&counter_list, log_entries.as_slice())
                {
                    tracing::warn!("could not persist manual send (counters + logs): {e}");
                }
            }
        }
        result.map(|(message_id, log_entries)| SendOutcome {
            message_id,
            counter_names: counter_list,
            log_entries,
        })
    }

    /// Send one message with the retry policy, then run the post-send
    /// layers (Auto Delete, Auto Break). Returns the message id and
    /// the send-log row the send produced (if any) — the caller
    /// persists the row: immediately for manual/test sends, inside
    /// the `record_send_with_logs` transaction for scheduled runs (T-PR1-08).
    // The retry path genuinely needs all eight inputs (scenario,
    // sender, destination, content, embeds, anti-ban, rng, nonce);
    // grouping them into a struct would churn every call site for
    // no gain.
    #[allow(clippy::too_many_arguments)]
    async fn send_message_with_retry(
        &self,
        scenario: &Scenario,
        sender: &MessageSender,
        destination: Option<&Destination>,
        clean: &str,
        embeds: &[crate::embed::Embed],
        antiban: &AntiBanConfig,
        rng: &mut StdRng,
        nonce: &str,
    ) -> Result<(String, Option<SendLogEntry>), String> {
        // Log channel: the destination's channel in webhook mode (so
        // per-destination stats and filters work), the scenario's
        // channel in user mode.
        let log_channel = destination
            .map(|d| d.channel_id.clone())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| scenario.channel_id.clone());
        // Mention control + silent send (idea #7): the scenario's
        // settings ride on every attempt, including retries.
        let opts = crate::discord::SendOptions {
            allow_mass_mentions: scenario.allow_mass_mentions,
            silent: scenario.silent_send,
        };
        // Attachments (idea #4): read once per send (retries
        // re-send the same bytes, no re-read). Missing/oversize
        // files are skipped with a warning; the message still
        // goes out. Edits never reach this fn, so files ride
        // fresh sends only.
        let (files, skipped) = load_attachments(&scenario.attachments);
        for s in &skipped {
            tracing::warn!("scenario '{}': attachment skipped: {s}", scenario.name);
        }
        // Follow-up/pr02-review, T-PR2-01: one nonce per logical
        // send — the caller passes the intent nonce for scheduled
        // runs (read back from the store, so every retry of the
        // same due run reuses it) or a fresh nonce for manual /
        // test sends. Kept identical across every attempt, so
        // Discord can dedupe a retry whose first attempt was
        // already accepted but whose response was lost.
        // A52-PR14-01: whether the previous attempt was ambiguous
        // (`DiscordError::Other` — the request may already have
        // been accepted). A pause recheck after such an attempt
        // must return `uncertain:`, not `defer:`, or the run loop
        // releases the intent and the next tick re-sends with a
        // fresh nonce — a possible duplicate.
        let mut prev_attempt_ambiguous = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            // A49-PR14-02: recheck the global pause right before
            // dispatch — a send already in flight when a 429 lands
            // must defer instead of firing into the pause.
            if self.is_globally_paused() {
                if prev_attempt_ambiguous {
                    return Err("uncertain: Discord đang tạm dừng toàn cục do giới hạn (429) nhưng lần thử trước đã mơ hồ, không rõ tin đã nhận hay chưa nên không thử lại".into());
                }
                return Err("defer: Discord đang tạm dừng toàn cục do giới hạn (429)".into());
            }
            let attempt_result = if files.is_empty() {
                sender
                    .send_with_embeds(
                        &scenario.channel_id,
                        clean,
                        embeds,
                        &opts,
                        scenario.poll.as_ref(),
                        nonce,
                    )
                    .await
            } else {
                sender
                    .send_with_files(
                        &scenario.channel_id,
                        clean,
                        embeds,
                        &opts,
                        scenario.poll.as_ref(),
                        &files,
                        nonce,
                    )
                    .await
            };
            match attempt_result {
                Ok(sent) => {
                    *self.sent_today.lock().await += 1;
                    // Record the actual send time for the destination's
                    // minimum-interval check.
                    if let Some(dest) = destination {
                        self.last_sent
                            .lock()
                            .await
                            .insert(dest.id.clone(), Instant::now());
                        self.reset_dest_errors(&dest.id);
                    }
                    // A webhook 204 has no message id: do not claim one.
                    let mut detail = if sent.id.is_empty() {
                        "đã gửi tin nhắn (webhook, không trả về id)".to_string()
                    } else {
                        format!("tin nhắn {}", sent.id)
                    };
                    if !skipped.is_empty() {
                        detail.push_str(&format!(
                            " (tệp đính kèm bị bỏ qua: {})",
                            skipped.join(", ")
                        ));
                    }
                    let entry = SendLogEntry {
                        scenario_id: scenario.id.clone(),
                        scenario_name: scenario.name.clone(),
                        channel_id: log_channel.clone(),
                        status: "sent".into(),
                        detail,
                        message_id: sent.id.clone(),
                        destination_id: destination.map(|d| d.id.clone()).unwrap_or_default(),
                    };
                    // T-PR1-08: the row is returned, not written
                    // here — the caller persists it atomically with
                    // the run consumption (scheduled runs) or
                    // immediately (manual/test sends).
                    crate::notify::play(crate::notify::SoundEvent::SendSuccess);
                    // PR-02 (B1-D02): the message is already
                    // accepted by Discord — a post-send failure
                    // (Emergency Stop interrupting auto-delete /
                    // auto-break) must NEVER turn this success
                    // into an error, or the run is not consumed
                    // and the next tick sends it again.
                    if let Err(e) = self
                        .maybe_auto_delete(scenario, sender, &sent.id, antiban)
                        .await
                    {
                        tracing::warn!(
                            "auto-delete after successful send failed (message {id} stays up): {e}",
                            id = sent.id
                        );
                    }
                    if let Err(e) = self.maybe_auto_break(antiban, rng).await {
                        tracing::warn!(
                            "auto-break after successful send was interrupted (message already sent): {e}"
                        );
                    }
                    return Ok((sent.id, Some(entry)));
                }
                Err(DiscordError::RateLimited {
                    retry_after_secs,
                    global,
                }) => {
                    // A56-PR14-01: a 429 only rejects the CURRENT
                    // attempt — it cannot erase the ambiguity of
                    // an earlier `Other` attempt, which may already
                    // have been accepted. Keep `prev_attempt_ambiguous`
                    // as it is, so a later pause recheck still
                    // returns `uncertain:` when any attempt was
                    // ambiguous.
                    tracing::warn!("Discord 429, waiting {retry_after_secs}s (global={global})");
                    // Webhook mode: record the cooldown and defer —
                    // other destinations keep running, and this run
                    // retries after `retry_after` without consuming.
                    // Never shorten `retry_after`.
                    if let Some(dest) = destination {
                        // A56-PR14-06: report the pause actually
                        // in effect — a global pause is clamped to
                        // 1–3600s and keeps a later deadline, so the
                        // raw retry_after can misstate it. A
                        // non-global 429 is a per-destination
                        // cooldown of exactly retry_after, so that
                        // number stays.
                        let reported = if global {
                            self.set_global_pause(retry_after_secs);
                            self.global_pause_remaining_ceil_secs()
                        } else {
                            self.set_cooldown(&dest.id, retry_after_secs);
                            retry_after_secs
                        };
                        return Err(format!(
                            "defer: Discord giới hạn, thử lại sau {reported}s (toàn cục={global})"
                        ));
                    }
                    // User mode: a global 429 pauses everything and
                    // defers at once (PR-08, B1-D04) — sleeping
                    // 3600s here would wedge the run loop for an
                    // hour. A non-global 429 still waits
                    // `retry_after`, aborting early on Emergency Stop.
                    if global {
                        self.set_global_pause(retry_after_secs);
                        let reported = self.global_pause_remaining_ceil_secs();
                        return Err(format!(
                            "defer: Discord giới hạn, thử lại sau {reported}s (toàn cục={global})"
                        ));
                    }
                    let paused = self
                        .sleep_interruptible(Duration::from_secs(retry_after_secs.max(1)))
                        .await;
                    if paused {
                        return Err("đã bấm dừng khẩn cấp trong lúc chờ hết giới hạn".into());
                    }
                    if attempt >= 3 {
                        return Err(format!(
                            "bị giới hạn liên tục (retry_after cuối {retry_after_secs}s)"
                        ));
                    }
                }
                Err(DiscordError::Unauthorized(m)) | Err(DiscordError::Forbidden(m)) => {
                    if let Some(dest) = destination {
                        self.persist_destination_failure(
                            &dest.id,
                            FailureState::Paused401,
                            &format!("dừng ngay: {m}"),
                        );
                        crate::notify::play(crate::notify::SoundEvent::DestinationPaused);
                    }
                    return Err(format!("dừng ngay: {m}"));
                }
                Err(DiscordError::NotFound(m)) => {
                    // A gone webhook pauses the destination (persisted):
                    // further sends would only 404 again. The user
                    // resumes it from Destinations after fixing it.
                    if let Some(dest) = destination {
                        self.persist_destination_failure(
                            &dest.id,
                            FailureState::Paused404,
                            &format!("dừng ngay: {m}"),
                        );
                        crate::notify::play(crate::notify::SoundEvent::DestinationPaused);
                    }
                    return Err(format!("dừng ngay: {m}"));
                }
                Err(DiscordError::Other(m)) => {
                    // A52-PR14-01: ambiguous — the request may
                    // already have been accepted.
                    prev_attempt_ambiguous = true;
                    // Follow-up/pr02-review, T-PR2-03: webhook
                    // execute has no nonce field, so an ambiguous
                    // webhook failure can never be deduped — a
                    // single attempt only. The `uncertain:` error
                    // is consumed by the run loop (intent marked
                    // uncertain, never re-sent) instead of
                    // releasing the intent for a retry that could
                    // duplicate the message.
                    if sender.is_webhook() {
                        return Err(format!(
                            "uncertain: webhook thất bại, không rõ tin đã nhận hay chưa nên không thử lại: {m}"
                        ));
                    }
                    if attempt >= 3 {
                        // Follow-up/pr01-review, T-PR1-02: after 3
                        // attempts the request may already have been
                        // accepted (timeout/5xx after accept), so
                        // this is ambiguous, not a proven failure —
                        // the run loop must consume it as uncertain
                        // instead of releasing the intent for retry.
                        return Err(format!("uncertain: thất bại sau 3 lần thử: {m}"));
                    }
                    let backoff = 2u64.pow(attempt) * 2;
                    if self.sleep_interruptible(Duration::from_secs(backoff)).await {
                        // Same ambiguity: an earlier attempt may
                        // have been accepted before the stop.
                        return Err("uncertain: đã bấm dừng khẩn cấp trong lúc chờ thử lại".into());
                    }
                }
            }
        }
    }

    /// Edit one message with the retry policy (idea #2). Returns
    /// `Ok((Some(id), entry))` when edited, `Ok((None, None))` when the target is gone
    /// (404 — the caller falls back to a fresh send; the destination
    /// is NOT paused: a deleted message says nothing about the
    /// webhook), `Err` on other failures. The log row is returned
    /// like in `send_message_with_retry` (T-PR1-08), not written
    /// here. Mirrors `send_message_with_retry` except: no auto-delete (deleting
    /// the living message would defeat edit mode), no destination
    /// pause on 404, and the log status is "edited" (counted as a
    /// delivery by the cap queries). Keep the two in sync.
    #[allow(clippy::too_many_arguments)]
    async fn edit_message_with_retry(
        &self,
        scenario: &Scenario,
        sender: &MessageSender,
        destination: Option<&Destination>,
        message_id: &str,
        clean: &str,
        embeds: &[crate::embed::Embed],
        antiban: &AntiBanConfig,
        rng: &mut StdRng,
    ) -> Result<(Option<String>, Option<SendLogEntry>), String> {
        let log_channel = destination
            .map(|d| d.channel_id.clone())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| scenario.channel_id.clone());
        let opts = crate::discord::SendOptions {
            allow_mass_mentions: scenario.allow_mass_mentions,
            silent: scenario.silent_send,
        };
        let mut attempt = 0;
        loop {
            attempt += 1;
            // A49-PR14-02: recheck the global pause right before
            // dispatch — an edit already in flight when a 429 lands
            // must defer instead of firing into the pause.
            if self.is_globally_paused() {
                return Err("defer: Discord đang tạm dừng toàn cục do giới hạn (429)".into());
            }
            match sender
                .edit_message(&scenario.channel_id, message_id, clean, embeds, &opts)
                .await
            {
                Ok(sent) => {
                    *self.sent_today.lock().await += 1;
                    if let Some(dest) = destination {
                        self.last_sent
                            .lock()
                            .await
                            .insert(dest.id.clone(), Instant::now());
                        self.reset_dest_errors(&dest.id);
                    }
                    // A 204 has no message id: the edited message
                    // keeps its old id.
                    let id = if sent.id.is_empty() {
                        message_id.to_string()
                    } else {
                        sent.id.clone()
                    };
                    let entry = SendLogEntry {
                        scenario_id: scenario.id.clone(),
                        scenario_name: scenario.name.clone(),
                        channel_id: log_channel.clone(),
                        status: "edited".into(),
                        detail: format!("tin nhắn đã sửa {id}"),
                        message_id: id.clone(),
                        destination_id: destination.map(|d| d.id.clone()).unwrap_or_default(),
                    };
                    crate::notify::play(crate::notify::SoundEvent::SendSuccess);
                    // PR-02 (B1-D02): the edit already landed —
                    // an interrupted auto-break must not turn it
                    // into a failure.
                    if let Err(e) = self.maybe_auto_break(antiban, rng).await {
                        tracing::warn!(
                            "auto-break after successful edit was interrupted (edit already applied): {e}"
                        );
                    }
                    return Ok((Some(id), Some(entry)));
                }
                Err(DiscordError::RateLimited {
                    retry_after_secs,
                    global,
                }) => {
                    tracing::warn!("Discord 429, waiting {retry_after_secs}s (global={global})");
                    if let Some(dest) = destination {
                        // A56-PR14-06: report the pause actually
                        // in effect — a global pause is clamped to
                        // 1–3600s and keeps a later deadline, so the
                        // raw retry_after can misstate it. A
                        // non-global 429 is a per-destination
                        // cooldown of exactly retry_after, so that
                        // number stays.
                        let reported = if global {
                            self.set_global_pause(retry_after_secs);
                            self.global_pause_remaining_ceil_secs()
                        } else {
                            self.set_cooldown(&dest.id, retry_after_secs);
                            retry_after_secs
                        };
                        return Err(format!(
                            "defer: Discord giới hạn, thử lại sau {reported}s (toàn cục={global})"
                        ));
                    }
                    // User mode: a global 429 pauses everything and
                    // defers at once (PR-08, B1-D04) — sleeping
                    // 3600s here would wedge the run loop for an
                    // hour. A non-global 429 still waits
                    // `retry_after`, aborting early on Emergency Stop.
                    if global {
                        self.set_global_pause(retry_after_secs);
                        let reported = self.global_pause_remaining_ceil_secs();
                        return Err(format!(
                            "defer: Discord giới hạn, thử lại sau {reported}s (toàn cục={global})"
                        ));
                    }
                    let paused = self
                        .sleep_interruptible(Duration::from_secs(retry_after_secs.max(1)))
                        .await;
                    if paused {
                        return Err("đã bấm dừng khẩn cấp trong lúc chờ hết giới hạn".into());
                    }
                    if attempt >= 3 {
                        return Err(format!(
                            "bị giới hạn liên tục (retry_after cuối {retry_after_secs}s)"
                        ));
                    }
                }
                Err(DiscordError::Unauthorized(m)) | Err(DiscordError::Forbidden(m)) => {
                    if let Some(dest) = destination {
                        self.persist_destination_failure(
                            &dest.id,
                            FailureState::Paused401,
                            &format!("dừng ngay: {m}"),
                        );
                        crate::notify::play(crate::notify::SoundEvent::DestinationPaused);
                    }
                    return Err(format!("dừng ngay: {m}"));
                }
                Err(DiscordError::NotFound(_)) => {
                    // The message is gone (deleted in Discord). Not
                    // a destination failure: fall back to a fresh
                    // send, decided by the caller.
                    return Ok((None, None));
                }
                Err(DiscordError::Other(m)) => {
                    if attempt >= 3 {
                        return Err(format!("thất bại sau 3 lần thử: {m}"));
                    }
                    let backoff = 2u64.pow(attempt) * 2;
                    if self.sleep_interruptible(Duration::from_secs(backoff)).await {
                        return Err("đã bấm dừng khẩn cấp trong lúc chờ thử lại".into());
                    }
                }
            }
        }
    }

    /// Auto Delete: delete the message after the
    /// configured delay. A delete failure is only logged — the send
    /// already succeeded. Err only when Emergency Stop interrupts the
    /// wait (the message stays up in that case).
    async fn maybe_auto_delete(
        &self,
        scenario: &Scenario,
        sender: &MessageSender,
        message_id: &str,
        antiban: &AntiBanConfig,
    ) -> Result<(), String> {
        // Webhook mode has no auto-delete in v1: sent messages stay up.
        if sender.is_webhook() {
            return Ok(());
        }
        let MessageSender::User(client) = sender else {
            return Ok(());
        };
        if !antiban.auto_delete {
            return Ok(());
        }
        if self
            .sleep_interruptible(Duration::from_millis(antiban.delete_delay_ms))
            .await
        {
            return Err("đã bấm dừng khẩn cấp trong lúc chờ xóa".into());
        }
        // A56-PR14-03: no DELETE while a global 429 pause is in
        // effect — the pause may have started while this send was
        // in flight, or during the delay above. Checked here, after
        // the wait, so a pause recorded mid-wait is seen. The
        // message simply stays up.
        if self.is_globally_paused() {
            return Ok(());
        }
        match client
            .delete_message(&scenario.channel_id, message_id)
            .await
        {
            Ok(()) => {
                if let Ok(mut d) = self.deleted_today.lock() {
                    *d += 1;
                }
                self.write_log(&SendLogEntry {
                    scenario_id: scenario.id.clone(),
                    scenario_name: scenario.name.clone(),
                    channel_id: scenario.channel_id.clone(),
                    status: "deleted".into(),
                    detail: format!("đã xóa tin nhắn {message_id}"),
                    message_id: message_id.to_string(),
                    destination_id: String::new(),
                });
            }
            Err(e) => {
                tracing::warn!("auto-delete failed for {message_id}: {e}");
            }
        }
        Ok(())
    }

    /// Auto Break: after a random 15–25 sends, rest for
    /// a random 10–30 minutes. Err only when Emergency Stop interrupts
    /// the rest.
    async fn maybe_auto_break(
        &self,
        antiban: &AntiBanConfig,
        rng: &mut StdRng,
    ) -> Result<(), String> {
        if !antiban.auto_break {
            return Ok(());
        }
        let break_sleep = {
            let mut st = self.break_state.lock().await;
            if st.next_break_at == 0 {
                st.next_break_at = antiban.break_after_target(rng);
            }
            st.sent_since_break += 1;
            if st.sent_since_break >= st.next_break_at {
                let reached = st.next_break_at;
                let dur = antiban.break_duration_secs(rng);
                st.sent_since_break = 0;
                st.next_break_at = antiban.break_after_target(rng);
                Some((reached, Duration::from_secs(dur)))
            } else {
                None
            }
        };
        if let Some((reached, d)) = break_sleep {
            tracing::info!(
                "auto-break: resting {} minutes after {} sends",
                d.as_secs() / 60,
                reached
            );
            if self.sleep_interruptible(d).await {
                return Err("đã bấm dừng khẩn cấp trong lúc nghỉ".into());
            }
        }
        Ok(())
    }

    /// Session-only guild cache (see the `guild_cache` field).
    /// Outer None = never resolved for this channel; inner None =
    /// a cached DM channel (no guild).
    fn cached_guild_id(&self, channel_id: &str) -> Option<Option<String>> {
        self.guild_cache.lock().ok()?.get(channel_id).cloned()
    }

    fn cache_guild_id(&self, channel_id: &str, guild_id: Option<String>) {
        if let Ok(mut cache) = self.guild_cache.lock() {
            cache.insert(channel_id.to_string(), guild_id);
        }
    }

    /// Run ALL `ActionSendCommand` nodes of a scenario, in node
    /// order, and return the last command's result (a message id for
    /// prefix commands, a summary for slash). Retry safety: a
    /// "defer:" error (rate limit / cooldown) means the run is
    /// retried later — safe only while nothing has run yet. Once a
    /// command already succeeded in this firing, ANY error from a
    /// later command (a "defer:", an Emergency Stop, a hard
    /// failure) becomes `uncertain:` (see
    /// `demote_defer_after_partial`), so the run is consumed and
    /// never re-fired — the earlier command is never sent twice. A
    /// bare hard error would NOT do: the `Failed` branch releases
    /// the intent and the next tick re-fires the same due run.
    /// Errors that already consume the run (`uncertain:`, `skip:`,
    /// `invalid scenario:`) pass through unchanged.
    /// `nonce` is the Discord-format nonce for this firing: the
    /// stored intent nonce (T-PR2-01). Each command node derives its
    /// own nonce from it (see `command_node_nonce`), so a retried
    /// node cannot duplicate an accepted send, while two distinct
    /// commands never share a nonce in the same channel.
    #[allow(clippy::too_many_arguments)]
    async fn send_commands(
        &self,
        scenario: &Scenario,
        cmd_nodes: &[&Node],
        sender: &MessageSender,
        username: &str,
        server_name: &str,
        antiban: &AntiBanConfig,
        nonce: &str,
    ) -> Result<SendOutcome, String> {
        let mut last_ok = String::new();
        let mut log_entries: Vec<SendLogEntry> = Vec::new();
        let mut ran = 0usize;
        for (node_idx, node) in cmd_nodes.iter().enumerate() {
            let cfg = CommandConfig::from_node(node);
            // One nonce per logical send: the node index makes each
            // command's nonce distinct within this firing, while the
            // intent nonce keeps it stable across a re-fire.
            let node_nonce = command_node_nonce(nonce, node_idx);
            match self
                .send_command(
                    scenario,
                    &cfg,
                    sender,
                    username,
                    server_name,
                    antiban,
                    &node_nonce,
                )
                .await
            {
                Ok(outcome) => {
                    last_ok = outcome.message_id;
                    log_entries.extend(outcome.log_entries);
                    ran += 1;
                }
                Err(e) => {
                    return Err(demote_defer_after_partial(ran, e));
                }
            }
        }
        Ok(SendOutcome {
            message_id: last_ok,
            // Commands do not render template counters (prefix
            // commands render with an empty counter map), so a
            // command firing advances no counters (T-PR1-04).
            counter_names: Vec::new(),
            log_entries,
        })
    }

    /// Execute one `ActionSendCommand` node (one config).
    /// Prefix commands flow through the normal message pipeline
    /// (template vars, sanitize, slot, typing, retry, auto-delete,
    /// auto-break) — but NOT Smart Templates variation, which would
    /// corrupt a command (random emoji / case flips). Slash commands
    /// use the interaction endpoint instead (see `send_slash`).
    #[allow(clippy::too_many_arguments)]
    async fn send_command(
        &self,
        scenario: &Scenario,
        cfg: &CommandConfig,
        sender: &MessageSender,
        username: &str,
        server_name: &str,
        antiban: &AntiBanConfig,
        nonce: &str,
    ) -> Result<SendOutcome, String> {
        // Defensive: send_once already rejects commands in webhook mode.
        let MessageSender::User(client) = sender else {
            return Err("chế độ Webhook không gửi được lệnh".into());
        };
        // Defensive: send_once already validates the scenario, but a
        // direct caller must never send a malformed command (H-CMD).
        cfg.validate()
            .map_err(|e| format!("lệnh không hợp lệ: {e}"))?;
        let mut rng = StdRng::from_os_rng();
        if cfg.is_slash() {
            let (summary, entry) = self.send_slash(scenario, cfg, sender, antiban).await?;
            return Ok(SendOutcome {
                message_id: summary,
                counter_names: Vec::new(),
                log_entries: entry.into_iter().collect(),
            });
        }
        let mut vars: HashMap<String, String> = scenario
            .variables
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect();
        vars.extend(scenario.set_variable_overrides());
        let composed = cfg.compose_prefix();
        // Commands do not use durable counters: the empty map
        // leaves any `{{counter:...}}` tag literal.
        let rendered = render_template_with_vars(
            &composed,
            username,
            server_name,
            &scenario.channel_id,
            &vars,
            &HashMap::new(),
        );
        // Commands are user-token only: the defang stays on, exactly
        // as before (F-GUI-3 does not apply here).
        let (clean, warnings) = sanitize_content(&rendered, antiban, true);
        for w in &warnings {
            tracing::warn!("anti-ban: {w}");
        }
        if clean.trim().is_empty() {
            return Err("lệnh rỗng sau khi làm sạch".into());
        }
        let wait_secs = scenario.wait_seconds();
        if wait_secs > 0 {
            let _ = self
                .sleep_interruptible(Duration::from_secs(wait_secs))
                .await;
            if self.emergency_stop.load(Ordering::SeqCst) {
                return Err("đã bấm dừng khẩn cấp trong lúc chờ".into());
            }
        }
        self.wait_for_slot(&scenario.channel_id).await;
        if self.emergency_stop.load(Ordering::SeqCst) {
            return Err("đã bấm dừng khẩn cấp trong lúc chờ".into());
        }
        // A56-PR14-03: no typing request while a global 429 pause
        // is in effect — the pause may have started during the
        // slot wait, after the top-of-function gate. The retry
        // loop's recheck defers right after this.
        if antiban.auto_typing && !self.is_globally_paused() {
            let _ = client.send_typing(&scenario.channel_id).await;
            let typing = Duration::from_secs(antiban.typing_secs(&mut rng));
            if self.sleep_interruptible(typing).await {
                return Err("đã bấm dừng khẩn cấp trong lúc đang gõ".into());
            }
        }
        // Prefix commands are user-mode only: no destination, no embed.
        let (message_id, entry) = self
            .send_message_with_retry(
                scenario,
                sender,
                None,
                &clean,
                &[],
                antiban,
                &mut rng,
                nonce,
            )
            .await?;
        Ok(SendOutcome {
            message_id,
            counter_names: Vec::new(),
            log_entries: entry.into_iter().collect(),
        })
    }

    /// Invoke a slash command (`POST /interactions`).
    /// Steps: resolve the guild from the channel, resolve the command
    /// ID/version (config, else the channel's application-commands
    /// search), get a gateway session (lazy connect), then invoke.
    /// Counts toward the daily cap like a message send.
    async fn send_slash(
        &self,
        scenario: &Scenario,
        cfg: &CommandConfig,
        sender: &MessageSender,
        antiban: &AntiBanConfig,
    ) -> Result<(String, Option<SendLogEntry>), String> {
        // Defensive: send_once already rejects commands in webhook mode.
        let MessageSender::User(client) = sender else {
            return Err("chế độ Webhook không gửi được lệnh".into());
        };
        // A49-PR14-03: gate at the top — a paused run must defer
        // before the UtilityWait delay, not after waiting it out.
        if self.is_globally_paused() {
            return Err("defer: Discord đang tạm dừng toàn cục do giới hạn (429)".into());
        }
        let mut rng = StdRng::from_os_rng();
        let wait_secs = scenario.wait_seconds();
        if wait_secs > 0 {
            let _ = self
                .sleep_interruptible(Duration::from_secs(wait_secs))
                .await;
            if self.emergency_stop.load(Ordering::SeqCst) {
                return Err("đã bấm dừng khẩn cấp trong lúc chờ".into());
            }
        }
        self.wait_for_slot(&scenario.channel_id).await;
        if self.emergency_stop.load(Ordering::SeqCst) {
            return Err("đã bấm dừng khẩn cấp trong lúc chờ".into());
        }
        // Guild of the channel (None for DMs — the payload omits it).
        // Session cache first: a failed channel read must not fail
        // the whole send when a previous firing already resolved it.
        let guild_id = match self.cached_guild_id(&scenario.channel_id) {
            Some(g) => g,
            None => {
                // A56-PR14-03: no lookup while a global 429 pause
                // is in effect — the pause may have started during
                // the wait/slot, after the top-of-function gate.
                if self.is_globally_paused() {
                    return Err("defer: Discord đang tạm dừng toàn cục do giới hạn (429)".into());
                }
                match client.get_channel(&scenario.channel_id).await {
                    Ok(ch) => {
                        let g = ch.guild_id.clone();
                        self.cache_guild_id(&scenario.channel_id, g.clone());
                        g
                    }
                    // A49-PR14-04: a global 429 from the lookup defers
                    // at once (and sets the pause) instead of falling
                    // back to a cached guild or failing with a plain
                    // error. A non-global 429 keeps the old path.
                    Err(DiscordError::RateLimited {
                        retry_after_secs,
                        global,
                    }) if global => {
                        self.set_global_pause(retry_after_secs);
                        let reported = self.global_pause_remaining_ceil_secs();
                        return Err(format!(
                            "defer: Discord giới hạn, thử lại sau {reported}s (toàn cục={global})"
                        ));
                    }
                    Err(e) => match self.cached_guild_id(&scenario.channel_id) {
                        Some(g) => g,
                        None => {
                            return Err(format!("không đọc được kênh cho lệnh slash: {e}"));
                        }
                    },
                }
            }
        };
        // Command ID / version: config first, else auto-resolve by name.
        let (command_id, version) = if !cfg.command_id.trim().is_empty() {
            (cfg.command_id.trim().to_string(), cfg.version.clone())
        } else {
            // A56-PR14-03: no lookup while a global 429 pause is
            // in effect — the pause may have started during the
            // channel lookup, after the top-of-function gate.
            if self.is_globally_paused() {
                return Err("defer: Discord đang tạm dừng toàn cục do giới hạn (429)".into());
            }
            match client
                .search_application_commands(&scenario.channel_id, cfg.name.trim())
                .await
            {
                Ok(found) => {
                    let hit = found.iter().find(|c| {
                        c.name == cfg.name.trim()
                            && (cfg.application_id.trim().is_empty()
                                || c.application_id == cfg.application_id.trim())
                    });
                    match hit {
                        Some(h) => (h.id.clone(), h.version.clone()),
                        None => {
                            return Err(format!(
                                "không tìm thấy lệnh slash /{} trong kênh này — dán Command ID thủ công trong phần sửa bước",
                                cfg.name.trim()
                            ));
                        }
                    }
                }
                Err(DiscordError::RateLimited {
                    retry_after_secs,
                    global,
                }) if global => {
                    // A49-PR14-04: same as the channel lookup — a
                    // global 429 defers at once; a non-global 429
                    // keeps the old error string.
                    self.set_global_pause(retry_after_secs);
                    let reported = self.global_pause_remaining_ceil_secs();
                    return Err(format!(
                        "defer: Discord giới hạn, thử lại sau {reported}s (toàn cục={global})"
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "không tìm được lệnh ứng dụng ({e}) — dán Command ID thủ công trong phần sửa bước"
                    ));
                }
            }
        };
        // Gateway session (lazy connect — only slash needs it).
        self.gateway.ensure_started(client.token().to_string());
        let session = match self.wait_for_session().await {
            Some(s) => s,
            None => {
                // Fallback: one-shot connect (the background task may be
                // wedged or still backing off) instead of failing outright.
                match Gateway::connect_once(client.token(), Duration::from_secs(15)).await {
                    Ok(s) => s,
                    Err(e) => {
                        return Err(format!(
                            "không kết nối được gateway — lệnh slash cần phiên gateway ({e}); kiểm tra mạng rồi thử lại"
                        ));
                    }
                }
            }
        };
        // Options: the node's `SlashOption`s (nested for subcommands);
        // a bad leaf value fails here, before anything reaches Discord.
        let payload = build_interaction_payload(
            cfg.application_id.trim(),
            guild_id.as_deref(),
            &scenario.channel_id,
            &session,
            &make_nonce(),
            &command_id,
            cfg.name.trim(),
            &version,
            &cfg.options,
        )
        .map_err(|e| format!("lệnh slash không hợp lệ: {e}"))?;
        // Retry like a message send: 429 toàn cục defer ngay, 429 thường chờ retry_after; 401/403 stop at once.
        // A52-PR14-01: same ambiguity tracking as
        // `send_message_with_retry` — slash invokes are not
        // idempotent either, so a pause recheck after an
        // ambiguous invoke must return `uncertain:`, not `defer:`.
        let mut prev_attempt_ambiguous = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            // A49-PR14-02: recheck the global pause right before
            // dispatch — an invoke already in flight when a 429
            // lands must defer instead of firing into the pause.
            if self.is_globally_paused() {
                if prev_attempt_ambiguous {
                    return Err("uncertain: Discord đang tạm dừng toàn cục do giới hạn (429) nhưng lần gọi trước đã mơ hồ, không rõ lệnh đã nhận hay chưa nên không thử lại".into());
                }
                return Err("defer: Discord đang tạm dừng toàn cục do giới hạn (429)".into());
            }
            match client.invoke_interaction(payload.clone()).await {
                Ok(()) => {
                    *self.sent_today.lock().await += 1;
                    let entry = SendLogEntry {
                        scenario_id: scenario.id.clone(),
                        scenario_name: scenario.name.clone(),
                        channel_id: scenario.channel_id.clone(),
                        status: "sent".into(),
                        detail: format!("lệnh slash /{}", cfg.name.trim()),
                        message_id: String::new(),
                        destination_id: String::new(),
                    };
                    // PR-02 (B1-D02): the slash command already
                    // landed — an interrupted auto-break must not
                    // turn it into a failure.
                    if let Err(e) = self.maybe_auto_break(antiban, &mut rng).await {
                        tracing::warn!(
                            "auto-break after successful slash command was interrupted (command already sent): {e}"
                        );
                    }
                    return Ok((format!("lệnh slash /{}", cfg.name.trim()), Some(entry)));
                }
                Err(DiscordError::RateLimited {
                    retry_after_secs,
                    global,
                }) => {
                    // A56-PR14-01: a 429 only rejects the CURRENT
                    // invoke — it cannot erase the ambiguity of
                    // an earlier `Other` invoke, which may already
                    // have been accepted. Keep `prev_attempt_ambiguous`
                    // as it is, so a later pause recheck still
                    // returns `uncertain:` when any invoke was
                    // ambiguous.
                    tracing::warn!(
                        "Discord trả 429 cho lệnh slash, chờ {retry_after_secs}s (toàn cục={global})"
                    );
                    // A global 429 pauses everything and defers at
                    // once (PR-08, B1-D04) — sleeping 3600s here
                    // would wedge the run loop for an hour.
                    if global {
                        self.set_global_pause(retry_after_secs);
                        let reported = self.global_pause_remaining_ceil_secs();
                        return Err(format!(
                            "defer: Discord giới hạn, thử lại sau {reported}s (toàn cục={global})"
                        ));
                    }
                    let paused = self
                        .sleep_interruptible(Duration::from_secs(retry_after_secs.max(1)))
                        .await;
                    if paused {
                        return Err("đã bấm dừng khẩn cấp trong lúc chờ hết giới hạn".into());
                    }
                    if attempt >= 3 {
                        return Err(format!(
                            "bị giới hạn liên tục (retry_after cuối {retry_after_secs}s)"
                        ));
                    }
                }
                Err(DiscordError::Unauthorized(m))
                | Err(DiscordError::Forbidden(m))
                | Err(DiscordError::NotFound(m)) => {
                    return Err(format!("dừng ngay: {m}"));
                }
                Err(DiscordError::Other(m)) => {
                    // A52-PR14-01: ambiguous — the invoke may
                    // already have been accepted.
                    prev_attempt_ambiguous = true;
                    if attempt >= 3 {
                        // A56-PR14-02: same as the message path —
                        // after 3 attempts the invoke may already
                        // have been accepted, so this is ambiguous,
                        // not a proven failure: the run loop must
                        // consume it as uncertain instead of
                        // releasing the intent for a retry that
                        // could run the command twice.
                        return Err(format!("uncertain: thất bại sau 3 lần thử: {m}"));
                    }
                    let backoff = 2u64.pow(attempt) * 2;
                    if self.sleep_interruptible(Duration::from_secs(backoff)).await {
                        return Err("đã bấm dừng khẩn cấp trong lúc chờ thử lại".into());
                    }
                }
            }
        }
    }

    /// Wait up to SESSION_WAIT_SECS for the gateway session id,
    /// polling every 500ms. None on timeout or Emergency Stop.
    async fn wait_for_session(&self) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(SESSION_WAIT_SECS);
        loop {
            if let Some(s) = self.gateway.session_id().await {
                return Some(s);
            }
            if self.emergency_stop.load(Ordering::SeqCst) {
                return None;
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Main loop: every second, fire scenarios whose schedule is due.
    /// `resolve_sender` maps each scenario to its targets: one
    /// (sender, destination) pair in user-token mode, one pair per
    /// destination in webhook mode (broadcast, idea #1). `scenarios`
    /// is re-read each tick so edits in the UI take effect without
    /// restarting the engine. One loop only (atomic guard); targets
    /// are processed sequentially in a stable order, with a fixed
    /// 1-second stagger between webhook sends in one tick.
    pub async fn run_loop(
        self: Arc<Self>,
        resolve_sender: impl Fn(&Scenario) -> Vec<(MessageSender, Option<Destination>)>
            + Send
            + Sync
            + 'static,
        scenarios_fn: impl Fn() -> Vec<Scenario> + Send + Sync + 'static,
    ) {
        // Single-loop guard: refuse a second concurrent loop (e.g. a
        // double Start click, or a Start during wind-down after Stop).
        if !self.try_claim_loop() {
            tracing::warn!("engine loop already active; refusing a second loop");
            return;
        }
        // Held for the whole loop body: `Drop` releases the claim and
        // clears `running` on every exit path, including a panic. A
        // panic used to wedge the engine until app restart — the claim
        // stayed held while no loop ran, so Start refused forever.
        // Deliberately fail-stop, not fail-continue: after a panic the
        // loop is dead and the user restarts it, rather than the loop
        // silently resuming with possibly partial send state.
        let _loop_guard = LoopGuard {
            engine: self.clone(),
        };
        self.running.store(true, Ordering::SeqCst);
        // PR-01 (B1-D01): a previous process may have died
        // mid-send, leaving `in_flight` intents behind. Mark
        // them `uncertain` now — the engine never re-sends an
        // uncertain run automatically (see the claim check
        // below), because the message may already be out.
        match self.store.mark_stale_send_intents_uncertain() {
            Ok(0) => {}
            Ok(n) => tracing::warn!(
                "{n} send intent(s) left in-flight by a previous run — marked uncertain, will not be re-sent automatically"
            ),
            Err(e) => tracing::error!("could not mark stale send intents uncertain: {e}"),
        }
        // Follow-up/pr01-review, T-PR1-09: terminal intents older
        // than 30 days (and safely behind each scenario's last
        // run) are pruned once per engine start, so the table does
        // not grow forever. Best-effort — a failure must never
        // block the loop; the Settings manual prune stays available.
        match self.store.prune_send_intents(30) {
            Ok(n) if n > 0 => {
                tracing::info!("pruned {n} old terminal send intent(s) at engine start");
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("startup send-intent prune failed: {e}"),
        }
        // Authoritative last-run state: scenario id -> (normalized
        // schedule, last scheduled time that fired). Persisted to
        // SQLite on every fire, so a restart resumes exactly where it
        // left off. The schedule is compared NORMALIZED, not by its
        // display label: reordering weekdays or retyping a cron
        // expression must not reset the anchor (duplicate send).
        let mut last_runs: HashMap<String, (Option<Schedule>, Option<DateTime<Utc>>)> =
            HashMap::new();
        let mut consecutive_errors: u32 = 0;
        // No startup identity fetch: user-mode identity is refreshed
        // per scenario below (throttled), and webhook-mode identity
        // comes from the stored destination (no network needed).
        while self.running.load(Ordering::SeqCst) && !self.emergency_stop.load(Ordering::SeqCst) {
            let now = Local::now();
            let scenarios = scenarios_fn();
            // PR-08 (B1-D04): while the 3-error pause is in effect,
            // skip firing new runs — but keep ticking once a second,
            // so Emergency Stop stays responsive and the pause expiry
            // is noticed promptly. The pause is state now
            // (`set_error_pause`), not a sleep in the loop. Placed
            // after `scenarios_fn()` so the tick itself stays
            // observable (and cheap).
            if self.error_pause_remaining().is_some() {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            // A49-PR14-06: same skip for the global 429 pause —
            // without it each tick claims the due intent, `send_once`
            // defers, and the intent is released again, churning
            // claim/defer/release once a second for the whole pause.
            // Keep ticking once a second, so Emergency Stop stays
            // responsive and the pause expiry is noticed promptly.
            if self.global_pause_remaining().is_some() {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            // Only the first distinct channel may send.
            let allowed_channel: Option<String> = scenarios
                .iter()
                .filter(|s| s.enabled && !s.channel_id.is_empty())
                .map(|s| s.channel_id.clone())
                .min();
            for mut scenario in scenarios.into_iter().filter(|s| s.enabled) {
                // Initialise creation time once, and reset last-run when
                // the schedule itself was edited.
                if scenario.created_at.is_none() {
                    scenario.created_at = Some(Utc::now());
                    self.save_run_state(&scenario, "save scenario creation time");
                }
                let sched = scenario.schedule.as_ref().map(|s| s.normalized());
                let entry = last_runs
                    .entry(scenario.id.clone())
                    .or_insert_with(|| (sched.clone(), scenario.last_run_at));
                if entry.0 != sched {
                    entry.0 = sched;
                    entry.1 = None;
                    scenario.last_run_at = None;
                    // Follow-up/pr01-review, T-PR1-07: the old
                    // schedule's `done` intents must not swallow a
                    // run under the new schedule — the intent id is
                    // (scenario, due), so a re-created due timestamp
                    // would otherwise claim-fail and be skipped.
                    if let Err(e) = self.store.delete_send_intents_for_scenario(&scenario.id) {
                        tracing::warn!(
                            "could not clear send intents after schedule change for {}: {e}",
                            scenario.name
                        );
                    }
                    self.save_run_state(&scenario, "save scenario after schedule change");
                }
                let last_run = entry.1;
                let Some(schedule) = scenario.schedule.clone() else {
                    continue;
                };
                let Some(due) = due_time(
                    &schedule,
                    last_run,
                    scenario.created_at,
                    now,
                    &scenario.timezone,
                ) else {
                    continue;
                };
                // Broadcast (idea #1): one firing sends to every
                // resolved target — one sender in user-token mode,
                // one sender per destination in webhook mode. An
                // empty list means nothing resolved (no credential /
                // no usable destination): skip quietly, as before.
                let targets = resolve_sender(&scenario);
                if targets.is_empty() {
                    continue;
                }
                let any_webhook = targets.iter().any(|(_, d)| d.is_some());
                // PR-01 (B1-D01): claim the intent for this due
                // run BEFORE sending anything. The intent id is
                // (scenario, due): a restart re-computes the same
                // due and hits the same intent.
                let due_utc = due.with_timezone(&Utc);
                let intent_id = format!("{}@{}", scenario.id, due_utc.to_rfc3339());
                // Follow-up/pr02-review, T-PR2-01: the intent nonce
                // is a Discord-format nonce (`make_nonce()`, decimal
                // snowflake), NOT a UUID — a UUID is not a snowflake
                // and Discord cannot dedupe on it. It is generated
                // here, at claim time, and read back below so every
                // retry of this due run reuses the same nonce.
                let intent_nonce = make_nonce();
                // A49-PR14-06 fix round 1 (test-only): count the due
                // scenario the loop is about to claim, so the
                // regression test can observe the tick-skip.
                #[cfg(test)]
                self.due_scenarios_reached.fetch_add(1, Ordering::SeqCst);
                match self.store.claim_send_intent(
                    &intent_id,
                    &scenario.id,
                    &due_utc.to_rfc3339(),
                    &intent_nonce,
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        // Already claimed for this due time.
                        let status = self
                            .store
                            .send_intent_status(&intent_id)
                            .unwrap_or_else(|| "unknown".to_string());
                        if status == "done" {
                            // Already consumed (e.g. crash between
                            // record_send_with_logs and the in-memory update):
                            // advance past it without sending again.
                            tracing::info!(
                                "scenario {} run at {due_utc} already recorded done — skipping re-send",
                                scenario.name
                            );
                            entry.1 = Some(due_utc);
                            scenario.last_run_at = Some(due_utc);
                            // Follow-up/pr01-review, T-PR1-10: a
                            // recovered `Once` is done — disable it
                            // like the Success/Skipped/Invalid
                            // branches do, or the UI keeps showing
                            // it as active.
                            if matches!(schedule, Schedule::Once { .. }) {
                                scenario.enabled = false;
                            }
                            self.save_run_state(
                                &scenario,
                                "save scenario last-run after done intent",
                            );
                        } else if status == "in_flight" {
                            // Follow-up/pr01-review, T-PR1-06: an
                            // `in_flight` row seen mid-loop can only
                            // be this process's own — the stale
                            // ones were converted to `uncertain` at
                            // loop start, so this one is a claim
                            // whose release failed on an earlier
                            // tick. Do NOT consume it: skip this
                            // tick and let the next tick retry the
                            // claim/release instead.
                            tracing::warn!(
                                "scenario {} run at {due_utc} is still in_flight from this process (release may have failed) — NOT consuming; will retry next tick",
                                scenario.name
                            );
                        } else {
                            // `uncertain` (previous process died
                            // mid-send) or stale `in_flight`: the
                            // message may already have been
                            // accepted, so do NOT send it again.
                            // Consume the run so it is not retried
                            // every tick, and leave a visible log
                            // row so the user can check Discord.
                            tracing::warn!(
                                "scenario {} run at {due_utc} is {status} from a previous run — NOT re-sending (possible duplicate); run consumed",
                                scenario.name
                            );
                            entry.1 = Some(due_utc);
                            scenario.last_run_at = Some(due_utc);
                            // T-PR1-10: same `Once` disable as the
                            // done branch above.
                            if matches!(schedule, Schedule::Once { .. }) {
                                scenario.enabled = false;
                            }
                            self.save_run_state(
                                &scenario,
                                "save scenario last-run after uncertain run",
                            );
                            self.write_log(&SendLogEntry {
                                scenario_id: scenario.id.clone(),
                                scenario_name: scenario.name.clone(),
                                channel_id: scenario.channel_id.clone(),
                                status: "uncertain".into(),
                                detail: "lần chạy trước có thể đã gửi nhưng chưa lưu được — không gửi lại tự động, kiểm tra Discord".into(),
                                message_id: String::new(),
                                destination_id: String::new(),
                            });
                        }
                        continue;
                    }
                    Err(e) => {
                        // Fail-stop: never send without an intent
                        // record, or a crash here recreates the
                        // duplicate-send window this PR closes.
                        self.record_persist_error("claim send intent", &e);
                        continue;
                    }
                }
                // Follow-up/pr02-review, T-PR2-01: use the nonce
                // STORED with the intent, not the fresh candidate
                // above — `claim_send_intent` uses INSERT OR IGNORE,
                // so when the row already existed the stored nonce
                // is the first one, and a retry must carry it for
                // Discord to dedupe against the first attempt. On a
                // fresh claim this is the nonce just generated.
                // (The read-back falls back to it if the row is
                // somehow gone — it cannot happen mid-tick, the
                // claim just succeeded.)
                let intent_nonce = self
                    .store
                    .send_intent_nonce(&intent_id)
                    .unwrap_or(intent_nonce);
                let mut results: Vec<TargetResult> = Vec::new();
                for (ti, (sender, destination)) in targets.iter().enumerate() {
                    // Only the first distinct channel may send (user mode).
                    // Webhook mode ignores channel_id: the URL is channel-bound.
                    if destination.is_none() && !sender.is_webhook() {
                        if let Some(allowed) = &allowed_channel {
                            if &scenario.channel_id != allowed {
                                tracing::warn!(
                                    "scenario {} uses channel {} but only {} may send — skipped",
                                    scenario.name,
                                    scenario.channel_id,
                                    allowed
                                );
                                continue;
                            }
                        }
                    }
                    // Fixed 1-second stagger between webhook sends
                    // in one firing (transparent, never random).
                    if ti > 0
                        && sender.is_webhook()
                        && self.sleep_interruptible(Duration::from_secs(1)).await
                    {
                        break;
                    }
                    // Template identity: per-destination in webhook mode
                    // (stored name, no network), global account identity
                    // in user mode (refreshed when still the fallback).
                    let (username, server_name) = if let Some(dest) = destination {
                        (dest.effective_username(), String::new())
                    } else {
                        if self.identity().await.0 == "you" {
                            if let MessageSender::User(client) = sender {
                                self.refresh_identity(client).await;
                            }
                        }
                        self.identity().await
                    };
                    let label = destination
                        .as_ref()
                        .map(|d| d.display_name())
                        .unwrap_or_else(|| "account".to_string());
                    let channel_id = destination
                        .as_ref()
                        .map(|d| d.channel_id.clone())
                        .filter(|c| !c.is_empty())
                        .unwrap_or_else(|| scenario.channel_id.clone());
                    let result = self
                        .send_once(
                            &scenario,
                            sender,
                            destination.as_ref(),
                            &username,
                            &server_name,
                            // PR-01: counters advance inside the
                            // `record_send_with_logs` transaction (finish_run),
                            // not per-target inside send_once.
                            false,
                            &intent_nonce,
                        )
                        .await;
                    results.push(TargetResult {
                        label,
                        destination_id: destination
                            .as_ref()
                            .map(|d| d.id.clone())
                            .unwrap_or_default(),
                        channel_id,
                        edit_key: edit_key(destination.as_ref(), &scenario.channel_id),
                        result,
                    });
                }
                if results.is_empty() {
                    // Nothing was attempted (every target filtered
                    // out, or Emergency Stop during the stagger):
                    // do not consume the run. PR-01: release the
                    // intent so a later tick can claim it fresh.
                    if let Err(err) = self.store.release_send_intent(&intent_id) {
                        tracing::warn!("could not release send intent {intent_id}: {err}");
                    }
                    continue;
                }
                match aggregate_broadcast(&results) {
                    BroadcastOutcome::Success => {
                        consecutive_errors = 0;
                        // Consume this scheduled run exactly once.
                        let due_utc = due.with_timezone(&Utc);
                        entry.1 = Some(due_utc);
                        scenario.last_run_at = Some(due_utc);
                        if matches!(schedule, Schedule::Once { .. }) {
                            scenario.enabled = false;
                            tracing::info!(
                                "Once scenario '{}' fired — disabling it",
                                scenario.name
                            );
                        }
                        // Edit-in-place (idea #2): record the
                        // message id per target so the next firing
                        // edits it. Empty ids (webhook 204) are
                        // skipped — an unrecorded target posts new
                        // next time, honestly.
                        if scenario.edit_last_message {
                            for r in &results {
                                if let Ok(outcome) = &r.result {
                                    if !outcome.message_id.is_empty() {
                                        scenario
                                            .last_message_ids
                                            .insert(r.edit_key.clone(), outcome.message_id.clone());
                                    }
                                }
                            }
                        }
                        // PR-01: consume the run atomically —
                        // intent `done` + scenario persist +
                        // counter increments in one transaction, so
                        // a crash here cannot re-fire the send.
                        // Follow-up/pr01-review, T-PR1-04/T-PR1-08:
                        // counters come from the content actually
                        // rendered on each target (union across the
                        // broadcast), and the send-log rows ride the
                        // same transaction.
                        let mut counter_names: Vec<String> = Vec::new();
                        let mut log_entries: Vec<SendLogEntry> = Vec::new();
                        for r in &results {
                            if let Ok(outcome) = &r.result {
                                for n in &outcome.counter_names {
                                    if !counter_names.contains(n) {
                                        counter_names.push(n.clone());
                                    }
                                }
                                log_entries.extend(outcome.log_entries.iter().cloned());
                            }
                        }
                        self.finish_run(&scenario, &intent_id, &counter_names, &log_entries);
                        // Partial failure: other targets succeeded, so
                        // the run is consumed and the engine error
                        // streak resets — but each failed target still
                        // gets its failure row and error counting, so
                        // Logs shows it and a sick destination still
                        // pauses itself.
                        self.log_broadcast_failures(&scenario, &results);
                        // Fixed 1-second stagger between webhook sends
                        // in one tick (transparent, never random).
                        if any_webhook && self.sleep_interruptible(Duration::from_secs(1)).await {
                            break;
                        }
                    }
                    BroadcastOutcome::Uncertain(e) => {
                        // Follow-up/pr01-review, T-PR1-02: at least
                        // one target's send may already have been
                        // accepted by Discord — consume the run
                        // instead of releasing the intent for a
                        // retry that could duplicate it. The intent
                        // is marked `uncertain` (not `done`: the
                        // send is unconfirmed, and the log row says
                        // so), the scenario anchor advances, and a
                        // `Once` is disabled like any consumed run.
                        // Not counted toward the error pause: the run
                        // was deliberately consumed, not failed.
                        let safe_err = crate::store::scrub_secrets(&e);
                        tracing::warn!(
                            "scenario {} send outcome uncertain — NOT retrying (possible duplicate): {safe_err}",
                            scenario.name
                        );
                        let due_utc = due.with_timezone(&Utc);
                        entry.1 = Some(due_utc);
                        scenario.last_run_at = Some(due_utc);
                        if matches!(schedule, Schedule::Once { .. }) {
                            scenario.enabled = false;
                        }
                        if let Err(err) = self.store.mark_send_intent_uncertain(&intent_id) {
                            tracing::warn!(
                                "could not mark send intent {intent_id} uncertain: {err}"
                            );
                        }
                        self.save_run_state(
                            &scenario,
                            "save scenario last-run after uncertain send",
                        );
                        self.write_log(&SendLogEntry {
                            scenario_id: scenario.id.clone(),
                            scenario_name: scenario.name.clone(),
                            channel_id: scenario.channel_id.clone(),
                            status: "uncertain".into(),
                            detail: format!(
                                "gửi không rõ kết quả, không gửi lại tự động: {}",
                                safe_err.chars().take(1000).collect::<String>()
                            ),
                            message_id: String::new(),
                            destination_id: String::new(),
                        });
                    }
                    BroadcastOutcome::Deferred(e) => {
                        // Short wait (interval / 429 cooldown / global
                        // pause): do NOT consume the run, count an
                        // error, or log a failure. The run retries on
                        // a later tick, slightly late. PR-01: release
                        // the intent so the retry can claim it fresh.
                        tracing::info!("scenario {} deferred: {e}", scenario.name);
                        if let Err(err) = self.store.release_send_intent(&intent_id) {
                            tracing::warn!("could not release send intent {intent_id}: {err}");
                        }
                    }
                    BroadcastOutcome::Skipped(e) => {
                        // Intentional skip (sleep window / cap / time
                        // window): consume the run so it is not retried
                        // every second, but do not count it as a failure.
                        tracing::info!("scenario {} skipped: {e}", scenario.name);
                        let due_utc = due.with_timezone(&Utc);
                        entry.1 = Some(due_utc);
                        scenario.last_run_at = Some(due_utc);
                        if matches!(schedule, Schedule::Once { .. }) {
                            scenario.enabled = false;
                        }
                        // PR-01: no message was sent, so the run is
                        // consumed without counters — still via the
                        // intent transaction, so the intent is done.
                        self.finish_run(&scenario, &intent_id, &[], &[]);
                    }
                    BroadcastOutcome::Invalid(e) => {
                        // A broken scenario is not a broken
                        // destination: consume the run (like a skip)
                        // so it is not retried every second, but do
                        // not count it toward the destination's error
                        // limit or the engine pause, and do not write
                        // a failure row — the destination did nothing
                        // wrong. The scenario stays enabled and will
                        // fail again at its next scheduled run until
                        // the user fixes it in the Builder.
                        tracing::info!("scenario {} invalid, run consumed: {e}", scenario.name);
                        let due_utc = due.with_timezone(&Utc);
                        entry.1 = Some(due_utc);
                        scenario.last_run_at = Some(due_utc);
                        if matches!(schedule, Schedule::Once { .. }) {
                            scenario.enabled = false;
                        }
                        // PR-01: same as Skipped — consumed, no send.
                        self.finish_run(&scenario, &intent_id, &[], &[]);
                    }
                    BroadcastOutcome::Failed(e) => {
                        // Defense in depth: error strings must never
                        // carry credentials into tracing output, the
                        // database, or the UI. Scrub once here so all
                        // sinks below share the cleaned text.
                        let safe_err = crate::store::scrub_secrets(&e);
                        tracing::warn!("scenario {} failed: {safe_err}", scenario.name);
                        // PR-01: the run was not consumed, so
                        // release the intent — a later tick retries
                        // the same due time with a fresh claim.
                        if let Err(err) = self.store.release_send_intent(&intent_id) {
                            tracing::warn!("could not release send intent {intent_id}: {err}");
                        }
                        // One failure row per failed target (in the
                        // single-target case exactly the old single
                        // row), so Logs filters see every
                        // destination's failure. Details are
                        // truncated: Discord error bodies can be long,
                        // and the log is for diagnosis, not a
                        // transcript. Scrubbed before truncating so a
                        // URL straddling the cut cannot survive in part.
                        self.log_broadcast_failures(&scenario, &results);
                        crate::notify::play(crate::notify::SoundEvent::SendFailure);
                        consecutive_errors += 1;
                        // Spec §6: 3 consecutive errors pauses the engine.
                        // PR-08 (B1-D04): the pause is state, not a
                        // sleep — `set_error_pause` records it and the
                        // tick check above skips firing while it lasts,
                        // so the loop keeps ticking and Emergency Stop
                        // stays responsive instead of waiting out 600s.
                        if consecutive_errors >= 3 {
                            tracing::error!("3 consecutive errors — pausing engine for 10 min");
                            // F-GUI-4: record the pause so the UI can
                            // show it instead of a misleading "Running".
                            self.set_error_pause(600);
                            consecutive_errors = 0;
                            // PR-08 fix round 1 (review I-1): the
                            // pause is already in effect, so stop this
                            // tick here — the remaining due scenarios
                            // must not fire. The loop takes its normal
                            // 1s bottom sleep and the next tick hits
                            // the skip check above.
                            break;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        // Normal exit: the guard below releases the claim as it drops.
    }
}

/// Releases the engine-loop claim and clears `running` when dropped,
/// on every exit path including a panic inside `run_loop`.
struct LoopGuard {
    engine: Arc<Engine>,
}

impl Drop for LoopGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            tracing::error!("engine loop panicked; claim released so the engine can be restarted");
        }
        self.engine.running.store(false, Ordering::SeqCst);
        self.engine.release_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn target(label: &str, result: Result<SendOutcome, String>) -> TargetResult {
        TargetResult {
            label: label.to_string(),
            destination_id: format!("dest-{label}"),
            channel_id: "chan-1".to_string(),
            edit_key: format!("dest-{label}"),
            result,
        }
    }

    fn ok_outcome(id: &str) -> SendOutcome {
        SendOutcome {
            message_id: id.to_string(),
            counter_names: Vec::new(),
            log_entries: Vec::new(),
        }
    }

    #[test]
    fn broadcast_aggregation_folds_per_target_results() {
        // Any success wins, even with failures alongside.
        let mixed = vec![
            target("a", Ok(ok_outcome("111"))),
            target("b", Err("network error".to_string())),
            target("c", Err("skip: quiet window".to_string())),
        ];
        assert!(matches!(
            aggregate_broadcast(&mixed),
            BroadcastOutcome::Success
        ));
        // Defer beats hard failure: a retryable target must retry.
        let deferred = vec![
            target("a", Err("defer: cooling down".to_string())),
            target("b", Err("network error".to_string())),
        ];
        assert!(matches!(
            aggregate_broadcast(&deferred),
            BroadcastOutcome::Deferred(_)
        ));
        // Hard failure beats skip: it must surface and count.
        let failed = vec![
            target("a", Err("skip: cap reached".to_string())),
            target("b", Err("network error".to_string())),
        ];
        match aggregate_broadcast(&failed) {
            BroadcastOutcome::Failed(detail) => {
                assert!(detail.contains("a:"), "detail: {detail}");
                assert!(detail.contains("b:"), "detail: {detail}");
                assert!(detail.contains("cho 2 đích"), "detail: {detail}");
            }
            other => panic!(
                "expected Failed, got {}",
                match other {
                    BroadcastOutcome::Success => "Success",
                    BroadcastOutcome::Uncertain(_) => "Uncertain",
                    BroadcastOutcome::Deferred(_) => "Deferred",
                    BroadcastOutcome::Skipped(_) => "Skipped",
                    BroadcastOutcome::Invalid(_) => "Invalid",
                    BroadcastOutcome::Failed(_) => "Failed",
                }
            ),
        }
        // All skipped -> Skipped; all invalid -> Invalid.
        let skipped = vec![target("a", Err("skip: cap".to_string()))];
        assert!(matches!(
            aggregate_broadcast(&skipped),
            BroadcastOutcome::Skipped(_)
        ));
        let invalid = vec![target("a", Err("invalid scenario: no name".to_string()))];
        assert!(matches!(
            aggregate_broadcast(&invalid),
            BroadcastOutcome::Invalid(_)
        ));
        // Single-target behaviour is unchanged: Ok -> Success,
        // hard Err -> Failed naming the target.
        let single_ok = vec![target("a", Ok(ok_outcome("1")))];
        assert!(matches!(
            aggregate_broadcast(&single_ok),
            BroadcastOutcome::Success
        ));
        let single_err = vec![target("a", Err("boom".to_string()))];
        match aggregate_broadcast(&single_err) {
            BroadcastOutcome::Failed(detail) => assert!(detail.contains("a: boom")),
            _ => panic!("expected Failed"),
        }
        // Follow-up/pr01-review, T-PR1-02: an ambiguous send is
        // consumed as Uncertain, never retried — and it beats a
        // defer, so a possibly-accepted send is not re-fired just
        // because another target wants to retry.
        let uncertain = vec![target(
            "a",
            Err("uncertain: timeout after accept".to_string()),
        )];
        assert!(matches!(
            aggregate_broadcast(&uncertain),
            BroadcastOutcome::Uncertain(_)
        ));
        let uncertain_vs_defer = vec![
            target("a", Err("uncertain: timeout after accept".to_string())),
            target("b", Err("defer: cooling down".to_string())),
        ];
        assert!(matches!(
            aggregate_broadcast(&uncertain_vs_defer),
            BroadcastOutcome::Uncertain(_)
        ));
    }

    #[test]
    fn demote_defer_after_partial_never_retries_a_ran_command() {
        // Nothing ran yet: a "defer:" passes through untouched, so
        // the run retries later (same as a single-command firing).
        assert_eq!(
            demote_defer_after_partial(0, "defer: cooling down".to_string()),
            "defer: cooling down"
        );
        // Nothing ran yet: an Emergency Stop also passes through —
        // no command went out, so the run may retry.
        assert_eq!(
            demote_defer_after_partial(0, "đã bấm dừng khẩn cấp trong lúc chờ".to_string()),
            "đã bấm dừng khẩn cấp trong lúc chờ"
        );
        // One command already ran: the "defer:" becomes
        // `uncertain:`, so the run loop consumes the run instead of
        // releasing the intent for a retry that would send the
        // first command twice.
        let demoted = demote_defer_after_partial(1, "defer: Discord giới hạn".to_string());
        assert!(
            demoted.starts_with("uncertain:"),
            "demoted error must be consumed, not retried: {demoted}"
        );
        assert!(demoted.contains("1 lệnh"), "detail: {demoted}");
        assert!(demoted.contains("Discord giới hạn"), "detail: {demoted}");
        // Follow-up/pr02-review, T-PR2-05: an Emergency Stop on
        // the next command after earlier commands ran is
        // non-retryable too — same `uncertain:` consumption.
        let stopped =
            demote_defer_after_partial(1, "đã bấm dừng khẩn cấp trong lúc chờ".to_string());
        assert!(
            stopped.starts_with("uncertain:"),
            "emergency stop after a partial run must not retry: {stopped}"
        );
        assert!(stopped.contains("1 lệnh"), "detail: {stopped}");
        // A hard error after a partial run is consumed the same way.
        let failed = demote_defer_after_partial(2, "network error".to_string());
        assert!(
            failed.starts_with("uncertain:"),
            "hard error after a partial run must not retry: {failed}"
        );
        assert!(failed.contains("2 lệnh"), "detail: {failed}");
        assert!(failed.contains("network error"), "detail: {failed}");
        // Errors that already consume the run pass through unchanged.
        assert_eq!(
            demote_defer_after_partial(1, "skip: cap reached".to_string()),
            "skip: cap reached"
        );
        assert_eq!(
            demote_defer_after_partial(1, "uncertain: thất bại sau 3 lần thử: timeout".to_string()),
            "uncertain: thất bại sau 3 lần thử: timeout"
        );
    }

    #[test]
    fn command_node_nonce_is_distinct_per_node_and_stable_across_refires() {
        // Follow-up/pr02-review, T-PR2-01: two distinct commands in
        // one firing share a channel, so they must never share a
        // nonce (Discord dedup would collapse the second into the
        // first); a re-fire of the same run must reuse the same
        // per-node nonce for the same node.
        let base = "123456789012345678";
        let n0 = command_node_nonce(base, 0);
        let n1 = command_node_nonce(base, 1);
        let n2 = command_node_nonce(base, 2);
        assert_eq!(n0, base);
        assert_ne!(n0, n1);
        assert_ne!(n1, n2);
        assert_ne!(n0, n2);
        assert!(n1.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(command_node_nonce(base, 1), n1);
    }

    #[test]
    fn load_attachments_skips_missing_and_oversize_files() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("nicord-attach-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let small = dir.join("hello.txt");
        std::fs::write(&small, b"hi").unwrap();
        let big = dir.join("big.bin");
        {
            let mut f = std::fs::File::create(&big).unwrap();
            f.write_all(&vec![
                0u8;
                (crate::discord::MAX_ATTACHMENT_BYTES + 1) as usize
            ])
            .unwrap();
        }
        let missing = dir.join("nope.png");
        let (files, skipped) = load_attachments(&[
            small.to_string_lossy().into_owned(),
            big.to_string_lossy().into_owned(),
            missing.to_string_lossy().into_owned(),
            String::new(),
        ]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "hello.txt");
        assert_eq!(files[0].content_type, "text/plain");
        assert_eq!(files[0].bytes, b"hi");
        assert_eq!(skipped.len(), 2);
        assert!(
            skipped.iter().any(|s| s.starts_with("big.bin")),
            "{skipped:?}"
        );
        assert!(
            skipped.iter().any(|s| s.starts_with("nope.png")),
            "{skipped:?}"
        );
        // Full paths never appear in skip reasons.
        for s in &skipped {
            assert!(!s.contains(dir.to_str().unwrap()), "{s}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_attachments_clamps_to_ten_files() {
        let dir = std::env::temp_dir().join(format!("nicord-attach-clamp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut paths = Vec::new();
        for i in 0..12 {
            let p = dir.join(format!("f{i}.txt"));
            std::fs::write(&p, b"x").unwrap();
            paths.push(p.to_string_lossy().into_owned());
        }
        let (files, skipped) = load_attachments(&paths);
        assert_eq!(files.len(), 10);
        assert!(skipped.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Build a UTC instant (never via Local wall-clock: these tests must
    /// pass under any machine timezone).
    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    #[test]
    fn cap_resets_at_utc_midnight_not_local_midnight() {
        let last_day = NaiveDate::from_ymd_opt(2026, 11, 16).unwrap();
        // 23:30 UTC on 16 Nov is already 06:30 on 17 Nov in +07 — the
        // local day has rolled over, but the UTC day has not: no reset.
        assert!(!utc_day_rolled_over(last_day, utc(2026, 11, 16, 23, 30)));
        // 17:00 UTC on 16 Nov is exactly 00:00 on 17 Nov in +07 (local
        // midnight) — still the same UTC day: no reset.
        assert!(!utc_day_rolled_over(last_day, utc(2026, 11, 16, 17, 0)));
        // 00:30 UTC on 17 Nov: the UTC day rolled over — reset.
        assert!(utc_day_rolled_over(last_day, utc(2026, 11, 17, 0, 30)));
        // Same UTC day, midday: no reset.
        assert!(!utc_day_rolled_over(last_day, utc(2026, 11, 16, 12, 0)));
        // A new UTC day also resets after a local midnight in -05
        // (05:00 UTC is 00:00 in -05, still the same UTC day: no reset).
        assert!(!utc_day_rolled_over(last_day, utc(2026, 11, 16, 5, 0)));
    }

    #[test]
    fn one_distinct_channel_enforced() {
        let mut a = Scenario::new("a");
        a.enabled = true;
        a.channel_id = "111".to_string();
        let mut b = Scenario::new("b");
        b.enabled = true;
        b.channel_id = "222".to_string();
        assert!(channels_violation(&[a.clone(), b.clone()]).is_some());
        // Same channel is fine.
        b.channel_id = "111".to_string();
        assert!(channels_violation(&[a.clone(), b.clone()]).is_none());
        // Disabled scenarios don't count.
        b.enabled = false;
        b.channel_id = "222".to_string();
        assert!(channels_violation(&[a.clone(), b.clone()]).is_none());
        // Empty channel ids don't count.
        let c = Scenario::new("c");
        assert!(channels_violation(&[a, c]).is_none());
    }

    #[test]
    fn loop_claim_is_exclusive_until_released() {
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        assert!(engine.try_claim_loop());
        assert!(!engine.try_claim_loop());
        assert!(engine.is_loop_active());
        engine.release_loop();
        assert!(!engine.is_loop_active());
        assert!(engine.try_claim_loop());
        engine.release_loop();
    }

    #[test]
    fn persist_error_is_remembered_until_a_save_succeeds() {
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        assert!(engine.last_persist_error().is_none());
        engine.record_persist_error("test save", "disk full (simulated)");
        let err = engine.last_persist_error().unwrap();
        assert!(err.contains("test save"), "{err}");
        assert!(err.contains("disk full"), "{err}");
        // A successful run-state save clears it.
        let scenario = Scenario::new("t");
        engine.save_run_state(&scenario, "test save");
        assert!(engine.last_persist_error().is_none());
    }

    #[test]
    fn db_lock_error_detection_matches_sqlite_lock_messages() {
        assert!(Engine::is_db_lock_error("database is locked"));
        assert!(Engine::is_db_lock_error("database is busy"));
        assert!(Engine::is_db_lock_error("database table is locked"));
        assert!(Engine::is_db_lock_error("Error code 5: database is locked"));
        assert!(!Engine::is_db_lock_error("disk I/O error"));
        assert!(!Engine::is_db_lock_error("no such table: meta"));
        assert!(!Engine::is_db_lock_error(""));
    }

    #[test]
    fn db_lock_retry_retries_once_then_succeeds() {
        // B1-D11: a transient lock must not lose the write — the
        // second attempt succeeds.
        let mut calls = 0;
        let r = Engine::retry_once_on_db_lock(|| {
            calls += 1;
            if calls == 1 {
                Err::<(), String>("database is locked".to_string())
            } else {
                Ok(())
            }
        });
        assert!(r.is_ok());
        assert_eq!(calls, 2);
    }

    #[test]
    fn db_lock_retry_gives_up_after_the_second_lock_failure() {
        let mut calls = 0;
        let r = Engine::retry_once_on_db_lock(|| {
            calls += 1;
            Err::<(), String>("database is locked".to_string())
        });
        assert!(r.is_err());
        assert_eq!(calls, 2, "exactly one retry, then give up");
    }

    #[test]
    fn db_lock_retry_does_not_retry_other_errors() {
        let mut calls = 0;
        let r = Engine::retry_once_on_db_lock(|| {
            calls += 1;
            Err::<(), String>("disk I/O error".to_string())
        });
        assert!(r.is_err());
        assert_eq!(calls, 1, "a non-lock error is not retried");
    }

    #[test]
    fn persist_destination_failure_persists_the_pause() {
        // B1-D11: the happy path — the pause lands in the DB so a
        // restart keeps the destination paused.
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store.clone(), AntiBanConfig::default(), 300, 5);
        let mut dest = crate::destination::Destination::new("D1");
        store.save_destination(&dest).unwrap();
        assert!(engine.persist_destination_failure(&dest.id, FailureState::Paused404, "gone",));
        dest = store.load_destination(&dest.id).unwrap().unwrap();
        assert_eq!(dest.failure_state, FailureState::Paused404);
        assert_eq!(dest.last_error, "gone");
        assert!(dest.paused_at.is_some());
        assert!(engine.last_persist_error().is_none());
    }

    #[test]
    fn persist_destination_failure_success_clears_old_persist_error() {
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store.clone(), AntiBanConfig::default(), 300, 5);
        let dest = crate::destination::Destination::new("D1");
        store.save_destination(&dest).unwrap();
        engine.record_persist_error("test save", "disk full (simulated)");
        assert!(engine.last_persist_error().is_some());
        assert!(engine.persist_destination_failure(&dest.id, FailureState::Paused404, "gone",));
        assert!(engine.last_persist_error().is_none());
    }

    #[test]
    fn persist_destination_failure_missing_destination_is_a_noop() {
        // set_destination_failure is a no-op for an unknown id, so
        // no persist error is recorded for it.
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        assert!(engine.persist_destination_failure("no-such-id", FailureState::Paused401, "x",));
        assert!(engine.last_persist_error().is_none());
    }

    #[test]
    fn error_pause_remaining_tracks_the_pause() {
        // F-GUI-4: fresh engine = no pause; after set, the
        // remaining time is ~the full pause (a few ms of test
        // overhead at most); it expires by time comparison.
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        assert!(engine.error_pause_remaining().is_none());
        engine.set_error_pause(600);
        let remaining = engine.error_pause_remaining().unwrap();
        assert!(remaining.as_secs() <= 600);
        assert!(remaining.as_secs() >= 590);
    }

    #[test]
    fn global_pause_is_clamped_to_one_hour() {
        // B1-D04: a huge Retry-After must not pause the engine
        // for longer than one hour.
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        assert!(engine.global_pause_remaining().is_none());
        engine.set_global_pause(7200);
        let remaining = engine.global_pause_remaining().unwrap();
        assert!(remaining <= Duration::from_secs(3600));
        assert!(remaining.as_secs() >= 3590);
    }

    #[test]
    fn global_pause_keeps_later_deadline() {
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        // 429 dài đến trước, 429 ngắn đến sau: pause không bị rút ngắn.
        engine.set_global_pause(300);
        engine.set_global_pause(5);
        let remaining = engine.global_pause_remaining().unwrap();
        assert!(remaining.as_secs() >= 290);
        // Chiều ngược lại, trên engine mới: 429 ngắn đến trước,
        // 429 dài đến sau kéo dài pause. (A56-PR14-07: nửa sau cũ
        // dùng lại deadline 300s từ nửa đầu nên luôn xanh dù
        // setter có lỗi bỏ qua deadline muộn hơn.)
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        engine.set_global_pause(5);
        engine.set_global_pause(300);
        let remaining = engine.global_pause_remaining().unwrap();
        assert!(remaining.as_secs() >= 290);
    }

    #[test]
    fn global_pause_zero_is_clamped_to_one_second() {
        // B1-D04: retry_after=0 still pauses briefly (.max(1)),
        // never zero or negative.
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        engine.set_global_pause(0);
        let remaining = engine.global_pause_remaining().unwrap();
        assert!(remaining.as_secs() <= 1);
        assert!(engine.is_globally_paused());
    }

    /// A49-PR14-01: `refresh_identity` must not spend a request
    /// while a global 429 pause is in effect.
    #[tokio::test]
    async fn refresh_identity_skipped_during_global_pause() {
        // Mock answers 200 for get_me, then an empty guild list.
        const ME: &str = r#"{"id":"1","username":"mockuser","global_name":"Mock User"}"#;
        let mock = MockHttpServer::new(vec![
            MockResponse::json(200, ME),
            MockResponse::json(200, "[]"),
        ]);
        let MessageSender::User(client) = user_sender(&mock) else {
            panic!("user_sender must return a User client");
        };
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        engine.set_global_pause(60);
        engine.refresh_identity(&client).await;
        assert_eq!(mock.request_count(), 0, "no request during global pause");
        assert_eq!(
            engine.identity().await,
            ("you".to_string(), "server".to_string())
        );

        // Negative check: same setup but no pause — refresh must
        // actually call get_me.
        let mock2 = MockHttpServer::new(vec![
            MockResponse::json(200, ME),
            MockResponse::json(200, "[]"),
        ]);
        let MessageSender::User(client2) = user_sender(&mock2) else {
            panic!("user_sender must return a User client");
        };
        let store2 = Arc::new(Store::open_memory().unwrap());
        let engine2 = Engine::new(store2, AntiBanConfig::default(), 300, 5);
        engine2.refresh_identity(&client2).await;
        assert!(
            mock2.request_count() >= 1,
            "without pause refresh_identity must call get_me"
        );
        assert_eq!(engine2.identity().await.0, "Mock User");
    }

    // --- A56-PR14-04: a global 429 from an identity lookup must
    // open the global pause, like the slash lookups already do —
    // otherwise later requests keep firing while Discord is
    // globally rate-limiting. ---

    #[tokio::test]
    async fn refresh_identity_global_429_from_get_me_sets_pause() {
        let mock = MockHttpServer::new(vec![MockResponse::json(429, GLOBAL_429)]);
        let MessageSender::User(client) = user_sender(&mock) else {
            panic!("user_sender must return a User client");
        };
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        engine.refresh_identity(&client).await;
        assert_eq!(mock.request_count(), 1, "get_me runs once");
        assert!(
            engine.is_globally_paused(),
            "a global 429 from get_me must open the global pause"
        );
        assert_eq!(
            engine.identity().await,
            ("you".to_string(), "server".to_string()),
            "identity still falls back after the 429"
        );
    }

    #[tokio::test]
    async fn refresh_identity_global_429_from_list_guilds_sets_pause() {
        const ME: &str = r#"{"id":"1","username":"mockuser","global_name":"Mock User"}"#;
        let mock = MockHttpServer::new(vec![
            MockResponse::json(200, ME),
            MockResponse::json(429, GLOBAL_429),
        ]);
        let MessageSender::User(client) = user_sender(&mock) else {
            panic!("user_sender must return a User client");
        };
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        engine.refresh_identity(&client).await;
        assert_eq!(mock.request_count(), 2, "get_me and list_guilds both run");
        assert!(
            engine.is_globally_paused(),
            "a global 429 from list_guilds must open the global pause"
        );
        assert_eq!(engine.identity().await.0, "Mock User");
        assert_eq!(
            engine.identity().await.1,
            "server",
            "server name falls back after the 429"
        );
    }

    #[tokio::test]
    async fn refresh_identity_nonglobal_429_sets_no_pause() {
        let mock = MockHttpServer::new(vec![MockResponse::json(
            429,
            r#"{"retry_after":5,"global":false}"#,
        )]);
        let MessageSender::User(client) = user_sender(&mock) else {
            panic!("user_sender must return a User client");
        };
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        engine.refresh_identity(&client).await;
        assert!(
            !engine.is_globally_paused(),
            "a non-global 429 from identity must not pause everything"
        );
        assert_eq!(
            engine.identity().await,
            ("you".to_string(), "server".to_string())
        );
    }

    // --- A56-PR14-06: a `defer:` error must report the pause
    // that is actually in effect, not the raw `retry_after` —
    // `set_global_pause` clamps to 1–3600s and keeps a later
    // deadline already in effect. ---

    #[tokio::test]
    async fn defer_reports_one_second_for_subsecond_retry_after() {
        // retry_after 0.5s and 0s both pause for 1s (the setter
        // clamps to at least 1s), so the defer must say 1s.
        for body in [
            r#"{"retry_after":0.5,"global":true}"#,
            r#"{"retry_after":0,"global":true}"#,
        ] {
            let mock = MockHttpServer::new(vec![MockResponse::json(429, body)]);
            let store = Arc::new(Store::open_memory().unwrap());
            let engine = Engine::new(store, fast_antiban(), 300, 5);
            let sender = user_sender(&mock);
            let scenario = user_scenario();
            let mut rng = StdRng::from_os_rng();
            let result = engine
                .send_message_with_retry(
                    &scenario,
                    &sender,
                    None,
                    "hello",
                    &[],
                    &fast_antiban(),
                    &mut rng,
                    "nonce-1",
                )
                .await;
            let err = result.unwrap_err();
            assert!(
                err.contains("thử lại sau 1s"),
                "sub-second retry_after must defer for 1s, got: {err}"
            );
            assert!(
                err.contains("toàn cục=true"),
                "error must say global: {err}"
            );
        }
    }

    #[tokio::test]
    async fn defer_reports_clamped_pause_for_huge_retry_after() {
        let mock = MockHttpServer::new(vec![MockResponse::json(
            429,
            r#"{"retry_after":7200,"global":true}"#,
        )]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let mut rng = StdRng::from_os_rng();
        let result = engine
            .send_message_with_retry(
                &scenario,
                &sender,
                None,
                "hello",
                &[],
                &fast_antiban(),
                &mut rng,
                "nonce-1",
            )
            .await;
        let err = result.unwrap_err();
        assert!(
            err.contains("thử lại sau 3600s"),
            "a 7200s retry_after pauses at most 3600s, got: {err}"
        );
        let remaining = engine.global_pause_remaining().unwrap();
        assert!(remaining.as_secs() <= 3600);
        assert!(remaining.as_secs() >= 3590);
    }

    #[tokio::test]
    async fn defer_reports_longer_pause_already_in_effect() {
        // The 100ms response delay gives the in-flight setter a
        // wide window: it records the 300s pause as soon as this
        // send's request lands, long before the 429 is processed.
        let mock = MockHttpServer::new_with_delay(
            vec![MockResponse::json(
                429,
                r#"{"retry_after":5,"global":true}"#,
            )],
            Duration::from_millis(100),
        );
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let mut rng = StdRng::from_os_rng();
        // A parallel send records a global 429 (300s pause) as
        // soon as this send's request lands — before the 5s
        // retry_after is processed, so the setter must keep the
        // 300s deadline and the defer must say ~300s, not 5s.
        let set_pause_in_flight = async {
            loop {
                if mock.request_count() >= 1 {
                    engine.set_global_pause(300);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let antiban = fast_antiban();
        let (result, _) = tokio::join!(
            engine.send_message_with_retry(
                &scenario,
                &sender,
                None,
                "hello",
                &[],
                &antiban,
                &mut rng,
                "nonce-1",
            ),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(
            err.contains("thử lại sau 300s"),
            "a 5s retry_after during a 300s pause must defer for ~300s, got: {err}"
        );
    }

    #[test]
    fn loop_guard_releases_on_panic() {
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Arc::new(Engine::new(store, AntiBanConfig::default(), 300, 5));
        assert!(engine.try_claim_loop());
        engine.running.store(true, Ordering::SeqCst);
        let engine2 = engine.clone();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = LoopGuard { engine: engine2 };
            panic!("simulated loop panic");
        }));
        assert!(caught.is_err());
        assert!(!engine.is_loop_active());
        assert!(!engine.running.load(Ordering::SeqCst));
        // The engine can be started again after the panic.
        assert!(engine.try_claim_loop());
        engine.release_loop();
    }

    #[test]
    fn cooldown_and_error_tracking() {
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 3);
        assert!(!engine.is_globally_paused());
        engine.set_global_pause(60);
        assert!(engine.is_globally_paused());
        assert!(engine.cooldown_remaining("d1").is_none());
        engine.set_cooldown("d1", 30);
        assert!(engine.cooldown_remaining("d1").is_some());
        assert!(engine.cooldown_remaining("d2").is_none());
        assert!(!engine.record_dest_error("d1"));
        assert!(!engine.record_dest_error("d1"));
        assert!(engine.record_dest_error("d1"));
        engine.reset_dest_errors("d1");
        assert!(!engine.record_dest_error("d1"));
    }

    #[tokio::test]
    async fn fetch_api_vars_skips_disabled_nodes() {
        // Bật/Tắt từng bước: a disabled data-fetch step never
        // fetches — even with an invalid config that would fail
        // validation if it ran. No network is touched either way:
        // the enabled control fails at structural validation,
        // before any fetch.
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 3);
        let mut scenario = Scenario::new("t");
        let mut node = Node::new(NodeKind::UtilityCallApi);
        node.config = serde_json::json!({
            "variable": "weather",
            "field_path": "temp",
        });
        node.enabled = false;
        scenario.nodes.push(node);
        let vars = engine.fetch_api_vars(&scenario, None).await.unwrap();
        assert!(vars.is_empty());
        // The same node, enabled, fails closed before fetching.
        scenario.nodes[2].enabled = true;
        assert!(engine.fetch_api_vars(&scenario, None).await.is_err());
    }

    // --- PR-08 (B1-D04): global 429 in user mode defers instead of
    // sleeping 3600s. Helpers below mirror tests/common/mock_http.rs
    // and tests/common/mock_gateway.rs, which unit tests in src/
    // cannot import (integration-test helpers only). ---

    /// Anti-ban config that never waits, so the only wait in these
    /// tests is the 429 path under test (same values as
    /// tests/common/fixture::fast_antiban).
    fn fast_antiban() -> AntiBanConfig {
        AntiBanConfig {
            min_interval_secs: 0,
            hard_floor_secs: 0,
            jitter_min_secs: 0,
            jitter_max_secs: 0,
            sleep_start_hour: 0,
            sleep_end_hour: 0,
            auto_typing: false,
            auto_delete: false,
            auto_break: false,
            ..AntiBanConfig::default()
        }
    }

    /// One scripted HTTP response for the mock Discord REST server.
    struct MockResponse {
        status: u16,
        body: &'static str,
    }

    impl MockResponse {
        fn json(status: u16, body: &'static str) -> Self {
            Self { status, body }
        }
    }

    /// Minimal scripted mock HTTP server on loopback: serves the
    /// scripted responses in order, repeating the last one. Only
    /// ever listens on 127.0.0.1 — no real network is touched.
    struct MockHttpServer {
        addr: std::net::SocketAddr,
        requests: Arc<std::sync::Mutex<usize>>,
    }

    impl MockHttpServer {
        fn new(script: Vec<MockResponse>) -> Self {
            Self::new_with_delay(script, Duration::ZERO)
        }

        /// Like `new`, but the server waits `delay` after reading
        /// each request (and counting it) before writing the
        /// response. Tests that set a global pause "in flight"
        /// use this so the pause is always recorded before the
        /// response is processed — without the delay the
        /// in-flight setter races the sub-millisecond round trip
        /// and flakes under parallel load (A56-PR14-06).
        fn new_with_delay(script: Vec<MockResponse>, delay: Duration) -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0")
                .expect("mock HTTP server must bind loopback");
            let addr = listener
                .local_addr()
                .expect("mock server must have an address");
            let requests: Arc<std::sync::Mutex<usize>> = Arc::new(std::sync::Mutex::new(0));
            let counted = Arc::clone(&requests);
            let script = Arc::new(std::sync::Mutex::new(script));
            std::thread::spawn(move || {
                let mut next = 0usize;
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    // Read the request (headers + Content-Length body).
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut content_length = 0usize;
                    let header_end = loop {
                        match stream.read(&mut chunk) {
                            Ok(0) => break None,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    let head =
                                        String::from_utf8_lossy(&buf[..pos + 4]).into_owned();
                                    for line in head.lines() {
                                        if let Some((k, v)) = line.split_once(':') {
                                            if k.trim().eq_ignore_ascii_case("content-length") {
                                                content_length = v.trim().parse().unwrap_or(0);
                                            }
                                        }
                                    }
                                    break Some(pos + 4);
                                }
                                if buf.len() > 64 * 1024 {
                                    break None;
                                }
                            }
                            Err(_) => break None,
                        }
                    };
                    let Some(header_end) = header_end else {
                        continue;
                    };
                    let mut body = buf[header_end..].to_vec();
                    while body.len() < content_length {
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => body.extend_from_slice(&chunk[..n]),
                            Err(_) => break,
                        }
                    }
                    *counted.lock().expect("mock request count poisoned") += 1;
                    let resp = {
                        let script = script.lock().expect("mock script poisoned");
                        if script.is_empty() {
                            MockResponse::json(404, "")
                        } else {
                            let r = &script[next.min(script.len() - 1)];
                            MockResponse {
                                status: r.status,
                                body: r.body,
                            }
                        }
                    };
                    next += 1;
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                    let reason = match resp.status {
                        200 => "OK",
                        429 => "Too Many Requests",
                        _ => "Status",
                    };
                    let bytes = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.status,
                        reason,
                        resp.body.len(),
                        resp.body
                    );
                    let _ = stream.write_all(bytes.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self { addr, requests }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn request_count(&self) -> usize {
            *self.requests.lock().expect("mock request count poisoned")
        }
    }

    /// Minimal mock Discord gateway (WebSocket) on loopback: HELLO →
    /// (client IDENTIFY) → READY with a fixed session id, mirroring
    /// tests/common/mock_gateway.rs. Started inside a tokio runtime.
    struct MockGateway {
        addr: std::net::SocketAddr,
    }

    impl MockGateway {
        async fn start() -> Self {
            use futures_util::{SinkExt, StreamExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("mock gateway must bind loopback");
            let addr = listener
                .local_addr()
                .expect("mock gateway must have an address");
            tokio::spawn(async move {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let hello = serde_json::json!({
                    "op": 10,
                    "d": { "heartbeat_interval": 45000 },
                })
                .to_string();
                if ws
                    .send(tokio_tungstenite::tungstenite::protocol::Message::Text(
                        hello.into(),
                    ))
                    .await
                    .is_err()
                {
                    return;
                }
                let mut sent_ready = false;
                while let Some(msg) = ws.next().await {
                    let Ok(tokio_tungstenite::tungstenite::protocol::Message::Text(text)) = msg
                    else {
                        break;
                    };
                    let is_identify = serde_json::from_str::<serde_json::Value>(&text)
                        .map(|v| v.get("op").and_then(|op| op.as_u64()) == Some(2))
                        .unwrap_or(false);
                    if is_identify && !sent_ready {
                        sent_ready = true;
                        let ready = serde_json::json!({
                            "op": 0,
                            "t": "READY",
                            "s": 1,
                            "d": {
                                "session_id": "mock-session-id",
                                "resume_gateway_url": "wss://gateway.discord.gg",
                            },
                        })
                        .to_string();
                        if ws
                            .send(tokio_tungstenite::tungstenite::protocol::Message::Text(
                                ready.into(),
                            ))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            });
            Self { addr }
        }

        fn ws_url(&self) -> String {
            // False positive của scanner bảo mật (Sourcery/OpenGrep
            // `javascript.lang.security.detect-insecure-websocket`):
            // mock gateway này chỉ bind 127.0.0.1 (loopback) trong
            // test, không có kết nối mạng thật nào dùng scheme `ws` —
            // gateway thật dùng wss://gateway.discord.gg (xem
            // src/gateway.rs). Giữ nguyên URL vì client test phải
            // nói đúng scheme mà mock gateway đang serve.
            // nosemgrep: javascript.lang.security.detect-insecure-websocket
            format!("ws://{}/?v=10&encoding=json", self.addr)
        }
    }

    /// A global 429 body: retry in 5s, global scope.
    const GLOBAL_429: &str = r#"{"retry_after":5,"global":true}"#;

    fn user_scenario() -> Scenario {
        let mut scenario = Scenario::new("t");
        scenario.channel_id = "123456789012345678".to_string();
        scenario
    }

    fn user_sender(mock: &MockHttpServer) -> MessageSender {
        let client = DiscordClient::new_with_base_url("test-token", &mock.base_url())
            .expect("mock client must build");
        MessageSender::User(client)
    }

    /// Shared assertions for the B1-D04 behaviour: the call returns
    /// at once with a `defer:` error, the global pause is set, and
    /// no retry loop slept (exactly `expected_requests` requests
    /// reached the mock: 1 for send/edit, 2 for slash because the
    /// guild lookup precedes the interaction).
    fn assert_global_429_deferred(
        result: Result<(String, Option<SendLogEntry>), String>,
        engine: &Engine,
        mock: &MockHttpServer,
        elapsed: Duration,
        expected_requests: usize,
    ) {
        assert!(
            elapsed < Duration::from_secs(2),
            "global 429 must return at once, took {elapsed:?}"
        );
        assert!(
            engine.is_globally_paused(),
            "global 429 must set the global pause"
        );
        let err = result.unwrap_err();
        assert!(err.starts_with("defer: "), "error must defer: {err}");
        assert!(err.contains("5s"), "error must carry retry_after: {err}");
        assert!(
            err.contains("toàn cục=true"),
            "error must say global: {err}"
        );
        assert_eq!(
            mock.request_count(),
            expected_requests,
            "no retry after the defer"
        );
    }

    #[tokio::test]
    async fn user_mode_global_429_send_defers_instead_of_sleeping() {
        let mock = MockHttpServer::new(vec![MockResponse::json(429, GLOBAL_429)]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let mut rng = StdRng::from_os_rng();
        let start = Instant::now();
        let result = engine
            .send_message_with_retry(
                &scenario,
                &sender,
                None,
                "hello",
                &[],
                &fast_antiban(),
                &mut rng,
                "nonce-1",
            )
            .await;
        assert_global_429_deferred(result, &engine, &mock, start.elapsed(), 1);
    }

    #[tokio::test]
    async fn user_mode_global_429_edit_defers_instead_of_sleeping() {
        let mock = MockHttpServer::new(vec![MockResponse::json(429, GLOBAL_429)]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let mut rng = StdRng::from_os_rng();
        let start = Instant::now();
        let result = engine
            .edit_message_with_retry(
                &scenario,
                &sender,
                None,
                "123456789012345678",
                "hello",
                &[],
                &fast_antiban(),
                &mut rng,
            )
            .await;
        // edit_message_with_retry returns (Option<message_id>, log
        // entry); normalize to the shared (String, log) shape.
        let result = result.map(|(id, entry)| (id.unwrap_or_default(), entry));
        assert_global_429_deferred(result, &engine, &mock, start.elapsed(), 1);
    }

    #[tokio::test]
    async fn slash_global_429_defers_instead_of_sleeping() {
        let gateway = MockGateway::start().await;
        let mock = MockHttpServer::new(vec![
            // get_channel (guild lookup) succeeds …
            MockResponse::json(
                200,
                r#"{"id":"123456789012345678","name":"general","type":0,"guild_id":null}"#,
            ),
            // … then the interaction itself hits the global 429.
            MockResponse::json(429, GLOBAL_429),
        ]);
        let store = Arc::new(Store::open_memory().unwrap());
        let mut engine = Engine::new(store, fast_antiban(), 300, 5);
        // Point the engine's gateway at the mock (test-only
        // injection: Gateway::new_with_url, same pattern as the
        // integration tests).
        engine.gateway = Arc::new(Gateway::new_with_url(&gateway.ws_url()));
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let cfg = CommandConfig {
            kind: "slash".to_string(),
            name: "daily".to_string(),
            application_id: "111111111111111111".to_string(),
            command_id: "222222222222222222".to_string(),
            ..CommandConfig::default()
        };
        let start = Instant::now();
        let result = engine
            .send_slash(&scenario, &cfg, &sender, &fast_antiban())
            .await;
        assert_global_429_deferred(result, &engine, &mock, start.elapsed(), 2);
    }

    // --- A49-PR14-02: recheck the global pause immediately before
    // dispatch, so a send already in flight when a 429 lands does
    // not fire into the pause. The pause is set BEFORE calling the
    // retry fns directly (bypassing the send_once gate — the
    // in-flight case). ---

    #[tokio::test]
    async fn send_message_rechecks_pause_before_dispatch() {
        let mock = MockHttpServer::new(vec![MockResponse::json(
            200,
            r#"{"id":"123456789012345678"}"#,
        )]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        engine.set_global_pause(300);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let mut rng = StdRng::from_os_rng();
        let result = engine
            .send_message_with_retry(
                &scenario,
                &sender,
                None,
                "hello",
                &[],
                &fast_antiban(),
                &mut rng,
                "nonce-1",
            )
            .await;
        let err = result.unwrap_err();
        assert!(err.starts_with("defer: "), "error must defer: {err}");
        assert_eq!(mock.request_count(), 0, "no dispatch while globally paused");
    }

    #[tokio::test]
    async fn edit_message_rechecks_pause_before_dispatch() {
        let mock = MockHttpServer::new(vec![MockResponse::json(
            200,
            r#"{"id":"123456789012345678"}"#,
        )]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        engine.set_global_pause(300);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let mut rng = StdRng::from_os_rng();
        let result = engine
            .edit_message_with_retry(
                &scenario,
                &sender,
                None,
                "123456789012345678",
                "hello",
                &[],
                &fast_antiban(),
                &mut rng,
            )
            .await;
        let err = result.unwrap_err();
        assert!(err.starts_with("defer: "), "error must defer: {err}");
        assert_eq!(mock.request_count(), 0, "no dispatch while globally paused");
    }

    #[tokio::test]
    async fn send_slash_rechecks_pause_before_invoke() {
        let gateway = MockGateway::start().await;
        let mock = MockHttpServer::new(vec![
            // get_channel (guild lookup) succeeds …
            MockResponse::json(
                200,
                r#"{"id":"123456789012345678","name":"general","type":0,"guild_id":null}"#,
            ),
            // … the interaction itself would succeed, but the
            // recheck before invoke must defer instead.
            MockResponse::json(200, r#"{}"#),
        ]);
        let store = Arc::new(Store::open_memory().unwrap());
        let mut engine = Engine::new(store, fast_antiban(), 300, 5);
        // Point the engine's gateway at the mock (test-only
        // injection: Gateway::new_with_url, same pattern as the
        // integration tests).
        engine.gateway = Arc::new(Gateway::new_with_url(&gateway.ws_url()));
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let cfg = CommandConfig {
            kind: "slash".to_string(),
            name: "daily".to_string(),
            application_id: "111111111111111111".to_string(),
            command_id: "222222222222222222".to_string(),
            ..CommandConfig::default()
        };
        // A49-PR14-03 changed the setup this test needs: the top
        // gate in send_slash now defers before the lookup when the
        // pause is already set, so setting it up front would never
        // reach the recheck. Set it in flight instead — as soon as
        // the lookup lands (request 1), before the gateway session
        // is ready and the invoke fires. The ordering is
        // deterministic: the gate already passed (pause was unset),
        // and the gateway handshake takes several round trips after
        // the lookup, so the pause is always set first.
        let set_pause_in_flight = async {
            loop {
                if mock.request_count() >= 1 {
                    engine.set_global_pause(300);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let antiban = fast_antiban();
        let (result, _) = tokio::join!(
            engine.send_slash(&scenario, &cfg, &sender, &antiban),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(err.starts_with("defer: "), "error must defer: {err}");
        // Only the guild lookup ran (1 request): the invoke never
        // fired. (The sibling 429 test counts 2 because the invoke
        // itself is the second request; here it is deferred.)
        assert_eq!(mock.request_count(), 1, "lookup runs, invoke deferred");
    }

    // --- A49-PR14-03/04/07: `send_slash` defends itself — a gate
    // at the top (before the UtilityWait delay), and a global 429
    // from either lookup (get_channel / search_application_commands)
    // sets the pause and defers at once instead of failing with a
    // plain error string. ---

    #[tokio::test]
    async fn send_slash_gate_defers_before_wait() {
        let mock = MockHttpServer::new(vec![MockResponse::json(
            200,
            r#"{"id":"123456789012345678"}"#,
        )]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        engine.set_global_pause(300);
        let sender = user_sender(&mock);
        let mut scenario = user_scenario();
        let mut wait = Node::new(NodeKind::UtilityWait);
        wait.config = serde_json::json!({ "seconds": 30 });
        scenario.nodes = vec![wait];
        assert_eq!(scenario.wait_seconds(), 30);
        let cfg = CommandConfig {
            kind: "slash".to_string(),
            name: "daily".to_string(),
            application_id: "111111111111111111".to_string(),
            command_id: "222222222222222222".to_string(),
            ..CommandConfig::default()
        };
        let start = Instant::now();
        let result = engine
            .send_slash(&scenario, &cfg, &sender, &fast_antiban())
            .await;
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "gate must return at once, took {:?}",
            start.elapsed()
        );
        let err = result.unwrap_err();
        assert!(err.starts_with("defer: "), "error must defer: {err}");
        assert_eq!(mock.request_count(), 0, "no request before the wait");
    }

    #[tokio::test]
    async fn slash_lookup_channel_global_429_defers() {
        let mock = MockHttpServer::new(vec![MockResponse::json(429, GLOBAL_429)]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let cfg = CommandConfig {
            kind: "slash".to_string(),
            name: "daily".to_string(),
            application_id: "111111111111111111".to_string(),
            command_id: "222222222222222222".to_string(),
            ..CommandConfig::default()
        };
        let start = Instant::now();
        let result = engine
            .send_slash(&scenario, &cfg, &sender, &fast_antiban())
            .await;
        assert_global_429_deferred(result, &engine, &mock, start.elapsed(), 1);
    }

    #[tokio::test]
    async fn slash_lookup_search_global_429_defers() {
        let mock = MockHttpServer::new(vec![
            // get_channel (guild lookup) succeeds …
            MockResponse::json(
                200,
                r#"{"id":"123456789012345678","name":"general","type":0,"guild_id":null}"#,
            ),
            // … then the application-command search hits the global 429.
            MockResponse::json(429, GLOBAL_429),
        ]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        // No command_id: forces the search_application_commands branch.
        let cfg = CommandConfig {
            kind: "slash".to_string(),
            name: "daily".to_string(),
            application_id: "111111111111111111".to_string(),
            command_id: String::new(),
            ..CommandConfig::default()
        };
        let start = Instant::now();
        let result = engine
            .send_slash(&scenario, &cfg, &sender, &fast_antiban())
            .await;
        assert_global_429_deferred(result, &engine, &mock, start.elapsed(), 2);
    }

    // --- A52-PR14-01: a global-pause recheck after an ambiguous
    // attempt must return `uncertain:`, not `defer:` — the first
    // attempt may already have been accepted, so releasing the
    // intent for a retry would send the message (or slash command)
    // twice. A non-global 429 after an ambiguous attempt is still
    // a definite rejection, so the old wait-and-retry behaviour
    // stays. ---

    #[tokio::test]
    async fn send_message_pause_after_ambiguous_attempt_returns_uncertain() {
        let mock = MockHttpServer::new(vec![
            // Attempt 1: 500 — ambiguous (DiscordError::Other).
            MockResponse::json(500, r#"{"message":"Internal Server Error"}"#),
            // Attempt 2 must never dispatch (the recheck returns
            // before it); this only guards the script order.
            MockResponse::json(200, r#"{"id":"123456789012345678"}"#),
        ]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let mut rng = StdRng::from_os_rng();
        // A parallel send records a global 429 while attempt 1
        // backs off (4s): as soon as the first request lands.
        let set_pause_in_flight = async {
            loop {
                if mock.request_count() >= 1 {
                    engine.set_global_pause(300);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let antiban = fast_antiban();
        let (result, _) = tokio::join!(
            engine.send_message_with_retry(
                &scenario,
                &sender,
                None,
                "hello",
                &[],
                &antiban,
                &mut rng,
                "nonce-1",
            ),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(
            err.starts_with("uncertain: "),
            "ambiguous attempt + pause must be uncertain, not defer: {err}"
        );
        assert_eq!(
            mock.request_count(),
            1,
            "no second dispatch after an ambiguous attempt"
        );
    }

    #[tokio::test]
    async fn send_slash_pause_after_ambiguous_attempt_returns_uncertain() {
        let gateway = MockGateway::start().await;
        let mock = MockHttpServer::new(vec![
            // get_channel (guild lookup) succeeds …
            MockResponse::json(
                200,
                r#"{"id":"123456789012345678","name":"general","type":0,"guild_id":null}"#,
            ),
            // … then the invoke itself hits a 500 — ambiguous.
            MockResponse::json(500, r#"{"message":"Internal Server Error"}"#),
            // Attempt 2 must never invoke; this only guards the
            // script order.
            MockResponse::json(200, r#"{}"#),
        ]);
        let store = Arc::new(Store::open_memory().unwrap());
        let mut engine = Engine::new(store, fast_antiban(), 300, 5);
        engine.gateway = Arc::new(Gateway::new_with_url(&gateway.ws_url()));
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let cfg = CommandConfig {
            kind: "slash".to_string(),
            name: "daily".to_string(),
            application_id: "111111111111111111".to_string(),
            command_id: "222222222222222222".to_string(),
            ..CommandConfig::default()
        };
        // A parallel send records a global 429 while the invoke
        // backs off (4s): as soon as the invoke request lands.
        let set_pause_in_flight = async {
            loop {
                if mock.request_count() >= 2 {
                    engine.set_global_pause(300);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let antiban = fast_antiban();
        let (result, _) = tokio::join!(
            engine.send_slash(&scenario, &cfg, &sender, &antiban),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(
            err.starts_with("uncertain: "),
            "ambiguous invoke + pause must be uncertain, not defer: {err}"
        );
        assert_eq!(
            mock.request_count(),
            2,
            "lookup runs, invoke runs once, no second invoke"
        );
    }

    #[tokio::test]
    async fn send_message_nonglobal_429_after_ambiguous_attempt_still_retries() {
        let mock = MockHttpServer::new(vec![
            // Attempt 1: 500 — ambiguous.
            MockResponse::json(500, r#"{"message":"Internal Server Error"}"#),
            // Attempt 2: non-global 429 — a definite rejection, so
            // the retry waits retry_after and tries again …
            MockResponse::json(429, r#"{"retry_after":1,"global":false}"#),
            // … and attempt 3 succeeds.
            MockResponse::json(200, r#"{"id":"123456789012345678"}"#),
        ]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let mut rng = StdRng::from_os_rng();
        let result = engine
            .send_message_with_retry(
                &scenario,
                &sender,
                None,
                "hello",
                &[],
                &fast_antiban(),
                &mut rng,
                "nonce-1",
            )
            .await;
        let (id, _) = result.expect("non-global 429 after Other must still retry to success");
        assert_eq!(id, "123456789012345678");
        assert_eq!(mock.request_count(), 3, "all three attempts must run");
    }

    // --- A56-PR14-01: a 429 must NOT clear the ambiguity of an
    // earlier `Other` attempt — a 429 only rejects the current
    // attempt, it cannot un-accept an earlier one. A pause
    // recorded while waiting out the 429 must turn `uncertain:`
    // at the next recheck, not `defer:`. ---

    #[tokio::test]
    async fn send_message_pause_after_nonglobal_429_after_ambiguous_attempt_returns_uncertain() {
        let mock = MockHttpServer::new(vec![
            // Attempt 1: 500 — ambiguous.
            MockResponse::json(500, r#"{"message":"Internal Server Error"}"#),
            // Attempt 2: non-global 429 — rejects only this
            // attempt; the earlier ambiguity survives it.
            MockResponse::json(429, r#"{"retry_after":1,"global":false}"#),
            // Attempt 3 must never dispatch; this only guards the
            // script order.
            MockResponse::json(200, r#"{"id":"123456789012345678"}"#),
        ]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let mut rng = StdRng::from_os_rng();
        // A parallel send records a global 429 while attempt 2
        // waits out its retry_after (1s): as soon as the second
        // request lands.
        let set_pause_in_flight = async {
            loop {
                if mock.request_count() >= 2 {
                    engine.set_global_pause(300);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let antiban = fast_antiban();
        let (result, _) = tokio::join!(
            engine.send_message_with_retry(
                &scenario,
                &sender,
                None,
                "hello",
                &[],
                &antiban,
                &mut rng,
                "nonce-1",
            ),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(
            err.starts_with("uncertain: "),
            "pause after a 429 that follows an ambiguous attempt must be uncertain, not defer: {err}"
        );
        assert_eq!(
            mock.request_count(),
            2,
            "no third dispatch once the pause is in effect"
        );
    }

    #[tokio::test]
    async fn send_slash_pause_after_nonglobal_429_after_ambiguous_attempt_returns_uncertain() {
        let gateway = MockGateway::start().await;
        let mock = MockHttpServer::new(vec![
            // get_channel (guild lookup) succeeds …
            MockResponse::json(
                200,
                r#"{"id":"123456789012345678","name":"general","type":0,"guild_id":null}"#,
            ),
            // … then the invoke itself hits a 500 — ambiguous.
            MockResponse::json(500, r#"{"message":"Internal Server Error"}"#),
            // Attempt 2: non-global 429 — rejects only this
            // invoke; the earlier ambiguity survives it.
            MockResponse::json(429, r#"{"retry_after":1,"global":false}"#),
            // Attempt 3 must never invoke; this only guards the
            // script order.
            MockResponse::json(200, r#"{}"#),
        ]);
        let store = Arc::new(Store::open_memory().unwrap());
        let mut engine = Engine::new(store, fast_antiban(), 300, 5);
        engine.gateway = Arc::new(Gateway::new_with_url(&gateway.ws_url()));
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let cfg = CommandConfig {
            kind: "slash".to_string(),
            name: "daily".to_string(),
            application_id: "111111111111111111".to_string(),
            command_id: "222222222222222222".to_string(),
            ..CommandConfig::default()
        };
        // A parallel send records a global 429 while the second
        // invoke waits out its retry_after (1s): as soon as the
        // second invoke request lands (request 3: lookup + 2
        // invokes).
        let set_pause_in_flight = async {
            loop {
                if mock.request_count() >= 3 {
                    engine.set_global_pause(300);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let antiban = fast_antiban();
        let (result, _) = tokio::join!(
            engine.send_slash(&scenario, &cfg, &sender, &antiban),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(
            err.starts_with("uncertain: "),
            "pause after a 429 that follows an ambiguous invoke must be uncertain, not defer: {err}"
        );
        assert_eq!(
            mock.request_count(),
            3,
            "lookup runs, invoke runs twice, no third invoke"
        );
    }

    // --- A56-PR14-02: the final slash invoke is ambiguous too —
    // like the message path, it must return `uncertain:`, not a
    // plain "failed after 3 attempts" error that the run loop
    // would retry with a fresh nonce. ---

    #[tokio::test]
    async fn send_slash_final_ambiguous_attempt_returns_uncertain() {
        let gateway = MockGateway::start().await;
        let mock = MockHttpServer::new(vec![
            // get_channel (guild lookup) succeeds …
            MockResponse::json(
                200,
                r#"{"id":"123456789012345678","name":"general","type":0,"guild_id":null}"#,
            ),
            // … then all three invokes hit a 500 — ambiguous.
            MockResponse::json(500, r#"{"message":"Internal Server Error"}"#),
        ]);
        let store = Arc::new(Store::open_memory().unwrap());
        let mut engine = Engine::new(store, fast_antiban(), 300, 5);
        engine.gateway = Arc::new(Gateway::new_with_url(&gateway.ws_url()));
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let cfg = CommandConfig {
            kind: "slash".to_string(),
            name: "daily".to_string(),
            application_id: "111111111111111111".to_string(),
            command_id: "222222222222222222".to_string(),
            ..CommandConfig::default()
        };
        // A global pause starts while the third invoke is in
        // flight: as soon as the third invoke request lands
        // (request 4: lookup + 3 invokes).
        let set_pause_in_flight = async {
            loop {
                if mock.request_count() >= 4 {
                    engine.set_global_pause(300);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let antiban = fast_antiban();
        let (result, _) = tokio::join!(
            engine.send_slash(&scenario, &cfg, &sender, &antiban),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(
            err.starts_with("uncertain: "),
            "final ambiguous slash invoke must be uncertain, not a plain failure: {err}"
        );
        assert_eq!(
            mock.request_count(),
            4,
            "lookup runs, invoke runs three times, no fourth invoke"
        );
    }

    #[tokio::test]
    async fn send_message_pause_after_nonglobal_429_still_defers() {
        // A56-PR14-01 (replaces the A52 version of this test):
        // the A52 version locked the old behaviour — a non-global
        // 429 clearing the ambiguity of an earlier `Other`. That
        // behaviour is reversed: a 429 only rejects the current
        // attempt. This test now covers the behaviour that stays:
        // a non-global 429 after an attempt that was NOT ambiguous
        // still defers at the next recheck.
        let mock = MockHttpServer::new(vec![
            // Attempt 1: non-global 429 — a definite rejection,
            // and no earlier attempt was ambiguous.
            MockResponse::json(429, r#"{"retry_after":1,"global":false}"#),
            // Attempt 2 must never dispatch; this only guards the
            // script order.
            MockResponse::json(200, r#"{"id":"123456789012345678"}"#),
        ]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let mut rng = StdRng::from_os_rng();
        // A parallel send records a global 429 while attempt 1
        // waits out its retry_after (1s): as soon as the first
        // request lands.
        let set_pause_in_flight = async {
            loop {
                if mock.request_count() >= 1 {
                    engine.set_global_pause(300);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let antiban = fast_antiban();
        let (result, _) = tokio::join!(
            engine.send_message_with_retry(
                &scenario,
                &sender,
                None,
                "hello",
                &[],
                &antiban,
                &mut rng,
                "nonce-1",
            ),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(
            err.starts_with("defer: "),
            "pause after a definite 429 with no earlier ambiguity must still defer: {err}"
        );
        assert_eq!(
            mock.request_count(),
            1,
            "no second dispatch once the pause is in effect"
        );
    }

    // --- A56-PR14-03: no secondary request may go out while a
    // global 429 pause is in effect — not typing, not the
    // auto-delete, not the slash lookups, not the second identity
    // lookup. Each test starts the pause mid-flight, after the
    // top-of-function gate has already passed. ---

    /// `fast_antiban` with Auto Typing on, so the typing request
    /// is the first thing a send does after the slot wait.
    fn typing_antiban() -> AntiBanConfig {
        AntiBanConfig {
            auto_typing: true,
            ..fast_antiban()
        }
    }

    #[tokio::test]
    async fn send_once_skips_typing_when_pause_starts_during_wait() {
        let mock = MockHttpServer::new(vec![MockResponse::json(
            200,
            r#"{"id":"123456789012345678"}"#,
        )]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, typing_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let mut scenario = user_scenario();
        scenario.messages = vec!["hello".to_string()];
        let mut wait = Node::new(NodeKind::UtilityWait);
        wait.config = serde_json::json!({ "seconds": 2 });
        // send_once validates the scenario: exactly one trigger.
        scenario.nodes = vec![Node::new(NodeKind::TriggerSchedule), wait];
        // A parallel send records a global 429 during the
        // UtilityWait delay: 100ms in, long before the typing.
        let set_pause_in_flight = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            engine.set_global_pause(300);
        };
        let (result, _) = tokio::join!(
            engine.send_once(&scenario, &sender, None, "you", "server", true, "nonce-1",),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(err.starts_with("defer: "), "error must defer: {err}");
        assert_eq!(
            mock.request_count(),
            0,
            "no typing request and no send while globally paused"
        );
    }

    #[tokio::test]
    async fn send_command_skips_typing_when_pause_starts_during_wait() {
        let mock = MockHttpServer::new(vec![MockResponse::json(
            200,
            r#"{"id":"123456789012345678"}"#,
        )]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let mut scenario = user_scenario();
        let mut wait = Node::new(NodeKind::UtilityWait);
        wait.config = serde_json::json!({ "seconds": 2 });
        scenario.nodes = vec![wait];
        let cfg = CommandConfig {
            kind: "prefix".to_string(),
            name: "ping".to_string(),
            ..CommandConfig::default()
        };
        // A parallel send records a global 429 during the
        // UtilityWait delay: 100ms in, long before the typing.
        let set_pause_in_flight = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            engine.set_global_pause(300);
        };
        let antiban = typing_antiban();
        let (result, _) = tokio::join!(
            engine.send_command(&scenario, &cfg, &sender, "you", "server", &antiban, "nonce-1"),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(err.starts_with("defer: "), "error must defer: {err}");
        assert_eq!(
            mock.request_count(),
            0,
            "no typing request and no send while globally paused"
        );
    }

    #[tokio::test]
    async fn auto_delete_skipped_when_pause_starts_after_send() {
        let mock = MockHttpServer::new(vec![MockResponse::json(
            200,
            r#"{"id":"123456789012345678"}"#,
        )]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        let mut rng = StdRng::from_os_rng();
        let antiban = AntiBanConfig {
            auto_delete: true,
            delete_delay_ms: 500,
            ..fast_antiban()
        };
        // A parallel send records a global 429 as soon as the
        // send lands — while the auto-delete is still waiting out
        // its delay.
        let set_pause_in_flight = async {
            loop {
                if mock.request_count() >= 1 {
                    engine.set_global_pause(300);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let (result, _) = tokio::join!(
            engine.send_message_with_retry(
                &scenario,
                &sender,
                None,
                "hello",
                &[],
                &antiban,
                &mut rng,
                "nonce-1",
            ),
            set_pause_in_flight
        );
        let (id, _) = result.expect("send itself must succeed");
        assert_eq!(id, "123456789012345678");
        assert_eq!(
            mock.request_count(),
            1,
            "the auto-delete DELETE must not go out during the pause"
        );
    }

    #[tokio::test]
    async fn send_slash_skips_channel_lookup_when_pause_starts_during_wait() {
        let mock = MockHttpServer::new(vec![MockResponse::json(
            200,
            r#"{"id":"123456789012345678","name":"general","type":0,"guild_id":null}"#,
        )]);
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let mut scenario = user_scenario();
        let mut wait = Node::new(NodeKind::UtilityWait);
        wait.config = serde_json::json!({ "seconds": 2 });
        scenario.nodes = vec![wait];
        let cfg = CommandConfig {
            kind: "slash".to_string(),
            name: "daily".to_string(),
            application_id: "111111111111111111".to_string(),
            command_id: "222222222222222222".to_string(),
            ..CommandConfig::default()
        };
        // A parallel send records a global 429 during the
        // UtilityWait delay: 100ms in, long before the lookup.
        let set_pause_in_flight = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            engine.set_global_pause(300);
        };
        let antiban = fast_antiban();
        let (result, _) = tokio::join!(
            engine.send_slash(&scenario, &cfg, &sender, &antiban),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(err.starts_with("defer: "), "error must defer: {err}");
        assert_eq!(
            mock.request_count(),
            0,
            "no channel lookup while globally paused"
        );
    }

    #[tokio::test]
    async fn send_slash_skips_command_search_when_pause_starts_after_channel_lookup() {
        // The 100ms response delay gives the in-flight setter a
        // wide window: it records the pause as soon as the lookup
        // lands, long before the lookup's response is processed.
        let mock = MockHttpServer::new_with_delay(
            vec![
                // get_channel (guild lookup) succeeds …
                MockResponse::json(
                    200,
                    r#"{"id":"123456789012345678","name":"general","type":0,"guild_id":null}"#,
                ),
                // … the search must never run; this only guards the
                // script order.
                MockResponse::json(200, r#"[]"#),
            ],
            Duration::from_millis(100),
        );
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, fast_antiban(), 300, 5);
        let sender = user_sender(&mock);
        let scenario = user_scenario();
        // No command_id: forces the search_application_commands branch.
        let cfg = CommandConfig {
            kind: "slash".to_string(),
            name: "daily".to_string(),
            application_id: "111111111111111111".to_string(),
            command_id: String::new(),
            ..CommandConfig::default()
        };
        // A parallel send records a global 429 as soon as the
        // channel lookup lands — the search must see the pause
        // before it fires.
        let set_pause_in_flight = async {
            loop {
                if mock.request_count() >= 1 {
                    engine.set_global_pause(300);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let antiban = fast_antiban();
        let (result, _) = tokio::join!(
            engine.send_slash(&scenario, &cfg, &sender, &antiban),
            set_pause_in_flight
        );
        let err = result.unwrap_err();
        assert!(err.starts_with("defer: "), "error must defer: {err}");
        assert_eq!(
            mock.request_count(),
            1,
            "lookup runs, command search must not fire during the pause"
        );
    }

    #[tokio::test]
    async fn refresh_identity_skips_second_lookup_when_pause_starts_after_get_me() {
        const ME: &str = r#"{"id":"1","username":"mockuser","global_name":"Mock User"}"#;
        // The 100ms response delay gives the in-flight setter a
        // wide window: it records the pause as soon as get_me
        // lands, long before get_me's response is processed.
        let mock = MockHttpServer::new_with_delay(
            vec![MockResponse::json(200, ME), MockResponse::json(200, "[]")],
            Duration::from_millis(100),
        );
        let MessageSender::User(client) = user_sender(&mock) else {
            panic!("user_sender must return a User client");
        };
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Engine::new(store, AntiBanConfig::default(), 300, 5);
        // A parallel send records a global 429 as soon as get_me
        // lands — list_guilds must see the pause before it fires.
        let set_pause_in_flight = async {
            loop {
                if mock.request_count() >= 1 {
                    engine.set_global_pause(300);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let ((), _) = tokio::join!(engine.refresh_identity(&client), set_pause_in_flight);
        assert_eq!(
            mock.request_count(),
            1,
            "get_me runs, list_guilds must not fire during the pause"
        );
        assert_eq!(engine.identity().await.0, "Mock User");
        assert_eq!(
            engine.identity().await.1,
            "server",
            "server name falls back when the second lookup is skipped"
        );
    }

    // --- PR-08 (B1-D04): the 3-error pause is state, not a 600s
    // sleep in the run loop. The loop keeps ticking once a second
    // while paused (skipping new fires) and resumes after expiry. ---

    /// A due `Once` scenario: fires on the first tick, and — when
    /// the send fails — stays due on every later tick, because a
    /// failed run is not consumed (the intent is released).
    fn once_due_scenario(name: &str) -> Scenario {
        let mut scenario = Scenario::new(name);
        scenario.enabled = true;
        scenario.channel_id = "123456789012345678".to_string();
        scenario.schedule = Some(Schedule::Once {
            at: Utc::now() - chrono::Duration::minutes(1),
        });
        scenario
    }

    /// Stop the engine when dropped, so a test that fails mid-way
    /// never leaves a `run_loop` task ticking forever (dropping a
    /// tokio runtime waits for its spawned tasks).
    struct StopOnDrop(Arc<Engine>);

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.stop_all();
        }
    }

    /// Spawn `run_loop` against the mock with due `Once`
    /// scenario(s). `ticks` counts `scenarios_fn` calls — exactly one
    /// per loop tick — so the test can tell a ticking loop from one
    /// wedged in a sleep. The sender is rebuilt per call from the
    /// mock's base URL (cheap, and `MessageSender` is not `Clone`).
    fn spawn_loop_with_mock(
        engine: &Arc<Engine>,
        mock: &Arc<MockHttpServer>,
        scenarios: Vec<Scenario>,
        ticks: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> tokio::task::JoinHandle<()> {
        let engine2 = Arc::clone(engine);
        let mock2 = Arc::clone(mock);
        let resolve_sender = move |_: &Scenario| vec![(user_sender(&mock2), None)];
        let ticks2 = Arc::clone(ticks);
        let scenarios_fn = move || {
            ticks2.fetch_add(1, Ordering::SeqCst);
            scenarios.clone()
        };
        tokio::spawn(async move { engine2.run_loop(resolve_sender, scenarios_fn).await })
    }

    /// Stop the loop and prove it exits promptly on Emergency Stop.
    async fn stop_loop_promptly(engine: &Engine, handle: tokio::task::JoinHandle<()>) {
        engine.stop_all();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("run_loop must exit promptly on Emergency Stop")
            .expect("run_loop task must not panic");
    }

    #[tokio::test]
    async fn three_errors_pause_keeps_loop_ticking_instead_of_sleeping() {
        // The mock always answers 401: every send fails at once
        // with "dừng ngay", no retry — so three ticks produce three
        // consecutive errors and the 10-minute error pause.
        let mock = Arc::new(MockHttpServer::new(vec![MockResponse::json(401, "")]));
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Arc::new(Engine::new(store, fast_antiban(), 300, 5));
        let _stop_guard = StopOnDrop(Arc::clone(&engine));
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = spawn_loop_with_mock(&engine, &mock, vec![once_due_scenario("t")], &ticks);
        // Three failing ticks (~1s apart) set the pause; allow 15s.
        let mut waited = 0;
        while engine.error_pause_remaining().is_none() && waited < 150 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            waited += 1;
        }
        assert!(
            engine.error_pause_remaining().is_some(),
            "3 consecutive failures must set the error pause"
        );
        // While paused the loop must keep ticking once a second
        // instead of sleeping 600s — and fire nothing new.
        let ticks_at_pause = ticks.load(Ordering::SeqCst);
        let reqs_at_pause = mock.request_count();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let ticks_after = ticks.load(Ordering::SeqCst);
        assert!(
            ticks_after >= ticks_at_pause + 2,
            "loop must keep ticking during the pause instead of sleeping 600s: {ticks_at_pause} -> {ticks_after} ticks"
        );
        assert_eq!(
            mock.request_count(),
            reqs_at_pause,
            "no new sends may fire while the error pause lasts"
        );
        stop_loop_promptly(&engine, handle).await;
    }

    #[tokio::test]
    async fn error_pause_skips_due_run_then_fires_after_expiry() {
        // The mock always succeeds, so any fire is a consumed run.
        let mock = Arc::new(MockHttpServer::new(vec![MockResponse::json(
            200,
            r#"{"id":"999999999999999999"}"#,
        )]));
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Arc::new(Engine::new(store, fast_antiban(), 300, 5));
        // A short pause, set BEFORE the loop starts: the tick-skip
        // reads `error_pause_remaining()` only, so a 3s pause
        // exercises the same path the 600s 3-error pause uses —
        // without waiting 10 real minutes.
        engine.set_error_pause(3);
        let _stop_guard = StopOnDrop(Arc::clone(&engine));
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = spawn_loop_with_mock(&engine, &mock, vec![once_due_scenario("t")], &ticks);
        // While paused, the loop ticks but nothing fires.
        tokio::time::sleep(Duration::from_millis(2000)).await;
        assert!(
            ticks.load(Ordering::SeqCst) >= 1,
            "loop must keep ticking during the pause"
        );
        assert_eq!(
            mock.request_count(),
            0,
            "due run must not fire while the error pause lasts"
        );
        // After the pause expires, the due run fires on a later tick.
        let mut waited = 0;
        while mock.request_count() == 0 && waited < 100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            waited += 1;
        }
        assert!(
            mock.request_count() >= 1,
            "due run must fire again after the pause expires"
        );
        // The firing tick makes several mock requests in quick
        // succession (identity refresh + the send itself), so a
        // count first observed as non-zero may still be mid-tick:
        // capturing the baseline there races the send landing
        // during the quiet window below (flaky: 2 vs 3). Wait for
        // quiescence first — the count stable for 300ms — so the
        // baseline is the finished tick, and the assertion below
        // measures only whether the consumed run fires again.
        let mut stable = 0;
        let mut last = mock.request_count();
        let mut waited = 0;
        while stable < 3 && waited < 100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            waited += 1;
            let now = mock.request_count();
            if now == last {
                stable += 1;
            } else {
                stable = 0;
                last = now;
            }
        }
        assert!(
            stable >= 3,
            "request count must settle after the fire (last={last})"
        );
        // The Once run is consumed: no more sends after the success.
        let reqs = mock.request_count();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            mock.request_count(),
            reqs,
            "consumed Once run must not re-fire"
        );
        stop_loop_promptly(&engine, handle).await;
    }

    #[tokio::test]
    async fn global_pause_skips_due_run_then_fires_after_expiry() {
        // Mirror error_pause_skips_due_run_then_fires_after_expiry,
        // but for the global 429 pause (A49-PR14-06). The mock
        // always succeeds, so any fire is a consumed run.
        let mock = Arc::new(MockHttpServer::new(vec![MockResponse::json(
            200,
            r#"{"id":"999999999999999999"}"#,
        )]));
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Arc::new(Engine::new(store, fast_antiban(), 300, 5));
        // A short pause, set BEFORE the loop starts: the tick-skip
        // reads `global_pause_remaining()` only, so a 3s pause
        // exercises the same path the 429 pause uses — without
        // waiting out a real global pause.
        engine.set_global_pause(3);
        let _stop_guard = StopOnDrop(Arc::clone(&engine));
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = spawn_loop_with_mock(&engine, &mock, vec![once_due_scenario("t")], &ticks);
        // While paused, the loop ticks but nothing fires.
        tokio::time::sleep(Duration::from_millis(2000)).await;
        assert!(
            ticks.load(Ordering::SeqCst) >= 1,
            "loop must keep ticking during the pause"
        );
        assert_eq!(
            mock.request_count(),
            0,
            "due run must not fire while the global pause lasts"
        );
        // A49-PR14-06 fix round 1: the tick-skip itself is only
        // observable through the test-only counter — the loop
        // reaches no due scenario while paused (without the skip
        // it would claim/defer/release once a tick, leaving no
        // other trace: `send_once` defers before any HTTP and
        // `release_send_intent` DELETEs the intent row).
        assert_eq!(
            engine.due_scenarios_reached(),
            0,
            "loop must not reach any due scenario while the global pause lasts"
        );
        // After the pause expires, the due run fires on a later tick.
        let mut waited = 0;
        while mock.request_count() == 0 && waited < 100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            waited += 1;
        }
        assert!(
            mock.request_count() >= 1,
            "due run must fire again after the pause expires"
        );
        assert!(
            engine.due_scenarios_reached() > 0,
            "loop must reach the due scenario once the pause expires"
        );
        // The firing tick makes several mock requests in quick
        // succession (identity refresh + the send itself), so a
        // count first observed as non-zero may still be mid-tick:
        // capturing the baseline there races the send landing
        // during the quiet window below (flaky: 2 vs 3). Wait for
        // quiescence first — the count stable for 300ms — so the
        // baseline is the finished tick, and the assertion below
        // measures only whether the consumed run fires again.
        let mut stable = 0;
        let mut last = mock.request_count();
        let mut waited = 0;
        while stable < 3 && waited < 100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            waited += 1;
            let now = mock.request_count();
            if now == last {
                stable += 1;
            } else {
                stable = 0;
                last = now;
            }
        }
        assert!(
            stable >= 3,
            "request count must settle after the fire (last={last})"
        );
        // The Once run is consumed: no more sends after the success.
        let reqs = mock.request_count();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            mock.request_count(),
            reqs,
            "consumed Once run must not re-fire"
        );
        stop_loop_promptly(&engine, handle).await;
    }

    #[tokio::test]
    async fn three_errors_pause_stops_rest_of_tick() {
        // Fix round 1 (review I-1): the tick-skip only guards the
        // top of the NEXT tick, so a pause set mid-tick must also
        // stop the remaining due scenarios in THAT tick. Two due
        // scenarios, same channel, mock always 401:
        // - tick 1: A fails (err 1), B fails (err 2);
        // - tick 2: A fails (err 3 -> pause set), B must NOT fire.
        let mock = Arc::new(MockHttpServer::new(vec![MockResponse::json(401, "")]));
        let store = Arc::new(Store::open_memory().unwrap());
        let engine = Arc::new(Engine::new(store, fast_antiban(), 300, 5));
        let _stop_guard = StopOnDrop(Arc::clone(&engine));
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = spawn_loop_with_mock(
            &engine,
            &mock,
            vec![once_due_scenario("a"), once_due_scenario("b")],
            &ticks,
        );
        // Two failing ticks (~1s apart) set the pause; allow 15s.
        let mut waited = 0;
        while engine.error_pause_remaining().is_none() && waited < 150 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            waited += 1;
        }
        assert!(
            engine.error_pause_remaining().is_some(),
            "3 consecutive failures must set the error pause"
        );
        // Let the loop tick on a few more times while paused.
        let ticks_at_pause = ticks.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(
            ticks.load(Ordering::SeqCst) >= ticks_at_pause + 2,
            "loop must keep ticking during the pause"
        );
        // Exactly 4 requests may have reached the mock: 1 identity
        // refresh (GET /users/@me, throttled to 60s afterwards) + 3
        // failing sends (A, B on tick 1; A on tick 2). A frozen-count
        // assertion alone would NOT catch the leak: B's extra send
        // in the same tick lands within milliseconds of the pause
        // being set, before any poll can observe it — so the total
        // is the discriminator (5 without the fix, 4 with it).
        assert_eq!(
            mock.request_count(),
            4,
            "no scenario may fire after the 3rd error sets the pause, not even in the same tick"
        );
        stop_loop_promptly(&engine, handle).await;
    }
}
