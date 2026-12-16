use super::*;

impl NicordApp {
    pub(super) fn show_onboarding(&mut self, ui: &mut egui::Ui) {
        // Center the card vertically, and scroll when it does not
        // fit: the token path (comparison + ToS warning + form) is
        // taller than a 700 px window, and a fixed spacer estimate
        // cannot cover every UI scale. The ScrollArea only scrolls
        // when the content overflows, so the webhook path looks
        // exactly as before.
        let est = if self.onboarding_mode == SendMode::Webhook {
            540.0
        } else {
            640.0
        };
        let top = ((ui.available_height() - est) / 2.0).max(8.0);
        ui.add_space(top);
        egui::ScrollArea::vertical()
            .id_salt("scroll_onboarding")
            .max_height((ui.available_height() - 8.0).max(140.0))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    theme::card_frame().show(ui, |ui| {
                        ui.set_max_width(620.0);
                        ui.heading("Chào mừng bạn đến với Nicord");
                        theme::muted(ui, "Gửi tin nhắn Discord tự động, theo lịch của bạn");
                        ui.add_space(6.0);
                        // Step indicator: both steps live on this one screen
                        // (pick a mode, then connect below) — the indicator
                        // describes the flow, not a wizard page.
                        ui.horizontal(|ui| {
                            ui.label(theme::semibold("1 · Chọn cách gửi", 13.0));
                            ui.label(RichText::new("->").color(theme::palette().text_muted));
                            ui.label(
                                RichText::new("2 · Kết nối")
                                    .size(13.0)
                                    .color(theme::palette().text_muted),
                            );
                        });
                        ui.add_space(10.0);
                        theme::section_title(ui, "Chọn cách gửi");
                        // Mode toggle as selectable labels, NOT radio_value:
                        // the labels are a larger click target with a
                        // clear selected state, and the GUI session
                        // verified the toggle works on the first click
                        // at the painted position. (An earlier
                        // radio_value version was replaced during QA:
                        // its small targets were repeatedly missed in
                        // GUI testing. No egui bug is claimed — the
                        // misses traced to imprecise click coordinates
                        // in the test harness, and the checkbox in this
                        // same card was verified working.)
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(
                                    self.onboarding_mode == SendMode::Webhook,
                                    "Webhook",
                                )
                                .clicked()
                            {
                                self.onboarding_mode = SendMode::Webhook;
                            }
                            theme::badge(ui, "Khuyến nghị", theme::BadgeKind::Success);
                            ui.add_space(16.0);
                            if ui
                                .selectable_label(
                                    self.onboarding_mode == SendMode::UserToken,
                                    "Tài khoản Discord",
                                )
                                .clicked()
                            {
                                self.onboarding_mode = SendMode::UserToken;
                            }
                        });
                        ui.add_space(4.0);
                        // Mode comparison: the trade-off in plain language,
                        // so the choice is informed. Labels only.
                        ui.columns(2, |cols| {
                            cols[0].vertical(|ui| {
                                theme::muted(ui, "• Cách chính thức của Discord");
                                theme::muted(ui, "• Không lo bị khóa vì self-bot");
                                theme::muted(ui, "• Chỉ gửi tin nhắn, không gửi lệnh");
                            });
                            cols[1].vertical(|ui| {
                                theme::muted(ui, "• Gửi như chính bạn, kèm lệnh Discord");
                                theme::muted(ui, "• Cần token tài khoản");
                                theme::muted(
                                    ui,
                                    "• Có nguy cơ khóa vĩnh viễn (xem cảnh báo bên dưới)",
                                );
                            });
                        });
                        ui.add_space(10.0);
                        if self.onboarding_mode == SendMode::Webhook {
                            self.show_onboarding_webhook(ui);
                        } else {
                            self.show_onboarding_token(ui);
                        }
                        ui.add_space(10.0);
                        if theme::ghost_button(ui, "Để sau -> Tổng quan").clicked() {
                            self.config.tos_accepted = self.tos_checked;
                            self.save_config_or_report();
                            // F-GUI-1: the health card was computed at startup
                            // (before this choice); refresh so Dashboard does
                            // not show stale issues for the other mode.
                            self.refresh_health();
                            self.screen = Screen::Dashboard;
                        }
                    });
                });
            });
    }

    /// Onboarding — Webhook path (official, recommended). The URL is
    /// the credential: it is validated, checked against Discord, then
    /// stored encrypted. It is never shown in full.
    pub(super) fn show_onboarding_webhook(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Webhook là cách chính thức của Discord để gửi tin nhắn tự động \
             tới 1 kênh. Tạo webhook trong Cài đặt kênh -> Tích hợp -> Webhook, \
             rồi dán URL vào đây. URL webhook là mật khẩu — đừng chia sẻ. \
             Webhook chỉ gửi tin nhắn, không gửi được lệnh.",
        );
        ui.add_space(8.0);
        if !self.config.webhook_id.is_empty() {
            ui.label(format!(
                "Webhook đã lưu: {} (ID {})",
                self.config.webhook_display_name(),
                self.config.webhook_id
            ));
        }
        ui.add_space(4.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.webhook_url_input)
                .password(true)
                .hint_text("dán webhook URL vào đây"),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if theme::ghost_button(ui, "Kiểm tra webhook").clicked() {
                let url = self.webhook_url_input.clone();
                self.check_webhook(url);
            }
            if theme::primary_button(ui, "Lưu webhook").clicked() {
                let input = self.webhook_url_input.trim().to_string();
                if input.is_empty() {
                    self.set_status("Webhook URL đang trống.");
                } else {
                    // Set the mode before saving so the helper's
                    // save_config persists it; restore on failure.
                    let prev_mode = self.config.send_mode;
                    self.config.send_mode = SendMode::Webhook;
                    if self.save_pasted_webhook() {
                        // F-GUI-1: refresh so the health card
                        // reflects webhook mode, not the
                        // startup-time token-mode warning.
                        self.refresh_health();
                        self.screen = Screen::Dashboard;
                    } else {
                        self.config.send_mode = prev_mode;
                    }
                }
            }
        });
        let check_msg = self
            .webhook_check_status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        if !check_msg.is_empty() {
            ui.add_space(4.0);
            ui.label(check_msg);
        }
    }

    /// Onboarding — user-token (self-bot) path. Kept verbatim, including
    /// the ToS warning: this mode carries a ban risk.
    pub(super) fn show_onboarding_token(&mut self, ui: &mut egui::Ui) {
        // Red ToS warning (kept verbatim, now in a red-bordered card).
        theme::danger_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("CẢNH BÁO — ĐỌC TRƯỚC")
                    .color(theme::palette().danger)
                    .text_style(egui::TextStyle::Name("SectionTitle".into())),
            );
            ui.label(
                "Tự động hóa tài khoản Discord thường (self-bot) bị cấm bởi \
                 Điều khoản Dịch vụ của Discord và có thể dẫn tới KHÓA VĨNH VIỄN \
                 tài khoản. Nicord không đảm bảo bạn sẽ không bao giờ bị khóa. \
                 Hãy dùng tài khoản PHỤ, không bao giờ dùng tài khoản chính.",
            );
        });
        ui.add_space(10.0);
        ui.checkbox(
            &mut self.tos_checked,
            "Tôi hiểu rủi ro và tự chịu trách nhiệm cho tài khoản của mình.",
        );
        ui.add_space(10.0);
        theme::section_title(ui, "Bước 1 — Token Discord của bạn");
        ui.label("Dán một lần, lưu mã hóa trên máy.");
        ui.label("Tự lấy từ Discord như token dành cho nhà phát triển. Không bao giờ chia sẻ với bất kỳ ai — kể cả hỗ trợ của Nicord.");
        if !self.config.token_last4.is_empty() {
            // token_last4 holds ONLY the last 4 chars (never the full token);
            // mask_token shows at most those 4, so even an old config that
            // still contains a full token can never leak it on screen.
            ui.label(format!(
                "Token đã lưu: {}",
                mask_token(&self.config.token_last4)
            ));
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.token_input)
                    .password(true)
                    .hint_text("dán token Discord vào đây"),
            );
            if theme::primary_button(ui, "Lưu token").clicked() {
                if self.token_input.trim().is_empty() {
                    self.set_status("Token đang trống.");
                } else {
                    match store_secret(ENTRY_ACCOUNT_TOKEN, self.token_input.trim()) {
                        Ok(enc) => {
                            // SECURITY: store ONLY the last 4 chars for display.
                            // The full token must never be written to config.json
                            // in plaintext (Spec §9).
                            let tok = self.token_input.trim();
                            self.config.token_last4 = tok
                                .chars()
                                .rev()
                                .take(4)
                                .collect::<Vec<_>>()
                                .into_iter()
                                .rev()
                                .collect();
                            self.config.encrypted_token = enc;
                            self.config.tos_accepted = self.tos_checked;
                            self.config.send_mode = SendMode::UserToken;
                            if let Err(e) = save_config(&self.config) {
                                self.set_status(&format!("Không lưu được cấu hình: {e}"));
                            } else {
                                self.token_input.clear();
                                // F-GUI-1: same staleness as the webhook
                                // path — refresh before showing Dashboard.
                                self.refresh_health();
                                self.screen = Screen::Dashboard;
                                self.set_status_with_kind(
                                    "Đã lưu token (mã hóa, chỉ trên máy này).",
                                    crate::theme::BannerKind::Success,
                                );
                            }
                        }
                        Err(e) => self.set_status(&format!("Không mã hóa được token: {e}")),
                    }
                }
            }
        });
    }
}
