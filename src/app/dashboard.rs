use super::*;

impl NicordApp {
    /// Left sidebar: brand, nav, today status card, Emergency Stop.
    /// Next-run times for all scenarios, via the display cache.
    /// Each screen calls this once per frame and looks up from the
    /// map, instead of running the (potentially ~38 ms) cron scan
    /// once per row per call site.
    pub(super) fn cached_next_runs(
        &mut self,
    ) -> std::collections::HashMap<String, chrono::DateTime<chrono::Local>> {
        let scenarios = self
            .scenarios
            .lock()
            .map(|l| l.to_vec())
            .unwrap_or_default();
        self.next_run_cache
            .next_runs(&scenarios, chrono::Local::now())
    }

    /// Cached destinations list (5 s TTL, invalidated on writes).
    /// Retains the previous cached list on transient DB errors and
    /// backs off for the TTL instead of retrying every frame.
    pub(super) fn cached_destinations(&mut self) -> Vec<Destination> {
        if self.destinations_updated.elapsed() >= std::time::Duration::from_secs(5) {
            if let Ok(dests) = self.store.load_destinations() {
                self.destinations_cache = dests;
            }
            self.destinations_updated = std::time::Instant::now();
        }
        self.destinations_cache.clone()
    }

    pub(super) fn invalidate_destinations_cache(&mut self) {
        self.destinations_updated =
            std::time::Instant::now() - std::time::Duration::from_secs(3600);
        self.timeline_updated = std::time::Instant::now() - std::time::Duration::from_secs(3600);
    }

    pub(super) fn invalidate_logs_cache(&mut self) {
        self.logs_cache_updated = std::time::Instant::now() - std::time::Duration::from_secs(3600);
        self.sent_today_updated = std::time::Instant::now() - std::time::Duration::from_secs(3600);
        self.activity_updated = std::time::Instant::now() - std::time::Duration::from_secs(3600);
    }

    /// Recompute the Dashboard timeline at most every 30 s. The
    /// computation walks each enabled scenario's schedule forward
    /// (a sparse cron costs ~38 ms per step), so it must not run
    /// every frame; 30 s staleness is invisible on a 7-day view.
    pub(super) fn refresh_timeline(&mut self) {
        if self.timeline_updated.elapsed() < std::time::Duration::from_secs(30) {
            return;
        }
        let scenarios = self
            .scenarios
            .lock()
            .map(|l| l.to_vec())
            .unwrap_or_default();
        let destinations = self.cached_destinations();
        let sent_by_dest = self.sent_by_dest_cache.clone();
        let is_webhook = self.config.send_mode == SendMode::Webhook;
        let global_cap = self.config.global_daily_cap;
        self.timeline_cache = crate::timeline::upcoming_runs(
            &scenarios,
            &destinations,
            is_webhook,
            &sent_by_dest,
            global_cap,
            chrono::Local::now(),
            7,
            10,
            20,
        );
        self.timeline_updated = std::time::Instant::now();
    }

    /// Recompute the Dashboard "recent activity" list at most
    /// every 30 s (same cadence as the timeline): one small
    /// indexed query (`ORDER BY id DESC LIMIT 5`), never per frame.
    pub(super) fn refresh_activity(&mut self) {
        if self.activity_updated.elapsed() < std::time::Duration::from_secs(30) {
            return;
        }
        self.activity_cache = self
            .store
            .query_logs(5, "", None, None, None)
            .unwrap_or_default();
        self.activity_updated = std::time::Instant::now();
    }

    /// 7-day sent/failed bar chart, hand-drawn with the egui
    /// painter (no chart dependency). Days with no history show
    /// no bars; the value labels show exact counts.
    pub(super) fn show_week_chart(&self, ui: &mut egui::Ui) {
        let counts = &self.week_counts_cache;
        let today = chrono::Utc::now().date_naive();
        let mut days: Vec<(String, u32, u32)> = Vec::new();
        for back in (0..7).rev() {
            let d = today - chrono::Duration::days(back);
            let key = d.format("%Y-%m-%d").to_string();
            let (s, f) = counts
                .iter()
                .find(|(k, _, _)| *k == key)
                .map(|(_, s, f)| (*s, *f))
                .unwrap_or((0, 0));
            days.push((d.format("%d/%m").to_string(), s, f));
        }
        let max = days.iter().map(|(_, s, f)| (*s).max(*f)).max().unwrap_or(0);
        if max == 0 {
            theme::muted(ui, "Chưa có lịch sử gửi trong 7 ngày qua.");
            return;
        }
        let height = 110.0;
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), height),
            egui::Sense::hover(),
        );
        let painter = ui.painter_at(rect);
        let palette = theme::palette();
        let small = egui::TextStyle::Small.resolve(ui.style());
        let slot = rect.width() / 7.0;
        let label_h = 16.0;
        let top_pad = 14.0;
        let plot_h = height - label_h - top_pad;
        let base = rect.top() + top_pad + plot_h;
        for (i, (label, sent, failed)) in days.iter().enumerate() {
            let cx = rect.left() + (i as f32 + 0.5) * slot;
            let bar_w = (slot * 0.32).min(22.0);
            let gap = 3.0;
            let sent_h = plot_h * (*sent as f32 / max as f32);
            let failed_h = plot_h * (*failed as f32 / max as f32);
            painter.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(cx - bar_w - gap / 2.0, base - sent_h),
                    egui::vec2(bar_w, sent_h),
                ),
                2.0,
                palette.success,
            );
            painter.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(cx + gap / 2.0, base - failed_h),
                    egui::vec2(bar_w, failed_h),
                ),
                2.0,
                palette.danger,
            );
            if *sent > 0 {
                painter.text(
                    egui::pos2(cx - bar_w / 2.0 - gap / 2.0, base - sent_h - 2.0),
                    egui::Align2::CENTER_BOTTOM,
                    sent.to_string(),
                    small.clone(),
                    palette.text,
                );
            }
            if *failed > 0 {
                painter.text(
                    egui::pos2(cx + bar_w / 2.0 + gap / 2.0, base - failed_h - 2.0),
                    egui::Align2::CENTER_BOTTOM,
                    failed.to_string(),
                    small.clone(),
                    palette.text,
                );
            }
            painter.text(
                egui::pos2(cx, rect.bottom() - 2.0),
                egui::Align2::CENTER_BOTTOM,
                label,
                small.clone(),
                palette.text_muted,
            );
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new("■").color(palette.success));
            ui.label("Đã gửi");
            ui.add_space(12.0);
            ui.label(RichText::new("■").color(palette.danger));
            ui.label("Thất bại");
        });
    }

    pub(super) fn show_sidebar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(theme::semibold("Nicord", 22.0).color(theme::palette().text));
            ui.label(RichText::new("•").size(22.0).color(theme::ACCENT_LIGHT));
        });
        ui.label(
            RichText::new("Gửi tin nhắn Discord tự động")
                .small()
                .color(theme::palette().text_muted),
        );
        ui.add_space(12.0);
        // The navigation block scrolls within the space left after
        // reserving the footer: at a 600 px window the brand + nav
        // + footer exceed the panel height and the bottom-up
        // footer pushed Emergency Stop below the window edge
        // (verified by screenshot). The reserve (140 px) covers
        // the one-line today card + gap + 40 px button with margin;
        // at normal heights the nav fits and nothing scrolls.
        let nav_max_height = (ui.available_height() - 140.0).max(120.0);
        egui::ScrollArea::vertical()
            .id_salt("scroll_sidebar_nav")
            .max_height(nav_max_height)
            .show(ui, |ui| {
                if self.screen != Screen::Onboarding {
                    // Navigation groups: the daily workspace first, system
                    // settings separated below — the information
                    // architecture from the redesign audit.
                    theme::nav_section_label(ui, "KHÔNG GIAN LÀM VIỆC");
                    ui.add_space(4.0);
                    for (label, screen) in [
                        (t(self.lang(), "nav.dashboard"), Screen::Dashboard),
                        (t(self.lang(), "nav.builder"), Screen::Builder),
                        (t(self.lang(), "nav.destinations"), Screen::Destinations),
                        (t(self.lang(), "nav.logs"), Screen::Logs),
                    ] {
                        if theme::nav_button_v2(ui, label, self.screen == screen).clicked() {
                            self.screen = screen;
                        }
                        ui.add_space(4.0);
                    }
                    theme::nav_separator(ui);
                    theme::nav_section_label(ui, "HỆ THỐNG");
                    ui.add_space(4.0);
                    if theme::nav_button_v2(
                        ui,
                        t(self.lang(), "nav.settings"),
                        self.screen == Screen::Settings,
                    )
                    .clicked()
                    {
                        self.screen = Screen::Settings;
                    }
                } else {
                    ui.label(
                        RichText::new("Hoàn tất thiết lập để tiếp tục")
                            .small()
                            .color(theme::palette().text_muted),
                    );
                }
            });
        // Bottom of the sidebar: today status, then Emergency Stop last.
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            if ui
                .add_sized(
                    [ui.available_width(), 40.0],
                    egui::Button::new(RichText::new("Dừng khẩn cấp").color(theme::WHITE))
                        .fill(theme::palette().danger),
                )
                .clicked()
            {
                self.engine.stop_all();
                self.set_status_with_kind(
                    "DỪNG KHẨN CẤP — mọi hàng đợi đã dừng.",
                    crate::theme::BannerKind::Danger,
                );
            }
            ui.add_space(8.0);
            theme::card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                // The footer uses a bottom-up layout, so force the card's
                // own contents back to top-down (otherwise "Hôm nay" would
                // render at the bottom of the card).
                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                    // Audit M5/H4: the card used to hold the title, a
                    // progress bar, the reset line, the engine status,
                    // the scenario count and the next run — taller than
                    // the footer reserve, so the 5th nav item hid below
                    // the sidebar fold at 900x600. One line now; the
                    // status and next run live on the Dashboard, and
                    // the sent-today count lives here only.
                    ui.label(theme::semibold("Hôm nay", 14.0));
                    ui.label(
                        RichText::new(format!("Đã gửi hôm nay: {} / 300", self.sent_today)).small(),
                    );
                });
            });
        });
    }

    /// Destination card (QoL Q2/Q4): one card for the active
    /// destination — health + last check (webhook mode), last send,
    /// persisted failures today, and the next scheduled run.
    pub(super) fn show_destination_card(
        &mut self,
        ui: &mut egui::Ui,
        next_text: &str,
        next_runs: &std::collections::HashMap<String, chrono::DateTime<chrono::Local>>,
    ) {
        let is_webhook = self.config.send_mode == SendMode::Webhook;
        let failed_today = self.failed_today;
        let last_send = self
            .last_send_time_cache
            .clone()
            .unwrap_or_else(|| "Chưa gửi lần nào".to_string());
        if self.engine.is_globally_paused() {
            theme::card(ui, |ui| {
                ui.label(
                    RichText::new(
                        "Discord yêu cầu chờ toàn cục (429) — mọi đích đến đang tạm chờ, sẽ tự tiếp tục.",
                    )
                    .color(theme::palette().danger),
                );
            });
            ui.add_space(8.0);
        }
        let dests = if is_webhook {
            self.cached_destinations()
        } else {
            Vec::new()
        };
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "dash.destination"));
            if is_webhook {
                if dests.is_empty() {
                    theme::muted(
                        ui,
                        "Chưa có đích đến nào — thêm một webhook trong Đích đến.",
                    );
                }
                for dest in &dests {
                    let sent = self.sent_by_dest_cache.get(&dest.id).copied().unwrap_or(0);
                    let state_color = if !dest.enabled {
                        theme::palette().text_secondary
                    } else if dest.failure_state.is_paused() {
                        theme::palette().danger
                    } else {
                        theme::palette().success
                    };
                    let state_text = if !dest.enabled {
                        "Đã tắt"
                    } else {
                        dest.failure_state.label()
                    };
                    ui.horizontal(|ui| {
                        ui.label(theme::semibold(&dest.display_name(), 15.0));
                        ui.label(RichText::new(state_text).color(state_color));
                        theme::muted(ui, &format!("đã gửi hôm nay: {sent}"));
                    });
                    // Next run for this destination (Q7), with the
                    // scenario's timezone shown.
                    let next_for_dest = self.scenarios.lock().map(|l| {
                        l.iter()
                            .filter(|s| {
                                s.enabled && s.destination_ids.iter().any(|id| id == &dest.id)
                            })
                            .filter_map(|s| next_runs.get(&s.id).map(|t| (*t, s.timezone.clone())))
                            .min_by_key(|(t, _)| *t)
                    });
                    if let Ok(Some((t, tz))) = next_for_dest {
                        theme::muted(
                            ui,
                            &format!("Lịch tới: {} ({})", t.format("%d/%m %H:%M"), tz),
                        );
                    }
                    if dest.failure_state.is_paused() && !dest.last_error.is_empty() {
                        theme::muted(ui, &format!("Lỗi: {}", dest.last_error));
                    }
                }
            } else {
                ui.label(format!(
                    "Tài khoản: {}",
                    mask_token(&self.config.token_last4)
                ));
            }
            theme::muted(ui, &format!("Gửi gần nhất: {last_send}"));
            theme::muted(ui, &format!("Thất bại hôm nay: {failed_today}"));
            theme::muted(ui, &format!("Lịch tới: {next_text}"));
        });
    }

    pub(super) fn show_dashboard(&mut self, ui: &mut egui::Ui) {
        let next_runs = self.cached_next_runs();
        // Dashboard figures, computed once up front: the engine
        // card, the metric row, and the export action all read
        // these. (count_status_today is one indexed scan.)
        let count = self.scenarios.lock().map(|l| l.len()).unwrap_or(0);
        let running = self
            .engine
            .running
            .load(std::sync::atomic::Ordering::SeqCst);
        // `.ok().flatten()` drops the lock guard (and the
        // poison-error carrier) immediately: holding the `Result`
        // would keep `self.scenarios` borrowed until the end of
        // this function and block later `&mut self` calls.
        // Next run across ENABLED scenarios only (a disabled
        // scenario never fires, so its time must not show here),
        // with the scenario's timezone labelled — the time alone
        // misled the audit into reading a UTC render as a wrong
        // time (the value was correct; the zone was unstated).
        let next_text = self
            .scenarios
            .lock()
            .map(|l| {
                l.iter()
                    .filter(|s| s.enabled)
                    .filter_map(|s| {
                        next_runs
                            .get(&s.id)
                            .copied()
                            .map(|t| (t, s.timezone.clone()))
                    })
                    .min_by_key(|(t, _)| *t)
            })
            .ok()
            .flatten()
            .map(|(t, tz)| format!("{} ({})", t.format("%d/%m %H:%M"), tz))
            .unwrap_or_else(|| "—".to_string());
        // Success rate uses persisted counts for both sides: sent
        // today AND failed today come from the log, so restarting the
        // app cannot reset the rate to 100%. (The session-only
        // failure counter still exists on the engine for live
        // status; the "Deleted" card below is honestly labeled
        // session-only.)
        let failed = self.failed_today;
        let deleted = self.engine.deleted_count();
        let total = self.sent_today + failed;
        let success_pct = if total == 0 {
            None
        } else {
            Some(self.sent_today as f64 * 100.0 / total as f64)
        };
        let elapsed_min = self.engine.started_at.elapsed().as_secs_f64() / 60.0;
        let rate_per_min = if elapsed_min > 0.0 {
            self.sent_today as f64 / elapsed_min
        } else {
            0.0
        };
        // F-GUI-4 + A56-PR14-05: show whichever engine pause
        // (3-error or global 429) has longer left, with countdown,
        // instead of a misleading "Running".
        let engine_status = if let Some(left) = self.engine_pause_label() {
            format!("Tạm dừng ({left})")
        } else if running {
            "Đang chạy".to_string()
        } else {
            "Đã dừng".to_string()
        };

        // Send mode + destination, so the user always knows how sends go out.
        let mode_text = match self.config.send_mode {
            SendMode::Webhook => format!(
                "Chế độ: Webhook — {} (ID {})",
                self.config.webhook_display_name(),
                self.config.webhook_id
            ),
            SendMode::UserToken => format!(
                "Chế độ: Tài khoản — {}",
                mask_token(&self.config.token_last4)
            ),
        };

        // SECTION 1 — Engine control, first on the Dashboard:
        // status, start/stop, and how sends go out. (Redesign: the
        // old "Hành động" card sat fourth, below the fold.)
        theme::card(ui, |ui| {
            theme::section_header(
                ui,
                "Điều khiển gửi tin",
                "Trạng thái hệ thống gửi tin và cách tin nhắn được gửi đi.",
            );
            ui.horizontal(|ui| {
                let kind = if self.engine_pause_label().is_some() {
                    theme::BadgeKind::Warning
                } else if running {
                    theme::BadgeKind::Success
                } else {
                    theme::BadgeKind::Muted
                };
                // Phase-2: status_chip có nền tint màu rõ hơn badge viền
                theme::status_chip(ui, &engine_status, kind);
                ui.label(
                    RichText::new(&mode_text)
                        .small()
                        .color(theme::palette().text_secondary),
                );
            });
            ui.add_space(6.0);
            // Wrapped, NOT plain horizontal: a vertical-only
            // ScrollArea follows its content's width (egui
            // auto_shrink), so one row wider than the viewport
            // widens the whole Dashboard — the metric columns
            // below then divide the widened width and the 4th
            // card slides off-screen (verified by debug probe:
            // content min_rect reached x=1233 on a 1100 px
            // window). The test-send label carries up to 24
            // chars of scenario name, so this row must wrap.
            ui.horizontal_wrapped(|ui| {
                if theme::primary_button(ui, "Chạy").clicked() {
                    self.start_engine();
                }
                if ui.button("Dừng").clicked() {
                    self.engine.stop_all();
                    self.set_status_with_kind("Đã dừng.", crate::theme::BannerKind::Info);
                }
                let test_label = match self.test_send_target() {
                    Some(s) => {
                        let name: String = s.name.chars().take(24).collect();
                        format!("Gửi thử '{name}' (gửi tin nhắn THẬT)")
                    }
                    None => "Gửi thử (gửi tin nhắn THẬT)".to_string(),
                };
                if ui.button(test_label).clicked() {
                    self.test_send();
                }
                if ui.button("Thu nhỏ (vẫn chạy nền)").clicked() {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                if ui.button("Export thống kê (.json)").clicked() {
                    let stats = serde_json::json!({
                        "sent_today": self.sent_today,
                        "failed_this_session": failed,
                        "deleted_this_session": deleted,
                        "success_rate_pct": success_pct,
                        "sends_per_min": rate_per_min,
                        "uptime_secs": self.engine.started_at.elapsed().as_secs(),
                        "generated_at_utc": chrono::Utc::now().to_rfc3339(),
                    });
                    let path = config_dir().join(format!(
                        "nicord-stats-{}.json",
                        chrono::Utc::now().format("%Y%m%d-%H%M%S")
                    ));
                    let result = serde_json::to_string_pretty(&stats)
                        .map_err(|e| e.to_string())
                        .and_then(|j| std::fs::write(&path, j).map_err(|e| e.to_string()));
                    match result {
                        Ok(()) => {
                            restrict_permissions(&path);
                            self.set_status_with_kind(
                                &format!("Đã xuất thống kê ra {}", path.display()),
                                crate::theme::BannerKind::Success,
                            )
                        }
                        Err(e) => self.set_status_with_kind(
                            &format!("Xuất thất bại: {e}"),
                            crate::theme::BannerKind::Danger,
                        ),
                    }
                }
            });
            ui.add_space(6.0);
            #[cfg(target_os = "windows")]
            let tray_note = if self.config.tray_enabled {
                "Đóng cửa sổ sẽ ẩn Nicord xuống khay — vẫn chạy nền."
            } else {
                "Lưu ý: bật “Khay hệ thống” trong Cài đặt để ẩn Nicord xuống khay khi đóng."
            };
            #[cfg(not(target_os = "windows"))]
            let tray_note = "Không có khay hệ thống — để cửa sổ mở, đóng cửa sổ sẽ dừng việc chạy.";
            theme::muted(ui, tray_note);
            theme::divider(ui);
            ui.add_space(6.0);
            theme::kv_row(ui, "Lần chạy tới", &next_text);
            if running {
                let up = self.engine.started_at.elapsed();
                let up_text = if up.as_secs() >= 3600 {
                    format!(
                        "{} giờ {} phút",
                        up.as_secs() / 3600,
                        (up.as_secs() % 3600) / 60
                    )
                } else if up.as_secs() >= 60 {
                    format!("{} phút", up.as_secs() / 60)
                } else {
                    format!("{} giây", up.as_secs())
                };
                theme::kv_row(ui, "Đang chạy được", &up_text);
            }
        });
        ui.add_space(12.0);
        // M2: a failed last-run save is surfaced live — the
        // engine remembers the last persistence error, and it
        // joins the startup issues in this card until a save
        // succeeds. (Startup issues refresh only on events;
        // this one must appear within a frame of the failure.)
        let persist_issue = self.engine.last_persist_error().map(|e| {
            crate::health::HealthIssue {
                severity: crate::health::Severity::Warning,
                message: format!(
                    "Không lưu được trạng thái gửi ({e}) — nếu app tắt đột ngột, một lịch có thể gửi lặp lại. Kiểm tra ổ đĩa và quyền ghi."
                ),
                target: None,
            }
        });
        // Startup health report (Q15): shown until dismissed.
        if !self.health_dismissed && (!self.health_issues.is_empty() || persist_issue.is_some()) {
            let mut jump_to: Option<Screen> = None;
            let mut dismiss = false;
            let mut recheck = false;
            theme::card(ui, |ui| {
                theme::section_title(ui, "Tình trạng khởi động");
                for issue in self.health_issues.iter().chain(persist_issue.iter()) {
                    let (label, kind) = match issue.severity {
                        crate::health::Severity::Error => ("Lỗi", theme::BadgeKind::Danger),
                        crate::health::Severity::Warning => ("Chú ý", theme::BadgeKind::Warning),
                        crate::health::Severity::Info => ("Gợi ý", theme::BadgeKind::Info),
                    };
                    // Badge + message on one row (the message wraps
                    // at the remaining width), the jump button on
                    // its own row below: badge + message + button in
                    // one horizontal overflowed the viewport and —
                    // via the ScrollArea content-width feedback
                    // loop — pushed the metric cards off-screen
                    // (verified by debug probe).
                    ui.horizontal(|ui| {
                        theme::badge(ui, label, kind);
                        ui.add(egui::Label::new(&issue.message).wrap());
                    });
                    if let Some(target) = issue.target {
                        let (screen, text) = match target {
                            crate::health::HealthTarget::Destinations => {
                                (Screen::Destinations, "Đi tới Đích đến")
                            }
                            crate::health::HealthTarget::Builder => {
                                (Screen::Builder, "Đi tới Soạn kịch bản")
                            }
                            crate::health::HealthTarget::Settings => {
                                (Screen::Settings, "Đi tới Cài đặt")
                            }
                        };
                        ui.horizontal(|ui| {
                            ui.add_space(52.0);
                            if theme::ghost_button(ui, text).clicked() {
                                jump_to = Some(screen);
                            }
                        });
                    }
                }
                ui.horizontal(|ui| {
                    if theme::ghost_button(ui, "Đã hiểu").clicked() {
                        dismiss = true;
                    }
                    if theme::ghost_button(ui, "Kiểm tra lại").clicked() {
                        recheck = true;
                    }
                });
            });
            ui.add_space(12.0);
            if dismiss {
                self.health_dismissed = true;
            }
            if recheck {
                self.refresh_health();
            }
            if let Some(screen) = jump_to {
                self.screen = screen;
            }
        }
        // SECTION 3 — Key metrics: the numbers that answer "how is
        // today going". (Audit H4 giữ nguyên: KHÔNG có card "Đã gửi
        // hôm nay" ở đây — số đó chỉ sống ở sidebar. Phase-3 review
        // fix cubic P2: card 1 là "Thất bại hôm nay" như bản gốc
        // trước Phase 2, không có progress bar — xem comment trong
        // cột dưới.)
        let enabled_count = self
            .scenarios
            .lock()
            .map(|l| l.iter().filter(|s| s.enabled).count())
            .unwrap_or(0);
        ui.columns(3, |cols| {
            // Phase-3: mỗi metric một màu đúng ngữ nghĩa (review
            // cubic P3) — không dùng chung ngưỡng 90% warning.
            // Card "Thất bại" không có progress bar: tỉ lệ thất bại
            // cao là XẤU, không có màu "tốt" để tô — để trống.
            theme::metric_card_with_progress(
                &mut cols[0],
                "Thất bại hôm nay",
                &failed.to_string(),
                "từ lịch sử gửi",
                None,
                theme::ProgressColor::Accent,
            );
            theme::metric_card_with_progress(
                &mut cols[1],
                "Tỉ lệ thành công",
                &success_pct
                    .map(|p| format!("{p:.0}%"))
                    .unwrap_or_else(|| "—".to_string()),
                "đã gửi / tổng số lần gửi",
                success_pct.map(|p| (p / 100.0) as f32),
                theme::ProgressColor::Success,
            );
            theme::metric_card_with_progress(
                &mut cols[2],
                "Kịch bản đang bật",
                &format!("{enabled_count} / {count}"),
                "kịch bản",
                if count > 0 {
                    Some(enabled_count as f32 / count as f32)
                } else {
                    None
                },
                theme::ProgressColor::Accent,
            );
        });
        ui.add_space(4.0);
        theme::muted(
            ui,
            &format!("Tốc độ gửi {rate_per_min:.1}/phút • Đã xóa {deleted} (phiên này)"),
        );
        ui.add_space(12.0);
        // Destination card (QoL Q2/Q4): health, last check, last send,
        // and persisted failure count for the active destination.
        self.show_destination_card(ui, &next_text, &next_runs);
        ui.add_space(12.0);
        ui.add_space(12.0);
        // Upcoming-sends timeline (Group 1): the next 20 runs
        // across enabled scenarios, with blocked-run warnings.
        self.refresh_timeline();
        let timeline = self.timeline_cache.clone();
        let mut jump_to: Option<String> = None;
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "dash.timeline"));
            if timeline.is_empty() {
                theme::muted(
                    ui,
                    "Không có lịch gửi nào trong 7 ngày tới — bật một kịch bản để xem tại đây.",
                );
            } else {
                for run in &timeline {
                    ui.horizontal(|ui| {
                        ui.label(run.at.format("%d/%m %H:%M").to_string());
                        ui.label(&run.scenario_name);
                        if !run.destination_name.is_empty() {
                            theme::muted(ui, &format!("tới {}", run.destination_name));
                        }
                        if let Some(reason) = &run.blocked {
                            ui.label(
                                RichText::new(format!("sẽ bỏ qua: {reason}"))
                                    .color(theme::palette().warning)
                                    .small(),
                            );
                        }
                        if ui
                            .small_button(t(self.lang(), "dash.timeline_edit"))
                            .clicked()
                        {
                            jump_to = Some(run.scenario_id.clone());
                        }
                    });
                }
                ui.label(
                    RichText::new("Dự đoán từ lịch và cài đặt hiện tại.")
                        .small()
                        .color(theme::palette().text_muted),
                )
                .on_hover_text(
                    "Giới hạn ngày chỉ tính cho hôm nay, cooldown 429 và giờ ngủ đêm không được tính.",
                );
            }
        });
        if let Some(id) = jump_to {
            if let Ok(list) = self.scenarios.lock() {
                if let Some(i) = list.iter().position(|s| s.id == id) {
                    self.selected = Some(i);
                    self.screen = Screen::Builder;
                }
            }
        }
        ui.add_space(12.0);
        // SECTION 5 — Recent activity: the 5 newest log rows, from
        // the 30 s activity cache. Same data as Logs, newest first;
        // details stay secret-scrubbed exactly like the Logs screen.
        self.refresh_activity();
        let activity = self.activity_cache.clone();
        theme::card(ui, |ui| {
            theme::section_header(
                ui,
                "Hoạt động gần đây",
                "5 lần gửi mới nhất. Xem đầy đủ trong Lịch sử.",
            );
            if activity.is_empty() {
                theme::empty_state_with_action(
                    ui,
                    "Chưa có hoạt động nào",
                    "Lịch sử gửi sẽ hiện ở đây sau lần gửi đầu tiên.",
                    "Bật engine và chạy lần đầu để thấy kết quả tại đây.",
                );
            } else {
                for row in &activity {
                    ui.horizontal(|ui| {
                        let kind = match row.status.as_str() {
                            "sent" | "edited" => theme::BadgeKind::Success,
                            "failed" => theme::BadgeKind::Danger,
                            "deleted" => theme::BadgeKind::Muted,
                            _ => theme::BadgeKind::Muted,
                        };
                        theme::status_chip(ui, log_status_label(&row.status), kind);
                        ui.label(
                            RichText::new(&row.created_at)
                                .small()
                                .color(theme::palette().text_muted),
                        );
                        ui.label(&row.scenario_name);
                        theme::muted(ui, &scrub_secrets(&row.detail));
                    });
                }
            }
            ui.add_space(4.0);
            if theme::ghost_button(ui, "Xem tất cả trong Lịch sử").clicked() {
                self.screen = Screen::Logs;
            }
        });
        ui.add_space(12.0);
        // Scenario list.
        theme::card(ui, |ui| {
            theme::section_title(ui, "Kịch bản");
            let rows: Vec<(usize, String, bool, String, String)> = self
                .scenarios
                .lock()
                .map(|l| {
                    l.iter()
                        .enumerate()
                        .map(|(i, s)| {
                            let next = next_runs
                                .get(&s.id)
                                .map(|t| {
                                    format!("tới {} ({})", t.format("%Y-%m-%d %H:%M"), s.timezone)
                                })
                                .unwrap_or_default();
                            (
                                i,
                                s.name.clone(),
                                s.enabled,
                                s.schedule.as_ref().map(|sc| sc.label()).unwrap_or_default(),
                                next,
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            if rows.is_empty() {
                theme::empty_state_with_action(
                    ui,
                    "Chưa có kịch bản nào",
                    "Tạo kịch bản đầu tiên để bắt đầu gửi tin tự động.",
                    "Bấm vào \"Kịch bản\" trên thanh bên để tạo mới.",
                );
                ui.add_space(4.0);
                if theme::primary_button(ui, "Tạo kịch bản").clicked() {
                    self.screen = Screen::Builder;
                }
            } else {
                let mut edit: Option<usize> = None;
                for (i, name, enabled, schedule, next) in &rows {
                    ui.horizontal(|ui| {
                        // Phase-2: status_chip có nền tint màu
                        theme::status_chip(
                            ui,
                            if *enabled {
                                "Đang bật"
                            } else {
                                "Đang tắt"
                            },
                            if *enabled {
                                theme::BadgeKind::Success
                            } else {
                                theme::BadgeKind::Muted
                            },
                        );
                        ui.label(theme::semibold(name, 15.0));
                        ui.label(
                            RichText::new(format!("{schedule}  {next}"))
                                .small()
                                .color(theme::palette().text_muted),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::ghost_button(ui, "Sửa").clicked() {
                                edit = Some(*i);
                            }
                        });
                    });
                    ui.separator();
                }
                if let Some(i) = edit {
                    self.selected = Some(i);
                    self.screen = Screen::Builder;
                }
            }
        });
        ui.add_space(12.0);
        // 7-day sent/failed chart (Group 1).
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "dash.week_chart"));
            self.show_week_chart(ui);
        });
    }
}
