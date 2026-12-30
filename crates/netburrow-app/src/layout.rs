use super::*;

impl NetBurrowApp {
    pub(super) fn main_ui(&mut self, ui: &mut egui::Ui) {
        // Each page fades in when you navigate to it.
        let entered = widgets::appear(ui.ctx(), egui::Id::new("page-fade"), self.view.page as u8, 0.18);
        ui.multiply_opacity(entered);
        if self.view.page != Page::Home {
            self.secondary_ui(ui);
            return;
        }
        egui::Panel::bottom("home-footer")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(pal().background)
                    .inner_margin(egui::Margin::symmetric(PAGE_MARGIN, 8)),
            )
            .show(ui, |ui| {
                art::backdrop(ui);
                ui.horizontal(|ui| {
                    if widgets::button(
                        ui,
                        widgets::Kind::Ghost,
                        Some(icons::Action::Log),
                        netburrow_core::text!("日志与诊断", "Diagnostics"),
                        Vec2::new(0.0, 32.0),
                    )
                    .clicked()
                    {
                        self.view.page = Page::Diagnostics;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(release) = self.update_check.newer_release() {
                            if ui.link(netburrow_core::text_format!("新版本 v{} · 查看", "Update v{} available · View", release.version)).clicked() {
                                self.open_settings();
                                self.view.settings_tab = SettingsTab::About;
                            }
                        } else {
                            ui.label(
                                RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                                    .size(12.0)
                                    .color(pal().subtle),
                            );
                        }
                    });
                });
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(pal().background).inner_margin(PAGE_MARGIN))
            .show(ui, |ui| {
                art::backdrop(ui);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Keep cards clear of the floating scroll bar.
                        egui::Frame::new()
                            .inner_margin(egui::Margin { right: 10, ..Default::default() })
                            .show(ui, |ui| self.home_content(ui));
                    });
            });
    }

    fn home_content(&mut self, ui: &mut egui::Ui) {
        self.header_ui(ui);
        if lan_ui::SHOW_LAN_EXTENSION {
            ui.add_space(12.0);
            self.mode_switch_ui(ui);
        }
        ui.add_space(16.0);
        if self.lan_selected() {
            self.lan_status_card(ui);
            self.notice_ui(ui);
            ui.add_space(8.0);
            return;
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            self.room_switch_ui(ui);
            ui.add_space(10.0);
        }
        self.status_card(ui);
        // 首页可能直接显示上次检查的拒绝原因。换组或换服务器后，旧结果只留在诊断页。
        if let (Some(message), Some((checked, report))) = (&self.notice, &self.preflight_report)
            && !checked.same_connection(&self.settings)
            && (report.checks.iter().any(|check| &check.detail == message)
                || message == netburrow_core::text!("检查完成", "Check complete"))
        {
            self.notice = None;
        }
        self.notice_ui(ui);
        #[cfg(any(windows, target_os = "macos"))]
        self.room_notice(ui);
        ui.add_space(14.0);
        #[cfg(any(windows, target_os = "macos"))]
        let show_group = !self.local_only() && self.p2p.entry_selected();
        #[cfg(not(any(windows, target_os = "macos")))]
        let show_group = true;
        if show_group { self.group_header(ui); }
        ui.add_space(6.0);
        widgets::card(Tone::Neutral)
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                #[cfg(any(windows, target_os = "macos"))]
                self.original_settings(ui);
                if show_group {
                    ui.add_space(4.0);
                    self.group_field(ui);
                }
                ui.add_space(4.0);
                self.profile_rows(ui);
            });
        ui.add_space(20.0);
        self.members_ui(ui);
        ui.add_space(8.0);
    }

    fn header_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            art::show(ui, art::Art::Logo, Vec2::new(56.0, 44.0), pal().text);
            ui.add_space(2.0);
            ui.vertical(|ui| {
                ui.label(RichText::new("NetBurrow").font(bold(25.0)));
                ui.label(
                    RichText::new(netburrow_core::text!("以撒好友联机", "Isaac co-op with friends"))
                        .size(13.0)
                        .color(pal().muted),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if widgets::icon_button(ui, icons::Action::Settings, netburrow_core::text!("设置", "Settings"))
                    .clicked()
                {
                    self.open_settings();
                }
            });
        });
    }

    /// The state-driven hero: illustration, status and the main on/off action in one card.
    fn status_card(&mut self, ui: &mut egui::Ui) {
        // Preview captures fake a phase without a client, so treat that as connected too.
        let active = self.client.is_some()
            || self.view.preview_phase.is_some_and(|phase| phase != Phase::Stopped);
        let checking = self.preflight.is_some();
        let phase = self.current_phase();
        let notice = self.client.as_ref().and_then(|_| self.last_snapshot.home_notice(Instant::now()));
        let waiting = notice.is_some_and(|(finding, _, _)|
            matches!(finding, netburrow_core::Finding::Interrupted | netburrow_core::Finding::Attention));
        let (status, tone) = if checking {
            (netburrow_core::text!("正在检查…", "Checking…"), Tone::Neutral)
        } else {
            self.status_label()
        };
        let (illustration, title) = if checking || waiting {
            (art::Art::Connecting, status)
        } else {
            match phase {
                Phase::Stopped => (art::Art::Idle, netburrow_core::text!("联机未启用", "You're offline")),
                Phase::Connecting | Phase::Attaching => (art::Art::Connecting, status),
                Phase::WaitingForGame => (art::Art::Waiting, status),
                Phase::Ready => (art::Art::Connected, status),
                Phase::RestartRequired | Phase::Failed => (art::Art::Error, status),
            }
        };
        let detail: String = if checking {
            if self.local_only() {
                netburrow_core::text!("正在检查网卡与游戏，不联系中继", "Checking the adapter and game without a relay")
            } else if self.preflight.as_ref().is_some_and(|pending| pending.start_after) {
                netburrow_core::text!("检查通过后自动启用联机", "Goes online once the check passes")
            } else {
                netburrow_core::text!("正在检查服务器与游戏设置", "Checking server and game settings")
            }
            .into()
        } else if let Some((_, _, action)) = notice {
            action.to_owned()
        } else if phase == Phase::Stopped {
            if self.local_only() {
                netburrow_core::text!("选好网卡后建房或加入，确认彼此就绪后在原版大厅邀请", "Select an adapter and create or join a room. Check readiness, then invite in the original lobby.")
            } else if self.settings.allow_late_hook {
                netburrow_core::text!("启用后，在游戏主菜单接入", "Go online, then attach from the game main menu")
            } else {
                netburrow_core::text!("启用后，从 Steam 启动游戏", "Go online, then launch the game from Steam")
            }
            .into()
        } else {
            let detail = self.last_snapshot.detail.trim();
            if !detail.is_empty() {
                detail.to_owned()
            } else {
                match phase {
                    Phase::WaitingForGame => netburrow_core::text!("从 Steam 启动游戏", "Launch the game from Steam"),
                    Phase::Ready => netburrow_core::text!("等好友也接入后，再在游戏里邀请", "Invite friends in the game once they are attached too"),
                    _ => "",
                }
                .into()
            }
        };
        #[cfg(target_os = "macos")]
        let (title, detail) = if !active && !checking {
            self.mac_setup_status().map_or((title, detail), |(heading, hint)| (heading, hint.to_owned()))
        } else {
            (title, detail)
        };
        // Colours ease between states; the illustration and title fade in when the state changes.
        let context = ui.ctx().clone();
        let id = egui::Id::new("status-card");
        const TINT_SECONDS: f32 = 0.3;
        // Picked with the card palette: these colours are drawn on the card, not the page.
        let (ink, detail_color, fill, border) = theme::in_card(|| {
            (
                widgets::animate_color(&context, id.with("ink"), if tone == Tone::Neutral { pal().text } else { tone.fg() }, TINT_SECONDS),
                widgets::animate_color(&context, id.with("detail"), if tone == Tone::Neutral { pal().muted } else { tone.fg() }, TINT_SECONDS),
                widgets::animate_color(&context, id.with("fill"), if tone == Tone::Neutral { pal().card } else { tone.soft() }, TINT_SECONDS),
                widgets::animate_color(&context, id.with("border"), tone.border(), TINT_SECONDS),
            )
        });
        let entered = widgets::appear(&context, id.with("enter"), (illustration, title), 0.35);
        // In-progress states breathe so the card reads as "working", not frozen.
        let breathing = illustration == art::Art::Connecting;
        let art_alpha = entered * if breathing { 0.65 + 0.35 * widgets::pulse(&context, 1.6) } else { 1.0 };
        let finished = self.client.as_ref().is_some_and(Client::is_finished);
        #[cfg(not(target_os = "macos"))]
        let missing_game = !Path::new(self.settings.game_path.trim()).is_file();
        #[cfg(target_os = "macos")]
        let missing_game = false; // macOS 的环境卡片区分应用、容器和游戏位置。
        let failed_check = self.group_check().is_some_and(|report| !report.can_start());
        let show_logs = active && matches!(phase, Phase::Connecting | Phase::RestartRequired | Phase::Failed);

        let card = widgets::card(tone).fill(fill).stroke(egui::Stroke::new(1.0, border)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                art::show(ui, illustration, Vec2::new(92.0, 76.0), ink.gamma_multiply(art_alpha));
                ui.add_space(6.0);
                ui.vertical(|ui| {
                    ui.add_space(4.0);
                    ui.label(RichText::new(title).font(bold(19.0)).color(ink.gamma_multiply(entered)));
                    if !detail.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&detail)
                                    .size(13.0)
                                    .color(detail_color.gamma_multiply(entered)),
                            )
                            .wrap(),
                        );
                    }
                    if phase == Phase::Ready && !checking && !waiting && !self.local_only() && !self.trusted_online() {
                        let (quality, reason) =
                            netburrow_core::connection_quality(&self.last_snapshot, Instant::now());
                        let (label, quality_tone) = match quality {
                            netburrow_core::Quality::Pending => (netburrow_core::text!("待测", "Pending"), Tone::Neutral),
                            netburrow_core::Quality::Normal => (netburrow_core::text!("良好", "Good"), Tone::Accent),
                            netburrow_core::Quality::Unstable => (netburrow_core::text!("波动", "Unstable"), Tone::Warn),
                            netburrow_core::Quality::Abnormal => (netburrow_core::text!("异常", "Abnormal"), Tone::Danger),
                        };
                        ui.add_space(2.0);
                        ui.horizontal_wrapped(|ui| {
                            widgets::status_chip(ui, label, quality_tone).on_hover_text(reason);
                            if let Some(ms) = self.last_snapshot.ping_ms {
                                let ping = netburrow_core::text_format!("本机到服务器 {ms} ms", "You to server: {ms} ms");
                                ui.label(RichText::new(ping).size(12.5).color(pal().muted))
                                    .on_hover_text(netburrow_core::text!(
                                        "低延迟不代表队友连接或游戏收发正常。请在「联机质量」查看。",
                                        "Low latency does not confirm that your friends are connected or the game is sending and receiving data. See Quality."
                                    ));
                            }
                            if theme::illustrated() {
                                widgets::hearts(ui, quality);
                            }
                        });
                    }
                });
            });
            if phase == Phase::Ready && !waiting && !self.last_snapshot.local_only
                && !self.last_snapshot.trusted && self.last_snapshot.rtt_samples.len() >= 2
            {
                let samples: Vec<u64> = self.last_snapshot.rtt_samples.iter().copied().collect();
                widgets::sparkline(ui, &samples, Vec2::new(ui.available_width(), 24.0), ink.gamma_multiply(0.6));
            }
            if finished {
                ui.add_space(4.0);
                widgets::banner(ui, Tone::Warn, netburrow_core::text!("请断开，处理问题后重连", "Disconnect, resolve the issue, then reconnect"), false);
            }
            #[cfg(target_os = "macos")]
            if !active && !checking {
                self.mac_environment_row(ui);
            } else if !checking && phase == Phase::WaitingForGame {
                self.mac_waiting_row(ui);
            }
            if !active && !checking && missing_game {
                ui.add_space(4.0);
                widgets::banner(ui, Tone::Warn, netburrow_core::text!("请设置游戏路径", "Set your game path"), false);
            }
            if let Some(error) = &self.config_error {
                ui.add_space(4.0);
                widgets::banner(ui, Tone::Danger, error, false);
            }
            #[cfg(windows)]
            if let Some(error) = &self.startup.problem {
                ui.add_space(4.0);
                widgets::banner(ui, Tone::Warn, error, false);
                ui.hyperlink_to(netburrow_core::text!("下载完整包 ↗", "Download the full archive ↗"), update_check::RELEASES);
            }
            ui.add_space(10.0);
            #[cfg(target_os = "macos")]
            if !active && !checking && !self.mac_ready() {
                return;
            }
            let label = if checking {
                netburrow_core::text!("取消检查", "Cancel check")
            } else if active {
                netburrow_core::text!("断开", "Disconnect")
            } else {
                #[cfg(any(windows, target_os = "macos"))]
                { self.room_action() }
                #[cfg(not(any(windows, target_os = "macos")))]
                { netburrow_core::text!("启用联机", "Go online") }
            };
            #[cfg(windows)]
            let ready = self.startup.runtime_ready();
            #[cfg(not(windows))]
            let ready = true;
            if ui.add_enabled_ui(active || checking || (ready && !self.lan_prompt_open()), |ui| {
                widgets::button(
                    ui,
                    if active || checking { widgets::Kind::Secondary } else { widgets::Kind::Primary },
                    Some(icons::Action::Power),
                    label,
                    Vec2::new(ui.available_width(), 46.0),
                )
            }).inner
            .clicked()
            {
                if active || checking {
                    #[cfg(any(windows, target_os = "macos"))]
                    self.request_disconnect();
                    #[cfg(not(any(windows, target_os = "macos")))]
                    self.stop();
                } else {
                    self.start();
                }
            }
            if active || failed_check || (missing_game && !checking) {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    if !active && missing_game
                        && widgets::button(ui, widgets::Kind::Ghost, Some(icons::Action::Settings), netburrow_core::text!("打开设置", "Open settings"), Vec2::new(0.0, 28.0)).clicked()
                    {
                        self.open_settings();
                    }
                    if failed_check
                        && widgets::button(ui, widgets::Kind::Ghost, None, netburrow_core::text!("查看检查结果", "View check results"), Vec2::new(0.0, 28.0)).clicked()
                    {
                        self.view.page = Page::Diagnostics;
                        self.view.diagnostic_tab = DiagnosticTab::Checks;
                    }
                    if show_logs
                        && widgets::button(ui, widgets::Kind::Ghost, Some(icons::Action::Log), netburrow_core::text!("查看日志", "View logs"), Vec2::new(0.0, 28.0)).clicked()
                    {
                        self.view.page = Page::Diagnostics;
                    }
                    if active && Client::steam_hooked_game_running() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(netburrow_core::text!("断开后需重开游戏", "Restart the game after disconnecting"))
                                    .size(12.0)
                                    .color(pal().muted),
                            );
                        });
                    }
                });
            }
        });
        // A failed run leaves a splat on the card corner.
        if tone == Tone::Danger && theme::illustrated() {
            let at = card.response.rect.right_top() + Vec2::new(-30.0, 22.0);
            art::paint_item(ui.painter(), egui::Rect::from_center_size(at, Vec2::splat(58.0)), art::Item::Splat, entered);
        }
    }

    fn members_ui(&mut self, ui: &mut egui::Ui) {
        let online = self.client.as_ref().is_some_and(|client| !client.is_finished());
        let recovering = online && self.last_snapshot.relay_recovering;
        let show_members = (online && (!recovering || self.last_snapshot.trusted)) || self.smoke_test.is_some();
        let count = if show_members { self.last_snapshot.peers.len() } else { 0 };
        let help_id = egui::Id::new("original-member-help");
        let mut help_open = ui.ctx().data(|data| data.get_temp::<bool>(help_id)).unwrap_or_default();
        let toggled = ui.horizontal(|ui| {
            ui.label(RichText::new(netburrow_core::text!("同组成员", "Group members")).font(bold(18.0)));
            if count > 0 {
                ui.label(
                    RichText::new(netburrow_core::text_format!("{count} 人", "{count}"))
                        .size(13.0)
                        .color(pal().muted),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if help_open {
                    netburrow_core::text!("收起帮助", "Hide help")
                } else {
                    netburrow_core::text!("少了朋友？", "Missing a friend?")
                };
                widgets::button(ui, widgets::Kind::Ghost, None, label, Vec2::new(0.0, 30.0)).clicked()
            }).inner
        }).inner;
        if toggled {
            help_open = !help_open;
            ui.ctx().data_mut(|data| data.insert_temp(help_id, help_open));
        }
        if help_open {
            let help = widgets::card(Tone::Neutral).show(ui, |ui| member_help(ui, self.local_only()));
            if toggled {
                help.response.scroll_to_me(Some(egui::Align::Center));
            }
            if help.inner {
                self.view.page = Page::Diagnostics;
                self.view.diagnostic_tab = DiagnosticTab::Quality;
            }
        }
        ui.add_space(6.0);
        if count == 0 {
            widgets::card(Tone::Neutral).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    art::show(ui, art::Art::EmptyMembers, Vec2::new(120.0, 76.0), pal().subtle);
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(if self.local_only() {
                            netburrow_core::text!("本机只显示自己能确认的路径，不代表其他成员彼此互通", "Only paths visible to this device are shown, not connectivity between other peers")
                        } else if recovering {
                            netburrow_core::text!("正在恢复连接，暂时无法核对成员", "Reconnecting. Member list unavailable.")
                        } else if online {
                            netburrow_core::text!("等待服务器发来成员名单", "Waiting for the member list from the server")
                        } else {
                            netburrow_core::text!("连接后可查看同组成员", "Connect to see group members")
                        })
                        .size(13.0)
                        .color(pal().muted),
                    );
                    ui.label(
                        RichText::new(if self.local_only() {
                            netburrow_core::text!("若缺少成员，请核对网卡并索取新邀请。", "Missing a member? Check the adapter and get a fresh invitation.")
                        } else {
                            netburrow_core::text!("和好友使用同一服务器和已获授权的完整组码", "Use the same server and full, authorized group code as your friends")
                        })
                            .size(12.0)
                            .color(pal().subtle),
                    );
                    #[cfg(any(windows, target_os = "macos"))]
                    let may_copy = !self.local_only() && self.p2p.entry_selected();
                    #[cfg(not(any(windows, target_os = "macos")))]
                    let may_copy = true;
                    if may_copy && !self.settings.group.trim().is_empty() {
                        ui.add_space(6.0);
                        if widgets::button(
                            ui,
                            widgets::Kind::Secondary,
                            Some(icons::Action::Copy),
                            netburrow_core::text!("复制完整组码", "Copy full group code"),
                            Vec2::new(0.0, 30.0),
                        )
                        .clicked()
                        {
                            self.copy_group_code(ui);
                        }
                    }
                });
            });
            return;
        }
        widgets::card(Tone::Neutral)
            .inner_margin(egui::Margin::symmetric(14, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                for (index, peer) in self.last_snapshot.peers.iter().enumerate() {
                    if index > 0 {
                        ui.separator();
                    }
                    member_row(ui, peer, &self.last_snapshot);
                    if !peer.is_self { quality_ui::route_line(ui, &self.last_snapshot, peer, false); }
                }
            });
    }

    fn profile_rows(&mut self, ui: &mut egui::Ui) {
        for is_server in [true, false] {
            #[cfg(any(windows, target_os = "macos"))]
            if is_server && !self.p2p.has_legacy_server() { continue; }
            ui.separator();
            ui.horizontal(|ui| {
                ui.set_min_height(38.0);
                icons::inline(
                    ui,
                    if is_server {
                        icons::Action::Server
                    } else {
                        icons::Action::User
                    },
                );
                ui.add_space(4.0);
                ui.allocate_ui_with_layout(
                    // Room for the longer English label without widening the Chinese layout.
                    Vec2::new(if netburrow_core::i18n::language() == netburrow_core::i18n::Language::En { 100.0 } else { 64.0 }, 34.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new(if is_server { netburrow_core::text!("服务器", "Server") } else { netburrow_core::text!("显示名", "Display name") })
                                .font(bold(15.0)),
                        );
                    },
                );
                let editing = if is_server {
                    self.edit_server
                } else {
                    self.edit_name
                };
                let enabled = self.connection_editable();
                let width = ui.available_width() - 56.0;
                ui.allocate_ui_with_layout(
                    Vec2::new(width, 34.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_min_width(width);
                        if editing {
                            let value = if is_server {
                                &mut self.settings.server
                            } else {
                                &mut self.settings.display_name
                            };
                            let editor = egui::TextEdit::singleline(value)
                                .id(egui::Id::new(if is_server {
                                    "server-edit"
                                } else {
                                    "name-edit"
                                }))
                                .desired_width(width);
                            let response = ui.add_enabled(
                                enabled,
                                if is_server {
                                    editor
                                } else {
                                    // 保留超长标志，不把误粘的组码/邀请截成能被发送的昵称。
                                    editor.char_limit(25)
                                },
                            );
                            if (response.has_focus() || response.lost_focus())
                                && ui.input(|i| i.key_pressed(egui::Key::Escape))
                            {
                                if is_server {
                                    self.settings.server = self.view.server_before.clone();
                                    self.edit_server = false;
                                } else {
                                    self.settings.display_name = self.view.name_before.clone();
                                    self.edit_name = false;
                                }
                                response.surrender_focus();
                            } else if response.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                if is_server {
                                    self.edit_server = false;
                                } else {
                                    self.edit_name = false;
                                }
                            }
                        } else {
                            let value = if is_server {
                                &self.settings.server
                            } else {
                                &self.settings.display_name
                            };
                            let value = if value.trim().is_empty() {
                                if is_server {
                                    netburrow_core::text!("未设置", "Not set")
                                } else {
                                    netburrow_core::text!("使用成员编号", "Use member ID")
                                }
                            } else {
                                value
                            };
                            ui.add(egui::Label::new(RichText::new(value).size(15.0)).truncate())
                                .on_hover_text(value);
                        }
                    },
                );
                if ui
                    .add_enabled(
                        enabled,
                        egui::Button::new(
                            RichText::new(if editing { netburrow_core::text!("完成", "Done") } else { netburrow_core::text!("编辑", "Edit") })
                                .size(14.0)
                                .color(pal().link),
                        )
                        .frame(false),
                    )
                    .on_disabled_hover_text(if self.preflight.is_some() {
                        netburrow_core::text!("检查完成后可编辑", "Wait for the check to finish")
                    } else {
                        netburrow_core::text!("断开后可编辑", "Disconnect to edit")
                    })
                    .clicked()
                {
                    if is_server {
                        if !editing {
                            self.view.server_before = self.settings.server.clone();
                            ui.memory_mut(|m| m.request_focus(egui::Id::new("server-edit")));
                        }
                        self.edit_server = !self.edit_server;
                    } else {
                        if !editing {
                            self.view.name_before = self.settings.display_name.clone();
                            ui.memory_mut(|m| m.request_focus(egui::Id::new("name-edit")));
                        }
                        self.edit_name = !self.edit_name;
                    }
                }
            });
        }
    }
}

fn member_help(ui: &mut egui::Ui, local: bool) -> bool {
    ui.set_width(ui.available_width());
    for (heading, detail) in [
        (
            netburrow_core::text!("名单里没有这位朋友", "Not on the list"),
            if local {
                netburrow_core::text!("每位朋友都要使用支持本地邀请的版本。核对网卡、网络范围和邀请有效期。两人不通时，其他成员不会代转。", "Everyone needs a version with local invitations. Check adapters, network scope and expiry. Other members cannot relay missing paths.")
            } else { netburrow_core::text!(
                "请对方启用原版联机，核对服务器地址、端口和完整组码。若提示组码未授权，联系该服务器的管理员。",
                "Ask them to go online in Original multiplayer. Compare the server address, port and full group code. If the code is rejected as unauthorized, contact the server admin."
            ) },
        ),
        (
            netburrow_core::text!("已入组，游戏还没接入", "Listed, but not attached"),
            netburrow_core::text!(
                "请对方看本机提示，等到「等待游戏」再从 Steam 启动。Mac 上要用所选 CrossOver 容器里安装游戏的那份 Windows Steam。",
                "Ask them to check their own status. At “Waiting for game”, launch from Steam. On Mac, use the Windows Steam installation with the game in the selected CrossOver bottle."
            ),
        ),
        (
            netburrow_core::text!("都已接入，邀请仍失败", "Everyone is attached, but invites fail"),
            netburrow_core::text!(
                "核对游戏版本和实际启动游戏的 Steam 账号，确认邀请发给了该账号。Crossplay 兼容性尚未确认。保持好友和服务器不变，分别开启、关闭游戏里的 Crossplay，对比游戏能否推进，收发和读取是否持续增加。",
                "Check game versions and invite the Steam account actually running the game. Crossplay compatibility is unconfirmed. Keep the same Steam friends and server. Compare Crossplay on and off. Does the game advance? Do sends, receives and game reads keep increasing?"
            ),
        ),
    ] {
        ui.label(RichText::new(heading).font(bold(14.0)));
        ui.add(egui::Label::new(RichText::new(detail).size(13.0).color(pal().muted)).wrap());
        ui.add_space(4.0);
    }
    widgets::button(
        ui,
        widgets::Kind::Secondary,
        Some(icons::Action::Log),
        netburrow_core::text!("联机质量 · 查看游戏收发", "Quality · View game traffic"),
        Vec2::new(0.0, 32.0),
    ).clicked()
}

fn member_row(ui: &mut egui::Ui, peer: &netburrow_core::PeerInfo, snapshot: &Snapshot) {
    let report = peer.status.as_ref();
    let name = report
        .filter(|r| !r.name.is_empty())
        .map(|r| r.name.clone())
        .unwrap_or_else(|| netburrow_core::text_format!("成员 {}", "Member {}", peer.client_id));
    let display = if peer.is_self {
        netburrow_core::text_format!("{name} · 本机", "{name} · You")
    } else {
        name.clone()
    };
    let stale = report.is_some() && peer.status_is_stale();
    let (status, tone) = if stale {
        (netburrow_core::text!("已过期", "Stale"), Tone::Warn)
    } else if let Some(report) = report {
        member_phase(report.phase)
    } else {
        // 成员名单只反映服务器登记的身份，不能据此推断对方正在等游戏。
        (netburrow_core::text!("等待状态", "Pending"), Tone::Neutral)
    };
    let ping = if stale || snapshot.relay_recovering {
        "—".to_owned()
    } else {
        report
            .and_then(|r| r.ping_ms)
            .map_or_else(|| "—".into(), |ms| format!("{ms} ms"))
    };
    let transport = if snapshot.local_only || snapshot.trusted {
        if snapshot.ipc_recovering {
            netburrow_core::text!("本机游戏通信恢复中", "Restoring game link")
        } else if snapshot.relay_recovering && !peer.is_self
            && !snapshot.routes.iter().any(|r| r.client_id == peer.client_id && snapshot.direct_available(r))
        {
            netburrow_core::text!("通信中断", "Path interrupted")
        } else if peer.ready {
            netburrow_core::text!("游戏通路已就绪", "Game path ready")
        } else if peer.is_self {
            netburrow_core::text!("工具已入组", "Tool in room")
        } else {
            netburrow_core::text!("游戏通路未就绪", "Game path not ready")
        }
    } else if stale {
        "—"
    } else {
        match report.map(|r| r.transport) {
            Some(0) => "TCP",
            Some(1) => netburrow_core::text!("UDP 待连接", "UDP pending"),
            Some(2) => "UDP + TCP",
            _ => netburrow_core::text!("等待数据", "Pending"),
        }
    };
    ui.horizontal(|ui| {
        ui.set_min_height(50.0);
        widgets::avatar(ui, &name, peer.client_id);
        ui.add_space(2.0);
        let width = (ui.available_width() - 160.0).max(60.0);
        ui.allocate_ui_with_layout(
            Vec2::new(width, 40.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(width);
                ui.add(egui::Label::new(RichText::new(display).size(14.0)).truncate())
                    .on_hover_text(netburrow_core::text_format!("{name}\n连接编号 #{}", "{name}\nConnection #{}", peer.client_id));
                let transport_label = ui.label(RichText::new(transport).size(11.5).color(pal().muted));
                if !snapshot.trusted && !snapshot.local_only {
                    transport_label.on_hover_text(netburrow_core::text!("不可靠消息使用 UDP，可靠消息使用 TCP", "UDP for unreliable messages; TCP for reliable messages"));
                }
            },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let chip = widgets::status_chip(ui, status, tone);
            if report.is_none() || stale {
                let hint = peer.status_updated.filter(|_| stale).map_or_else(
                    || netburrow_core::text!("尚无近期状态，无法确认游戏是否接入。", "No recent report. Game attachment is unknown.").to_owned(),
                    |at| netburrow_core::text_format!("上次报告为 {} 秒前，当前状态未知。", "Last report {}s ago. Current status unknown.", at.elapsed().as_secs()),
                );
                chip.on_hover_text(hint);
            }
            if !snapshot.local_only {
                ui.label(RichText::new(ping).size(13.0).color(pal().muted))
                    .on_hover_text(netburrow_core::text!("成员到服务器的往返延迟，不代表玩家间延迟", "Round-trip latency from this member to the server, not between players"));
            }
            // Illustrated themes colour-code the member state with a pill.
            let pill = match tone {
                Tone::Accent => Some(art::Item::PillGreen),
                Tone::Warn => Some(art::Item::PillBlue),
                Tone::Danger => Some(art::Item::PillRed),
                Tone::Neutral | Tone::Info => None,
            };
            if let Some(pill) = pill.filter(|_| theme::illustrated()) {
                art::item(ui, pill, 20.0);
            }
        });
    });
}
