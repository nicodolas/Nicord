//! Shared fixtures for integration tests (Phase 0, plan §3.1):
//! an in-memory store, a valid sample scenario / destination, and
//! an anti-ban config that never makes the engine sleep.

use std::sync::Arc;

use nicord::antiban::AntiBanConfig;
use nicord::destination::Destination;
use nicord::scenario::Scenario;
use nicord::store::Store;

/// An in-memory store (no files, no keyring, no network).
pub fn memory_store() -> Arc<Store> {
    Arc::new(Store::open_memory().expect("Store::open_memory must succeed"))
}

/// Anti-ban config that never waits, so `send_once` returns at once
/// instead of sleeping on jitter (default 5–25s) or a sleep window:
/// intervals 0 (A2-PR10-03: the old 5s `min_interval_secs` /
/// `hard_floor_secs` made `effective_interval_secs()` 5s, so
/// consecutive user-mode sends still waited ~5s despite this doc),
/// jitter 0, sleep window 0..0 (disabled — `in_sleep_window` is
/// false for every hour when start == end == 0), no auto-typing,
/// auto-delete, or auto-break.
pub fn fast_antiban() -> AntiBanConfig {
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

/// A minimal valid user-mode scenario: one trigger, one message,
/// channel `123456789012345678`. The message carries a
/// `{{counter:it01_counter}}` template so tests can prove the
/// counter moves inside the record transaction.
pub fn sample_scenario() -> Scenario {
    let mut s = Scenario::new("IT scenario");
    s.channel_id = "123456789012345678".to_string();
    s.messages = vec!["hello {{counter:it01_counter}}".to_string()];
    s
}

/// A minimal webhook destination for webhook-mode tests.
pub fn sample_destination() -> Destination {
    let mut d = Destination::new("IT dest");
    d.channel_id = "123456789012345678".to_string();
    d.default_messages = vec!["hello from dest".to_string()];
    d
}
