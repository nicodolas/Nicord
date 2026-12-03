//! IT-01 (plan §3.2): happy path of the core flow.
//!
//! The mock Discord server answers 200 + a message id, the intent
//! becomes `done`, and `last_run_at` + counter + log row are
//! persisted in one transaction, while the mock receives exactly
//! one request.
//!
//! This is the Phase 0 smoke test for the shared infra
//! (`tests/common/`): if this test passes, the mock server, the
//! fixture scenario, and the lib split all work.

mod common;

use chrono::Utc;
use nicord::discord::{make_nonce, DiscordClient};
use nicord::scheduler::Engine;
use nicord::store::Store;
use nicord::webhook::MessageSender;

use common::fixture::{fast_antiban, memory_store, sample_scenario};
use common::mock_http::{MockHttpServer, MockResponse};

/// A counter that does not exist yet reads as 1 (the value the next
/// render shows); the record transaction bumps it by exactly 1.
#[tokio::test]
async fn it01_send_once_happy_path() {
    // Mock Discord: one 200 with a message id.
    let mock = MockHttpServer::new(vec![MockResponse::json(
        200,
        r#"{"id":"987654321098765432","channel_id":"123456789012345678"}"#,
    )]);

    let store: std::sync::Arc<Store> = memory_store();
    let scenario = sample_scenario();
    store
        .save_scenario(&scenario)
        .expect("fixture scenario must save");
    let counter_before = store.get_counter("it01_counter");

    // Claim the run (what the scheduler loop does before sending).
    let nonce = make_nonce();
    let due = Utc::now();
    let intent_id = format!("{}@{}", scenario.id, due.to_rfc3339());
    assert!(
        store
            .claim_send_intent(&intent_id, &scenario.id, &due.to_rfc3339(), &nonce)
            .expect("claim must not fail"),
        "fresh intent must be claimable"
    );

    // Send through the engine against the mock (no real network).
    let client = DiscordClient::new_with_base_url("test-token", &mock.base_url())
        .expect("mock client must build");
    let engine = Engine::new(store.clone(), fast_antiban(), 300, 5);
    let outcome = engine
        .send_once(
            &scenario,
            &MessageSender::User(client),
            None,
            "tester",
            "test-server",
            false, // scheduled run: counters/logs persist in the transaction below
            &nonce,
        )
        .await
        .expect("send_once against the mock must succeed");
    assert_eq!(outcome.message_id, "987654321098765432");
    assert_eq!(outcome.counter_names, vec!["it01_counter".to_string()]);
    assert_eq!(outcome.log_entries.len(), 1);
    assert_eq!(outcome.log_entries[0].status, "sent");
    assert_eq!(
        outcome.log_entries[0].message_id, "987654321098765432",
        "log row must carry the Discord message id"
    );

    // Persist like the run loop does: intent `done` + scenario
    // (with last_run_at) + counter + log rows, in one transaction.
    let mut scenario = scenario;
    scenario.last_run_at = Some(due);
    store
        .record_send_with_logs(
            &scenario,
            &intent_id,
            &outcome.counter_names,
            &outcome.log_entries,
        )
        .expect("record must succeed");

    // Intent is done …
    assert_eq!(
        store.send_intent_status(&intent_id).as_deref(),
        Some("done"),
        "intent must be done after record"
    );
    // … last_run_at persisted …
    let (saved, warnings) = store
        .load_scenarios_with_warnings()
        .expect("scenarios must load");
    assert!(warnings.is_empty(), "warnings: {warnings:?}");
    let saved = saved
        .iter()
        .find(|s| s.id == scenario.id)
        .expect("scenario must still be stored");
    let saved_run = saved.last_run_at.expect("last_run_at must be set");
    assert_eq!(
        saved_run.timestamp(),
        due.timestamp(),
        "last_run_at must be the due time that fired"
    );
    // … counter moved by exactly 1 …
    assert_eq!(
        store.get_counter("it01_counter"),
        counter_before + 1,
        "counter must advance by exactly 1 in the transaction"
    );
    // … and exactly one log row exists, with the message id.
    let logs = store
        .query_logs(10, "", None, Some(&scenario.id), None)
        .expect("logs must query");
    assert_eq!(logs.len(), 1, "exactly one log row, got {logs:?}");
    assert_eq!(logs[0].status, "sent");
    assert_eq!(logs[0].message_id, "987654321098765432");

    // The mock received exactly one request, with the right shape.
    let requests = mock.requests();
    assert_eq!(
        requests.len(),
        1,
        "Discord must receive exactly one request, got {}",
        requests.len()
    );
    let req = &requests[0];
    assert_eq!(req.method, "POST");
    assert_eq!(
        req.path, "/channels/123456789012345678/messages",
        "send must hit the channel messages endpoint"
    );
    assert_eq!(
        req.header("Authorization"),
        Some("test-token"),
        "user-token auth header must be the raw token"
    );
    let body = req.json_body();
    assert_eq!(
        body["content"], "hello 1",
        "counter renders as 1 on first send"
    );
    assert_eq!(body["nonce"], nonce, "request must carry the intent nonce");
    assert_eq!(
        body["enforce_nonce"], true,
        "nonce must be enforced so a retry dedupes"
    );
}
