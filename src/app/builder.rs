use super::*;

impl NicordApp {
    pub(super) fn show_builder(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Thêm bước, bấm vào bước để sửa chi tiết. Kiểm tra hợp lệ chỉ kiểm tra, không gửi.",
        );
        ui.add_space(12.0);
        // Responsive two columns: scenario list | editor. The old
        // `ui.columns(2, …)` split the width 50/50 with only the
        // default thin gutter, so the two cards sat pressed against
        // the centre line while the mostly-empty list took as much
        // room as the dense editor. The list now takes ~35% of the
        // content width, clamped to 240–320 px, the editor takes
        // the rest, and a clear 14 px gutter separates them. The
        // rects are allocated explicitly instead of a horizontal
        // flow, so the gutter is exact — a horizontal flow would
        // add its own item spacing on top of it. (egui
        // `allocate_new_ui` advances the parent cursor to just
        // below the rect, so no extra spacing call is needed.)
        let gap = 14.0;
        let area = ui.available_rect_before_wrap();
        let mut list_w = (area.width() * 0.35).clamp(240.0, 320.0);
        // Safety net for windows shrunk far below the tested sizes:
        // never let the editor drop under 200 px — shrink the list
        // instead of clipping the editor past the right edge.
        if area.width() - list_w - gap < 200.0 {
            list_w = (area.width() - gap - 200.0).max(160.0);
        }
        let editor_w = (area.width() - list_w - gap).max(200.0);
        let list_rect = egui::Rect::from_min_size(area.min, egui::vec2(list_w, area.height()));
        let editor_rect = egui::Rect::from_min_size(
            egui::pos2(area.min.x + list_w + gap, area.min.y),
            egui::vec2(editor_w, area.height()),
        );
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(list_rect), |ui| {
            // Distinct id_salts: two ScrollAreas in one frame must not
            // share an auto ID (egui debug-clash warnings + shared scroll
            // state).
            egui::ScrollArea::vertical()
                .id_salt("builder_list")
                .show(ui, |ui| {
                    self.show_builder_list(ui);
                });
        });
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(editor_rect), |ui| {
            let selected = self.selected;
            match selected {
                Some(i) => {
                    // Height reserved for the pinned action bar, so
                    // the editor ScrollArea stops above it. The bar
                    // is ONE row now (audit H1/M8: validate + an
                    // "add step" menu; import/export moved to the
                    // Messages tab's File menu), so 72 px covers it
                    // with margin. Too small and the bar slides past
                    // the window bottom at 900x600.
                    let action_h = 72.0;
                    let avail = ui.available_height();
                    egui::ScrollArea::vertical()
                        .id_salt("builder_editor")
                        .max_height((avail - action_h).max(140.0))
                        .show(ui, |ui| {
                            // Inset: the scroll bar overlays the
                            // content's right edge, so full-width
                            // cards hid their border and the last
                            // glyphs of wrapped lines under it
                            // (verified by screenshot).
                            ui.set_max_width((ui.available_width() - 14.0).max(200.0));
                            self.show_builder_editor(ui, i);
                        });
                    ui.add_space(8.0);
                    self.show_builder_actions(ui, i);
                }
                None => {
                    theme::card(ui, |ui| {
                        theme::section_title(ui, t(self.lang(), "builder.editor"));
                        theme::muted(
                            ui,
                            "Chọn một kịch bản bên trái để sửa, hoặc tạo mới trong danh sách.",
                        );
                    });
                }
            }
        });
    }

    /// Left column of the Builder: the scenario list.
    pub(super) fn show_builder_list(&mut self, ui: &mut egui::Ui) {
        theme::card(ui, |ui| {
            // Always stacked (field above the button): a one-row
            // field + button needs the field width computed from
            // the button's width, and the fixed reserve for it
            // (132 px) was already too small at 1100x700 (button
            // 130 px + 12 px spacing = 142 px), overflowing the
            // card by ~15 px and eating the gutter. A
            // right-to-left layout was tried instead and made it
            // worse: inside this ScrollArea the RTL row is
            // vertically centered and pushes the rest of the list
            // below the fold (egui 0.31 placer quirk with a
            // full-height available rect). Stacked, the row fits
            // at any width or UI scale, and the list column has
            // empty space below anyway.
            ui.add(
                egui::TextEdit::singleline(&mut self.new_scenario_name)
                    .hint_text("Tên kịch bản mới")
                    .desired_width(ui.available_width()),
            );
            ui.add_space(4.0);
            if theme::primary_button(ui, "+ Kịch bản mới").clicked() {
                self.create_scenario();
            }
            ui.add_space(8.0);
            // Search + bulk actions. Labels are resolved before the
            // row: the search field holds a &mut borrow of the query
            // while the row is built, so no `self` calls inside.
            let search_hint = t(self.lang(), "builder.search_hint");
            let enable_all_label = t(self.lang(), "builder.enable_all");
            let disable_all_label = t(self.lang(), "builder.disable_all");
            let mut bulk_enable = false;
            let mut bulk_disable = false;
            // F-GUI-2: the search field and the two bulk buttons used
            // to share one row with a fixed 170 px reserve, which the
            // buttons overflow at the default window width (the second
            // button slid under the editor panel). Two rows: the field
            // takes the full width, the buttons sit below it — robust
            // at any width, language, or UI scale.
            ui.add(
                egui::TextEdit::singleline(&mut self.builder_search)
                    .hint_text(search_hint)
                    .desired_width(ui.available_width()),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button(enable_all_label).clicked() {
                    bulk_enable = true;
                }
                if ui.button(disable_all_label).clicked() {
                    bulk_disable = true;
                }
            });
            ui.add_space(8.0);
            theme::section_title(ui, "Kịch bản của bạn");
            let mut selected = self.selected;
            let mut to_delete: Option<usize> = None;
            let mut to_toggle: Option<usize> = None;
            let mut to_clone: Option<usize> = None;
            // Delete confirmation (Group 1): deleting a scenario
            // used to happen on one click with no way back. The
            // first click now arms the confirm state (keyed by
            // scenario id, stable across list changes); the second
            // click deletes. Read once, before the list borrow.
            let mut to_arm_delete: Option<String> = None;
            let mut cancel_delete = false;
            let pending_del = self.pending_delete_scenario.clone();
            // Indices matching the search query, in list order. Bulk
            // actions apply to exactly these (what you see is what
            // you act on); indices stay valid because the list is
            // only mutated after this scope.
            let query = self.builder_search.clone();
            let mut visible: Vec<usize> = Vec::new();
            let total: usize;
            {
                let list = self.scenarios.lock().unwrap();
                total = list.len();
                if list.is_empty() {
                    theme::muted(ui, "Chưa có kịch bản nào — tạo kịch bản đầu tiên ở trên.");
                }
                for (i, s) in list.iter().enumerate() {
                    if scenario_matches_query(s, &query) {
                        visible.push(i);
                    }
                }
                if total > 0 && visible.is_empty() {
                    theme::muted(ui, "Không có kịch bản nào khớp với tìm kiếm.");
                }
                for &i in &visible {
                    let s = &list[i];
                    // Two rows: the name alone on the first row, the
                    // actions below it. Name + right-aligned actions
                    // in one row squeezed the name text at narrow
                    // windows (verified at 900 px: "Kich ban thu"
                    // rendered as "Kich ban"); a wrapping row did not
                    // help because the right-to-left action group
                    // reserves its width first.
                    if ui
                        .selectable_label(selected == Some(i), &s.name)
                        .on_hover_text(&s.name)
                        .clicked()
                    {
                        selected = Some(i);
                    }
                    // The delete control (arm → confirm/cancel) is
                    // shared by both row layouts below.
                    let mut delete_controls = |ui: &mut egui::Ui| {
                        // Delete is destructive: red text so it can
                        // never be confused with Enable at a glance,
                        // and two clicks so one stray tap cannot wipe
                        // a scenario (destinations already confirm
                        // the same way).
                        if pending_del.as_deref() == Some(s.id.as_str()) {
                            if theme::danger_button(ui, "Xóa thật?").clicked() {
                                to_delete = Some(i);
                            }
                            if ui.button("Hủy").clicked() {
                                cancel_delete = true;
                            }
                        } else if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Xóa").color(theme::palette().danger),
                                )
                                .fill(theme::palette().btn_bg),
                            )
                            .clicked()
                        {
                            to_arm_delete = Some(s.id.clone());
                        }
                    };
                    // Narrow list column: the three action buttons
                    // ("Nhân bản" + "Bật"/"Tắt" + "Xóa" ≈ 221 px)
                    // are wider than the ~210 px inside the card, so
                    // on one row they would widen the card past its
                    // column and eat the gutter to the editor — the
                    // same overflow the new-scenario row avoids by
                    // stacking. Below 225 px the delete control
                    // drops to a second row; wider columns keep the
                    // single row.
                    let narrow_actions = ui.available_width() < 225.0;
                    ui.horizontal(|ui| {
                        if ui.button("Nhân bản").clicked() {
                            to_clone = Some(i);
                        }
                        if ui.button(if s.enabled { "Tắt" } else { "Bật" }).clicked() {
                            to_toggle = Some(i);
                        }
                        if !narrow_actions {
                            delete_controls(ui);
                        }
                    });
                    if narrow_actions {
                        ui.horizontal(|ui| {
                            delete_controls(ui);
                        });
                    }
                    if !s.channel_id.is_empty() {
                        theme::muted(ui, &format!("kênh: {}", s.channel_id));
                    }
                    ui.separator();
                }
            }
            if !query.trim().is_empty() && total > 0 {
                theme::muted(
                    ui,
                    &format!("Hiển thị {} / {} kịch bản", visible.len(), total),
                );
            }
            self.selected = selected;
            if let Some(i) = to_toggle {
                let is_webhook = self.config.send_mode == SendMode::Webhook;
                let mut msg: Option<String> = None;
                // Follow-up/pr01-review, T-PR1-07: a re-enabled
                // `Once` must fire again — its old `done` intents
                // are cleared below, or the re-created due would
                // claim-fail and be silently skipped.
                let mut reenabled_once: Option<String> = None;
                if let Ok(mut list) = self.scenarios.lock() {
                    let was_enabled = list.get(i).map(|s| s.enabled).unwrap_or(false);
                    if was_enabled {
                        if let Some(s) = list.get_mut(i) {
                            s.enabled = false;
                        }
                    } else {
                        // Same validation as before, now shared with
                        // bulk enable (see `try_enable_scenario`).
                        msg = try_enable_scenario(&mut list, i, is_webhook);
                        if msg.is_none() {
                            reenabled_once = list
                                .get(i)
                                .filter(|s| matches!(s.schedule, Some(Schedule::Once { .. })))
                                .map(|s| s.id.clone());
                        }
                    }
                }
                self.save_scenarios_or_report();
                if let Some(id) = reenabled_once {
                    if let Err(e) = self.store.delete_send_intents_for_scenario(&id) {
                        tracing::warn!(
                            "could not clear send intents after re-enabling Once scenario {id}: {e}"
                        );
                    }
                }
                if let Some(m) = msg {
                    self.set_status(&m);
                }
            }
            if bulk_enable {
                // Enable every visible scenario, validating each one
                // in turn (a failure leaves that scenario disabled
                // and is reported; the rest still go through).
                let is_webhook = self.config.send_mode == SendMode::Webhook;
                let mut enabled = 0usize;
                let mut failed = 0usize;
                let mut first_err: Option<String> = None;
                // Follow-up/pr01-review, T-PR1-07: re-enabled
                // `Once` scenarios (see the single-toggle path).
                let mut reenabled_once: Vec<String> = Vec::new();
                if let Ok(mut list) = self.scenarios.lock() {
                    for &i in &visible {
                        if list.get(i).map(|s| s.enabled).unwrap_or(true) {
                            continue;
                        }
                        match try_enable_scenario(&mut list, i, is_webhook) {
                            None => {
                                enabled += 1;
                                if let Some(s) = list.get(i) {
                                    if matches!(s.schedule, Some(Schedule::Once { .. })) {
                                        reenabled_once.push(s.id.clone());
                                    }
                                }
                            }
                            Some(e) => {
                                failed += 1;
                                if first_err.is_none() {
                                    first_err = Some(e);
                                }
                            }
                        }
                    }
                }
                self.save_scenarios_or_report();
                for id in reenabled_once {
                    if let Err(e) = self.store.delete_send_intents_for_scenario(&id) {
                        tracing::warn!(
                            "could not clear send intents after re-enabling Once scenario {id}: {e}"
                        );
                    }
                }
                if failed == 0 {
                    self.set_status_with_kind(
                        &format!("Đã bật {enabled} kịch bản."),
                        crate::theme::BannerKind::Success,
                    );
                } else if let Some(e) = first_err {
                    self.set_status_with_kind(
                        &format!("Đã bật {enabled} kịch bản, {failed} không bật được: {e}"),
                        crate::theme::BannerKind::Warning,
                    );
                }
            }
            if bulk_disable {
                let mut disabled = 0usize;
                if let Ok(mut list) = self.scenarios.lock() {
                    for &i in &visible {
                        if let Some(s) = list.get_mut(i) {
                            if s.enabled {
                                s.enabled = false;
                                disabled += 1;
                            }
                        }
                    }
                }
                if self.save_scenarios_or_report() {
                    self.set_status_with_kind(
                        &format!("Đã tắt {disabled} kịch bản."),
                        crate::theme::BannerKind::Success,
                    );
                }
            }
            if let Some(i) = to_delete {
                if let Ok(mut list) = self.scenarios.lock() {
                    if i < list.len() {
                        let id = list[i].id.clone();
                        list.remove(i);
                        self.persist_or_report(
                            "xóa được kịch bản",
                            self.store.delete_scenario(&id),
                        );
                    }
                }
                self.selected = None;
                self.pending_delete_scenario = None;
            }
            if cancel_delete {
                self.pending_delete_scenario = None;
            }
            if let Some(id) = to_arm_delete {
                self.pending_delete_scenario = Some(id);
            }
            let mut clone_saved = false;
            if let Some(i) = to_clone {
                // Clone (QoL Q5): fresh id, disabled, no run history,
                // name marked as a copy. The clone is selected so the
                // user can edit it right away.
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(orig) = list.get(i).cloned() {
                        let mut copy = orig;
                        copy.id = uuid::Uuid::new_v4().to_string();
                        copy.name = format!("{} (bản sao)", copy.name);
                        copy.enabled = false;
                        copy.last_run_at = None;
                        copy.created_at = None;
                        list.push(copy.clone());
                        let idx = list.len() - 1;
                        clone_saved = self.persist_or_report(
                            "lưu được kịch bản",
                            self.store.save_scenario(&copy),
                        );
                        selected = Some(idx);
                    }
                }
                self.selected = selected;
                if clone_saved {
                    self.set_status("Đã nhân bản kịch bản (đang tắt — kiểm tra rồi bật lại).");
                }
            }
        });
    }

    /// Right column of the Builder: edit the selected scenario in place.
    /// Messages tab: the message list (Group 1 edit/delete/move),
    /// the compose field, the emoji picker, the content source and
    /// the live preview. Extracted from `show_builder_editor` when
    /// the editor split into tabs (audit H1).
    pub(super) fn show_messages_tab(
        &mut self,
        ui: &mut egui::Ui,
        i: usize,
        scenario_id: &str,
        messages: &[String],
    ) {
        theme::card(ui, |ui| {
            ui.label("Tin nhắn:").on_hover_text(
                "Mỗi lần gửi chọn ngẫu nhiên một tin. Viết {a|b} trong một tin để xoay mẫu.",
            );
            if messages.is_empty() {
                theme::muted(ui, "Chưa có tin nhắn nào — thêm ở dưới.");
            }
            // Group 1: every message can be edited, deleted, or
            // moved. Previously the list was display-only and the
            // only way to drop a message was deleting the whole
            // scenario. Scenario mutations are collected during the
            // rows and applied after the rows (same pattern
            // as the scenario list); only session state is set
            // inside the rows. Row text is truncated to the
            // available width so the editor ScrollArea content
            // width stays bounded (redesign feedback-loop rule).
            // Group 1: every message can be edited, deleted, or
            // moved. Previously the list was display-only and the
            // only way to drop a message was deleting the whole
            // scenario. Two rows per message (text, then actions),
            // like the scenario and destination rows: one row cannot
            // hold the text plus four buttons at 900 px. The
            // truncation width is read once, before the rows: a
            // vertical ScrollArea follows its content width, so
            // measuring per-row feeds back into a narrow
            // equilibrium that clipped the move buttons (verified
            // by screenshot at 900x600).
            let list_w = ui.available_width();
            let mut msg_delete: Option<usize> = None;
            let mut msg_move: Option<(usize, bool)> = None;
            let editing_idx = self.edit_message.as_ref().and_then(|(sid, idx)| {
                if sid == scenario_id {
                    Some(*idx)
                } else {
                    None
                }
            });
            // No inner ScrollArea here on purpose: a nested vertical
            // ScrollArea only gets the outer viewport's remaining
            // height (egui caps its content Ui at the outer inner
            // height), so at scroll 0 it was ~88 px tall and clipped
            // the 2nd row's buttons at its bottom edge — the "stuck"
            // look the user reported (verified live + in egui 0.31
            // ScrollArea::begin). The outer editor ScrollArea already
            // scrolls, so the list renders inline and every row is
            // fully visible.
            for (idx, m) in messages.iter().enumerate() {
                let over = over_limit(m);
                let shown = truncate_display(m, ((list_w - 24.0) / 8.0).max(8.0) as usize);
                let text = if over {
                    format!("• {shown} (quá 2000 ký tự)")
                } else {
                    format!("• {shown}")
                };
                ui.label(RichText::new(text).color(if over {
                    theme::palette().danger
                } else {
                    theme::palette().text
                }))
                .on_hover_text(m);
                ui.horizontal(|ui| {
                    if editing_idx == Some(idx) {
                        theme::muted(ui, "Đang sửa — sửa ở ô bên dưới.");
                    } else if self.pending_delete_message.as_ref()
                        == Some(&(scenario_id.to_string(), idx))
                    {
                        if theme::danger_button(ui, "Xóa thật?").clicked() {
                            msg_delete = Some(idx);
                        }
                        if ui.button("Hủy").clicked() {
                            self.pending_delete_message = None;
                        }
                    } else {
                        if ui.button("Sửa").clicked() {
                            self.edit_message = Some((scenario_id.to_string(), idx));
                            self.new_message = m.clone();
                            self.pending_delete_message = None;
                        }
                        if ui.button("Xóa").clicked() {
                            self.pending_delete_message = Some((scenario_id.to_string(), idx));
                        }
                        // Only render the move buttons that
                        // apply: a disabled button is
                        // near-invisible in this theme
                        // (noninteractive fill) but still takes
                        // its space, so an invisible "Lên"
                        // between "Xóa" and "Xuống" read as a
                        // stray 74 px gap (verified by
                        // screenshot + pixel measurement).
                        if idx > 0 && ui.button("Lên").clicked() {
                            msg_move = Some((idx, true));
                        }
                        if idx + 1 < messages.len() && ui.button("Xuống").clicked() {
                            msg_move = Some((idx, false));
                        }
                    }
                });
            }
            // Small gap between the list and the add-message field.
            ui.add_space(6.0);
            if let Some(idx) = msg_delete {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        s.remove_message(idx);
                    }
                }
                // Indices shift: any in-progress edit is stale.
                self.pending_delete_message = None;
                self.edit_message = None;
                self.save_scenarios_or_report();
            }
            if let Some((idx, up)) = msg_move {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        s.move_message(idx, up);
                    }
                }
                self.edit_message = None;
                self.save_scenarios_or_report();
            }
            // Always stacked (field above, button(s) below): the
            // old one-row layout sized the field from a fixed
            // 132 px reserve for the "+ Thêm tin nhắn" button, but
            // the button is ~150 px wide, so the row depended on a
            // hardcoded reserve that was already wrong — the same
            // bug class as the new-scenario row. (Measured: the
            // card stayed 313 px wide before and after this change,
            // so this row was NOT the widener behind the editor
            // overflow; that was the tabs row. The stacking is kept
            // as the same robustness rule, not as that fix.)
            ui.add(
                egui::TextEdit::singleline(&mut self.new_message)
                    .hint_text(if editing_idx.is_some() {
                        "Sửa tin nhắn..."
                    } else {
                        "Thêm tin nhắn..."
                    })
                    .desired_width(ui.available_width()),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                // Over the Discord limit: the button is disabled and
                // the preview below shows why (QoL Q1).
                let too_long = over_limit(self.new_message.trim());
                let save_label = if editing_idx.is_some() {
                    "Lưu tin nhắn"
                } else {
                    "+ Thêm tin nhắn"
                };
                let save_clicked = ui
                    .add_enabled(
                        !self.new_message.trim().is_empty() && !too_long,
                        egui::Button::new(save_label),
                    )
                    .clicked();
                if save_clicked {
                    if let Ok(mut list) = self.scenarios.lock() {
                        if let Some(s) = list.get_mut(i) {
                            if let Some(idx) = editing_idx {
                                if idx < s.messages.len() {
                                    s.messages[idx] = self.new_message.trim().to_string();
                                }
                            } else {
                                s.messages.push(self.new_message.trim().to_string());
                            }
                        }
                    }
                    self.new_message.clear();
                    self.edit_message = None;
                    self.save_scenarios_or_report();
                }
                if editing_idx.is_some() && ui.button("Hủy").clicked() {
                    self.new_message.clear();
                    self.edit_message = None;
                }
            });
            // Emoji picker (Q10) + content source line (Q6).
            self.show_emoji_picker(ui);
            ui.add_space(4.0);
            self.show_content_source(ui, i);
            ui.add_space(6.0);
            // Q1 preview: live Discord-style preview of the text
            // being composed, with a 2000-character counter.
            self.show_message_preview(ui);
            ui.add_space(6.0);
        });
    }

    /// Schedule tab: the workflow steps + the step inspector.
    /// Extracted from `show_builder_editor` (audit H1); the schedule
    /// editor itself is `show_schedule_editor`, called right after.
    pub(super) fn show_schedule_tab(
        &mut self,
        ui: &mut egui::Ui,
        i: usize,
        nodes: &[(NodeKind, String, String, bool)],
    ) {
        // Workflow overview (redesign): the step list sits right
        // after the compose area, so the scenario's shape is visible
        // without scrolling through every section. Order is the
        // execution order. Group 1: every step can be deleted or
        // moved up/down — previously steps were add-only, so one
        // wrong step meant rebuilding the scenario.
        theme::card(ui, |ui| {
            theme::section_header(ui, "Các bước chạy", "Chạy theo thứ tự từ trên xuống.");
            // The only trigger step is protected (see
            // `Scenario::remove_node`): a scenario needs exactly
            // one trigger, and the schedule is edited in the
            // schedule section below.
            let trigger_count = nodes
                .iter()
                .filter(|(k, _, _, _)| k.group() == "Trigger")
                .count();
            let mut node_delete: Option<String> = None;
            let mut node_move: Option<(String, bool)> = None;
            let mut node_toggle: Option<(String, bool)> = None;
            for (pos, (kind, id, cmd_name, step_enabled)) in nodes.iter().enumerate() {
                // One clickable chip per step, showing the full
                // label ("Kích hoạt: Theo lịch"): the old badge +
                // separate short name read as two buttons, and the
                // selected name highlighted like an action button.
                // The group is still in the text, so nothing is
                // lost by dropping the badge here.
                let full = if kind == &NodeKind::ActionSendCommand {
                    format!("{} — {cmd_name}", kind.label())
                } else {
                    kind.label().to_string()
                };
                // A long command name must not widen the card (the
                // editor ScrollArea follows content width); the
                // full name stays on hover.
                // A disabled step must read as OFF, never as
                // selected: muted text + a "(tắt)" suffix that
                // survives truncation (the base is cut shorter so
                // the suffix always fits), while the blue selected
                // state stays the "being edited" marker.
                let full_shown = if *step_enabled {
                    truncate_display(&full, 36)
                } else {
                    format!("{} (tắt)", truncate_display(&full, 30))
                };
                // Two rows, like the scenario and destination rows:
                // name first, actions below, so names never clip at
                // narrow windows.
                ui.horizontal(|ui| {
                    let label = if *step_enabled {
                        egui::RichText::new(full_shown)
                    } else {
                        egui::RichText::new(full_shown).color(theme::palette().text_muted)
                    };
                    if ui
                        .selectable_label(self.selected_node.as_deref() == Some(id.as_str()), label)
                        .on_hover_text(full)
                        .clicked()
                    {
                        self.selected_node = Some(id.clone());
                    }
                });
                // Wrapped: four buttons (Bật/Tắt, Xóa, Lên,
                // Xuống) exceed the editor column at narrow
                // windows — a plain horizontal row would widen the
                // whole screen through the ScrollArea feedback
                // loop, so the row wraps instead.
                ui.horizontal_wrapped(|ui| {
                    let is_only_trigger = kind.group() == "Trigger" && trigger_count == 1;
                    // The trigger has no toggle at all: a scenario
                    // needs exactly one live trigger (validation
                    // rejects a disabled one too).
                    if kind.group() != "Trigger"
                        && ui
                            .button(if *step_enabled { "Tắt" } else { "Bật" })
                            .clicked()
                    {
                        node_toggle = Some((id.clone(), !*step_enabled));
                    }
                    // The only trigger has no Xóa button at all, and
                    // only the move buttons that apply are rendered:
                    // a disabled button is near-invisible in this
                    // theme but still takes its space, so an invisible
                    // button in the middle of the row read as a stray
                    // gap (same defect as the message rows). The
                    // trigger stays protected by
                    // `Scenario::remove_node` (exactly one trigger
                    // required); its schedule is edited in the
                    // schedule section below.
                    if !is_only_trigger {
                        if self.pending_delete_node.as_deref() == Some(id.as_str()) {
                            if theme::danger_button(ui, "Xóa thật?").clicked() {
                                node_delete = Some(id.clone());
                            }
                            if ui.button("Hủy").clicked() {
                                self.pending_delete_node = None;
                            }
                        } else if ui.button("Xóa").clicked() {
                            self.pending_delete_node = Some(id.clone());
                        }
                    }
                    if pos > 0 && ui.button("Lên").clicked() {
                        node_move = Some((id.clone(), true));
                    }
                    if pos + 1 < nodes.len() && ui.button("Xuống").clicked() {
                        node_move = Some((id.clone(), false));
                    }
                });
            }
            if let Some(id) = node_delete {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        // Deleting a data-fetch step must also drop
                        // its saved URL from the secret store, or
                        // the secret would linger with no step
                        // pointing at it.
                        let api_url_ref = s.nodes.iter().find(|n| n.id == id).and_then(|n| {
                            if n.kind == NodeKind::UtilityCallApi {
                                let r = ApiCallConfig::from_node(n).url_ref;
                                if r.trim().is_empty() {
                                    None
                                } else {
                                    Some(r)
                                }
                            } else {
                                None
                            }
                        });
                        match s.remove_node(&id) {
                            Ok(()) => {
                                if let Some(r) = api_url_ref {
                                    delete_secret(&r);
                                }
                                if self.selected_node.as_deref() == Some(id.as_str()) {
                                    self.selected_node = None;
                                }
                                self.pending_delete_node = None;
                                self.set_status_with_kind(
                                    "Đã xóa bước.",
                                    crate::theme::BannerKind::Success,
                                );
                            }
                            Err(e) => self.set_status(&e),
                        }
                    }
                }
                self.save_scenarios_or_report();
            }
            if let Some((id, up)) = node_move {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        s.move_node(&id, up);
                    }
                }
                self.save_scenarios_or_report();
            }
            if let Some((id, enabled)) = node_toggle {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == id) {
                            // Defense in depth: the trigger can
                            // never be disabled (validation rejects
                            // it too); the UI never offers its toggle.
                            if n.kind.group() != "Trigger" {
                                n.enabled = enabled;
                            }
                        }
                    }
                }
                self.save_scenarios_or_report();
            }
        });
        ui.add_space(6.0);
        // Context inspector: the selected command / data-fetch
        // step's editor, in the secondary surface, directly under
        // the list. Other step kinds have no editor, so no empty
        // panel shows.
        let inspector_open = nodes.iter().any(|(kind, id, _, _)| {
            self.selected_node.as_deref() == Some(id.as_str())
                && matches!(kind, NodeKind::ActionSendCommand | NodeKind::UtilityCallApi)
        });
        if inspector_open {
            theme::inspector_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                theme::section_title(ui, "Chi tiết bước");
                self.show_step_toggle(ui, i);
                self.show_command_editor(ui, i);
                self.show_api_editor(ui, i);
            });
            ui.add_space(6.0);
        }
    }

    /// Bật/Tắt toggle for the selected step, at the top of the
    /// inspector (the same control as the row button in "Các bước
    /// chạy"). The trigger never gets one: a scenario needs
    /// exactly one live trigger.
    pub(super) fn show_step_toggle(&mut self, ui: &mut egui::Ui, i: usize) {
        let Some(sel_id) = self.selected_node.clone() else {
            return;
        };
        let mut state: Option<(bool, bool)> = None; // (enabled, is_trigger)
        if let Ok(list) = self.scenarios.lock() {
            if let Some(s) = list.get(i) {
                if let Some(n) = s.nodes.iter().find(|n| n.id == sel_id) {
                    state = Some((n.enabled, n.kind.group() == "Trigger"));
                }
            }
        }
        let Some((enabled, is_trigger)) = state else {
            return;
        };
        if is_trigger {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            theme::muted(
                ui,
                if enabled {
                    "Bước này đang bật."
                } else {
                    "Bước này đang tắt — các lần chạy sẽ bỏ qua nó."
                },
            );
            if ui
                .button(if enabled {
                    "Tắt bước này"
                } else {
                    "Bật lại bước này"
                })
                .clicked()
            {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        if let Some(n) = s.nodes.iter_mut().find(|n| n.id == sel_id) {
                            n.enabled = !enabled;
                        }
                    }
                }
                self.save_scenarios_or_report();
            }
        });
    }

    pub(super) fn show_builder_editor(&mut self, ui: &mut egui::Ui, i: usize) {
        let mut channel_id = String::new();
        let mut scenario_id = String::new();
        let mut messages: Vec<String> = Vec::new();
        // (kind, id, command display name — "" for non-command
        // nodes, whether the step is enabled).
        let mut nodes: Vec<(NodeKind, String, String, bool)> = Vec::new();
        if let Ok(list) = self.scenarios.lock() {
            if let Some(s) = list.get(i) {
                channel_id = s.channel_id.clone();
                scenario_id = s.id.clone();
                messages = s.messages.clone();
                nodes = s
                    .nodes
                    .iter()
                    .map(|n| {
                        let cmd = if n.kind == NodeKind::ActionSendCommand {
                            CommandConfig::from_node(n).display_name()
                        } else {
                            String::new()
                        };
                        (n.kind.clone(), n.id.clone(), cmd, n.enabled)
                    })
                    .collect();
            }
        }
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "builder.editor"));
            if self.config.send_mode == SendMode::Webhook {
                // Destination picker (broadcast, idea #1): each
                // firing sends to EVERY checked destination. A
                // scenario with none checked cannot be enabled
                // (validation blocks it with a clear error).
                let dests = self.store.load_destinations().unwrap_or_default();
                let selected_ids: Vec<String> = self
                    .scenarios
                    .lock()
                    .map(|l| {
                        l.get(i)
                            .map(|s| s.destination_ids.clone())
                            .unwrap_or_default()
                    })
                    .unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.label("Gửi tới:");
                    if ui.button("Sửa đích đến").clicked() {
                        self.screen = Screen::Destinations;
                    }
                });
                let mut toggled: Option<(String, bool)> = None;
                for d in &dests {
                    let mut checked = selected_ids.iter().any(|id| id == &d.id);
                    if d.enabled {
                        if ui.checkbox(&mut checked, d.display_name()).changed() {
                            toggled = Some((d.id.clone(), checked));
                        }
                    } else if checked {
                        // Selected but disabled: shown, not clickable
                        // — the id stays in the list and the engine
                        // skips it until the destination is re-enabled.
                        ui.add_enabled(
                            false,
                            egui::Checkbox::new(
                                &mut checked,
                                format!("{} (đã tắt)", d.display_name()),
                            ),
                        );
                    }
                }
                if let Some((id, checked)) = toggled {
                    if let Ok(mut list) = self.scenarios.lock() {
                        if let Some(s) = list.get_mut(i) {
                            if checked {
                                if !s.destination_ids.iter().any(|x| x == &id) {
                                    s.destination_ids.push(id);
                                }
                            } else {
                                s.destination_ids.retain(|x| x != &id);
                            }
                            self.persist_or_report(
                                "lưu được kịch bản",
                                self.store.save_scenario(s),
                            );
                        }
                    }
                }
                if dests
                    .iter()
                    .any(|d| !d.enabled && !selected_ids.iter().any(|id| id == &d.id))
                {
                    theme::muted(ui, "Đích đến đã tắt và không được chọn không hiện ở đây.");
                }
                // Same-channel warning: two webhooks in one channel
                // would post the same message twice per firing.
                let selected_dests: Vec<&Destination> = dests
                    .iter()
                    .filter(|d| selected_ids.iter().any(|id| id == &d.id))
                    .collect();
                let mut seen_channels: Vec<&str> = Vec::new();
                let mut dup_channel = false;
                for d in &selected_dests {
                    if d.channel_id.is_empty() {
                        continue;
                    }
                    if seen_channels.contains(&d.channel_id.as_str()) {
                        dup_channel = true;
                    }
                    seen_channels.push(d.channel_id.as_str());
                }
                if dup_channel {
                    ui.label(
                        RichText::new(
                            "Cảnh báo: hai đích đến cùng một kênh — mỗi lần chạy sẽ gửi trùng tin nhắn.",
                        )
                        .color(theme::palette().danger),
                    );
                }
                if selected_dests.is_empty() {
                    if dests.is_empty() {
                        theme::muted(
                            ui,
                            "Chưa có đích đến nào — thêm một webhook trong Đích đến.",
                        );
                    } else {
                        theme::muted(ui, "Chọn ít nhất một đích đến để bật kịch bản này.");
                    }
                } else {
                    theme::muted(
                        ui,
                        &format!(
                            "Sẽ gửi tới {} đích đến mỗi lần chạy, mỗi đích có giới hạn và lỗi riêng.",
                            selected_dests.len()
                        ),
                    );
                }
                theme::muted(ui, "Lệnh (bước Gửi lệnh) không hoạt động ở chế độ Webhook.");
                ui.add_space(6.0);
            } else {
                // One channel per scenario in account mode: pick
                // it above, or paste its ID below.
                theme::muted(
                    ui,
                    "Ở chế độ Tài khoản, mỗi kịch bản chỉ gửi vào 1 kênh — chọn kênh ở trên, hoặc dán ID kênh vào ô dưới.",
                );
                ui.horizontal(|ui| {
                    if ui.button("Tải server").clicked() {
                        self.load_guilds();
                    }
                });
                // Explicit labels BEFORE their dropdowns:
                // ComboBox::from_label renders the button first and
                // the label after, which read as misaligned.
                let guilds = self.guilds.lock().map(|g| g.clone()).unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.label("Máy chủ:");
                    if guilds.is_empty() {
                        theme::muted(ui, "chưa có — bấm Tải server.");
                    } else {
                        let mut picked = self.picker_guild_id.clone();
                        egui::ComboBox::from_id_salt("picker_guild")
                            .selected_text(
                                guilds
                                    .iter()
                                    .find(|g| g.id == picked)
                                    .map(|g| g.name.clone())
                                    .unwrap_or_else(|| "chọn server".to_string()),
                            )
                            .show_ui(ui, |ui| {
                                for g in &guilds {
                                    if ui
                                        .selectable_value(&mut picked, g.id.clone(), &g.name)
                                        .clicked()
                                    {
                                        self.picker_guild_id = g.id.clone();
                                        self.load_channels(g.id.clone());
                                    }
                                }
                            });
                    }
                });
                let channels = self.channels.lock().map(|c| c.clone()).unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.label("Kênh:");
                    if channels.is_empty() {
                        theme::muted(ui, "chưa có — chọn máy chủ trước.");
                    } else {
                        let mut picked = channel_id.clone();
                        egui::ComboBox::from_id_salt("picker_channel")
                            .selected_text(
                                channels
                                    .iter()
                                    .find(|c| c.id == picked)
                                    .map(|c| format!("#{}", c.name))
                                    .unwrap_or_else(|| "chọn kênh".to_string()),
                            )
                            .show_ui(ui, |ui| {
                                for c in &channels {
                                    if ui
                                        .selectable_value(
                                            &mut picked,
                                            c.id.clone(),
                                            format!("#{}", c.name),
                                        )
                                        .clicked()
                                    {
                                        channel_id = c.id.clone();
                                    }
                                }
                            });
                    }
                });
                ui.label("ID kênh đích (hoặc chọn ở trên):");
                ui.add(
                    egui::TextEdit::singleline(&mut channel_id).hint_text("vd: 123456789012345678"),
                );
            } // end user-mode channel picker
        });
        ui.add_space(6.0);
        // Builder tabs (audit H1): the editor used to stack
        // everything — messages, steps, schedule, templates,
        // embeds, polls — in one ~6-screen column. The target
        // above stays visible; the rest splits into three tabs.
        // Session-only (see `builder_tab`): which tab is open is
        // transient UI state, like the selected node.
        // Wrapped, not a single row: the three labels total
        // ~306 px, wider than the ~288 px content width at
        // 800x600, and a non-wrapping row wider than the viewport
        // widens the whole editor ScrollArea (the feedback loop),
        // so every card after the tabs — messages, templates —
        // and the pinned bar stuck out ~26 px past the window's
        // right margin (verified by debug print: available width
        // 258 px before the tabs, 284.5 px after them). Wrapped,
        // the third tab drops to a second line at narrow windows
        // and everything stays inside.
        ui.horizontal_wrapped(|ui| {
            for (tab, label) in [
                (BuilderTab::Messages, "Tin nhắn"),
                (BuilderTab::Schedule, "Bước & Lịch"),
                (BuilderTab::Advanced, "Nâng cao"),
            ] {
                if ui
                    .selectable_label(self.builder_tab == tab, label)
                    .clicked()
                {
                    self.builder_tab = tab;
                }
            }
        });
        ui.add_space(6.0);
        match self.builder_tab {
            BuilderTab::Messages => {
                // Import warnings from the last import (Q3), if any.
                if !self.import_warnings.is_empty() {
                    theme::card(ui, |ui| {
                        theme::section_title(ui, "Cảnh báo import");
                        for w in &self.import_warnings {
                            theme::muted(ui, &format!("• {w}"));
                        }
                    });
                    ui.add_space(6.0);
                }
                self.show_messages_tab(ui, i, &scenario_id, &messages);
                ui.add_space(6.0);
                // Templates are message text, so they live on the
                // Messages tab (not with the schedule, as before).
                self.show_template_library(ui, i);
                ui.add_space(6.0);
                self.show_scenario_file_menu(ui, i);
            }
            BuilderTab::Schedule => {
                self.show_schedule_tab(ui, i, &nodes);
                ui.add_space(6.0);
                self.show_schedule_editor(ui, i);
            }
            BuilderTab::Advanced => {
                self.show_send_options_card(ui, i);
            }
        }

        // Persist channel_id edits (1 distinct channel).
        if let Ok(mut list) = self.scenarios.lock() {
            let cur = list.get(i).map(|s| s.channel_id.clone());
            if cur.as_deref() != Some(channel_id.as_str()) {
                let mut hypo = list.clone();
                if let Some(h) = hypo.get_mut(i) {
                    h.channel_id = channel_id.clone();
                }
                if let Some(v) = channels_violation(&hypo) {
                    self.set_status(&v);
                } else if let Some(s) = list.get_mut(i) {
                    s.channel_id = channel_id;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// Content source line (Q6): which messages will actually send,
    /// and — when the choice is unambiguous — the exact next message.
    /// Rotation is random (never repeats the last pick), so with
    /// several candidates the UI says so honestly instead of
    /// predicting a message it cannot know.
    pub(super) fn show_content_source(&mut self, ui: &mut egui::Ui, i: usize) {
        let (scenario, dest) = {
            let list = self.scenarios.lock().map(|l| l.get(i).cloned());
            let scenario = list.unwrap_or(None);
            let dest = scenario
                .as_ref()
                .and_then(|s| s.primary_destination_id().map(str::to_string))
                .and_then(|id| self.store.load_destination(&id).ok().flatten());
            (scenario, dest)
        };
        let Some(scenario) = scenario else {
            return;
        };
        // Checkbox: use destination messages outright (webhook mode).
        if self.config.send_mode == SendMode::Webhook {
            if let Some(d) = &dest {
                let mut use_dest = scenario.use_destination_messages;
                if ui
                    .checkbox(
                        &mut use_dest,
                        "Dùng bộ tin của đích đến thay cho tin của kịch bản",
                    )
                    .changed()
                {
                    if let Ok(mut list) = self.scenarios.lock() {
                        if let Some(s) = list.get_mut(i) {
                            s.use_destination_messages = use_dest;
                            self.persist_or_report(
                                "lưu được kịch bản",
                                self.store.save_scenario(s),
                            );
                        }
                    }
                }
                let _ = d;
            }
        }
        // Mention control (idea #7). Silent send moved to the
        // Advanced tab's "Tùy chọn gửi" card: it is a send option,
        // not message content.
        let mut allow_mass = scenario.allow_mass_mentions;
        if ui
            .checkbox(
                &mut allow_mass,
                "Cho phép ping hàng loạt (@everyone, @here, vai trò)",
            )
            .changed()
        {
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.allow_mass_mentions = allow_mass;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
        if !scenario.allow_mass_mentions {
            let has_mass_ping = scenario
                .messages
                .iter()
                .any(|m| m.contains("@everyone") || m.contains("@here"))
                || scenario
                    .node_message()
                    .is_some_and(|m| m.contains("@everyone") || m.contains("@here"));
            if has_mass_ping {
                ui.label(
                    RichText::new(
                        "Tin nhắn chứa @everyone/@here nhưng ping hàng loạt đang bị chặn — Discord sẽ hiển thị chữ, không ping ai. Bật ô trên nếu bạn thật sự muốn ping.",
                    )
                    .color(theme::palette().warning),
                );
            }
        }
        // Durable counters (idea #6): the counters this scenario's
        // messages reference, with their current values and a
        // reset. Values come from the store (durable), not from
        // the scenario clone.
        let mut counter_text = scenario.messages.join("\n");
        if let Some(m) = scenario.node_message() {
            counter_text.push('\n');
            counter_text.push_str(&m);
        }
        let counter_list = crate::scenario::counter_names(&counter_text);
        if !counter_list.is_empty() {
            for name in &counter_list {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "Bộ đếm '{name}': hiện tại {}",
                        self.store.get_counter(name)
                    ));
                    if theme::ghost_button(ui, "Đặt lại").clicked() {
                        self.persist_or_report("xóa được bộ đếm", self.store.delete_counter(name));
                    }
                });
            }
            theme::muted(
                ui,
                "Bộ đếm tăng 1 sau mỗi lần gửi thành công dùng tới nó; lần gửi đầu tiên hiển thị 1.",
            );
        }
        // Template variables (audit H3): the full list used to take
        // three permanent lines. It now lives behind a button; the
        // popup lists every variable.
        if ui.button("Xem biến mẫu").clicked() {
            self.show_variables_popup = true;
        }
        if self.show_variables_popup {
            egui::Window::new("Biến mẫu dùng được trong tin nhắn")
                .collapsible(false)
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    ui.label(
                        "{{username}} {{server}} {{channel}} {{date}} {{time}} {{weekday}} {{week_number}} {{days_until:YYYY-MM-DD}} {{counter:tên}}",
                    );
                    ui.add_space(6.0);
                    if ui.button("Đóng").clicked() {
                        self.show_variables_popup = false;
                    }
                });
        }
        // Source line.
        if let Some(node_msg) = scenario.node_message() {
            theme::muted(ui, &format!("Tin tiếp theo (từ bước): {node_msg}"));
        } else if scenario.use_destination_messages {
            match &dest {
                Some(d) if !d.default_messages.is_empty() => {
                    if d.default_messages.len() == 1 {
                        theme::muted(
                            ui,
                            &format!("Tin tiếp theo (bộ tin đích đến): {}", d.default_messages[0]),
                        );
                    } else {
                        theme::muted(ui, &format!(
                            "Nguồn tin: bộ tin của đích đến ({} tin, chọn ngẫu nhiên, không lặp lại tin vừa gửi)",
                            d.default_messages.len()
                        ));
                    }
                }
                _ => {
                    ui.label(
                        RichText::new(
                            "Cảnh báo: đang dùng bộ tin của đích đến nhưng đích đến chưa có tin nào — kịch bản sẽ không gửi được.",
                        )
                        .color(theme::palette().danger),
                    );
                }
            }
        } else if !scenario.messages.is_empty() {
            if scenario.messages.len() == 1 {
                theme::muted(ui, &format!("Tin tiếp theo: {}", scenario.messages[0]));
            } else {
                theme::muted(
                    ui,
                    &format!(
                    "Nguồn tin: {} tin của kịch bản (chọn ngẫu nhiên, không lặp lại tin vừa gửi)",
                    scenario.messages.len()
                ),
                );
            }
        } else if let Some(d) = &dest {
            if !d.default_messages.is_empty() {
                theme::muted(ui, &format!(
                    "Nguồn tin: bộ tin của đích đến ({} tin) — kịch bản đang trống nên dùng bộ tin này.",
                    d.default_messages.len()
                ));
            } else {
                ui.label(
                    RichText::new(
                        "Cảnh báo: kịch bản và đích đến đều chưa có tin nào — kịch bản sẽ không gửi được.",
                    )
                    .color(theme::palette().danger),
                );
            }
        } else if scenario.messages.is_empty() {
            ui.label(
                RichText::new("Cảnh báo: kịch bản chưa có tin nào.").color(theme::palette().danger),
            );
        }
    }

    /// Schedule editor (Q7): type + fields + presets + timezone.
    /// Reads a snapshot, renders controls, writes back on change.
    /// Invalid input (bad time, bad cron, unknown timezone) is shown
    /// as an error and never written (fail-closed).
    /// Convert the draft schedule to another editor mode, keeping
    /// the current values whenever they carry over (e.g. "Mỗi 30
    /// phút" -> "Tùy chỉnh" fills 1800 seconds; "Hàng ngày 9:00"
    /// -> "Một lần" keeps 9:00). Values with nowhere to go are
    /// remembered per mode (session-only) and restored when the
    /// user switches back.
    pub(super) fn sched_convert(
        &mut self,
        from: &Option<Schedule>,
        to: SchedMode,
        timezone: &str,
    ) -> Schedule {
        // Remember what the current schedule holds first.
        match from {
            Some(Schedule::EveryMinutes { minutes }) => self.sched_last_minutes = *minutes,
            Some(Schedule::EveryHours { hours }) => self.sched_last_hours = *hours,
            Some(Schedule::EverySeconds { seconds }) => self.sched_last_seconds = *seconds,
            Some(Schedule::Daily { time }) => self.sched_last_time = *time,
            Some(Schedule::Weekly { weekdays, time }) => {
                self.sched_last_weekdays = weekdays.clone();
                self.sched_last_time = *time;
            }
            Some(Schedule::Once { at }) => {
                let tz = crate::scenario::tz_from_name(timezone);
                self.sched_last_time = at.with_timezone(&tz).time();
            }
            Some(Schedule::Cron { .. }) | None => {}
        }
        let tz = crate::scenario::tz_from_name(timezone);
        match to {
            SchedMode::Minutes => {
                let minutes = match from {
                    Some(Schedule::EveryMinutes { minutes }) => *minutes,
                    Some(Schedule::EveryHours { hours }) => hours.saturating_mul(60).max(1),
                    Some(Schedule::EverySeconds { seconds }) => (*seconds / 60).max(1),
                    _ => self.sched_last_minutes,
                };
                Schedule::EveryMinutes { minutes }
            }
            SchedMode::Hours => {
                let hours = match from {
                    Some(Schedule::EveryHours { hours }) => *hours,
                    Some(Schedule::EveryMinutes { minutes }) => (*minutes / 60).max(1),
                    Some(Schedule::EverySeconds { seconds }) => (*seconds / 3600).max(1),
                    _ => self.sched_last_hours,
                };
                Schedule::EveryHours { hours }
            }
            SchedMode::Daily => {
                let time = match from {
                    Some(Schedule::Daily { time }) | Some(Schedule::Weekly { time, .. }) => *time,
                    Some(Schedule::Once { at }) => at.with_timezone(&tz).time(),
                    _ => self.sched_last_time,
                };
                Schedule::Daily { time }
            }
            SchedMode::Weekly => {
                let (weekdays, time) = match from {
                    Some(Schedule::Weekly { weekdays, time }) => (weekdays.clone(), *time),
                    Some(Schedule::Daily { time }) => (self.sched_last_weekdays.clone(), *time),
                    Some(Schedule::Once { at }) => (
                        self.sched_last_weekdays.clone(),
                        at.with_timezone(&tz).time(),
                    ),
                    _ => (self.sched_last_weekdays.clone(), self.sched_last_time),
                };
                let weekdays = if weekdays.is_empty() {
                    vec![0]
                } else {
                    weekdays
                };
                Schedule::Weekly { weekdays, time }
            }
            SchedMode::Once => {
                // Tomorrow at the current wall time, in the scenario
                // timezone (today if that time has not passed yet).
                let now_tz = chrono::Local::now().with_timezone(&tz);
                let time = match from {
                    Some(Schedule::Daily { time }) | Some(Schedule::Weekly { time, .. }) => *time,
                    Some(Schedule::Once { at }) => at.with_timezone(&tz).time(),
                    _ => self.sched_last_time,
                };
                let mut date = now_tz.date_naive();
                if time <= now_tz.time() {
                    date += chrono::Duration::days(1);
                }
                let at = crate::scenario::resolve_wall_time(date, time, tz)
                    .map(|t| t.with_timezone(&chrono::Utc))
                    .unwrap_or_else(|| {
                        // Gap day (spring-forward): try the next day.
                        let d2 = date + chrono::Duration::days(1);
                        crate::scenario::resolve_wall_time(d2, time, tz)
                            .map(|t| t.with_timezone(&chrono::Utc))
                            .unwrap_or_else(|| chrono::Utc::now() + chrono::Duration::days(1))
                    });
                Schedule::Once { at }
            }
            SchedMode::Custom => {
                let seconds = match from {
                    Some(Schedule::EverySeconds { seconds }) => *seconds,
                    Some(Schedule::EveryMinutes { minutes }) => minutes.saturating_mul(60),
                    Some(Schedule::EveryHours { hours }) => hours.saturating_mul(3600),
                    _ => self.sched_last_seconds,
                };
                Schedule::EverySeconds {
                    seconds: seconds.max(crate::scenario::MIN_EVERY_SECONDS),
                }
            }
            SchedMode::Cron => match from {
                Some(Schedule::Cron { expr }) => Schedule::Cron { expr: expr.clone() },
                _ => Schedule::Cron {
                    expr: "0 9 * * *".to_string(),
                },
            },
        }
    }

    pub(super) fn show_schedule_editor(&mut self, ui: &mut egui::Ui, i: usize) {
        // In-progress draft, keyed by (list index, scenario id):
        // the editor used to re-clone the schedule from storage
        // every frame and only write back when valid, so a
        // half-typed value (a fresh cron expression, a new time)
        // was reverted on the very next frame and could never be
        // typed. The draft survives invalid frames; the scenario
        // is only updated on a valid write-back below.
        let scenario_id = self
            .scenarios
            .lock()
            .map(|l| l.get(i).map(|s| s.id.clone()))
            .unwrap_or_default();
        let draft_key = scenario_id.map(|id| (i, id));
        if self.sched_draft_for != draft_key {
            let (schedule, timezone) = self
                .scenarios
                .lock()
                .map(|l| {
                    l.get(i)
                        .map(|s| (s.schedule.clone(), s.timezone.clone()))
                        .unwrap_or((None, "Asia/Ho_Chi_Minh".to_string()))
                })
                .unwrap_or((None, "Asia/Ho_Chi_Minh".to_string()));
            self.sched_draft = Some((schedule, timezone));
            self.sched_draft_for = draft_key;
        }
        let (mut schedule, mut timezone) = self
            .sched_draft
            .clone()
            .unwrap_or((None, "Asia/Ho_Chi_Minh".to_string()));
        let mut changed = false;
        let mut error: Option<String> = None;
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "builder.schedule"));
            // Presets (Q7).
            ui.label("Mẫu nhanh:");
            ui.horizontal_wrapped(|ui| {
                let presets: [(&str, Schedule); 6] = [
                    ("Mỗi 30 phút", Schedule::EveryMinutes { minutes: 30 }),
                    ("Mỗi giờ", Schedule::EveryHours { hours: 1 }),
                    (
                        "Sáng 8:00",
                        Schedule::Daily {
                            time: chrono::NaiveTime::from_hms_opt(8, 0, 0).unwrap_or_default(),
                        },
                    ),
                    (
                        "Tối 20:00",
                        Schedule::Daily {
                            time: chrono::NaiveTime::from_hms_opt(20, 0, 0).unwrap_or_default(),
                        },
                    ),
                    (
                        "T2–T6 9:00",
                        Schedule::Weekly {
                            weekdays: vec![0, 1, 2, 3, 4],
                            time: chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap_or_default(),
                        },
                    ),
                    (
                        "Cuối tuần 10:00",
                        Schedule::Weekly {
                            weekdays: vec![5, 6],
                            time: chrono::NaiveTime::from_hms_opt(10, 0, 0).unwrap_or_default(),
                        },
                    ),
                ];
                for (label, preset) in presets {
                    if ui.button(label).clicked() {
                        schedule = Some(preset);
                        changed = true;
                    }
                }
            });
            ui.separator();
            // Mode chips in plain language (no cron jargon on the
            // main screen). The mode is derived from the draft
            // schedule every frame, so a preset click or a loaded
            // scenario always shows the right chip.
            let mode = sched_mode(&schedule);
            ui.label("Chạy khi nào:");
            ui.horizontal_wrapped(|ui| {
                for (m, label) in [
                    (SchedMode::Minutes, "Mỗi vài phút"),
                    (SchedMode::Hours, "Mỗi vài giờ"),
                    (SchedMode::Daily, "Hàng ngày"),
                    (SchedMode::Weekly, "Hàng tuần"),
                    (SchedMode::Once, "Một lần"),
                    (SchedMode::Custom, "Tùy chỉnh (giây)"),
                    (SchedMode::Cron, "Nâng cao (Cron)"),
                ] {
                    let chip = ui.selectable_label(mode == m, label);
                    let chip = if m == SchedMode::Cron {
                        chip.on_hover_text("Biểu thức Cron cho lịch phức tạp — chỉ dùng khi cần.")
                    } else {
                        chip
                    };
                    if chip.clicked() {
                        if m == SchedMode::Cron && mode == SchedMode::Cron {
                            // Already a cron schedule: the chip
                            // toggles the advanced section.
                            let open = self.sched_cron_open.unwrap_or(true);
                            self.sched_cron_open = Some(!open);
                        } else if mode != m {
                            schedule = Some(self.sched_convert(&schedule, m, &timezone));
                            if m == SchedMode::Cron {
                                self.sched_cron_open = Some(true);
                            }
                            changed = true;
                        }
                    }
                }
            });
            // Per-mode fields (only the active mode's inputs show).
            match &mut schedule {
                Some(Schedule::EveryMinutes { minutes }) => {
                    ui.horizontal(|ui| {
                        ui.label("Cứ mỗi");
                        if ui
                            .add(egui::DragValue::new(minutes).range(1..=1440))
                            .changed()
                        {
                            self.sched_last_minutes = *minutes;
                            changed = true;
                        }
                        ui.label("phút gửi một lần.");
                    });
                }
                Some(Schedule::EveryHours { hours }) => {
                    ui.horizontal(|ui| {
                        ui.label("Cứ mỗi");
                        if ui.add(egui::DragValue::new(hours).range(1..=24)).changed() {
                            self.sched_last_hours = *hours;
                            changed = true;
                        }
                        ui.label("giờ gửi một lần.");
                    });
                }
                Some(Schedule::EverySeconds { seconds }) => {
                    ui.horizontal(|ui| {
                        ui.label("Cứ mỗi");
                        if ui
                            .add(egui::DragValue::new(seconds).range(60..=86400))
                            .changed()
                        {
                            self.sched_last_seconds = *seconds;
                            changed = true;
                        }
                        ui.label("giây gửi một lần.");
                    });
                    ui.label(
                        RichText::new(format!("= {}", crate::scenario::describe_seconds(*seconds)))
                            .small()
                            .color(theme::palette().text_muted),
                    )
                    .on_hover_text(
                        "Tối thiểu 60 giây: mỗi kênh chỉ gửi tối đa 1 lần/phút theo mặc định.",
                    );
                }
                Some(Schedule::Daily { time }) => {
                    let mut text = time.format("%H:%M").to_string();
                    ui.horizontal(|ui| {
                        ui.label("Vào lúc");
                        if ui
                            .add(egui::TextEdit::singleline(&mut text).desired_width(64.0))
                            .changed()
                        {
                            match chrono::NaiveTime::parse_from_str(&text, "%H:%M") {
                                Ok(t) => {
                                    *time = t;
                                    self.sched_last_time = t;
                                    changed = true;
                                }
                                Err(_) => error = Some("Giờ phải là HH:MM (24h).".to_string()),
                            }
                        }
                        ui.label("hàng ngày.");
                    });
                }
                Some(Schedule::Weekly { weekdays, time }) => {
                    let names = ["T2", "T3", "T4", "T5", "T6", "T7", "CN"];
                    ui.label("Vào những ngày:");
                    ui.horizontal_wrapped(|ui| {
                        for (day, name) in names.iter().enumerate() {
                            let mut on = weekdays.contains(&(day as u8));
                            if ui.checkbox(&mut on, *name).changed() {
                                if on {
                                    weekdays.push(day as u8);
                                    weekdays.sort_unstable();
                                } else {
                                    weekdays.retain(|d| *d != day as u8);
                                }
                                self.sched_last_weekdays = weekdays.clone();
                                changed = true;
                            }
                        }
                    });
                    if weekdays.is_empty() {
                        error = Some("Chọn ít nhất một ngày trong tuần.".to_string());
                    }
                    let mut text = time.format("%H:%M").to_string();
                    ui.horizontal(|ui| {
                        ui.label("Vào lúc");
                        if ui
                            .add(egui::TextEdit::singleline(&mut text).desired_width(64.0))
                            .changed()
                        {
                            match chrono::NaiveTime::parse_from_str(&text, "%H:%M") {
                                Ok(t) => {
                                    *time = t;
                                    self.sched_last_time = t;
                                    changed = true;
                                }
                                Err(_) => error = Some("Giờ phải là HH:MM (24h).".to_string()),
                            }
                        }
                        ui.label("hàng tuần.");
                    });
                }
                Some(Schedule::Once { at }) => {
                    let tz = crate::scenario::tz_from_name(&timezone);
                    let at_tz = at.with_timezone(&tz);
                    let mut date_text = at_tz.format("%d/%m/%Y").to_string();
                    let mut time_text = at_tz.format("%H:%M").to_string();
                    ui.horizontal(|ui| {
                        ui.label("Ngày (DD/MM/YYYY):");
                        if ui
                            .add(egui::TextEdit::singleline(&mut date_text).desired_width(96.0))
                            .changed()
                        {
                            match chrono::NaiveDate::parse_from_str(&date_text, "%d/%m/%Y") {
                                Ok(d) => {
                                    match crate::scenario::resolve_wall_time(d, at_tz.time(), tz) {
                                        Some(t) => {
                                            *at = t.with_timezone(&chrono::Utc);
                                            changed = true;
                                        }
                                        None => {
                                            error = Some(
                                                "Ngày/giờ này không tồn tại (đổi giờ mùa hè)."
                                                    .to_string(),
                                            )
                                        }
                                    }
                                }
                                Err(_) => error = Some("Ngày phải là DD/MM/YYYY.".to_string()),
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Giờ (HH:MM):");
                        if ui
                            .add(egui::TextEdit::singleline(&mut time_text).desired_width(64.0))
                            .changed()
                        {
                            match chrono::NaiveTime::parse_from_str(&time_text, "%H:%M") {
                                Ok(t) => {
                                    match crate::scenario::resolve_wall_time(
                                        at_tz.date_naive(),
                                        t,
                                        tz,
                                    ) {
                                        Some(res) => {
                                            *at = res.with_timezone(&chrono::Utc);
                                            changed = true;
                                        }
                                        None => {
                                            error = Some(
                                                "Ngày/giờ này không tồn tại (đổi giờ mùa hè)."
                                                    .to_string(),
                                            )
                                        }
                                    }
                                }
                                Err(_) => error = Some("Giờ phải là HH:MM (24h).".to_string()),
                            }
                        }
                    });
                }
                Some(Schedule::Cron { expr }) => {
                    // Advanced only: behind the "Nâng cao (Cron)"
                    // chip above, auto-open when the draft schedule
                    // is already Cron, so an old cron is never hidden
                    // silently. (No second toggle here: the chip
                    // already toggles it, and two identical controls
                    // stacked read as a bug.)
                    if self.sched_cron_open.unwrap_or(true) {
                        ui.horizontal(|ui| {
                            ui.label("Biểu thức Cron:");
                            if ui.text_edit_singleline(expr).changed() {
                                changed = true;
                            }
                        });
                        theme::muted(ui, "Ví dụ: 0 9 * * * = 9:00 hàng ngày.");
                    }
                    // Inline validation on every frame (not only on
                    // change): without it, a half-typed expression
                    // reaches the write-back, fails validate(), and
                    // leaves a stale "Lịch không hợp lệ — chưa lưu"
                    // status banner even after the user fixes it and
                    // the value saves.
                    if let Err(e) = crate::scenario::parse_cron(expr) {
                        error = Some(e);
                    }
                }
                None => {
                    theme::muted(ui, "Chưa có lịch — chọn một mẫu nhanh ở trên.");
                }
            }
            // Timezone (Q7: shown with the schedule, fail-closed).
            ui.horizontal(|ui| {
                ui.label("Múi giờ:");
                if ui.text_edit_singleline(&mut timezone).changed() {
                    changed = true;
                }
            });
            ui.horizontal_wrapped(|ui| {
                for tz in [
                    "Asia/Ho_Chi_Minh",
                    "Asia/Bangkok",
                    "UTC",
                    "Asia/Tokyo",
                    "Europe/London",
                    "America/New_York",
                ] {
                    if ui.small_button(tz).clicked() {
                        timezone = tz.to_string();
                        changed = true;
                    }
                }
            });
            // Next run with timezone shown. Direct call, deliberately
            // not cached: this is the DRAFT schedule being edited
            // (one call per frame for one scenario), and every
            // keystroke changes the schedule anyway.
            if let Some(sc) = &schedule {
                let next = sc.next_after(chrono::Local::now(), &timezone);
                theme::muted(
                    ui,
                    &format!("Lịch tới: {} ({})", next.format("%d/%m/%Y %H:%M"), timezone),
                );
            }
            // Simulation (Group 1): the next 10 runs of the DRAFT
            // schedule with blocked-run warnings. Cached by draft
            // key so a sparse cron is not re-walked every frame.
            ui.separator();
            ui.label(RichText::new(t(self.lang(), "builder.simulation")).strong());
            let key = format!("{i}|{schedule:?}|{timezone}");
            let cached =
                self.sim_cache
                    .as_ref()
                    .and_then(|(k, v)| if *k == key { Some(v.clone()) } else { None });
            let sim_runs = match cached {
                Some(v) => v,
                None => {
                    let draft = self
                        .scenarios
                        .lock()
                        .map(|l| l.get(i).cloned())
                        .unwrap_or_default();
                    let runs = match draft {
                        Some(mut sc) => {
                            sc.schedule = schedule.clone();
                            sc.timezone = timezone.clone();
                            let dest = sc
                                .primary_destination_id()
                                .and_then(|id| self.store.load_destination(id).ok().flatten());
                            let sent = dest
                                .as_ref()
                                .map(|d| self.store.count_sends_today_for_destination(&d.id))
                                .unwrap_or(0);
                            let is_webhook = self.config.send_mode == SendMode::Webhook;
                            let cap = self.config.global_daily_cap;
                            crate::timeline::simulate_scenario(
                                &sc,
                                dest.as_ref(),
                                is_webhook,
                                sent,
                                cap,
                                chrono::Local::now(),
                                10,
                            )
                        }
                        None => Vec::new(),
                    };
                    self.sim_cache = Some((key, runs.clone()));
                    runs
                }
            };
            if sim_runs.is_empty() {
                theme::muted(ui, "Không có lần chạy nào trong 30 ngày tới.");
            } else {
                // Audit M7: when every run is blocked for the same
                // reason, ten identical warnings bury the signal.
                // Show the first three + one summary line instead.
                let (shown, shared_reason) = collapse_sim_runs(&sim_runs);
                for run in &sim_runs[..shown] {
                    ui.horizontal(|ui| {
                        ui.label(run.at.format("%d/%m/%Y %H:%M").to_string());
                        if let Some(reason) = &run.blocked {
                            ui.label(
                                RichText::new(format!("sẽ bỏ qua: {reason}"))
                                    .color(theme::palette().warning)
                                    .small(),
                            );
                        }
                    });
                }
                if let Some(reason) = shared_reason {
                    if sim_runs.len() > shown {
                        theme::muted(
                            ui,
                            &format!(
                                "và {} lần nữa — tất cả sẽ bị bỏ qua vì {}",
                                sim_runs.len() - shown,
                                reason
                            ),
                        );
                    }
                }
            }
            if let Some(e) = &error {
                ui.label(RichText::new(e).color(theme::palette().danger));
            }
        });
        // Keep the session draft in sync with the editor, valid
        // or not, so an invalid half-typed value is kept for the
        // next frame instead of reverting to the saved schedule.
        // (Before the write-back below: its early returns must not
        // skip the sync.)
        self.sched_draft = Some((schedule.clone(), timezone.clone()));
        // Write back (only when valid: schedule validates + timezone parses).
        if changed && error.is_none() {
            if timezone.parse::<chrono_tz::Tz>().is_err() {
                self.set_status(&format!("Múi giờ '{timezone}' không rõ — chưa lưu."));
                return;
            }
            if let Some(sc) = &schedule {
                if let Err(e) = sc.validate() {
                    self.set_status(&format!("Lịch không hợp lệ — chưa lưu: {e}"));
                    return;
                }
            }
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.schedule = schedule;
                    s.timezone = timezone;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// Template library (Q6): save the composed text as a template,
    /// insert a template into this scenario's messages, delete one.
    pub(super) fn show_template_library(&mut self, ui: &mut egui::Ui, i: usize) {
        theme::card(ui, |ui| {
            theme::section_title(ui, t(self.lang(), "builder.templates"));
            let templates = self.store.load_templates().unwrap_or_default();
            // One row cannot hold the name field plus the long
            // save button in this narrow column (the row widened
            // the card and clipped the note below it — verified by
            // screenshot at 900x600): field above, button below.
            ui.add(egui::TextEdit::singleline(&mut self.template_name).hint_text("Tên mẫu..."));
            {
                let can_save = !self.template_name.trim().is_empty()
                    && !self.new_message.trim().is_empty()
                    && !over_limit(self.new_message.trim());
                if ui
                    .add_enabled(can_save, egui::Button::new("Lưu tin đang soạn thành mẫu"))
                    .clicked()
                {
                    match self
                        .store
                        .save_template(&self.template_name, self.new_message.trim())
                    {
                        Ok(_) => {
                            self.template_name.clear();
                            self.set_status("Đã lưu mẫu.");
                        }
                        Err(e) => self.set_status(&format!("Không lưu được mẫu: {e}")),
                    }
                }
            }
            theme::muted(
                ui,
                "Mẫu được lưu chung cho mọi kịch bản, không chứa secret.",
            );
            if templates.is_empty() {
                theme::muted(ui, "Chưa có mẫu nào.");
            }
            for (id, name, content) in &templates {
                ui.horizontal(|ui| {
                    ui.label(format!("• {name}: {content}"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Xóa").clicked() {
                            self.persist_or_report("xóa được mẫu", self.store.delete_template(id));
                        }
                        if ui.button("Chèn vào kịch bản").clicked() {
                            if let Ok(mut list) = self.scenarios.lock() {
                                if let Some(s) = list.get_mut(i) {
                                    s.messages.push(content.clone());
                                }
                            }
                            if self.save_scenarios_or_report() {
                                self.set_status("Đã chèn mẫu vào kịch bản này.");
                            }
                        }
                    });
                });
            }
        });
    }

    /// Emoji picker (Q10): offline grid from the shortcode table
    /// (inserts the real Unicode character, so the sent message
    /// contains the emoji itself) + custom emoji markup paste.
    pub(super) fn show_emoji_picker(&mut self, ui: &mut egui::Ui) {
        if ui
            .button(if self.show_emoji_picker {
                "Đóng bảng emoji"
            } else {
                "Emoji"
            })
            .clicked()
        {
            self.show_emoji_picker = !self.show_emoji_picker;
        }
        if !self.show_emoji_picker {
            return;
        }
        theme::card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (_, emoji) in crate::preview::EMOJI_PICKER_LIST {
                    if ui.button(*emoji).clicked() {
                        self.new_message.push_str(emoji);
                    }
                }
            });
            ui.separator();
            ui.label("Emoji tùy chỉnh (dán <:tên:id> hoặc URL CDN):");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.custom_emoji_input)
                        .hint_text("<:name:123456789>"),
                );
                if ui.button("Chèn").clicked() && !self.custom_emoji_input.trim().is_empty() {
                    self.new_message.push_str(self.custom_emoji_input.trim());
                    self.custom_emoji_input.clear();
                }
            });
            ui.label(
                RichText::new("Chỉ hiện trong Discord nếu server có emoji đó.")
                    .small()
                    .color(theme::palette().text_muted),
            )
            .on_hover_text(
                "Webhook dùng emoji của server chứa kênh. Xem trước hiện nguyên văn markup.",
            );
        });
    }

    /// Embed composer (Q8, extended by idea #8): up to 10 rich
    /// embeds per scenario, sent with every message. Limits are
    /// shown live (per embed AND the 6000-char total across all
    /// of them); drafts save as edited, and validation gates
    /// enabling/sending instead of the editor.
    /// Advanced tab (audit H1/M10): every send option in ONE card,
    /// one row per option, with each composer expanding inline under
    /// its checkbox. Previously each option was its own large card
    /// (title + padding) for a single checkbox. The four composers
    /// below render bare into this card.
    pub(super) fn show_send_options_card(&mut self, ui: &mut egui::Ui, i: usize) {
        theme::card(ui, |ui| {
            theme::section_title(ui, "Tùy chọn gửi");
            // Silent send (moved here from the message tab's content
            // source: it is a send option, not message content).
            let mut silent = self
                .scenarios
                .lock()
                .map(|l| l.get(i).map(|s| s.silent_send).unwrap_or(false))
                .unwrap_or(false);
            if ui
                .checkbox(&mut silent, "Gửi im lặng (không tạo thông báo)")
                .changed()
            {
                if let Ok(mut list) = self.scenarios.lock() {
                    if let Some(s) = list.get_mut(i) {
                        s.silent_send = silent;
                        self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                    }
                }
            }
            ui.separator();
            self.show_embed_composer(ui, i);
            ui.separator();
            self.show_poll_composer(ui, i);
            ui.separator();
            self.show_edit_mode_section(ui, i);
            ui.separator();
            self.show_attachments_section(ui, i);
        });
    }

    pub(super) fn show_embed_composer(&mut self, ui: &mut egui::Ui, i: usize) {
        let mut embeds = self
            .scenarios
            .lock()
            .map(|l| l.get(i).map(|s| s.embeds.clone()).unwrap_or_default())
            .unwrap_or_default();
        let mut changed = false;
        let mut error: Option<String> = None;
        let mut enabled = !embeds.is_empty();
        if ui.checkbox(&mut enabled, "Gửi kèm embed").changed() {
            if enabled {
                if embeds.is_empty() {
                    embeds.push(crate::embed::Embed::default());
                }
            } else {
                embeds.clear();
            }
            changed = true;
        }
        if enabled {
            let mut to_remove: Option<usize> = None;
            for (idx, embed) in embeds.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(theme::semibold(&format!("Embed {}", idx + 1), 15.0));
                    if ui.button("Xóa embed này").clicked() {
                        to_remove = Some(idx);
                    }
                });
                Self::show_embed_editor(ui, embed, &mut changed, &mut error);
                ui.separator();
            }
            if let Some(idx) = to_remove {
                embeds.remove(idx);
                changed = true;
            }
            if embeds.len() < crate::embed::EMBED_MAX_COUNT && ui.button("+ Thêm embed").clicked()
            {
                embeds.push(crate::embed::Embed::default());
                changed = true;
            }
            let total: usize = embeds.iter().map(|e| e.total_chars()).sum();
            theme::muted(
                ui,
                &format!(
                    "Tổng tất cả embed: {total}/6000 ký tự (giới hạn của Discord, tính chung).",
                ),
            );
            if let Err(validation) = crate::embed::validate_embeds(&embeds) {
                ui.label(RichText::new(validation).color(theme::palette().danger));
            }
        }
        if let Some(e) = &error {
            ui.label(RichText::new(e).color(theme::palette().danger));
        }
        if changed && error.is_none() {
            // Drafts save unconditionally: the composer is an
            // editor, not a gate. An invalid embed set cannot be
            // ENABLED or SENT (validate_inner rejects it), but
            // the draft must persist across frames — otherwise
            // the enable checkbox unchecks itself on the next
            // frame and the composer can never be filled in.
            // (This was a latent Q8 bug: the old fail-closed
            // save made the composer un-enterable.)
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.embeds = embeds;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// The field editor + preview for ONE embed. Shared by every
    /// embed in the composer; touches no app state.
    pub(super) fn show_embed_editor(
        ui: &mut egui::Ui,
        e: &mut crate::embed::Embed,
        changed: &mut bool,
        error: &mut Option<String>,
    ) {
        ui.horizontal(|ui| {
            ui.label("Tiêu đề (tối đa 256):");
            if ui.text_edit_singleline(&mut e.title).changed() {
                *changed = true;
            }
        });
        ui.label("Mô tả (tối đa 4096):");
        if ui
            .add(
                egui::TextEdit::multiline(&mut e.description)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            )
            .changed()
        {
            *changed = true;
        }
        ui.horizontal(|ui| {
            ui.label("Tác giả (tối đa 256):");
            if ui.text_edit_singleline(&mut e.author_name).changed() {
                *changed = true;
            }
        });
        ui.horizontal(|ui| {
            ui.label("Link tiêu đề (https, để trống = không link):");
            if ui.text_edit_singleline(&mut e.url).changed() {
                *changed = true;
            }
        });
        ui.horizontal(|ui| {
            ui.label("Ảnh lớn (URL https, để trống = không ảnh):");
            if ui.text_edit_singleline(&mut e.image_url).changed() {
                *changed = true;
            }
        });
        ui.horizontal(|ui| {
            ui.label("Ảnh nhỏ góc phải (URL https):");
            if ui.text_edit_singleline(&mut e.thumbnail_url).changed() {
                *changed = true;
            }
        });
        // Color: hex field + presets.
        let mut hex = e.color.map(|c| format!("{c:06X}")).unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label("Màu (hex RRGGBB, để trống = mặc định):");
            if ui.text_edit_singleline(&mut hex).changed() {
                let hex_trim = hex.trim().trim_start_matches('#');
                if hex_trim.is_empty() {
                    e.color = None;
                    *changed = true;
                } else if hex_trim.len() == 6 && u32::from_str_radix(hex_trim, 16).is_ok() {
                    e.color = u32::from_str_radix(hex_trim, 16).ok();
                    *changed = true;
                } else {
                    *error = Some("Màu phải là 6 ký tự hex (vd: 5865F2).".to_string());
                }
            }
            for (label, value) in [
                ("Tím Discord", 0x5865F2u32),
                ("Xanh", 0x57F287),
                ("Đỏ", 0xED4245),
                ("Vàng", 0xFEE75C),
                ("Tím", 0x9B59B6),
            ] {
                if ui.small_button(label).clicked() {
                    e.color = Some(value);
                    *changed = true;
                }
            }
        });
        ui.label("Các trường (tối đa 25, tên 256 / giá trị 1024):");
        let mut to_remove: Option<usize> = None;
        for (idx, field) in e.fields.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut field.name).hint_text("Tên trường"));
                ui.add(egui::TextEdit::singleline(&mut field.value).hint_text("Giá trị"));
                ui.checkbox(&mut field.inline, "Cùng hàng");
                if ui.button("Xóa").clicked() {
                    to_remove = Some(idx);
                }
            });
        }
        if let Some(idx) = to_remove {
            e.fields.remove(idx);
            *changed = true;
        }
        if e.fields.len() < crate::embed::EMBED_MAX_FIELDS && ui.button("+ Thêm trường").clicked()
        {
            e.fields.push(crate::embed::EmbedField::default());
            *changed = true;
        }
        ui.horizontal(|ui| {
            ui.label("Chân trang (tối đa 2048):");
            if ui.text_edit_singleline(&mut e.footer_text).changed() {
                *changed = true;
            }
        });
        theme::muted(ui, &format!("Embed này: {}/6000 ký tự.", e.total_chars()));
        if let Err(validation) = e.validate() {
            ui.label(RichText::new(validation).color(theme::palette().danger));
        }
        // Preview card.
        ui.add_space(4.0);
        theme::card(ui, |ui| {
            if let Some(color) = e.color {
                ui.label(
                    RichText::new(format!("■ Màu #{color:06X}"))
                        .color(theme::palette().text_secondary),
                );
            }
            if !e.author_name.trim().is_empty() {
                theme::muted(ui, &e.author_name);
            }
            if !e.title.trim().is_empty() {
                ui.label(theme::semibold(&e.title, 16.0));
            }
            if !e.url.trim().is_empty() {
                theme::muted(ui, &format!("Liên kết: {}", e.url));
            }
            if !e.description.trim().is_empty() {
                ui.label(&e.description);
            }
            for field in &e.fields {
                ui.horizontal(|ui| {
                    ui.label(theme::semibold(&field.name, 14.0));
                    ui.label(&field.value);
                });
            }
            if !e.footer_text.trim().is_empty() {
                theme::muted(ui, &e.footer_text);
            }
            if !e.thumbnail_url.trim().is_empty() {
                theme::muted(ui, &format!("Ảnh nhỏ: {}", e.thumbnail_url));
            }
            if !e.image_url.trim().is_empty() {
                theme::muted(ui, &format!("Ảnh lớn: {}", e.image_url));
            }
        });
    }

    /// Poll composer (idea #3): one poll per scenario, sent with
    /// every message. Limits are shown live; drafts save as
    /// edited, and validation gates enabling/sending instead of
    /// the editor. Results are NOT readable via webhook — the
    /// note says so.
    pub(super) fn show_poll_composer(&mut self, ui: &mut egui::Ui, i: usize) {
        let mut poll = self
            .scenarios
            .lock()
            .map(|l| l.get(i).and_then(|s| s.poll.clone()))
            .unwrap_or(None);
        let mut changed = false;
        let mut enabled = poll.is_some();
        if ui
            .checkbox(&mut enabled, "Gửi kèm bình chọn")
            .on_hover_text("Bình chọn có thể gửi kèm tin nhắn trống.")
            .changed()
        {
            poll = if enabled {
                Some(crate::poll::Poll::default())
            } else {
                None
            };
            changed = true;
        }
        if let Some(p) = &mut poll {
            ui.horizontal(|ui| {
                ui.label("Câu hỏi (tối đa 300):");
                if ui.text_edit_singleline(&mut p.question).changed() {
                    changed = true;
                }
            });
            ui.label("Đáp án (2–10, mỗi đáp án tối đa 55 ký tự):");
            let mut to_remove: Option<usize> = None;
            // Length read before the mutable iteration: the
            // remove button must not borrow `p.answers` again.
            let n_answers = p.answers.len();
            for (idx, answer) in p.answers.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(format!("{}.", idx + 1));
                    if ui.text_edit_singleline(answer).changed() {
                        changed = true;
                    }
                    if n_answers > crate::poll::POLL_MIN_ANSWERS && ui.button("Xóa").clicked() {
                        to_remove = Some(idx);
                    }
                });
            }
            if let Some(idx) = to_remove {
                p.answers.remove(idx);
                changed = true;
            }
            if p.answers.len() < crate::poll::POLL_MAX_ANSWERS
                && ui.button("+ Thêm đáp án").clicked()
            {
                p.answers.push(String::new());
                changed = true;
            }
            ui.horizontal(|ui| {
                ui.label("Hết hạn sau:");
                if ui
                    .add(
                        egui::DragValue::new(&mut p.duration_hours)
                            .range(1..=168)
                            .suffix(" giờ"),
                    )
                    .changed()
                {
                    changed = true;
                }
                if ui
                    .checkbox(&mut p.allow_multiselect, "Cho chọn nhiều đáp án")
                    .changed()
                {
                    changed = true;
                }
            });
            if let Err(validation) = p.validate() {
                ui.label(RichText::new(validation).color(theme::palette().danger));
            }
            theme::muted(
                ui,
                "Kết quả bình chọn không đọc được qua webhook — xem trên Discord.",
            );
        }
        if changed {
            // Drafts save unconditionally (same reason as the
            // embed composer): an invalid poll cannot be enabled
            // or sent, but the draft must persist across frames.
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.poll = poll;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// Edit-in-place section (idea #2): toggle + explanation + the
    /// remembered message ids + a "forget" button. Reads the
    /// scenario into locals, edits, and writes back when changed
    /// (same pattern as the composers).
    pub(super) fn show_edit_mode_section(&mut self, ui: &mut egui::Ui, i: usize) {
        let (mut edit_on, remembered) = self
            .scenarios
            .lock()
            .map(|l| {
                l.get(i)
                    .map(|s| (s.edit_last_message, s.last_message_ids.len()))
                    .unwrap_or((false, 0))
            })
            .unwrap_or((false, 0));
        let mut changed = false;
        let mut forget = false;
        if ui
                .checkbox(
                    &mut edit_on,
                    "Mỗi lần chạy sửa tin nhắn cũ thay vì gửi tin mới",
                )
                .on_hover_text(
                    "Chỉ nội dung và embed được sửa — bình chọn và tệp đính kèm chỉ đi kèm tin gửi mới.",
                )
                .changed()
            {
                changed = true;
            }
        theme::muted(
            ui,
            "Lần đầu vẫn gửi tin mới; các lần sau sửa tin đó. Tin đã xóa thì gửi mới.",
        );
        if remembered > 0 {
            ui.horizontal(|ui| {
                theme::muted(ui, &format!("Đang nhớ {remembered} tin nhắn."));
                if ui.button("Quên tin nhắn cũ").clicked() {
                    forget = true;
                }
            });
            theme::muted(ui, "Quên xong, lần chạy tới sẽ gửi tin mới.");
        }
        if changed || forget {
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.edit_last_message = edit_on;
                    if forget {
                        s.last_message_ids.clear();
                    }
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// Attachments section (idea #4): editable path list with a
    /// per-file status (exists/size/missing/oversize), an add row,
    /// and remove buttons. Paths are edited in a local draft and
    /// written back when changed (same pattern as the composers).
    /// Status checks are plain `metadata` calls — cheap for a
    /// handful of files, and they never read file contents.
    pub(super) fn show_attachments_section(&mut self, ui: &mut egui::Ui, i: usize) {
        let mut paths: Vec<String> = self
            .scenarios
            .lock()
            .map(|l| l.get(i).map(|s| s.attachments.clone()).unwrap_or_default())
            .unwrap_or_default();
        let mut changed = false;
        let mut remove: Option<usize> = None;
        ui.label(theme::semibold("Tệp đính kèm", 15.0))
            .on_hover_text(
                "Tệp đi kèm mỗi tin gửi mới, không đi kèm khi sửa tin cũ. File không đi kèm khi xuất cấu hình.",
            );
        theme::muted(
            ui,
            "Tối đa 10 tệp, mỗi tệp tối đa 8 MB; chỉ đường dẫn được lưu.",
        );
        for (idx, path) in paths.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::TextEdit::singleline(path)
                            .hint_text("/đường/dẫn/tới/file.png")
                            .desired_width(260.0),
                    )
                    .changed()
                {
                    changed = true;
                }
                // Per-file status, computed fresh each frame.
                let status = attachment_status(path.trim());
                match status {
                    AttachmentStatus::Ok(size) => {
                        theme::muted(ui, &format_bytes(size));
                    }
                    AttachmentStatus::Missing => {
                        ui.label(
                            RichText::new("không tìm thấy — sẽ bị bỏ qua")
                                .color(theme::palette().danger),
                        );
                    }
                    AttachmentStatus::Oversize(size) => {
                        ui.label(
                            RichText::new(format!(
                                "{} — quá 8 MB, sẽ bị bỏ qua",
                                format_bytes(size)
                            ))
                            .color(theme::palette().danger),
                        );
                    }
                    AttachmentStatus::NotAFile => {
                        ui.label(
                            RichText::new("không phải file — sẽ bị bỏ qua")
                                .color(theme::palette().danger),
                        );
                    }
                    AttachmentStatus::Empty => {}
                }
                if ui.button("x").clicked() {
                    remove = Some(idx);
                }
            });
        }
        if let Some(idx) = remove {
            paths.remove(idx);
            changed = true;
        }
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.new_attachment_path)
                    .hint_text("Đường dẫn file mới…")
                    .desired_width(260.0),
            );
            let can_add = !self.new_attachment_path.trim().is_empty() && paths.len() < 10;
            if ui
                .add_enabled(can_add, egui::Button::new("+ Thêm tệp"))
                .clicked()
            {
                paths.push(self.new_attachment_path.trim().to_string());
                self.new_attachment_path.clear();
                changed = true;
            }
            theme::muted(ui, &format!("{}/10 tệp", paths.len()));
        });
        if changed {
            if let Ok(mut list) = self.scenarios.lock() {
                if let Some(s) = list.get_mut(i) {
                    s.attachments = paths;
                    self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                }
            }
        }
    }

    /// Discord-style preview of the message being composed (QoL Q1):
    /// markdown segments, emoji shortcodes expanded for display, and
    /// a live character counter. Empty input shows nothing.
    pub(super) fn show_message_preview(&self, ui: &mut egui::Ui) {
        if self.new_message.trim().is_empty() {
            return;
        }
        let raw = self.new_message.trim();
        let count = char_count(raw);
        let too_long = count > crate::preview::DISCORD_CONTENT_LIMIT;
        ui.horizontal(|ui| {
            ui.label("Xem trước:");
            let counter = format!("{count}/2000 ký tự");
            if too_long {
                ui.label(RichText::new(counter).color(theme::palette().danger));
            } else {
                theme::muted(ui, &counter);
            }
        });
        theme::card(ui, |ui| {
            // Expand shortcodes for display only; the sent text keeps
            // exactly what the user typed (see preview.rs).
            let expanded = expand_shortcodes(raw);
            ui.horizontal_wrapped(|ui| {
                for seg in parse_markdown(&expanded) {
                    let mut text = RichText::new(seg.text);
                    if seg.bold {
                        text = text.strong();
                    }
                    if seg.italic {
                        text = text.italics();
                    }
                    if seg.strike {
                        text = text.strikethrough();
                    }
                    if seg.underline {
                        text = text.underline();
                    }
                    if seg.code {
                        text = text.monospace();
                    }
                    ui.label(text);
                }
            });
        });
        theme::muted(
            ui,
            "Xem trước hiển thị emoji từ :tên:; tin gửi đi giữ nguyên văn bản đã gõ.",
        );
    }

    /// Editor panel for the selected `ActionSendCommand` node: kind,
    /// name, prefix/args or slash application/options, plus a Test
    /// button. Reads the node config into a local `CommandConfig`,
    /// edits it, and writes it back when changed (same pattern as
    /// channel_id above).
    pub(super) fn show_command_editor(&mut self, ui: &mut egui::Ui, i: usize) {
        let Some(sel_id) = self.selected_node.clone() else {
            return;
        };
        let mut cfg_opt: Option<CommandConfig> = None;
        if let Ok(list) = self.scenarios.lock() {
            if let Some(s) = list.get(i) {
                if let Some(n) = s.nodes.iter().find(|n| n.id == sel_id) {
                    if n.kind == NodeKind::ActionSendCommand {
                        cfg_opt = Some(CommandConfig::from_node(n));
                    }
                }
            }
        }
        let Some(mut cfg) = cfg_opt else {
            return;
        };
        ui.separator();
        theme::section_title(ui, "Lệnh Discord");
        let mut is_slash = cfg.is_slash();
        egui::ComboBox::from_label("Loại lệnh")
            .selected_text(if is_slash {
                "Slash (/daily)"
            } else {
                "Lệnh thường (!rank)"
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut is_slash, false, "Lệnh thường (!rank)");
                ui.selectable_value(&mut is_slash, true, "Slash (/daily)");
            });
        cfg.kind = if is_slash {
            "slash".to_string()
        } else {
            "prefix".to_string()
        };
        ui.horizontal(|ui| {
            ui.label("Tên lệnh:");
            ui.add(egui::TextEdit::singleline(&mut cfg.name).hint_text("vd: daily, rank"));
        });
        if is_slash {
            ui.horizontal(|ui| {
                ui.label("Application ID:");
                ui.add(
                    egui::TextEdit::singleline(&mut cfg.application_id)
                        .hint_text("ID của bot (bắt buộc)"),
                );
            });
            ui.horizontal(|ui| {
                ui.label("Command ID:");
                ui.add(
                    egui::TextEdit::singleline(&mut cfg.command_id).hint_text("để trống để tự tìm"),
                );
            });
            ui.horizontal(|ui| {
                ui.label("Phiên bản:");
                ui.add(
                    egui::TextEdit::singleline(&mut cfg.version).hint_text("để trống để tự tìm"),
                );
            });
            ui.label("Tham số:");
            let mut opt_remove: Option<usize> = None;
            let mut child_remove: Option<(usize, usize)> = None;
            let mut child_add: Option<(usize, u8)> = None;
            for oi in 0..cfg.options.len() {
                let top_kind = cfg.options[oi].kind;
                let is_container = matches!(top_kind, 1 | 2);
                // Wrapped: name + kind + value + remove exceeds
                // the editor column at narrow windows (same
                // ScrollArea feedback-loop class).
                ui.horizontal_wrapped(|ui| {
                    let opt = &mut cfg.options[oi];
                    ui.add(
                        egui::TextEdit::singleline(&mut opt.name)
                            .hint_text(if is_container {
                                "tên lệnh con"
                            } else {
                                "tên"
                            })
                            .desired_width(90.0),
                    );
                    let mut kind = opt.kind;
                    egui::ComboBox::from_id_salt(format!("cmd_opt_kind_{oi}"))
                        .selected_text(slash_option_kind_label(kind))
                        .show_ui(ui, |ui| {
                            for (k, label) in SLASH_OPTION_KINDS {
                                ui.selectable_value(&mut kind, *k, *label);
                            }
                        });
                    // Kind switched to/from a container: drop the
                    // stale side (a container carries no value; a
                    // leaf carries no children).
                    if kind != opt.kind {
                        if matches!(kind, 1 | 2) {
                            opt.value.clear();
                        } else {
                            opt.options.clear();
                        }
                        opt.kind = kind;
                    }
                    if !matches!(opt.kind, 1 | 2) {
                        ui.add(
                            egui::TextEdit::singleline(&mut opt.value)
                                .hint_text("giá trị")
                                .desired_width(110.0),
                        );
                    }
                    if ui.button("x").clicked() {
                        opt_remove = Some(oi);
                    }
                });
                if is_container {
                    // Children, indented: leaf kinds inside a
                    // subcommand, only subcommands inside a group.
                    let child_kinds: &[(u8, &str)] = if top_kind == 2 {
                        &[(1, "Lệnh con")]
                    } else {
                        SLASH_LEAF_OPTION_KINDS
                    };
                    for ci in 0..cfg.options[oi].options.len() {
                        ui.horizontal_wrapped(|ui| {
                            ui.add_space(16.0);
                            let child = &mut cfg.options[oi].options[ci];
                            ui.add(
                                egui::TextEdit::singleline(&mut child.name)
                                    .hint_text("tên")
                                    .desired_width(90.0),
                            );
                            let mut kind = child.kind;
                            egui::ComboBox::from_id_salt(format!("cmd_opt_child_kind_{oi}_{ci}"))
                                .selected_text(slash_option_kind_label(kind))
                                .show_ui(ui, |ui| {
                                    for (k, label) in child_kinds {
                                        ui.selectable_value(&mut kind, *k, *label);
                                    }
                                });
                            if kind != child.kind {
                                if matches!(kind, 1 | 2) {
                                    child.value.clear();
                                } else {
                                    child.options.clear();
                                }
                                child.kind = kind;
                            }
                            if !matches!(child.kind, 1 | 2) {
                                ui.add(
                                    egui::TextEdit::singleline(&mut child.value)
                                        .hint_text("giá trị")
                                        .desired_width(110.0),
                                );
                            }
                            if ui.button("x").clicked() {
                                child_remove = Some((oi, ci));
                            }
                        });
                    }
                    let (add_label, add_kind) = if top_kind == 2 {
                        ("+ Thêm lệnh con", 1u8)
                    } else {
                        ("+ Thêm tham số con", 3u8)
                    };
                    if ui.button(add_label).clicked() {
                        child_add = Some((oi, add_kind));
                    }
                }
            }
            if let Some((oi, ci)) = child_remove {
                cfg.options[oi].options.remove(ci);
            }
            if let Some((oi, kind)) = child_add {
                cfg.options[oi].options.push(SlashOption {
                    kind,
                    ..Default::default()
                });
            }
            if let Some(oi) = opt_remove {
                cfg.options.remove(oi);
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("+ Thêm tham số").clicked() {
                    cfg.options.push(SlashOption::default());
                }
                if ui.button("+ Thêm lệnh con").clicked() {
                    cfg.options.push(SlashOption {
                        kind: 1,
                        ..Default::default()
                    });
                }
                if ui.button("+ Thêm nhóm lệnh con").clicked() {
                    cfg.options.push(SlashOption {
                        kind: 2,
                        ..Default::default()
                    });
                }
            });
            theme::muted(
                ui,
                "Lệnh slash cần Application ID của bot. Command ID để trống sẽ tự tìm theo tên; nếu không tìm được, hãy dán ID thủ công. Mỗi lần chạy sẽ chạy tất cả các bước Gửi lệnh theo thứ tự.",
            );
        } else {
            ui.horizontal(|ui| {
                ui.label("Tiền tố:");
                ui.add(
                    egui::TextEdit::singleline(&mut cfg.prefix)
                        .hint_text("!")
                        .desired_width(40.0),
                );
            });
            ui.label("Tham số:");
            let mut arg_remove: Option<usize> = None;
            for (ai, arg) in cfg.args.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(arg).hint_text("tham số"));
                    if ui.button("x").clicked() {
                        arg_remove = Some(ai);
                    }
                });
            }
            if let Some(ai) = arg_remove {
                cfg.args.remove(ai);
            }
            if ui.button("+ Thêm tham số").clicked() {
                cfg.args.push(String::new());
            }
            ui.label(format!("Xem trước: {}", cfg.compose_prefix()));
        }
        if self.config.send_mode == SendMode::Webhook {
            theme::muted(
                ui,
                "Chế độ Webhook không gửi được lệnh — chuyển sang chế độ Tài khoản để dùng lệnh.",
            );
        }
        ui.horizontal(|ui| {
            let enabled = self.config.send_mode != SendMode::Webhook;
            if ui
                .add_enabled(enabled, egui::Button::new("Test lệnh"))
                .clicked()
            {
                self.test_command(i, &sel_id);
            }
            theme::muted(ui, "Gửi thử lệnh này một lần ngay bây giờ.");
        });
        // Write back when changed (same pattern as channel_id).
        if let Ok(mut list) = self.scenarios.lock() {
            if let Some(s) = list.get_mut(i) {
                if let Some(n) = s.nodes.iter_mut().find(|n| n.id == sel_id) {
                    let new_cfg = serde_json::to_value(&cfg).unwrap_or_default();
                    if n.config != new_cfg {
                        n.config = new_cfg;
                        self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                    }
                }
            }
        }
    }

    /// Editor panel for the selected `UtilityCallApi` node (idea
    /// #5): HTTPS URL (saved via the secret store, never shown in
    /// plaintext after saving), variable name, JSON field path,
    /// timeout, and failure policy. Reads the node config into a
    /// local `ApiCallConfig`, edits it, and writes it back when
    /// changed (same pattern as the command editor).
    pub(super) fn show_api_editor(&mut self, ui: &mut egui::Ui, i: usize) {
        let Some(sel_id) = self.selected_node.clone() else {
            return;
        };
        let mut cfg_opt: Option<ApiCallConfig> = None;
        if let Ok(list) = self.scenarios.lock() {
            if let Some(s) = list.get(i) {
                if let Some(n) = s.nodes.iter().find(|n| n.id == sel_id) {
                    if n.kind == NodeKind::UtilityCallApi {
                        cfg_opt = Some(ApiCallConfig::from_node(n));
                    }
                }
            }
        }
        let Some(mut cfg) = cfg_opt else {
            return;
        };
        ui.separator();
        theme::section_title(ui, "Lấy dữ liệu từ đường link");
        theme::muted(
            ui,
            "Mỗi lần chạy, Nicord tải JSON từ địa chỉ này và đưa một trường vào biến mẫu. Chỉ dùng https. Địa chỉ có thể chứa khóa API nên được lưu mã hóa và không bao giờ hiện lại.",
        );
        if cfg.url_ref.trim().is_empty() {
            theme::muted(ui, "Chưa có địa chỉ nào được lưu.");
        } else if cfg.url_host.trim().is_empty() {
            theme::muted(ui, "Đã lưu một địa chỉ (máy này).");
        } else {
            theme::muted(
                ui,
                &format!("Đã lưu địa chỉ cho host {}.", cfg.url_host.trim()),
            );
        }
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.api_url_input)
                    .hint_text("https://api.example.com/data?key=...")
                    .password(true)
                    .desired_width(300.0),
            );
            if ui.button("Lưu địa chỉ").clicked() {
                let input = self.api_url_input.trim().to_string();
                match crate::apidata::parse_api_url(&input) {
                    Ok(host) => {
                        match store_secret(&api_url_entry(&sel_id), &input) {
                            Ok(stored) => {
                                // Best-effort cleanup of the previous
                                // entry (a re-save replaces it).
                                if !cfg.url_ref.trim().is_empty() {
                                    delete_secret(&cfg.url_ref);
                                }
                                cfg.url_ref = stored;
                                cfg.url_host = host;
                                self.api_url_input.clear();
                                self.set_status("Đã lưu địa chỉ API (mã hóa).");
                            }
                            Err(e) => {
                                self.set_status(&format!("Không lưu được địa chỉ API: {e}"));
                            }
                        }
                    }
                    Err(e) => self.set_status(&format!("Địa chỉ API không hợp lệ: {e}")),
                }
            }
            if !cfg.url_ref.trim().is_empty() && ui.button("Xóa địa chỉ").clicked() {
                delete_secret(&cfg.url_ref);
                cfg.url_ref.clear();
                cfg.url_host.clear();
                self.set_status("Đã xóa địa chỉ API.");
            }
        });
        ui.horizontal(|ui| {
            ui.label("Biến mẫu:");
            ui.add(
                egui::TextEdit::singleline(&mut cfg.variable)
                    .hint_text("temp")
                    .desired_width(120.0),
            );
            theme::muted(ui, "dùng trong tin nhắn như {{temp}}");
        });
        ui.horizontal(|ui| {
            ui.label("Trường JSON:");
            ui.add(
                egui::TextEdit::singleline(&mut cfg.field_path)
                    .hint_text("weather.temp")
                    .desired_width(180.0),
            );
            theme::muted(ui, "đường dẫn chấm, số là vị trí trong mảng");
        });
        ui.horizontal(|ui| {
            ui.label("Chờ tối đa (giây):");
            ui.add(egui::DragValue::new(&mut cfg.timeout_secs).range(1..=60));
            theme::muted(ui, "quá thời gian coi như lỗi");
        });
        let mut policy_empty = cfg.effective_on_failure() == "empty";
        egui::ComboBox::from_label("Khi lấy dữ liệu lỗi")
            .selected_text(if policy_empty {
                "Gửi với giá trị rỗng"
            } else {
                "Bỏ lượt này"
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut policy_empty, false, "Bỏ lượt này (ghi vào lịch sử)");
                ui.selectable_value(&mut policy_empty, true, "Gửi với giá trị rỗng");
            });
        cfg.on_failure = if policy_empty {
            "empty".to_string()
        } else {
            "skip".to_string()
        };
        if let Err(e) = cfg.validate() {
            ui.label(RichText::new(e).color(theme::palette().danger));
        }
        // Write back when changed (same pattern as the command editor).
        if let Ok(mut list) = self.scenarios.lock() {
            if let Some(s) = list.get_mut(i) {
                if let Some(n) = s.nodes.iter_mut().find(|n| n.id == sel_id) {
                    let new_cfg = serde_json::to_value(&cfg).unwrap_or_default();
                    if n.config != new_cfg {
                        n.config = new_cfg;
                        self.persist_or_report("lưu được kịch bản", self.store.save_scenario(s));
                    }
                }
            }
        }
    }

    /// Pinned action bar under the Builder editor: Validate, node
    /// buttons, Export/Import. Kept outside the editor's ScrollArea
    /// so the key actions are always visible in the 700 px window.
    /// Pinned action bar (audit H1/M8): ONE row — validate + an
    /// "add step" menu. Import/export used to take three more rows
    /// here; they moved to the Messages tab's File menu.
    pub(super) fn show_builder_actions(&mut self, ui: &mut egui::Ui, i: usize) {
        theme::slim_card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                if theme::primary_button(ui, "Kiểm tra hợp lệ").clicked() {
                    let result = self
                        .scenarios
                        .lock()
                        .ok()
                        .and_then(|l| l.get(i).map(|s| s.validate()));
                    match result {
                        Some(Ok(())) => self.set_status_with_kind(
                            "Hợp lệ: kịch bản đủ điều kiện chạy, chưa gửi gì.",
                            crate::theme::BannerKind::Success,
                        ),
                        Some(Err(e)) => self.set_status_with_kind(
                            &format!("Kiểm tra thất bại: {e}"),
                            crate::theme::BannerKind::Danger,
                        ),
                        None => self.set_status("Chưa chọn kịch bản nào."),
                    }
                }
                ui.menu_button("+ Thêm bước", |ui| {
                    let mut add: Option<NodeKind> = None;
                    if ui.button("Gửi tin nhắn").clicked() {
                        add = Some(NodeKind::ActionSendMessage);
                    }
                    if ui.button("Gửi lệnh").clicked() {
                        add = Some(NodeKind::ActionSendCommand);
                    }
                    if ui.button("Chờ").clicked() {
                        add = Some(NodeKind::UtilityWait);
                    }
                    if ui.button("Lấy dữ liệu").clicked() {
                        add = Some(NodeKind::UtilityCallApi);
                    }
                    if let Some(kind) = add {
                        if let Ok(mut list) = self.scenarios.lock() {
                            if let Some(s) = list.get_mut(i) {
                                s.nodes.push(Node::new(kind));
                            }
                        }
                        self.save_scenarios_or_report();
                        ui.close_menu();
                    }
                });
            });
        });
    }

    /// Export the selected scenario to `nicord-export-<id>.json` in
    /// the config dir (Group 2 flow, moved here from the pinned
    /// action bar — audit M8).
    pub(super) fn export_scenario_to_file(&mut self, i: usize) {
        let path = config_dir().join(format!(
            "nicord-export-{}.json",
            self.scenarios
                .lock()
                .ok()
                .and_then(|l| l.get(i).map(|s| s.id.clone()))
                .unwrap_or_default()
        ));
        let result = self.scenarios.lock().ok().and_then(|l| {
            l.get(i).map(|s| {
                serde_json::to_string_pretty(s)
                    .map_err(|e| e.to_string())
                    .and_then(|j| std::fs::write(&path, j).map_err(|e| e.to_string()))
            })
        });
        match result {
            Some(Ok(())) => {
                restrict_permissions(&path);
                self.set_status(&format!("Đã xuất ra {}", path.display()))
            }
            Some(Err(e)) => self.set_status(&format!("Xuất thất bại: {e}")),
            None => self.set_status("Chưa chọn kịch bản nào."),
        }
    }

    /// Import a scenario from `self.import_path` (Group 2 / QoL Q3:
    /// analyse first, import only when the file is usable).
    pub(super) fn import_scenario_from_path(&mut self) {
        let path = self.import_path.trim().to_string();
        match crate::backup::read_import_file(std::path::Path::new(&path)) {
            Ok(text) => {
                let is_webhook = self.config.send_mode == SendMode::Webhook;
                // QoL Q3: analyse first (warnings + validation),
                // import only when the file is usable.
                let (scenario, warnings) = analyze_import(&text, is_webhook);
                self.import_warnings = warnings;
                let Some(mut imported) = scenario else {
                    self.set_status("Nhập bị chặn — xem cảnh báo trong phần sửa.");
                    return;
                };
                imported.id = uuid::Uuid::new_v4().to_string();
                imported.enabled = false;
                let mut ok = true;
                if !is_webhook {
                    if let Ok(list) = self.scenarios.lock() {
                        let mut hypo = list.clone();
                        // Check the violation as if enabled: a disabled
                        // import never counts, so check the enabled form.
                        let mut as_enabled = imported.clone();
                        as_enabled.enabled = true;
                        hypo.push(as_enabled);
                        if let Some(v) = channels_violation(&hypo) {
                            self.set_status(&format!("Nhập bị chặn: {v}"));
                            ok = false;
                        }
                    }
                }
                if ok {
                    if let Ok(mut list) = self.scenarios.lock() {
                        list.push(imported);
                    }
                    if self.save_scenarios_or_report() {
                        let n = self.import_warnings.len();
                        if n == 0 {
                            self.set_status("Đã nhập kịch bản (đang tắt — bật để chạy).");
                        } else {
                            self.set_status(&format!(
                                "Đã nhập kịch bản với {n} cảnh báo — xem trong phần sửa (đang tắt — bật để chạy)."
                            ));
                        }
                    }
                }
            }
            Err(e) => self.set_status(&format!("Không đọc được file nhập: {e}")),
        }
    }

    /// File menu at the end of the Messages tab (audit M8).
    /// Export/import used to take three pinned rows in the action
    /// bar. The exported-file list picks the import path; the
    /// manual path field stays as a fallback line below. A native
    /// file dialog would need a new dependency (`rfd`, whose Linux
    /// backend is GTK or a desktop portal — a CI risk on all three
    /// OSes), so the list + the manual path cover the same need
    /// with no new dependency.
    pub(super) fn show_scenario_file_menu(&mut self, ui: &mut egui::Ui, i: usize) {
        let exported = exported_scenario_files();
        ui.horizontal(|ui| {
            ui.menu_button("File", |ui| {
                if ui.button("Lưu kịch bản ra file").clicked() {
                    self.export_scenario_to_file(i);
                    ui.close_menu();
                }
                if ui.button("Nhập kịch bản").clicked() {
                    self.import_scenario_from_path();
                    ui.close_menu();
                }
                if !exported.is_empty() {
                    ui.separator();
                    for name in &exported {
                        if ui.button(name).clicked() {
                            self.import_path = config_dir().join(name).display().to_string();
                        }
                    }
                }
            });
            if exported.is_empty() {
                // One line at 900 px: the longer version wrapped to
                // two lines and pushed the import field past the
                // window bottom (the path hint below already says
                // where to paste a path).
                theme::muted(ui, "Chưa có file kịch bản đã xuất.");
            }
        });
        ui.add(
            egui::TextEdit::singleline(&mut self.import_path)
                .hint_text("Hoặc dán đường dẫn file .json đã xuất"),
        );
    }
}
