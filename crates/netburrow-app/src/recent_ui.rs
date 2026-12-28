use super::*;

fn generated_group_notice() -> &'static str {
    netburrow_core::text!(
        "组码仅在本机生成。请复制给服务器管理员，获授权后再发给好友。",
        "Code generated locally. Copy it to the server admin for approval before sharing it with friends."
    )
}

impl NetBurrowApp {
    fn misplaced_group(&mut self, input: &str) -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        {
            if let Some(hint) = netburrow_core::p2p_settings::misplaced(input) {
                self.settings.group.clear();
                self.preflight_report = None;
                self.notice = Some(hint.to_owned());
                return true;
            }
            false
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        { self.try_lan_invite(input) }
    }

    fn edit_group_code(&mut self, group: String) {
        self.settings.group = group;
        // 编辑或粘贴后，不能把本机生成的提示当作新输入的授权状态。
        if self.notice.as_deref() == Some(generated_group_notice()) {
            self.notice = None;
        }
    }

    pub(super) fn copy_group_code(&mut self, ui: &egui::Ui) {
        ui.ctx().copy_text(self.settings.group.clone());
        self.notice = Some(netburrow_core::text!("组码已复制", "Group code copied").into());
    }

    pub(super) fn select_recent(&mut self, recent: &netburrow_core::RecentConnection) {
        if !self.connection_editable() {
            return;
        }
        #[cfg(any(windows, target_os = "macos"))]
        if !self.p2p.recent_visible(recent) { return; }
        let changed_server = !self.trusted_online() && self.settings.server != recent.server;
        if !self.trusted_online() { self.settings.server = recent.server.clone(); }
        self.settings.group = recent.group.clone();
        self.view.history_open = false;
        self.notice = Some(if changed_server {
            netburrow_core::text_format!("已选择服务器 {}，连接后生效", "Server set to {}. Applies when you connect.", recent.server)
        } else {
            netburrow_core::text!("已选择联机组，点击启用联机加入", "Group selected. Click Go online to join.").into()
        });
    }
    fn store_history(&mut self, recent: Vec<netburrow_core::RecentConnection>) -> bool {
        let result = if self.smoke_test.is_some() {
            Ok(())
        } else {
            netburrow_core::save_recent_connections(&recent)
        };
        match result {
            Ok(()) => {
                self.settings.recent_connections = recent;
                true
            }
            Err(error) => {
                self.notice = Some(netburrow_core::text_format!("无法保存最近记录：{error}", "Could not save recent groups: {error}"));
                false
            }
        }
    }
    pub(super) fn group_check(&self) -> Option<&netburrow_core::PreflightReport> {
        self.preflight_report
            .as_ref()
            .filter(|(checked, _)| checked.same_connection(&self.settings))
            .map(|(_, report)| report)
    }

    fn group_status(&self) -> &'static str {
        if self.client.is_some() && self.last_snapshot.trusted && self.last_snapshot.relay_recovering {
            return netburrow_core::text!("正在恢复中继", "Restoring relay");
        }
        if self.preflight.as_ref().is_some_and(|pending| pending.settings.same_connection(&self.settings)) {
            return netburrow_core::text!("检查中…", "Checking…");
        }
        // 预检成功后会退组。只有正式连接的当前名单包含本机，才能说现在还在组内。
        if self.active_settings.as_ref().is_some_and(|active| active.same_connection(&self.settings))
            && self.client.as_ref().is_some_and(|client| !client.is_finished())
            && !self.last_snapshot.relay_recovering
            && self.last_snapshot.peers.iter().any(|peer| peer.is_self)
        {
            return netburrow_core::text!("当前已入组", "In group");
        }
        if let Some(report) = self.group_check() {
            return if report.can_start() {
                netburrow_core::text!("曾通过入组检查", "Previously passed join check")
            } else {
                // 本机环境或网络也可能阻止检查，具体原因由检查结果说明。
                netburrow_core::text!("检查未通过", "Check failed")
            };
        }
        if self.settings.group.trim().is_empty() {
            netburrow_core::text!("新组码需管理员授权", "New codes need admin approval")
        } else {
            netburrow_core::text!("授权尚未确认", "Authorization unconfirmed")
        }
    }

    pub(super) fn group_header(&mut self, ui: &mut egui::Ui) {
        let enabled = self.connection_editable();
        ui.horizontal(|ui| {
            ui.label(RichText::new(netburrow_core::text!("联机组", "Group")).font(bold(18.0)));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let lan = self.lan_selected();
                let action = if lan {
                    netburrow_core::text!("+ 创建联机组", "+ New group")
                } else {
                    netburrow_core::text!("生成组码", "Generate code")
                };
                let generate = ui
                    .add_enabled_ui(enabled, |ui| {
                        widgets::button(ui, widgets::Kind::Ghost, None, action, Vec2::new(0.0, 30.0))
                    })
                    .inner;
                if !lan {
                    ui.add(egui::Label::new(RichText::new(self.group_status()).size(12.0).color(pal().muted)).truncate());
                }
                let generate = if lan {
                    generate
                } else {
                    generate.on_hover_text(netburrow_core::text!(
                        "仅在本机生成，新组码需服务器管理员授权。",
                        "Generates a local code. New codes need approval from the server admin."
                    ))
                };
                if generate.clicked() {
                    match netburrow_core::new_group() {
                        Ok(group) => {
                            if lan {
                                self.set_lan_group(group);
                            } else {
                                self.settings.group = group;
                                self.view.history_open = false;
                                self.notice = Some(generated_group_notice().into());
                            }
                        }
                        Err(error) => self.notice = Some(error),
                    }
                }
            });
        });
    }
    pub(super) fn group_field(&mut self, ui: &mut egui::Ui) {
        let enabled = self.connection_editable();
        let field = egui::Frame::new()
            .fill(pal().field)
            .stroke(egui::Stroke::new(1.0, pal().border))
            .corner_radius(pal().control_radius)
            .inner_margin(egui::Margin::symmetric(12, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    // Leave exactly enough room for the three 34 px icon buttons that follow.
                    let icons_width = 3.0 * (34.0 + ui.spacing().item_spacing.x);
                    let mut input = self.settings.group.clone();
                    #[cfg(any(windows, target_os = "macos"))]
                    let editor_id = egui::Id::new(("group-code", self.p2p.editor_generation));
                    #[cfg(not(any(windows, target_os = "macos")))]
                    let editor_id = egui::Id::new("group-code");
                    let response = ui
                        .add_enabled_ui(enabled, |ui| {
                            ui.add_sized(
                                [ui.available_width() - icons_width, 36.0],
                                egui::TextEdit::singleline(&mut input)
                                    .id(editor_id)
                                    .font(egui::FontId::proportional(16.0))
                                    .frame(egui::Frame::NONE)
                                    .vertical_align(egui::Align::Center)
                                    .hint_text(netburrow_core::text!("输入或粘贴组码", "Enter or paste group code")),
                            )
                        })
                        .inner;
                    if response.clicked() {
                        self.view.history_open = true;
                        self.view.history_filter.clear();
                        self.view.history_selection = None;
                    }
                    if response.changed() {
                        let pasted = lan_ui::pasted_invite(ui, &response);
                        if self.misplaced_group(pasted.as_deref().unwrap_or(&input)) {
                            response.surrender_focus();
                            self.view.history_open = false;
                        } else {
                            self.edit_group_code(input);
                            self.view.history_filter = self.settings.group.clone();
                            self.view.history_open = true;
                        }
                        self.view.history_selection = None;
                    }
                    ui.add_enabled_ui(enabled, |ui| {
                        if widgets::icon_button(ui, icons::Action::Down, netburrow_core::text!("最近使用", "Recent groups")).clicked()
                        {
                            self.view.history_open = !self.view.history_open;
                            self.view.history_filter.clear();
                            self.view.history_selection = None;
                        }
                        if widgets::icon_button(ui, icons::Action::Paste, netburrow_core::text!("粘贴组码", "Paste group code")).clicked() {
                            match clipboard::read_text() {
                                Ok(group) => {
                                    if !self.misplaced_group(&group) {
                                        self.edit_group_code(group);
                                    }
                                    self.view.history_open = false;
                                }
                                Err(error) => self.notice = Some(error),
                            }
                        }
                    });
                    if ui
                        .add_enabled_ui(!self.settings.group.trim().is_empty(), |ui| {
                            widgets::icon_button(ui, icons::Action::Copy, netburrow_core::text!("复制完整组码", "Copy full group code"))
                        })
                        .inner
                        .clicked()
                    {
                        self.copy_group_code(ui);
                    }
                });
            });
        field.response.clone().on_hover_text(if self.preflight.is_some() {
            netburrow_core::text!("检查完成后可编辑", "Wait for the check to finish")
        } else if !enabled {
            netburrow_core::text!("断开后可编辑", "Disconnect to edit")
        } else {
            netburrow_core::text!("与朋友使用相同服务器和组码", "Use the same server and group code as your friends")
        });
        if !enabled || self.lan_selected() || self.lan_prompt_open() {
            self.view.history_open = false;
        }
        if !self.view.history_open {
            return;
        }
        let filter = self.view.history_filter.trim().to_lowercase();
        let records: Vec<_> = self
            .settings
            .recent_connections
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                #[cfg(any(windows, target_os = "macos"))]
                if !self.p2p.recent_visible(r) { return false; }
                r.group.to_lowercase().contains(&filter)
                    || r.server.to_lowercase().contains(&filter)
            })
            .map(|(i, r)| (i, r.clone()))
            .collect();
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.view.history_open = false;
            return;
        }
        if !records.is_empty() {
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)) {
                self.view.history_selection = Some(
                    self.view
                        .history_selection
                        .map_or(0, |i| (i + 1) % records.len()),
                );
            }
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)) {
                self.view.history_selection =
                    Some(self.view.history_selection.map_or(records.len() - 1, |i| {
                        (i + records.len() - 1) % records.len()
                    }));
            }
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)) {
                if let Some((_, recent)) = self.view.history_selection.and_then(|i| records.get(i))
                {
                    self.select_recent(recent);
                    return;
                }
            }
        }
        let mut open = self.view.history_open;
        let mut chosen = None;
        let mut remove = None;
        let mut undo = false;
        egui::Popup::from_response(&field.response)
            .open_bool(&mut open)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .width(field.response.rect.width())
            .show(|ui| {
                ui.set_width(field.response.rect.width() - 16.0);
                ui.label(RichText::new(netburrow_core::text!("最近使用", "Recent groups")).font(bold(15.0)));
                if records.is_empty() {
                    ui.small(if self.settings.recent_connections.is_empty() || filter.is_empty() {
                        netburrow_core::text!("暂无记录", "No recent groups")
                    } else {
                        netburrow_core::text!("无匹配记录", "No matching groups")
                    });
                }
                egui::ScrollArea::vertical()
                    .max_height(250.0)
                    .show(ui, |ui| {
                        for (position, (index, recent)) in records.iter().enumerate() {
                            ui.push_id(index, |ui| {
                                let selected = self.view.history_selection == Some(position);
                                #[cfg(any(windows, target_os = "macos"))]
                                let server = self.p2p.recent_label(recent);
                                #[cfg(not(any(windows, target_os = "macos")))]
                                let server = &recent.server;
                                let label = format!(
                                    "{}{}\n{}",
                                    if recent.group == self.settings.group
                                        && server == self.settings.server.as_str()
                                    {
                                        netburrow_core::text!("当前 · ", "Current · ")
                                    } else {
                                        ""
                                    },
                                    recent.group,
                                    server
                                );
                                let response = ui.add_sized(
                                    [ui.available_width(), 48.0],
                                    egui::Button::new(RichText::new(label).size(12.0))
                                        .selected(selected)
                                        .wrap(),
                                );
                                if selected {
                                    response.scroll_to_me(Some(egui::Align::Center));
                                }
                                if response.clicked() {
                                    chosen = Some(recent.clone());
                                }
                                if self.view.history_manage && ui.small_button(netburrow_core::text!("移除", "Remove")).clicked() {
                                    remove = Some(*index);
                                }
                            });
                        }
                    });
                ui.separator();
                if ui
                    .small_button(if self.view.history_manage {
                        netburrow_core::text!("完成", "Done")
                    } else {
                        netburrow_core::text!("管理", "Manage")
                    })
                    .clicked()
                {
                    self.view.history_manage = !self.view.history_manage;
                }
                if self.view.history_undo.is_some() && ui.small_button(netburrow_core::text!("撤销", "Undo")).clicked() {
                    undo = true;
                }
            });
        self.view.history_open = open;
        if let Some(recent) = chosen {
            self.select_recent(&recent);
        }
        if let Some(index) = remove {
            let previous = self.settings.recent_connections.clone();
            let mut next = previous.clone();
            next.remove(index);
            if self.store_history(next) {
                self.view.history_undo = Some(previous);
                self.view.history_selection = None;
            }
        }
        if undo {
            if let Some(previous) = self.view.history_undo.clone() {
                if self.store_history(previous) {
                    self.view.history_undo = None;
                }
            }
        }
    }
}
