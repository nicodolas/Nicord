//! Startup health report (Q15): offline checks over the loaded
//! config, destinations, and scenarios, shown once on the Dashboard.
//!
//! No network calls: webhook reachability stays a manual,
//! per-destination check (the Destinations screen). The checks are
//! pure functions over plain data, so the rules are unit-tested
//! without a database or a window. Messages are Vietnamese (the
//! default UI language); the report is a summary, not a settings
//! screen — each issue points at the screen where it can be fixed.

use crate::destination::{Destination, FailureState};
use crate::scenario::{ApiCallConfig, NodeKind, Scenario};
use crate::store::{AppConfig, SendMode};

/// How much the user should care.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

/// Where the fix lives, if the issue has one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthTarget {
    Destinations,
    Builder,
    Settings,
}

#[derive(Debug, Clone)]
pub struct HealthIssue {
    pub severity: Severity,
    pub message: String,
    pub target: Option<HealthTarget>,
}

/// At most this many per-issue rows of one kind; the rest collapse
/// into a "+N nữa" line so a big setup cannot flood the Dashboard.
const MAX_ROWS_PER_KIND: usize = 5;

/// Count machine-blob secrets stored in Settings-reachable places
/// (account token, webhook URL): a value counts when it is
/// non-empty and is not a `kr:` keyring reference (A3-PR9-05).
/// Destination URLs are counted separately (A9-PR9-03): they can
/// only be re-saved on the Destinations screen, not in Settings.
pub fn count_settings_blobs(config: &AppConfig) -> usize {
    (!config.encrypted_token.trim().is_empty() && !config.encrypted_token.starts_with("kr:"))
        as usize
        + (!config.encrypted_webhook_url.trim().is_empty()
            && !config.encrypted_webhook_url.starts_with("kr:")) as usize
}

/// Count machine-blob destination URLs (A9-PR9-03): a destination
/// URL counts when it is non-empty and is not a `kr:` keyring
/// reference. Split out of `count_settings_blobs` because a
/// destination URL can only be re-saved on the Destinations screen.
pub fn count_destination_blobs(destinations: &[Destination]) -> usize {
    destinations
        .iter()
        .filter(|d| !d.encrypted_url.trim().is_empty() && !d.encrypted_url.starts_with("kr:"))
        .count()
}

/// Count machine-blob API URL references in scenario nodes
/// (A3-PR9-05, T2-PR9-06): an enabled `UtilityCallApi` node whose
/// `url_ref` is a non-`kr:` blob counts here, just like a
/// destination URL. Only enabled nodes are counted: a disabled
/// step never fetches, and its stored reference is inert. The
/// scenario itself is not filtered: like destinations, the warning
/// is about how the secret is stored, not about whether it will
/// be sent.
pub fn count_scenario_api_blobs(scenarios: &[Scenario]) -> usize {
    scenarios
        .iter()
        .flat_map(|s| s.nodes.iter())
        .filter(|n| n.enabled && n.kind == NodeKind::UtilityCallApi)
        .filter(|n| {
            let url_ref = ApiCallConfig::from_node(n).url_ref;
            !url_ref.trim().is_empty() && !url_ref.starts_with("kr:")
        })
        .count()
}

/// Whether any machine blob exists at all — the single definition
/// both `startup_checks` and `refresh_health` use (A3-PR9-05,
/// A4-PR9-02), so the keyring probe can never disagree with what
/// the health report counts: an API-only blob used to skip the
/// probe and be reported as fallback-encrypted even when its KEK
/// was readable.
pub fn has_machine_blob(
    config: &AppConfig,
    destinations: &[Destination],
    scenarios: &[Scenario],
) -> bool {
    count_settings_blobs(config)
        + count_destination_blobs(destinations)
        + count_scenario_api_blobs(scenarios)
        > 0
}

/// Run every startup check. `destinations` and `scenarios` are the
/// currently loaded lists; `config` is the loaded config.
/// `kek_accessible` says whether a usable machine KEK could be
/// read from the OS keyring (see
/// `crate::secret_store::machine_kek_available`); when it is true,
/// machine blobs are presumed KEK-backed and are not counted as
/// unprotected. The order is worst-first (errors, then warnings,
/// then info).
pub fn startup_checks(
    config: &AppConfig,
    destinations: &[Destination],
    scenarios: &[Scenario],
    kek_accessible: bool,
) -> Vec<HealthIssue> {
    let mut issues = Vec::new();
    let webhook_mode = config.send_mode == SendMode::Webhook;

    if webhook_mode {
        let with_url = destinations
            .iter()
            .filter(|d| !d.encrypted_url.trim().is_empty())
            .count();
        if with_url == 0 {
            issues.push(HealthIssue {
                severity: Severity::Error,
                message: "Chưa có đích đến nào có URL webhook — thêm một đích đến để bắt đầu gửi."
                    .to_string(),
                target: Some(HealthTarget::Destinations),
            });
        } else if destinations.iter().all(|d| !d.enabled) {
            issues.push(HealthIssue {
                severity: Severity::Warning,
                message: "Tất cả đích đến đang tắt — Nicord sẽ không gửi tin nào.".to_string(),
                target: Some(HealthTarget::Destinations),
            });
        }
        // Paused destinations (persisted failure state).
        let paused: Vec<&Destination> = destinations
            .iter()
            .filter(|d| d.failure_state != FailureState::Ok)
            .collect();
        for d in paused.iter().take(MAX_ROWS_PER_KIND) {
            issues.push(HealthIssue {
                severity: Severity::Warning,
                message: format!(
                    "Đích đến '{}' đang tạm dừng ({}). Kiểm tra lại trong màn hình Đích đến.",
                    d.display_name(),
                    d.failure_state.label()
                ),
                target: Some(HealthTarget::Destinations),
            });
        }
        if paused.len() > MAX_ROWS_PER_KIND {
            issues.push(HealthIssue {
                severity: Severity::Warning,
                message: format!(
                    "Và {} đích đến khác cũng đang tạm dừng.",
                    paused.len() - MAX_ROWS_PER_KIND
                ),
                target: Some(HealthTarget::Destinations),
            });
        }
        if config.global_daily_cap == 0 {
            issues.push(HealthIssue {
                severity: Severity::Warning,
                message: "Giới hạn gửi toàn cục đang là 0 — không tin nào được gửi cho tới khi bạn tăng nó lên."
                    .to_string(),
                target: Some(HealthTarget::Settings),
            });
        }
        if destinations.len() as u32 > config.max_destinations.max(1) {
            issues.push(HealthIssue {
                severity: Severity::Warning,
                message: format!(
                    "Bạn có {} đích đến nhưng giới hạn đang là {} — không thêm được đích mới cho tới khi tăng giới hạn hoặc xóa bớt.",
                    destinations.len(),
                    config.max_destinations
                ),
                target: Some(HealthTarget::Settings),
            });
        }
    } else if config.encrypted_token.trim().is_empty() {
        issues.push(HealthIssue {
            severity: Severity::Error,
            message: "Chế độ Tài khoản đang bật nhưng chưa có token — thêm token trong Cài đặt hoặc chuyển sang chế độ Webhook."
                .to_string(),
            target: Some(HealthTarget::Settings),
        });
    }

    // B2-D11: secrets stored as machine blobs (not in the OS
    // keyring) must be visible, not silent. A blob only protects
    // against casual inspection — the user must know to unlock
    // their platform store and re-save the secret so it moves
    // into the keyring.
    //
    // T2-PR9-05: a blob encrypted with the KEK is protected by
    // the keyring after all (the KEK itself lives there), even
    // though the stored string carries no `kr:` prefix — so
    // when a usable KEK is readable, blobs are not counted here.
    // The stored string alone cannot tell a KEK-backed blob from
    // an older derived-key blob, so this is a heuristic: a
    // pre-KEK blob may stop warning once a KEK exists. New blobs
    // are always written with the KEK when the keyring is
    // reachable, so the heuristic is right for every blob the
    // current version writes.
    //
    // A11-PR9-01: one residual hole remains in that premise —
    // when the keyring accepts a KEK write but its read-back
    // fails twice in a row, the blob is written with the derived
    // key (`verify_stored_kek` retries once first) while a valid
    // KEK stays in the store, so this check will not warn about
    // that one blob. Closing it fully would need the blob to
    // carry which key encrypted it, or a persistent fallback
    // record — both out of scope for this PR.
    //
    // A4-PR9-01: the blob kinds get separate issues because they
    // are fixed in different places — token/webhook blobs are
    // re-saved in Settings, destination URL blobs only on the
    // Destinations screen (A9-PR9-03), and a scenario API URL blob
    // only in the Builder node editor. One combined
    // Settings-targeted issue used to send the user to a screen
    // that cannot fix a destination or API-only blob.
    let settings_blobs = if kek_accessible {
        0
    } else {
        count_settings_blobs(config)
    };
    let destination_blobs = if kek_accessible {
        0
    } else {
        count_destination_blobs(destinations)
    };
    let api_blobs = if kek_accessible {
        0
    } else {
        count_scenario_api_blobs(scenarios)
    };
    if settings_blobs > 0 {
        issues.push(HealthIssue {
            severity: Severity::Warning,
            message: format!(
                "Có {settings_blobs} secret đang lưu dạng mã hoá theo máy (không dùng khóa hệ thống) — chỉ chống xem qua loa. Mở khóa hệ thống rồi lưu lại secret để chuyển sang khóa hệ thống."
            ),
            target: Some(HealthTarget::Settings),
        });
    }
    if destination_blobs > 0 {
        issues.push(HealthIssue {
            severity: Severity::Warning,
            message: format!(
                "Có {destination_blobs} địa chỉ đích đến đang lưu dạng mã hoá theo máy (không dùng khóa hệ thống) — chỉ chống xem qua loa. Mở màn hình Đích đến rồi lưu lại địa chỉ để chuyển sang khóa hệ thống."
            ),
            target: Some(HealthTarget::Destinations),
        });
    }
    if api_blobs > 0 {
        issues.push(HealthIssue {
            severity: Severity::Warning,
            message: format!(
                "Có {api_blobs} địa chỉ API trong kịch bản đang lưu dạng mã hoá theo máy (không dùng khóa hệ thống) — chỉ chống xem qua loa. Mở màn hình Soạn kịch bản, mở node lấy dữ liệu rồi lưu lại địa chỉ để chuyển sang khóa hệ thống."
            ),
            target: Some(HealthTarget::Builder),
        });
    }

    // Enabled scenarios that would fail at send time.
    let mut bad = 0usize;
    for s in scenarios.iter().filter(|s| s.enabled) {
        let result = if webhook_mode {
            s.validate_for_webhook()
        } else {
            s.validate()
        };
        if let Err(e) = result {
            bad += 1;
            if bad <= MAX_ROWS_PER_KIND {
                issues.push(HealthIssue {
                    severity: Severity::Warning,
                    message: format!("Kịch bản '{}' đang bật nhưng lỗi: {e}", s.name),
                    target: Some(HealthTarget::Builder),
                });
            }
        }
    }
    if bad > MAX_ROWS_PER_KIND {
        issues.push(HealthIssue {
            severity: Severity::Warning,
            message: format!(
                "Và {} kịch bản đang bật khác cũng lỗi.",
                bad - MAX_ROWS_PER_KIND
            ),
            target: Some(HealthTarget::Builder),
        });
    }

    if scenarios.is_empty() {
        issues.push(HealthIssue {
            severity: Severity::Info,
            message: "Chưa có kịch bản nào — tạo kịch bản đầu tiên trong màn hình Soạn kịch bản."
                .to_string(),
            target: Some(HealthTarget::Builder),
        });
    }

    // Backup reminder: only when there is actually a setup to lose.
    if config.last_export_at.trim().is_empty()
        && (!scenarios.is_empty() || !destinations.is_empty())
    {
        issues.push(HealthIssue {
            severity: Severity::Info,
            message: "Bạn chưa xuất cấu hình lần nào — xuất một bản sao lưu trong Cài đặt để chuyển máy hoặc phòng khi mất dữ liệu."
                .to_string(),
            target: Some(HealthTarget::Settings),
        });
    }

    // Worst first, stable within a severity.
    issues.sort_by_key(|i| std::cmp::Reverse(i.severity));
    issues
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::destination::Destination;

    fn webhook_config() -> AppConfig {
        AppConfig {
            send_mode: SendMode::Webhook,
            ..AppConfig::default()
        }
    }

    #[test]
    fn empty_webhook_setup_reports_error_and_info() {
        let issues = startup_checks(&webhook_config(), &[], &[], false);
        assert!(issues.iter().any(|i| i.severity == Severity::Error));
        assert!(issues
            .iter()
            .any(|i| i.message.contains("Chưa có kịch bản")));
        // No backup reminder when there is nothing to back up.
        assert!(!issues.iter().any(|i| i.message.contains("chưa xuất")));
    }

    #[test]
    fn paused_destination_and_zero_cap_warn() {
        let mut d = Destination::new("Kênh A");
        d.encrypted_url = "blob".to_string();
        d.failure_state = FailureState::Paused404;
        let mut cfg = webhook_config();
        cfg.global_daily_cap = 0;
        let issues = startup_checks(&cfg, &[d], &[], false);
        assert!(issues
            .iter()
            .any(|i| i.message.contains("Kênh A") && i.message.contains("tạm dừng")));
        assert!(issues
            .iter()
            .any(|i| i.message.contains("Giới hạn gửi toàn cục")));
        assert!(issues.iter().any(|i| i.message.contains("chưa xuất")));
    }

    #[test]
    fn healthy_setup_is_quiet_except_backup_reminder() {
        let mut d = Destination::new("Kênh A");
        d.encrypted_url = "kr:destination:test".to_string();
        let mut cfg = webhook_config();
        cfg.last_export_at = "2026-11-17T00:00:00Z".to_string();
        let mut s = Scenario::new("Kịch bản");
        s.destination_ids = vec!["d1".to_string()];
        s.enabled = true;
        let issues = startup_checks(&cfg, &[d], &[s], false);
        assert!(issues.is_empty(), "expected no issues, got: {issues:?}");
    }

    #[test]
    fn machine_blob_secrets_warn() {
        // B2-D11: a secret stored as a machine blob (not a `kr:`
        // reference) must surface in the health report.
        let mut d = Destination::new("Kênh A");
        d.encrypted_url = "AAAA_nonce_and_ciphertext".to_string();
        let mut cfg = webhook_config();
        cfg.last_export_at = "2026-11-17T00:00:00Z".to_string();
        let issues = startup_checks(&cfg, &[d.clone()], &[], false);
        assert!(issues.iter().any(|i| i.severity == Severity::Warning
            && i.message.contains("mã hoá theo máy")
            && i.message.contains("không dùng khóa hệ thống")));
        // The same setup with keyring references stays quiet.
        d.encrypted_url = "kr:destination:test".to_string();
        let issues = startup_checks(&cfg, &[d], &[], false);
        assert!(
            !issues.iter().any(|i| i.message.contains("mã hoá theo máy")),
            "unexpected blob warning: {issues:?}"
        );
    }

    #[test]
    fn api_url_blob_secrets_warn() {
        // T2-PR9-06: an enabled `UtilityCallApi` node whose
        // `url_ref` is a machine blob (not a `kr:` ref) counts as
        // a fallback-stored secret in the health report.
        use crate::scenario::{Node, NodeKind};
        let mut node = Node::new(NodeKind::UtilityCallApi);
        node.config = serde_json::json!({
            "url_ref": "AAAA_nonce_and_ciphertext",
            "variable": "temp",
            "field_path": "weather.temp",
            "timeout_secs": 10
        });
        let mut s = Scenario::new("Kịch bản API");
        s.nodes.push(node);
        // `Scenario::new` already ships two default nodes, so the
        // API node is the last one.
        let api_idx = s.nodes.len() - 1;
        let mut cfg = webhook_config();
        cfg.last_export_at = "2026-11-17T00:00:00Z".to_string();
        let issues = startup_checks(&cfg, &[], &[s.clone()], false);
        assert!(issues.iter().any(|i| i.severity == Severity::Warning
            && i.message.contains("mã hoá theo máy")
            && i.message.contains("không dùng khóa hệ thống")));
        // A `kr:` url_ref stays quiet.
        s.nodes[api_idx].config = serde_json::json!({
            "url_ref": "kr:api-url:test",
            "variable": "temp",
            "field_path": "weather.temp",
            "timeout_secs": 10
        });
        let issues = startup_checks(&cfg, &[], &[s.clone()], false);
        assert!(
            !issues.iter().any(|i| i.message.contains("mã hoá theo máy")),
            "unexpected blob warning: {issues:?}"
        );
        // A disabled node does not count, even with a blob ref.
        s.nodes[api_idx].enabled = false;
        s.nodes[api_idx].config = serde_json::json!({
            "url_ref": "AAAA_nonce_and_ciphertext",
            "variable": "temp",
            "field_path": "weather.temp",
            "timeout_secs": 10
        });
        let issues = startup_checks(&cfg, &[], &[s], false);
        assert!(
            !issues.iter().any(|i| i.message.contains("mã hoá theo máy")),
            "unexpected blob warning: {issues:?}"
        );
    }

    #[test]
    fn api_url_blob_warns_target_builder_not_settings() {
        // A4-PR9-01: an API URL blob can only be re-saved in the
        // Builder node editor, so its warning must target Builder —
        // a Settings-targeted issue would send the user to a screen
        // that cannot fix it.
        use crate::scenario::{Node, NodeKind};
        let mut node = Node::new(NodeKind::UtilityCallApi);
        node.config = serde_json::json!({
            "url_ref": "AAAA_nonce_and_ciphertext",
            "variable": "temp",
            "field_path": "weather.temp",
            "timeout_secs": 10
        });
        let mut s = Scenario::new("Kịch bản API");
        s.nodes.push(node);
        let mut cfg = webhook_config();
        cfg.last_export_at = "2026-11-17T00:00:00Z".to_string();
        let issues = startup_checks(&cfg, &[], &[s], false);
        let blob_issues: Vec<_> = issues
            .iter()
            .filter(|i| i.message.contains("mã hoá theo máy"))
            .collect();
        assert_eq!(
            blob_issues.len(),
            1,
            "expected one blob warning, got: {issues:?}"
        );
        assert_eq!(blob_issues[0].target, Some(HealthTarget::Builder));
    }

    #[test]
    fn destination_and_api_blobs_warn_separately() {
        // A4-PR9-01 + A9-PR9-03: when both kinds exist, each gets
        // its own issue pointing at the screen where it can be
        // fixed — a destination URL blob targets Destinations
        // (it used to be lumped into the Settings issue), an API
        // URL blob targets Builder.
        use crate::scenario::{Node, NodeKind};
        let mut d = Destination::new("Kênh A");
        d.encrypted_url = "AAAA_nonce_and_ciphertext".to_string();
        let mut node = Node::new(NodeKind::UtilityCallApi);
        node.config = serde_json::json!({
            "url_ref": "AAAA_nonce_and_ciphertext",
            "variable": "temp",
            "field_path": "weather.temp",
            "timeout_secs": 10
        });
        let mut s = Scenario::new("Kịch bản API");
        s.nodes.push(node);
        let mut cfg = webhook_config();
        cfg.last_export_at = "2026-11-17T00:00:00Z".to_string();
        let issues = startup_checks(&cfg, &[d], &[s], false);
        let blob_issues: Vec<_> = issues
            .iter()
            .filter(|i| i.message.contains("mã hoá theo máy"))
            .collect();
        assert_eq!(
            blob_issues.len(),
            2,
            "expected two blob warnings, got: {issues:?}"
        );
        assert!(blob_issues
            .iter()
            .any(|i| i.target == Some(HealthTarget::Destinations)));
        assert!(blob_issues
            .iter()
            .any(|i| i.target == Some(HealthTarget::Builder)));
    }

    #[test]
    fn destination_blobs_warn_target_destinations_not_settings() {
        // A9-PR9-03: a destination URL blob can only be re-saved
        // on the Destinations screen, so its warning must target
        // Destinations — a Settings-targeted issue would send the
        // user to a screen that cannot fix it.
        let mut d = Destination::new("Kênh A");
        d.encrypted_url = "AAAA_nonce_and_ciphertext".to_string();
        let mut cfg = webhook_config();
        cfg.last_export_at = "2026-11-17T00:00:00Z".to_string();
        let issues = startup_checks(&cfg, &[d], &[], false);
        let blob_issues: Vec<_> = issues
            .iter()
            .filter(|i| i.message.contains("mã hoá theo máy"))
            .collect();
        assert_eq!(
            blob_issues.len(),
            1,
            "expected one blob warning, got: {issues:?}"
        );
        assert_eq!(blob_issues[0].target, Some(HealthTarget::Destinations));
    }

    #[test]
    fn token_blobs_still_warn_target_settings() {
        // A9-PR9-03: the split must not move token blobs — the
        // account token is re-saved in Settings, so its warning
        // still targets Settings.
        let mut cfg = webhook_config();
        cfg.encrypted_token = "AAAA_nonce_and_ciphertext".to_string();
        cfg.last_export_at = "2026-11-17T00:00:00Z".to_string();
        let issues = startup_checks(&cfg, &[], &[], false);
        let blob_issues: Vec<_> = issues
            .iter()
            .filter(|i| i.message.contains("mã hoá theo máy"))
            .collect();
        assert_eq!(
            blob_issues.len(),
            1,
            "expected one blob warning, got: {issues:?}"
        );
        assert_eq!(blob_issues[0].target, Some(HealthTarget::Settings));
    }

    #[test]
    fn has_machine_blob_covers_scenario_api_blobs() {
        // A4-PR9-02: the probe decision must see scenario API URL
        // blobs too — the old `refresh_health` copy only looked at
        // token/webhook/destinations, so an API-only blob skipped
        // the keyring probe.
        use crate::scenario::{Node, NodeKind};
        let cfg = webhook_config();
        assert!(!has_machine_blob(&cfg, &[], &[]));
        let mut node = Node::new(NodeKind::UtilityCallApi);
        node.config = serde_json::json!({
            "url_ref": "AAAA_nonce_and_ciphertext",
            "variable": "temp",
            "field_path": "weather.temp",
            "timeout_secs": 10
        });
        let mut s = Scenario::new("Kịch bản API");
        s.nodes.push(node);
        assert!(has_machine_blob(&cfg, &[], &[s.clone()]));
        // A `kr:` url_ref is not a blob.
        let api_idx = s.nodes.len() - 1;
        s.nodes[api_idx].config = serde_json::json!({
            "url_ref": "kr:api-url:test",
            "variable": "temp",
            "field_path": "weather.temp",
            "timeout_secs": 10
        });
        assert!(!has_machine_blob(&cfg, &[], &[s]));
        // A destination blob still counts.
        let mut d = Destination::new("Kênh A");
        d.encrypted_url = "AAAA_nonce_and_ciphertext".to_string();
        assert!(has_machine_blob(&cfg, &[d], &[]));
    }

    #[test]
    fn kek_backed_blobs_do_not_warn() {
        // T2-PR9-05: when a usable KEK is readable from the
        // keyring, machine blobs are presumed KEK-backed — their
        // protection does come from the keyring — so no fallback
        // warning, even though the stored string has no `kr:`.
        let mut d = Destination::new("Kênh A");
        d.encrypted_url = "AAAA_nonce_and_ciphertext".to_string();
        let mut cfg = webhook_config();
        cfg.last_export_at = "2026-11-17T00:00:00Z".to_string();
        let issues = startup_checks(&cfg, &[d.clone()], &[], true);
        assert!(
            !issues.iter().any(|i| i.message.contains("mã hoá theo máy")),
            "KEK-backed blob must not warn: {issues:?}"
        );
        // Same blob, KEK not readable: the warning is back.
        let issues = startup_checks(&cfg, &[d], &[], false);
        assert!(issues
            .iter()
            .any(|i| i.severity == Severity::Warning && i.message.contains("mã hoá theo máy")));
    }

    #[test]
    fn user_mode_without_token_errors() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.send_mode, SendMode::UserToken);
        let issues = startup_checks(&cfg, &[], &[], false);
        assert!(issues
            .iter()
            .any(|i| i.severity == Severity::Error && i.message.contains("token")));
    }
}
