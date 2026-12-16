use super::*;

impl NicordApp {
    /// Send one real test message to a destination (Destinations
    /// "Gửi thử"). Runs through the normal send pipeline, so caps,
    /// quiet window, and minimum interval all apply — there is no
    /// bypass. The message is clearly labelled as a test.
    pub(super) fn test_destination(&self, dest_id: &str) {
        let Ok(Some(dest)) = self.store.load_destination(dest_id) else {
            self.set_status("Không tìm thấy đích đến.");
            return;
        };
        let Some(sender) = sender_for_destination(&dest) else {
            self.set_status("Đích đến chưa có webhook URL dùng được.");
            return;
        };
        let mut scenario = Scenario::new("Nicord gửi thử");
        scenario.messages = vec![format!(
            "Tin thử từ Nicord — đích đến '{}'. Bạn có thể xóa tin này trong Discord.",
            dest.display_name()
        )];
        scenario.destination_ids = vec![dest.id.clone()];
        let engine = self.engine.clone();
        let status = self.status.clone();
        let username = dest.effective_username();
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
            let result = rt.block_on(engine.send_once(
                &scenario,
                &sender,
                Some(&dest),
                &username,
                "",
                true,
                &crate::discord::make_nonce(),
            ));
            if result.is_ok() {
                crate::notify::play(crate::notify::SoundEvent::SendSuccess);
            } else {
                crate::notify::play(crate::notify::SoundEvent::SendFailure);
            }
            if let Ok(mut s) = status.lock() {
                *s = match result {
                    Ok(outcome) if outcome.message_id.is_empty() => {
                        "Đã gửi thử! (webhook, không trả về id)".to_string()
                    }
                    Ok(outcome) => {
                        format!("Đã gửi thử! id tin nhắn {}", outcome.message_id)
                    }
                    Err(e) => format!("Gửi thử thất bại: {e}"),
                };
            }
        });
    }

    /// Save the destination draft (validates first). A pasted URL in
    /// `dest_url_input` replaces the stored URL (parsed + encrypted);
    /// an empty input keeps the existing URL. A destination without a
    /// URL is saved disabled. Returns true on success.
    pub(super) fn save_dest_draft(&mut self) -> bool {
        let Some(mut draft) = self.dest_draft.clone() else {
            return false;
        };
        let url_input = self.dest_url_input.trim().to_string();
        if !url_input.is_empty() {
            match parse_webhook_url(&url_input) {
                Ok(parsed) => match store_secret(&destination_entry(&draft.id), &url_input) {
                    Ok(enc) => {
                        draft.encrypted_url = enc;
                        draft.webhook_id = parsed.id.clone();
                        // Fill display metadata from the last check
                        // when it matches this webhook.
                        if let Ok(info) = self.webhook_info.lock() {
                            if let Some(w) = info.as_ref() {
                                if w.id == parsed.id {
                                    draft.webhook_name = w.display_name();
                                    draft.channel_id = w.channel_id.clone().unwrap_or_default();
                                    draft.guild_id = w.guild_id.clone().unwrap_or_default();
                                }
                            }
                        }
                        // A new URL clears any old pause.
                        draft.failure_state = crate::destination::FailureState::Ok;
                        draft.last_error.clear();
                        draft.paused_at = None;
                    }
                    Err(e) => {
                        self.set_status(&format!("Không mã hóa được webhook URL: {e}"));
                        return false;
                    }
                },
                Err(e) => {
                    self.set_status(&e);
                    return false;
                }
            }
        }
        if draft.encrypted_url.trim().is_empty() {
            draft.enabled = false;
        }
        if let Err(e) = draft.validate() {
            self.set_status(&format!("Không lưu được đích đến: {e}"));
            return false;
        }
        draft.updated_at = Some(chrono::Utc::now().to_rfc3339());
        match self.store.save_destination(&draft) {
            Ok(()) => {
                self.invalidate_destinations_cache();
                self.dest_selected_id = Some(draft.id.clone());
                self.dest_draft = Some(draft);
                self.dest_url_input.clear();
                self.set_status("Đã lưu đích đến.");
                true
            }
            Err(e) => {
                self.set_status(&format!("Không lưu được đích đến: {e}"));
                false
            }
        }
    }

    /// Destinations screen (webhook mode only). Left: list + actions.
    /// Right: editor for the selected destination (or a new one).
    /// In user-token mode this screen explains that destinations
    /// only exist in webhook mode.
    pub(super) fn show_destinations(&mut self, ui: &mut egui::Ui) {
        if self.config.send_mode != SendMode::Webhook {
            theme::card(ui, |ui| {
                ui.label(
                    "Đích đến chỉ tồn tại ở chế độ Webhook. Chế độ Tài khoản giữ nguyên quy tắc 1 kênh.",
                );
                theme::muted(
                    ui,
                    "Đổi sang chế độ Webhook trong Cài đặt để dùng nhiều kênh.",
                );
            });
            return;
        }
        let dests = self.cached_destinations();
        let max_allowed = self
            .config
            .max_destinations
            .min(crate::destination::MAX_DESTINATIONS_HARD as u32)
            .max(1);
        let at_limit = dests.len() as u32 >= max_allowed;
        ui.horizontal(|ui| {
            ui.label(format!("{} / {} đích đến", dests.len(), max_allowed));
            if at_limit {
                theme::muted(
                    ui,
                    "Đã đạt giới hạn — tăng giới hạn trong Cài đặt (tối đa 20).",
                );
            }
        });
        ui.add_space(8.0);
        ui.columns(2, |cols| {
            // Left: list.
            cols[0].vertical(|ui| {
                theme::card(ui, |ui| {
                    theme::section_title(ui, t(self.lang(), "dest.list"));
                    if ui
                        .add_enabled(!at_limit, egui::Button::new("+ Thêm đích đến"))
                        .clicked()
                    {
                        self.dest_selected_id = None;
                        self.dest_draft = Some(Destination::new("Đích đến mới"));
                        self.dest_url_input.clear();
                        self.dest_new_message.clear();
                    }
                    ui.add_space(6.0);
                    if dests.is_empty() {
                        theme::empty_state_with_action(
                            ui,
                            "Chưa có đích đến nào",
                            "Thêm webhook đầu tiên để gửi tới nhiều kênh.",
                            "Bấm \"+ Thêm đích đến\" phía trên.",
                        );
                    }
                    for dest in &dests {
                        let selected = self.dest_selected_id.as_deref() == Some(dest.id.as_str());
                        let (state_text, state_kind) = if dest.encrypted_url.trim().is_empty() {
                            ("Chưa có URL", theme::BadgeKind::Warning)
                        } else if !dest.enabled {
                            ("Đã tắt", theme::BadgeKind::Muted)
                        } else {
                            match dest.failure_state {
                                crate::destination::FailureState::Ok => {
                                    ("Đang chạy", theme::BadgeKind::Success)
                                }
                                crate::destination::FailureState::Paused404
                                | crate::destination::FailureState::Paused401 => {
                                    (dest.failure_state.label(), theme::BadgeKind::Danger)
                                }
                                crate::destination::FailureState::PausedErrors => {
                                    (dest.failure_state.label(), theme::BadgeKind::Warning)
                                }
                            }
                        };
                        // Two rows, like the scenario rows: status_chip +
                        // name on the first, actions below.
                        ui.horizontal(|ui| {
                            theme::status_chip(ui, state_text, state_kind);
                            if ui
                                .selectable_label(selected, dest.display_name())
                                .on_hover_text(dest.display_name())
                                .clicked()
                            {
                                self.dest_selected_id = Some(dest.id.clone());
                                self.dest_draft = Some(dest.clone());
                                self.dest_url_input.clear();
                                self.dest_new_message.clear();
                                self.dest_delete_confirm = None;
                            }
                        });
                        ui.horizontal(|ui| {
                            if ui.button("Gửi thử").clicked() {
                                self.test_destination(&dest.id);
                            }
                            let toggle = if dest.enabled { "Tắt" } else { "Bật" };
                            if ui.button(toggle).clicked() {
                                let mut updated = dest.clone();
                                updated.enabled = !dest.enabled;
                                if updated.enabled && updated.encrypted_url.trim().is_empty() {
                                    self.set_status(
                                        "Không bật được: đích đến chưa có webhook URL.",
                                    );
                                } else if let Err(e) = updated.validate() {
                                    self.set_status(&format!("Không bật được: {e}"));
                                } else if self.persist_or_report(
                                    "lưu được đích đến",
                                    self.store.save_destination(&updated),
                                ) {
                                    // Only refresh the draft when the
                                    // toggle actually reached the disk
                                    // (B3-D01): otherwise the UI would
                                    // show the new state while the DB
                                    // still holds the old one.
                                    if self.dest_selected_id.as_deref() == Some(dest.id.as_str()) {
                                        self.dest_draft = Some(updated);
                                    }
                                    self.invalidate_destinations_cache();
                                }
                            }
                        });
                        if !dest.channel_id.is_empty() {
                            theme::muted(ui, &format!("kênh: {}", dest.channel_id));
                        }
                        ui.separator();
                    }
                });
            });
            // Right: editor.
            cols[1].vertical(|ui| {
                self.show_destination_editor(ui, &dests);
            });
        });
    }

    /// Editor panel for the selected destination draft.
    pub(super) fn show_destination_editor(&mut self, ui: &mut egui::Ui, dests: &[Destination]) {
        let Some(mut draft) = self.dest_draft.clone() else {
            theme::card(ui, |ui| {
                theme::muted(ui, "Chọn một đích đến để sửa, hoặc thêm mới.");
            });
            return;
        };
        let is_new = self.dest_selected_id.is_none();
        theme::card(ui, |ui| {
            theme::section_title(
                ui,
                if is_new {
                    t(self.lang(), "dest.create")
                } else {
                    t(self.lang(), "dest.edit")
                },
            );
            theme::group_label(ui, "KẾT NỐI");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("Tên thân thiện:");
                ui.text_edit_singleline(&mut draft.name);
            });
            // URL: never prefilled, never shown in full.
            ui.horizontal(|ui| {
                ui.label("Webhook URL:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.dest_url_input)
                        .password(true)
                        .hint_text(if draft.encrypted_url.is_empty() {
                            "dán webhook URL vào đây"
                        } else {
                            "để trống để giữ URL đã lưu, dán URL mới để đổi"
                        }),
                );
            });
            if !draft.encrypted_url.is_empty() {
                theme::muted(ui, "URL đã lưu: có (không hiển thị).");
            }
            if !draft.webhook_id.is_empty() {
                // M11: no "?" placeholders for missing data — the
                // line either names what is known or says so.
                if draft.webhook_name.is_empty() && draft.channel_id.is_empty() {
                    theme::muted(ui, "Chưa có thông tin webhook.");
                } else {
                    theme::muted(
                        ui,
                        &format!(
                            "Webhook: {} (ID {}), kênh {}",
                            if draft.webhook_name.is_empty() {
                                "chưa rõ"
                            } else {
                                &draft.webhook_name
                            },
                            draft.webhook_id,
                            if draft.channel_id.is_empty() {
                                "chưa rõ"
                            } else {
                                &draft.channel_id
                            }
                        ),
                    );
                }
            }
            ui.horizontal(|ui| {
                if theme::ghost_button(ui, "Kiểm tra URL").clicked() {
                    let url = self.dest_url_input.clone();
                    if url.trim().is_empty() {
                        self.set_status("Dán webhook URL trước.");
                    } else {
                        self.check_webhook(url);
                    }
                }
                let check_msg = self
                    .webhook_check_status
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                if !check_msg.is_empty() {
                    ui.label(check_msg);
                }
            });
            theme::muted(ui, "Tạo webhook trong Discord: Cài đặt kênh -> Tích hợp -> Webhook. URL là mật khẩu — đừng chia sẻ.");
            ui.add_space(8.0);
            theme::group_label(ui, "HIỂN THỊ");
            ui.add_space(4.0);
            ui.checkbox(&mut draft.enabled, "Bật đích đến này");
            // Label above the field: the long labels squeezed the
            // fields to ~55 px in the narrow editor column.
            // M6: short labels; the "(để trống = ...)" detail is the
            // field's placeholder instead of part of the label.
            ui.label("Tên hiển thị");
            ui.add(
                egui::TextEdit::singleline(&mut draft.username_override)
                    .hint_text("để trống = tên webhook"),
            );
            crate::destination::truncate_username_override(&mut draft.username_override);
            ui.label("Avatar URL");
            ui.add(
                egui::TextEdit::singleline(&mut draft.avatar_url_override)
                    .hint_text("https, để trống = avatar webhook"),
            );
            ui.label("Thread ID");
            ui.add(
                egui::TextEdit::singleline(&mut draft.thread_id)
                    .hint_text("chỉ số, để trống = gửi vào kênh"),
            );
            ui.label(
                RichText::new("Thread phải thuộc kênh của webhook.")
                    .small()
                    .color(theme::palette().text_muted),
            )
            .on_hover_text(
                "Hành vi với thread bị khóa chưa được kiểm chứng — hãy thử trên thread thật trước khi dựa vào nó.",
            );
            ui.add_space(8.0);
            theme::group_label(ui, "GIỚI HẠN");
            ui.add_space(4.0);
            // Label above the value: label + DragValue in one
            // horizontal overflowed the narrow editor column and
            // — via the ScrollArea content-width feedback loop —
            // widened the whole screen (same class of bug as the
            // Dashboard metric clip).
            ui.label("Giới hạn tin/ngày")
                .on_hover_text("0 = dùng giới hạn toàn cục, tối đa 300");
            ui.add(egui::DragValue::new(&mut draft.daily_cap).range(0..=300));
            ui.label("Khoảng cách tối thiểu giữa 2 lần gửi (giây)")
                .on_hover_text("tối thiểu 5");
            ui.add(egui::DragValue::new(&mut draft.min_interval_secs).range(5..=3600));
            // Quiet window.
            let mut quiet_enabled = draft.quiet_start.is_some();
            ui.checkbox(
                &mut quiet_enabled,
                "Cửa sổ im lặng (không gửi trong khoảng này)",
            );
            if quiet_enabled {
                let mut start = draft
                    .quiet_start
                    .clone()
                    .unwrap_or_else(|| "22:00".to_string());
                let mut end = draft
                    .quiet_end
                    .clone()
                    .unwrap_or_else(|| "06:00".to_string());
                ui.horizontal(|ui| {
                    ui.label("Từ (HH:MM):");
                    ui.add(egui::TextEdit::singleline(&mut start).desired_width(70.0));
                    ui.label("đến (HH:MM):");
                    ui.add(egui::TextEdit::singleline(&mut end).desired_width(70.0));
                });
                theme::muted(ui, "Hỗ trợ qua đêm (vd: 22:00 -> 06:00). Giờ địa phương.");
                draft.quiet_start = Some(start);
                draft.quiet_end = Some(end);
            } else {
                draft.quiet_start = None;
                draft.quiet_end = None;
            }
            ui.add_space(8.0);
            theme::group_label(ui, "TIN MẶC ĐỊNH");
            ui.add_space(4.0);
            ui.label("Bộ tin mặc định (dùng khi kịch bản không có tin riêng):");
            let mut to_remove: Option<usize> = None;
            for (idx, msg) in draft.default_messages.iter().enumerate() {
                // Button first: a long message + button in one
                // horizontal would overflow the column (same
                // ScrollArea feedback-loop class). The message
                // wraps at the remaining width.
                ui.horizontal(|ui| {
                    if ui.button("Xóa").clicked() {
                        to_remove = Some(idx);
                    }
                    ui.add(egui::Label::new(format!("• {msg}")).wrap());
                });
            }
            if let Some(idx) = to_remove {
                draft.default_messages.remove(idx);
            }
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.dest_new_message)
                        .hint_text("Thêm tin nhắn mặc định..."),
                );
                let too_long = over_limit(self.dest_new_message.trim());
                if ui
                    .add_enabled(
                        !self.dest_new_message.trim().is_empty() && !too_long,
                        egui::Button::new("+ Thêm"),
                    )
                    .clicked()
                {
                    draft
                        .default_messages
                        .push(self.dest_new_message.trim().to_string());
                    self.dest_new_message.clear();
                }
            });
            // Failure state + resume.
            if draft.failure_state.is_paused() {
                ui.separator();
                ui.label(
                    RichText::new(format!("Đang tạm dừng: {}", draft.failure_state.label()))
                        .color(theme::palette().danger),
                );
                if !draft.last_error.is_empty() {
                    theme::muted(ui, &format!("Lỗi: {}", draft.last_error));
                }
                if ui.button("Tiếp tục (thử lại)").clicked() {
                    // B1-D11: resume through the engine helper
                    // (retry once on a DB lock, record the failure)
                    // and only clear the in-memory pause when the DB
                    // actually persisted it — otherwise the draft
                    // would show "resumed" while the DB still has
                    // it paused.
                    if self.engine.persist_destination_failure(
                        &draft.id,
                        crate::destination::FailureState::Ok,
                        "",
                    ) {
                        draft.failure_state = crate::destination::FailureState::Ok;
                        draft.last_error.clear();
                        draft.paused_at = None;
                        self.set_status("Đã tiếp tục đích đến.");
                    }
                }
                theme::muted(ui, "Nếu webhook đã bị xóa trong Discord, hãy dán URL mới và kiểm tra lại thay vì chỉ tiếp tục.");
            }
            ui.separator();
            ui.horizontal(|ui| {
                if theme::primary_button(ui, "Lưu đích đến").clicked() {
                    self.dest_draft = Some(draft.clone());
                    self.save_dest_draft();
                    // Reload the draft from the saved state.
                    if let Some(id) = &self.dest_selected_id {
                        if let Ok(Some(saved)) = self.store.load_destination(id) {
                            self.dest_draft = Some(saved);
                        }
                    }
                }
                if !is_new {
                    if ui.button("Nhân bản").clicked() {
                        // Clone (Q5): settings copied, URL starts empty,
                        // disabled until a URL is pasted + checked.
                        let mut copy = draft.clone();
                        copy.id = uuid::Uuid::new_v4().to_string();
                        copy.name = format!("{} (bản sao)", copy.name);
                        copy.encrypted_url.clear();
                        copy.webhook_id.clear();
                        copy.webhook_name.clear();
                        copy.channel_id.clear();
                        copy.guild_id.clear();
                        copy.enabled = false;
                        copy.failure_state = crate::destination::FailureState::Ok;
                        copy.last_error.clear();
                        copy.paused_at = None;
                        let now = chrono::Utc::now().to_rfc3339();
                        copy.created_at = Some(now.clone());
                        copy.updated_at = Some(now);
                        if self.store.save_destination(&copy).is_ok() {
                            self.invalidate_destinations_cache();
                            self.dest_selected_id = Some(copy.id.clone());
                            self.dest_draft = Some(copy);
                            self.dest_url_input.clear();
                            self.set_status(
                                "Đã nhân bản đích đến (chưa có URL — dán URL và kiểm tra).",
                            );
                        }
                    }
                    if theme::danger_button(ui, "Xóa").clicked() {
                        self.dest_delete_confirm = Some(draft.id.clone());
                        self.dest_delete_target = String::new();
                    }
                }
            });
            // Write the draft back (editor edits are local until Save).
            self.dest_draft = Some(draft);
        });
        // Delete confirmation + scenario reassignment.
        if let Some(confirm_id) = self.dest_delete_confirm.clone() {
            if let Ok(Some(target)) = self.store.load_destination(&confirm_id) {
                let users: Vec<String> = self
                    .scenarios
                    .lock()
                    .map(|list| {
                        list.iter()
                            .filter(|s| s.destination_ids.iter().any(|id| id == &confirm_id))
                            .map(|s| s.name.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                ui.add_space(8.0);
                theme::card(ui, |ui| {
                    theme::section_title(ui, "Xóa đích đến?");
                    ui.label(format!(
                        "Đích đến '{}' đang được {} kịch bản dùng.",
                        target.display_name(),
                        users.len()
                    ));
                    for name in &users {
                        theme::muted(ui, &format!("• {name}"));
                    }
                    if users.is_empty() {
                        theme::muted(ui, "Không có kịch bản nào dùng đích đến này.");
                    } else {
                        ui.label("Kịch bản nào không còn đích đến sẽ chuyển sang:");
                        let others: Vec<Destination> = dests
                            .iter()
                            .filter(|d| d.id != confirm_id)
                            .cloned()
                            .collect();
                        let target_label = others
                            .iter()
                            .find(|d| d.id == self.dest_delete_target)
                            .map(|d| d.display_name())
                            .unwrap_or_else(|| "Tắt các kịch bản này".to_string());
                        egui::ComboBox::from_id_salt("dest_delete_target")
                            .selected_text(target_label)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.dest_delete_target,
                                    String::new(),
                                    "Tắt các kịch bản này",
                                );
                                for d in &others {
                                    ui.selectable_value(
                                        &mut self.dest_delete_target,
                                        d.id.clone(),
                                        d.display_name(),
                                    );
                                }
                            });
                    }
                    ui.horizontal(|ui| {
                        if theme::danger_button(ui, "Xóa thật").clicked() {
                            // Remove the deleted id from every scenario;
                            // a scenario left with no destination is
                            // reassigned or disabled, as chosen.
                            if let Ok(mut list) = self.scenarios.lock() {
                                for s in list.iter_mut() {
                                    if s.destination_ids.iter().any(|id| id == &confirm_id) {
                                        s.destination_ids.retain(|id| id != &confirm_id);
                                        if s.destination_ids.is_empty() {
                                            if self.dest_delete_target.is_empty() {
                                                s.enabled = false;
                                            } else {
                                                s.destination_ids
                                                    .push(self.dest_delete_target.clone());
                                            }
                                        }
                                    }
                                }
                            }
                            let scenarios_saved = self.save_scenarios_or_report();
                            // Remove the destination's keyring entry
                            // too, so deleting a destination does not
                            // orphan a live credential.
                            if let Ok(Some(d)) = self.store.load_destination(&confirm_id) {
                                delete_secret(&d.encrypted_url);
                            }
                            let dest_deleted = self.persist_or_report(
                                "xóa được đích đến",
                                self.store.delete_destination(&confirm_id),
                            );
                            if dest_deleted {
                                self.invalidate_destinations_cache();
                            }
                            self.dest_delete_confirm = None;
                            self.dest_selected_id = None;
                            self.dest_draft = None;
                            if scenarios_saved && dest_deleted {
                                self.set_status("Đã xóa đích đến.");
                            }
                        }
                        if ui.button("Hủy").clicked() {
                            self.dest_delete_confirm = None;
                        }
                    });
                });
            }
        }
    }
}
