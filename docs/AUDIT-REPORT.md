# Nicord Codebase Audit Report — Performance & Completeness

Date: 2026-12-16

## 1. Performance Bottlenecks Identified & Fixed

### 1.1 Per-Frame SQLite Queries & JSON Deserialization in `src/app.rs`
- **Issue**: While `sent_today` (5 s), `timeline_cache` (30 s), and `activity_cache` (30 s) were cached, several UI screens still hit SQLite on **every single frame**:
  - `show_dashboard` & `show_destination_card` called `count_status_today("failed")` **twice per frame**, `last_send_time()`, `load_destinations()` (deserializing JSON for every destination), `count_sends_today_for_destination()` in an N+1 loop, and `counts_by_day(7)` in `show_week_chart`.
  - `show_destinations` called `load_destinations()` every frame.
  - `show_logs` called `load_destinations()` and `query_logs(100, ...)` every frame even when filters were unchanged.
- **Fix**:
  - Consolidated Dashboard persisted stats (`sent_today`, `failed_today`, `last_send_time_cache`, `sent_by_dest_cache`, `week_counts_cache`) into the 5 s refresh cadence in `NicordApp::update`.
  - Added `Store::count_sends_today_by_destination()` (`GROUP BY destination_id` indexed query) in `src/store.rs` to eliminate N+1 queries in both Dashboard and `refresh_timeline`.
  - Added `cached_destinations()` (5 s TTL) and `logs_cache` (keyed by filter tuple + 5 s TTL) on `NicordApp`.
  - Enabled `PRAGMA temp_store=MEMORY;` in `Store::open_at` so `GROUP BY` / `ORDER BY` temp tables stay in RAM.

### 1.2 O(N) Minute-by-Minute Cron Scanning in `src/scenario.rs`
- **Issue**:
  - `cron_next_after` walked minute-by-minute up to `366 * 24 * 60 = 527,040` iterations (noted in `src/app.rs` as ~38 ms per sparse cron step).
  - `due_time` for `Schedule::Cron` walked backwards minute-by-minute up to `7 * 24 * 60 = 10,080` iterations on every 1-second engine tick when `last_run_at` was old or `None`.
- **Fix**:
  - Extracted `cron_day_matches(fields, date)` and updated both `cron_next_after` and `due_time` to skip non-matching days and non-matching hours directly, while falling back to 1-minute steps across rare DST transition boundaries to preserve exact L4 DST semantics.
  - Added `fast_cron_matches_bruteforce_across_sparse_and_dst` test verifying exact equivalence against the brute-force reference across sparse crons, leap days, DOM+DOW OR semantics, and DST spring-forward/fall-back/midnight-gap timezones.

### 1.3 Per-Send `reqwest::Client` Reconstruction in `src/discord.rs` & `src/webhook.rs`
- **Issue**: `DiscordClient::new` and `WebhookClient::new` constructed a brand-new `reqwest::Client` (reloading `rustls` root certificates and creating a new connection pool) on every due scenario tick and UI test action.
- **Fix**:
  - Added a process-wide `OnceLock<Client>` (`shared_http_client`, never caching failed builds) shared by production `DiscordClient::new` and `WebhookClient::new` to reuse TLS sessions, DNS cache, and HTTP/2 connection pools, while keeping test constructors (`new_with_base_url`, `new_for_test`) isolated per test runtime.

### 1.4 Pre-existing Clippy Warnings Fixed (`src/updater.rs`)
- Fixed 3 `clippy::nonminimal_bool` errors in `src/updater.rs` tests (`!(a > b)` → `a <= b`) so `cargo clippy --all-targets -- -D warnings` passes cleanly.

### 1.5 Modularization of `src/app.rs` into `src/app/`
- **Issue**: `src/app.rs` (~9.3k lines) combined all 5 screens, onboarding, helpers, engine wiring, and tests in one file, slowing incremental compilation and making reviews harder.
- **Fix**: Split `src/app.rs` into focused submodules under `src/app/`: `mod.rs`, `helpers.rs`, `onboarding.rs`, `dashboard.rs`, `builder.rs`, `destinations.rs`, `logs.rs`, and `settings.rs`.

### 1.6 Documentation & Security Policy Synchronization
- Updated `README.md` (removed outdated bilingual/tray claims, added build/test/architecture sections).
- Replaced the placeholder `SECURITY.md` with Nicord's actual security model and private vulnerability reporting instructions.
- Synchronized `docs/ARCHITECTURE.md` and `docs/CONFIG-RULES.md`, and removed outdated `docs/TECHNICAL.md` and completed plan `2026-12-16-perf-and-gaps.md`.

### 1.7 Bug Fix: Unchecked Mutex `.unwrap()` in Builder (`src/app/builder.rs`)
- Replaced `self.scenarios.lock().unwrap()` in `show_builder_list` with graceful `let Ok(list) = ... else { ... }` handling so a poisoned mutex cannot panic the UI thread.

---

## 2. Remaining Gaps & Recommendations (Not Changed in This PR)

1. **Large Scheduler File (`src/scheduler.rs` ~5.4k lines)**
   - **Recommendation**: Split `src/scheduler.rs` unit tests and helper functions into submodules (following the `src/app/` pattern).

2. **Secret Store Thread Spawn per Keyring Read (`src/secret_store.rs`)**
   - `on_keyring_thread` spawns a fresh OS thread for every `load_secret("kr:...")` call. While acceptable at low send rates, caching decrypted credentials in memory (with `Zeroizing` + invalidation on `store_secret`/`delete_secret`) or using a persistent worker thread would eliminate thread-spawn overhead.

3. **Release Pipeline & Windows Installer Verification (`.github/workflows/release.yml`, `docs/ARCHITECTURE.md`)**
   - As noted in `docs/ARCHITECTURE.md`, no release tag (`v*`) has been pushed yet, so `.github/workflows/release.yml` (including `NICORD_ED25519_SIGNING_KEY` signing and Windows zip assembly) is unverified end-to-end.
   - Windows MSI installer (`cargo-packager` or WiX) is not yet configured.

4. **Test Injection for `gateway` & `updater` (`src/lib.rs`)**
   - `src/lib.rs` notes that `gateway` and `updater` remain crate-private until full integration test injection lands (though `gateway` already has `tests/it_mock_gateway.rs` and `updater` has comprehensive unit tests).

5. **UI Virtualization for Large Lists (`src/app.rs`)**
   - `show_logs` is bounded to 100 rows (`LIMIT 100`) and `show_builder` scenario list is typically small, so rendering is fast; if `LIMIT` is ever raised or users have hundreds of scenarios, switching to `ScrollArea::vertical().show_rows(...)` is recommended.
