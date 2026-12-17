use super::*;

impl NicordApp {
    /// Backup card (Settings): export/import the whole config for
    /// another machine. Export writes a versioned JSON file; import
    /// REPLACES the current config (after an automatic local backup)
    /// and requires the engine to be stopped + explicit confirmation.
    pub(super) fn show_backup_card(&mut self, ui: &mut egui::Ui) {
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
    pub(super) fn maybe_auto_backup(&mut self) {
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
    pub(super) fn show_maintenance_card(&mut self, ui: &mut egui::Ui) {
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
    pub(super) fn do_import(&mut self) {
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
    pub(super) fn save_pasted_webhook(&mut self) -> bool {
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

    pub(super) fn save_settings(&mut self) {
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

    pub(super) fn show_settings(&mut self, ui: &mut egui::Ui) {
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

    pub(super) fn show_settings_cards(&mut self, ui: &mut egui::Ui) {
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
                                "Webhook đã bị xóa hoặc URL đã đổi. Tạo webhook mới trong Discord (Cài đặt kênh -> Tích hợp -> Webhook), dán URL mới bên dưới và lưu lại.",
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
                    theme::help_tip(ui, "Tự xóa chỉ xóa tin Nicord vừa gửi, không xóa tin cũ.");
                });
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
            if theme::setting_toggle(
                ui,
                &mut self.config.start_minimized,
                start_minimized_label,
                "Thu nhỏ cửa sổ ngay khi khởi động app.",
            )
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
                theme::help_tip(ui, "Âm báo không bao giờ chặn việc gửi tin.");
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
    pub(super) fn show_update_dialog(&self, ctx: &egui::Context) {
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
