# Nicord Performance Optimization & Gap Audit Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Eliminate per-frame SQLite/JSON bottlenecks in the UI, speed up sparse cron scheduling by ~1000x, share HTTP connection pools across Discord/Webhook clients, and document remaining product/architecture gaps in an audit report.

**Architecture:** Keep all existing data models, DST semantics (L4), and security invariants intact. Cache read-heavy UI queries in `NicordApp` with 5s TTL + explicit invalidation on writes, replace N+1 destination send-count queries with a single `GROUP BY` query in `Store`, optimize `cron_next_after` and `due_time` in `scenario.rs` to skip non-matching days/hours instead of stepping minute-by-minute, and share a single `OnceLock<Client>` defined in `discord.rs` and reused by `webhook.rs`.

**Tech Stack:** Rust 2021, eframe/egui 0.31, tokio, reqwest 0.12 (rustls), rusqlite 0.32 (WAL), chrono/chrono-tz.

---

### Task 1: Batch Destination Send Counts & SQLite Temp Store (`src/store.rs`)

**Files:**
- Modify: `src/store.rs`

- [ ] **Step 1: Add `PRAGMA temp_store=MEMORY;` in `Store::open_at`**
  Keeps `GROUP BY` and `ORDER BY` temp tables in RAM rather than hitting temp disk files.
- [ ] **Step 2: Add `Store::count_sends_today_by_destination(&self) -> HashMap<String, u32>`**
  Single indexed query over `send_logs` (`WHERE status IN ('sent', 'edited') AND created_at >= ?1 AND created_at < ?2 AND destination_id != '' GROUP BY destination_id`).
- [ ] **Step 3: Add unit test `count_sends_today_by_destination_matches_individual_counts`**
  Verify counts across multiple destinations, `sent` + `edited` vs `failed`, and empty `destination_id` exclusion.

---

### Task 2: Fast Cron Stepping (`src/scenario.rs`)

**Files:**
- Modify: `src/scenario.rs`

- [ ] **Step 1: Write equivalence tests against brute-force minute-by-minute reference**
  Cover sparse crons (`0 9 1 1 *`, `30 14 29 2 *`), weekday+DOM OR semantics, and DST spring-forward / fall-back transitions for both `cron_next_after` and `due_time`.
- [ ] **Step 2: Optimize `cron_next_after` to skip non-matching months/days/hours**
  When `month` or `(dom, dow)` doesn't match, jump to `00:00` of the next day; when `hour` doesn't match, jump to minute `0` of the next hour (using `from_tz + Duration` / local resolution safely across DST).
- [ ] **Step 3: Optimize `due_time` backward cron walk to skip non-matching days/hours**
  When `month` or `(dom, dow)` doesn't match, step back to `23:59` of the previous day; when `hour` doesn't match, step back to minute `59` of the previous hour, preserving `!is_second_occurrence(cand, tz)`.
- [ ] **Step 4: Run `cargo test --offline scenario` and verify all pass**

---

### Task 3: Shared `reqwest::Client` Connection Pool (`src/discord.rs`, `src/webhook.rs`)

**Files:**
- Modify: `src/discord.rs`
- Modify: `src/webhook.rs`

- [ ] **Step 1: Use `OnceLock<reqwest::Client>` in `DiscordClient::new`**
  Share one `reqwest::Client` (`timeout(30s)`) across all production `DiscordClient` instances to reuse TLS sessions, DNS cache, and HTTP/2 connection pools.
- [ ] **Step 2: Use `OnceLock<reqwest::Client>` in `WebhookClient::new`**
  Share one `reqwest::Client` (`timeout(30s)`, `redirect::Policy::none()`) across all production `WebhookClient` instances.
- [ ] **Step 3: Run `cargo test --offline discord webhook` and verify all pass**

---

### Task 4: Eliminate Per-Frame SQLite & JSON Deserialization in UI (`src/app.rs`)

**Files:**
- Modify: `src/app.rs`

- [ ] **Step 1: Add UI read caches on `NicordApp`**
  - `failed_today: u32`, `last_send_time_cache: Option<String>`, `week_counts_cache: Vec<(String, u32, u32)>`, `sent_by_dest_cache: HashMap<String, u32>` refreshed on the 5s cadence (alongside `sent_today`) or invalidated on log mutations.
  - `destinations_cache: Vec<Destination>` + `destinations_updated: Instant` (5s TTL + invalidated on destination save/delete/import/mode change).
  - `logs_cache: Vec<LogRow>` + `logs_cache_key: (String, String, String, String)` + `logs_cache_updated: Instant` (5s TTL + invalidated when filter changes or logs are cleared/pruned/deleted).
- [ ] **Step 2: Wire `show_dashboard`, `show_destination_card`, `show_week_chart`, `refresh_timeline`, `show_destinations`, and `show_logs` to use the caches + `count_sends_today_by_destination()`**
- [ ] **Step 3: Add `invalidate_ui_caches()` helper called after log delete/prune/import/destination mutations**

---

### Task 5: Audit Report & Full Local Verification (`docs/AUDIT-REPORT.md`)

**Files:**
- Create: `docs/AUDIT-REPORT.md`

- [ ] **Step 1: Write `docs/AUDIT-REPORT.md`** summarizing:
  - Performance bottlenecks found & fixed (with exact file/line references and measured/structural impact).
  - Remaining architectural, testing, security, and release/packaging gaps (`app.rs` monolith, `release.yml` unverified until first tag, Windows MSI installer, `gateway`/`updater` test injection, etc.).
- [ ] **Step 2: Run full local verification**
  - `cargo fmt --check`
  - `cargo clippy --all-targets --offline -- -D warnings`
  - `cargo test --offline`
  - `cargo check --release --offline`
- [ ] **Step 3: Commit, push branch to `origin`, open PR to `main`, and run `/pr-review-loop`**
