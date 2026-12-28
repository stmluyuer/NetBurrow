use super::*;
use std::{
    io::Read,
    time::{SystemTime, UNIX_EPOCH},
};

fn note(ui: &mut egui::Ui, detail: &str) {
    ui.add(egui::Label::new(RichText::new(detail).size(12.5).color(pal().muted)).wrap());
}

fn action(ui: &mut egui::Ui, label: &str) -> bool {
    widgets::button(ui, widgets::Kind::Ghost, None, label, Vec2::new(0.0, 30.0)).clicked()
}

fn adapter_name(adapter: &Interface) -> String {
    format!("{} · {}", adapter.name, adapter.ip)
}

fn trust_details(ui: &mut egui::Ui, server: &TrustedServer) {
    ui.label(trf!("入口：{}", "Endpoint: {}", server.address));
    ui.label(trf!("TLS 服务名：{}", "TLS name: {}", server.name));
    let fingerprint = server.fingerprint();
    ui.label(tr!("管理员提供的信任证书 · SHA-256", "Trust certificate from administrator · SHA-256"));
    ui.monospace(format!("{}\n{}", &fingerprint[..32], &fingerprint[32..]));
    if let Some(leaf) = &server.leaf {
        ui.label(tr!("固定的服务证书 · SHA-256", "Pinned server certificate · SHA-256"));
        ui.monospace(format!("{}\n{}", &leaf[..32], &leaf[32..]));
    }
    if server.stun.is_empty() {
        note(
            ui,
            tr!(
                "未配置外部 STUN，公网穿透受限。同网直连与安全中继仍可用。",
                "No external STUN configured. Internet traversal is limited; same-network direct paths and secure relay remain available."
            ),
        );
    } else {
        let hosts = server.stun.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        note(
            ui,
            &trf!(
                "智能直连可联系这些 STUN 服务，它们会看到请求来源：{hosts}",
                "Smart direct may contact these STUN services. They see the request source: {hosts}"
            ),
        );
    }
}

fn read_trust() -> Result<Option<TrustedServer>, String> {
    let Some(path) = file_picker::choose_trusted_config()? else {
        return Ok(None);
    };
    let mut input = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(p2p_settings::CONFIG_LIMIT as u64 + 1).read_to_string(&mut input))
        .map_err(|_| {
            tr!(
                "无法读取可信配置，请选择管理员提供的 steam-server.txt 或 UTF-8 JSON 文件。",
                "Cannot read trusted configuration. Select steam-server.txt or a UTF-8 JSON file from the administrator."
            )
        })?;
    TrustedServer::parse(&input).map(Some)
}

impl NetBurrowApp {
    pub(crate) fn room_switch_ui(&mut self, ui: &mut egui::Ui) {
        let mut local = self.p2p.local;
        let can_switch = !self.lan_busy()
            && !self.lan_prompt_open()
            && !self.quit_requested.load(Ordering::Acquire)
            && self.update_check.activity != update_check::Activity::Preparing;
        if ui
            .add_enabled_ui(can_switch, |ui| {
                widgets::segmented(
                    ui,
                    &mut local,
                    &[(false, tr!("在线组队", "Online")), (true, tr!("仅局域网", "Local only"))],
                )
            })
            .inner
        {
            if self.client.is_some() {
                self.p2p.prompt = Some(Prompt::Leave { switch_to_local: Some(local), relay_only: false });
            } else {
                self.switch_room(local, false);
            }
        }
        if self.p2p.local {
            note(
                ui,
                tr!(
                    "每人运行新版 NetBurrow。只使用所选物理或虚拟网卡的合规私网地址，不走公网中继或 STUN。仍从 Steam 原版大厅加入，无需 Isaac LAN。",
                    "Everyone needs this version of NetBurrow. Local only uses eligible private addresses on the selected LAN or VPN, without a public relay or STUN. Join through the original Steam lobby, not Isaac LAN."
                ),
            );
        }
    }

    pub(crate) fn room_action(&self) -> &'static str {
        if !self.p2p.local {
            tr!("启用联机", "Go online")
        } else if self.p2p.join {
            tr!("加入本地房间", "Join local room")
        } else {
            tr!("创建本地房间", "Create local room")
        }
    }

    pub(crate) fn room_notice(&self, ui: &mut egui::Ui) {
        if let Some(message) = &self.p2p.stored_error {
            ui.add_space(6.0);
            widgets::banner(ui, Tone::Warn, message, false);
        }
        if self.client.is_none() {
            return;
        }
        let snapshot = &self.last_snapshot;
        if let Some(message) = &snapshot.room_notice {
            ui.add_space(6.0);
            widgets::banner(ui, Tone::Info, message, false);
        } else if snapshot.trusted
            && snapshot.smart
            && !snapshot.relay_recovering
            && snapshot.peers.iter().any(|p| p.is_self)
            && !snapshot.routes.iter().any(|r| r.allowed)
        {
            ui.add_space(6.0);
            note(
                ui,
                tr!(
                    "暂无双方均允许且已获授权的直连对象。继续使用中继。",
                    "No mutually permitted, authorized direct peers yet. Staying on relay."
                ),
            );
        }
    }

    pub(crate) fn original_settings(&mut self, ui: &mut egui::Ui) {
        if self.p2p.local {
            self.local_panel(ui);
        } else {
            self.online_panel(ui);
        }
    }

    fn online_panel(&mut self, ui: &mut egui::Ui) {
        let editable = self.connection_editable();
        ui.add_enabled_ui(editable, |ui| {
            ui.horizontal_wrapped(|ui| {
                let mut selected = self.p2p.prefs.entry;
                if widgets::segmented(ui, &mut selected, &[
                    (Entry::Trusted, tr!("可信入口", "Trusted TLS")),
                    (Entry::Legacy, tr!("原有服务器", "Legacy server")),
                ]) {
                    if selected == Entry::Trusted && self.p2p.prefs.server.is_none() {
                        // 已经选了可信入口但尚未导入时，不允许主按钮沿用先前的明文地址。
                        if self.p2p.prefs.entry == Entry::Legacy { self.select_entry(Entry::Choose, None); }
                        self.notice = Some(tr!("请导入 steam-server.txt 或 JSON 配置，核对证书后再填组码。", "Import steam-server.txt or JSON and verify the certificate before entering your group code.").into());
                    } else {
                        self.select_entry(selected, None);
                    }
                }
                let file = action(ui, tr!("导入配置", "Import file"));
                let paste = action(ui, tr!("粘贴配置", "Paste config"));
                if file || paste {
                    let result = if file { read_trust() } else {
                        clipboard::read_text().and_then(|s| TrustedServer::parse(&s)).map(Some)
                    };
                    match result {
                        Ok(Some(server)) => self.p2p.prompt = Some(Prompt::Import(server)),
                        Ok(None) => {}
                        Err(error) => {
                            // 未导入成功时不沿用先前任何入口，需重新明确选择；不删除已核对的信任。
                            if self.p2p.entry_selected() { self.select_entry(Entry::Choose, None); }
                            self.notice = Some(error);
                        }
                    }
                }
            });
        });
        if self.p2p.prefs.entry == Entry::Choose {
            note(
                ui,
                tr!(
                    "导入 steam-server.txt 或 JSON 配置，也可粘贴 nbt1: 内容。组码另填。只有旧服务时请选择原有服务器。",
                    "Import steam-server.txt or JSON, or paste the nbt1: text. Enter the group code separately. Choose Legacy server only for legacy access."
                ),
            );
        } else if !self.trusted_online() {
            note(
                ui,
                tr!(
                    "旧入口仅支持中继，连接可能为明文。要用智能直连，请向管理员索取新版可信配置。",
                    "Legacy relay only. Traffic may be unencrypted. Ask the administrator for a trusted entry to use smart direct."
                ),
            );
        } else {
            if let Some(server) = &self.p2p.prefs.server {
                egui::CollapsingHeader::new(trf!("信任来源 · {}", "Trust details · {}", server.name))
                    .id_salt("original-trust")
                    .show(ui, |ui| trust_details(ui, server));
            }
            let active = self.client.is_some();
            let smart = if active {
                self.last_snapshot.smart
            } else {
                self.p2p.prefs.smart(&self.settings.group, self.p2p.online_ip.as_ref())
            };
            let mut selected = smart;
            let can_edit_policy =
                editable || self.preflight.is_some() || self.client.as_ref().is_some_and(|c| !c.is_finished());
            if ui
                .add_enabled_ui(can_edit_policy, |ui| {
                    widgets::segmented(
                        ui,
                        &mut selected,
                        &[(false, tr!("仅用中继", "Relay only")), (true, tr!("智能直连", "Smart direct"))],
                    )
                })
                .inner
            {
                if self.preflight.is_some() {
                    self.stop();
                }
                if selected {
                    match self.settings.validate_connection().and_then(|_| self.p2p.draft(&self.settings)) {
                        Ok(request) => self.p2p.prompt = Some(Prompt::Smart(request)),
                        Err(error) => self.notice = Some(error),
                    }
                } else {
                    self.set_policy(false);
                }
            }
            if smart {
                note(
                    ui,
                    tr!(
                        "先走安全中继，逐人比较。获准队友可能看到你的网络地址。",
                        "Start on secure relay and compare per peer. Authorized peers may see your network addresses."
                    ),
                );
            } else {
                note(
                    ui,
                    tr!(
                        "不向队友交换直连地址。中继服务器仍能看到连接来源和转发内容。",
                        "No direct addresses shared with peers. The relay can see your connection source and forwarded contents."
                    ),
                );
            }
            let label = self
                .p2p
                .online_ip
                .as_ref()
                .map_or_else(|| tr!("全部可用网卡", "All eligible adapters").to_owned(), adapter_name);
            egui::CollapsingHeader::new(trf!("直连范围 · {label}", "Direct scope · {label}"))
                .id_salt("original-scope")
                .show(ui, |ui| {
                    if active {
                        note(
                            ui,
                            tr!(
                                "可随时改为仅中继。断开后可选择其他网卡。",
                                "You can switch to relay only at any time. Disconnect to change adapters."
                            ),
                        );
                    } else {
                        ui.add_enabled_ui(editable, |ui| {
                            if self.p2p.adapters.is_empty() && self.p2p.adapter_error.is_none() {
                                self.p2p.refresh();
                            }
                            self.interface_picker(ui, false);
                        });
                    }
                });
        }
    }

    fn interface_picker(&mut self, ui: &mut egui::Ui, local: bool) {
        let mut choice = if local { self.p2p.local_ip.clone() } else { self.p2p.online_ip.clone() };
        let selected = choice.as_ref().map_or_else(
            || {
                if local {
                    tr!("请选择网卡", "Select adapter")
                } else {
                    tr!("全部可用网卡", "All eligible adapters")
                }
                .to_string()
            },
            adapter_name,
        );
        let changed = ui
            .horizontal(|ui| {
                let previous = choice.clone();
                egui::ComboBox::from_id_salt(("original-interfaces", local))
                    .width((ui.available_width() - 96.0).max(120.0))
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        if !local {
                            ui.selectable_value(&mut choice, None, tr!("全部可用网卡", "All eligible adapters"));
                        }
                        for adapter in &self.p2p.adapters {
                            ui.selectable_value(&mut choice, Some(adapter.clone()), adapter_name(adapter));
                        }
                    });
                if action(ui, tr!("刷新", "Refresh")) {
                    self.p2p.refresh();
                    self.preflight_report = None;
                }
                previous != choice
            })
            .inner;
        if changed {
            if local {
                self.p2p.local_ip = choice;
            } else {
                if self.p2p.prefs.smart(&self.settings.group, self.p2p.online_ip.as_ref()) {
                    self.set_policy(false);
                }
                self.p2p.online_ip = choice;
                self.notice = Some(
                    tr!(
                        "已更改网卡范围。请核对本组的直连许可。",
                        "Adapter scope changed. Check the direct permission for this group."
                    )
                    .into(),
                );
            }
            self.preflight_report = None;
        }
        if let Some(error) = &self.p2p.adapter_error {
            ui.colored_label(Tone::Warn.fg(), error);
        } else if self.p2p.adapters.is_empty() {
            note(
                ui,
                tr!(
                    "未发现合适网卡。请连接网络或打开虚拟组网后刷新。",
                    "No eligible adapter. Connect to a network or your virtual LAN, then refresh."
                ),
            );
        } else if !local && self.p2p.online_ip.as_ref().is_some_and(|a| !self.p2p.adapters.contains(a)) {
            note(
                ui,
                tr!(
                    "此前选定的网卡已不可用。不会自动改用其他网卡。",
                    "Previously selected adapter unavailable. Other adapters will not be used automatically."
                ),
            );
        }
    }

    fn local_panel(&mut self, ui: &mut egui::Ui) {
        if let Some(client) = &self.client {
            let live = !client.is_finished() && self.last_snapshot.batch == self.p2p.batch;
            if let Some(adapter) = &self.p2p.local_ip {
                note(ui, &adapter_name(adapter));
            }
            if live {
                if let Some(invite) = self.last_snapshot.local_invite.as_ref() {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                    let seconds = invite.expires.saturating_sub(now);
                    ui.horizontal_wrapped(|ui| {
                        if seconds == 0 {
                            ui.colored_label(Tone::Warn.fg(), tr!("邀请已过期", "Invitation expired"));
                        } else {
                            ui.label(trf!("我的邀请 · 还剩 {} 分钟", "My invitation · {} min left", seconds.div_ceil(60)));
                            if action(ui, tr!("复制临时邀请", "Copy invitation")) {
                                match invite.encode() {
                                    Ok(text) => {
                                        ui.ctx().copy_text(text);
                                        self.notice = Some(tr!("本地邀请已复制。只分享给本次入房的朋友。", "Local invitation copied. Share it privately with the friends joining this room.").into());
                                    }
                                    Err(error) => self.notice = Some(error),
                                }
                            }
                        }
                        if action(ui, tr!("换新邀请", "Renew invitation")) {
                            self.notice = client.renew_invite(self.p2p.batch).err();
                        }
                    });
                    note(
                        ui,
                        tr!(
                            "换新或离开会使旧邀请失效，不会解散其他人已有的连接。",
                            "Renewing or leaving invalidates this invitation, not other members' existing connections."
                        ),
                    );
                } else {
                    note(
                        ui,
                        tr!(
                            "本地入口准备好后才能分享邀请。",
                            "Wait for the local entry to be ready before sharing an invitation."
                        ),
                    );
                }
                if action(ui, tr!("离房并改用在线中继…", "Leave for online relay…")) {
                    self.p2p.prompt = Some(Prompt::Leave { switch_to_local: Some(false), relay_only: true });
                }
            }
            return;
        }
        ui.add_enabled_ui(self.connection_editable(), |ui| {
            if widgets::segmented(ui, &mut self.p2p.join, &[
                (false, tr!("新建", "Create")),
                (true, tr!("加入", "Join")),
            ]) {
                self.preflight_report = None;
                self.notice = None;
            }
            if self.p2p.join {
                ui.horizontal(|ui| {
                    let editor = egui::TextEdit::singleline(&mut self.p2p.invitation)
                        .password(true).char_limit(8192).desired_width((ui.available_width() - 94.0).max(120.0))
                        .hint_text(tr!("粘贴本地邀请 nbp1:…", "Paste a local invitation nbp1:…"));
                    if ui.add(editor).changed() { self.preflight_report = None; }
                    if action(ui, tr!("粘贴", "Paste")) {
                        self.preflight_report = None;
                        match clipboard::read_text().and_then(|text| LocalInvitation::parse(&text).map(|_| text)) {
                            Ok(text) => { self.p2p.invitation = text; self.notice = None; }
                            Err(error) => { self.p2p.invitation.clear(); self.notice = Some(error); }
                        }
                    }
                });
            }
            self.interface_picker(ui, true);
            note(ui, tr!("仅向房内成员提供所选网卡地址。每位朋友分别确认网卡和路径，再通过游戏内邀请加入。", "Share the selected address only with room members. Each player checks their own adapter and paths, then joins via an in-game invite."));
        });
    }

    pub(crate) fn original_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.p2p.prompt.take() else {
            return;
        };
        let modal = egui::Modal::new(egui::Id::new("original-confirm")).show(ctx, |ui| {
            ui.set_width(394.0);
            let (title, confirm) = match &prompt {
                Prompt::Import(_) => (tr!("核对可信入口", "Verify trusted entry"), tr!("确认信任并使用", "Trust and use")),
                Prompt::Smart(_) => (tr!("允许本组智能直连？", "Allow smart direct in this group?"), tr!("允许本组直连", "Allow in this group")),
                Prompt::Local(_) => (tr!("确认本地网络范围", "Confirm local network scope"), tr!("确认并继续", "Confirm and continue")),
                Prompt::Leave { .. } => (tr!("退出当前工具房间？", "Leave this tool room?"), tr!("确认退出", "Leave")),
            };
            ui.label(RichText::new(title).font(bold(17.0)));
            ui.add_space(6.0);
            egui::ScrollArea::vertical().max_height(390.0).show(ui, |ui| {
                match &prompt {
                    Prompt::Import(server) => {
                        if let Some(previous) = &self.p2p.prefs.server && previous != server {
                            widgets::banner(ui, Tone::Warn, tr!("将替换原配置。新身份不会继承旧组码或许可。", "This replaces the previous configuration. A new identity does not inherit its group codes or permissions."), false);
                            let old = previous.leaf.clone().unwrap_or_else(|| previous.fingerprint());
                            note(ui, &trf!("原服务名：{}；原服务证书指纹：{old}", "Previous service: {}; previous server certificate fingerprint: {old}", previous.name));
                        }
                        trust_details(ui, server);
                        ui.label(tr!("请通过可信渠道与管理员核对。只导入公开配置，组码另填。", "Verify these details with your administrator via a trusted channel. Enter the group code separately."));
                    }
                    Prompt::Smart(request) => {
                        ui.label(tr!("同组且同意直连的工具成员可能看到你的网络地址。组码不验证 Steam 好友身份。仅用中继不会把你的直连地址发给队友，服务器仍能看到连接来源。", "Tool members in this group who also allow direct connections may see your network addresses. Group codes do not verify Steam friends. Relay only does not share direct addresses with peers; the server still sees your connection source."));
                        if let Room::Trusted { server, interface, .. } = &request.room {
                            trust_details(ui, server);
                            let adapter = interface.as_ref().map_or_else(|| tr!("全部可用网卡（含虚拟网卡）", "All eligible adapters, including virtual adapters").to_owned(), adapter_name);
                            ui.label(trf!("参与范围：{adapter}", "Scope: {adapter}"));
                        }
                        note(ui, tr!("此选择按入口、组和网卡范围保存。可随时撤回，但已披露的地址无法收回。此设置不影响 Steam。", "Saved for this entry, group and adapter scope. You can withdraw permission but cannot undo prior disclosure. This setting does not affect Steam."));
                    }
                    Prompt::Local(request) => {
                        if let Room::Local { interface, invite } = &request.room {
                            ui.label(adapter_name(interface));
                            if let Some(invite) = invite {
                                ui.label(trf!("邀请入口：{}", "Invitation endpoint: {}", invite.endpoint));
                            }
                            ui.label(tr!("房间成员将获得所选网络地址。只接受可信朋友的邀请，不使用公网 Relay 或 STUN，也不由队友代转。", "Room members will receive your selected network address. Accept invitations only from trusted friends. No public relay, STUN, or forwarding through peers."));
                            note(ui, tr!("需全员使用新版 NetBurrow；游戏仍需 Steam。创建者离开不保证游戏能迁移房主。", "Everyone needs this version of NetBurrow and the game still needs Steam. Game host migration is not guaranteed if the creator leaves."));
                        }
                    }
                    Prompt::Leave { switch_to_local, relay_only } => {
                        if *relay_only {
                            ui.label(tr!("仅中继需要另建或加入在线组。本地邀请与成员不会带过去。", "Relay only requires a separate online group. Local invitations and members do not transfer."));
                        } else if switch_to_local.is_some() {
                            ui.label(tr!("切换入口会先退出当前房间，不会替其他人换房，也不会自动加入新房间。", "Switching entries leaves this room first. It does not move other players or join a new room automatically."));
                        }
                        if Client::steam_hooked_game_running() {
                            widgets::banner(ui, Tone::Warn, tr!("本机游戏已经接入。退出后需从 Steam 重开游戏才能再次接入。", "Your game is attached. Restart it from Steam after leaving to attach again."), false);
                        }
                    }
                }
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let apply = widgets::button(ui, widgets::Kind::Primary, None, confirm, Vec2::new(0.0, 34.0)).clicked();
                (apply, action(ui, tr!("取消", "Cancel")))
            }).inner
        });
        let (accept, cancel) = modal.inner;
        if cancel || modal.should_close() {
            return;
        }
        if !accept {
            self.p2p.prompt = Some(prompt);
            return;
        }
        match prompt {
            Prompt::Import(server) => self.select_entry(Entry::Trusted, Some(server)),
            Prompt::Smart(request) => {
                if self.p2p.matches(&request, &self.settings) && self.trusted_online() {
                    self.set_policy(true);
                } else {
                    self.notice = Some(
                        tr!("组或网络范围已变化，请重新确认。", "Group or network scope changed. Confirm again.")
                            .into(),
                    );
                }
            }
            Prompt::Local(request) if self.connection_editable() && self.local_only() => {
                if self.p2p.matches(&request, &self.settings) {
                    self.run_check(true, request);
                } else {
                    self.notice = Some(
                        tr!("邀请或网卡已变化，请重新确认。", "Invitation or adapter changed. Confirm again.")
                            .into(),
                    );
                }
            }
            Prompt::Leave { switch_to_local, relay_only } => {
                if let Some(local) = switch_to_local {
                    self.switch_room(local, relay_only);
                } else {
                    self.stop();
                }
            }
            _ => {}
        }
    }
}
