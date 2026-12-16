use super::*;

impl NicordApp {
    pub(super) fn show_logs(&mut self, ui: &mut egui::Ui) {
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
    pub(super) fn delete_log_message(&mut self, row: crate::store::LogRow) {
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
}
