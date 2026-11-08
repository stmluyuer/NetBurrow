use super::*;
use netburrow_core::{CheckLevel, PreflightReport, text as tr, text_format as trf};
use netburrow_core::lan::{LanAction, LanClient, LanCommand, LanError, LanPhase, LanRole, LanSnapshot, LanStartRequest, Member, Observation, RoomId, RoomState};
use netburrow_core::lan_settings::{ConnectionMode, LanInvite, LanServerConfig, LanSettings, load_lan_settings, save_lan_settings};

const EXTENSION_GUIDE: &str = "https://github.com/BMingSY/isaac-lan/blob/1ad729ad5b93efe510c91b26fa3a97ae2eaf0f35/README.md";
const SERVER_CONFIG_LIMIT: u64 = 24 * 1024;

pub(super) struct LanUi {
    settings: LanSettings,
    config_error: Option<String>,
    client: Option<LanClient>,
    snapshot: LanSnapshot,
    stopping: bool,
    failed: bool,
    steam_hook_present: bool,
    check: Option<PreflightReport>,
    prompt: Option<LanPrompt>,
    group_dirty: bool,
    port_notice: Option<String>,
    host_resume_room: Option<RoomId>,
}

struct LanImport {
    server: LanServerConfig,
    group: Option<String>,
}

enum LanPrompt {
    Invite { input: String, error: Option<String> },
    Certificate { import: LanImport, old: String, new: String },
    Name(String),
    Port { input: String, invalid: bool },
    HostCommand(LanCommand),
}

impl LanUi {
    pub(super) fn load(preview: bool) -> Self {
        let (settings, config_error) = match if preview { Ok(LanSettings::default()) } else { load_lan_settings() } {
            Ok(settings) => (settings, None),
            Err(error) => (LanSettings::default(), Some(error)),
        };
        Self {
            settings,
            config_error,
            client: None,
            snapshot: LanSnapshot::default(),
            stopping: false,
            failed: false,
            steam_hook_present: false,
            check: None,
            prompt: None,
            group_dirty: false,
            port_notice: None,
            host_resume_room: None,
        }
    }
}

impl NetBurrowApp {
    pub(super) fn lan_selected(&self) -> bool {
        self.lan.settings.mode == ConnectionMode::Lan
    }

    pub(super) fn lan_busy(&self) -> bool {
        self.lan.client.is_some()
    }

    pub(super) fn lan_prompt_open(&self) -> bool {
        self.lan.prompt.is_some()
    }

    pub(super) fn lan_diagnostic_snapshot(&self) -> LanSnapshot {
        if let Some(client) = self.lan.client.as_ref().filter(|_| !self.lan.stopping) {
            return client.snapshot();
        }
        let mut snapshot = self.lan.snapshot.clone();
        snapshot.logs.push(if snapshot.session == 0 {
            tr!("暂无 LAN 运行记录", "No LAN session recorded")
        } else {
            tr!("以下为上次运行记录", "Statistics from the last session")
        }.into());
        snapshot
    }

    pub(super) fn lan_log_lines(&self) -> &[String] {
        &self.lan.snapshot.logs
    }

    fn save_lan_draft(&mut self, next: LanSettings) -> bool {
        // 读取失败的原文件留在磁盘，用户重新导入的配置仍可供本次运行使用。
        if self.smoke_test.is_none() && self.lan.config_error.is_none() {
            if let Err(error) = save_lan_settings(&next) {
                self.notice = Some(error);
                return false;
            }
        }
        self.lan.settings = next;
        self.lan.group_dirty = false;
        true
    }

    pub(super) fn mode_switch_ui(&mut self, ui: &mut egui::Ui) {
        let mut mode = self.lan.settings.mode;
        let editable = self.connection_editable();
        let changed = ui.add_enabled_ui(editable, |ui| {
            widgets::segmented(ui, &mut mode, &[
                (ConnectionMode::Steam, tr!("原版联机", "Original multiplayer")),
                (ConnectionMode::Lan, tr!("LAN 扩展", "LAN extension")),
            ])
        }).inner;
        if changed {
            let mut next = self.lan.settings.clone();
            next.mode = mode;
            if self.save_lan_draft(next) {
                self.notice = None;
                self.view.history_open = false;
                self.lan.port_notice = None;
                self.lan.steam_hook_present = mode == ConnectionMode::Lan && Client::steam_hooked_game_running();
            }
        }
        ui.add(egui::Label::new(RichText::new(if self.lan_selected() {
            tr!("配合 Isaac LAN 扩展 v0.7.0，在游戏菜单选「局域网联机」", "Use Isaac LAN v0.7.0 and select LAN Multiplayer in the game menu")
        } else {
            tr!("使用游戏自带的在线联机功能", "Use the game's built-in online multiplayer")
        }).size(12.0).color(pal().muted)).wrap());
    }

    pub(super) fn stop_lan(&mut self) {
        if let Some(client) = &self.lan.client {
            if !self.lan.stopping {
                self.lan.stopping = true;
                client.request_stop();
            }
        }
        self.lan.prompt = None;
    }

    pub(super) fn wait_for_lan_stop(&mut self) {
        if let Some(mut client) = self.lan.client.take() {
            client.stop();
            self.finish_lan_stop();
        }
    }

    fn finish_lan_stop(&mut self) {
        self.lan.stopping = false;
        self.lan.failed = false;
        self.lan.port_notice = None;
        self.lan.host_resume_room = None;
        self.notifications.reset_lan();
        self.notice = Some(tr!("已断开 LAN 扩展联机", "Disconnected from LAN multiplayer").into());
    }

    pub(super) fn poll_lan(&mut self, background: bool) {
        if !self.lan_selected() {
            return;
        }
        let was_hooked = self.lan.steam_hook_present;
        self.lan.steam_hook_present = !self.lan_busy() && Client::steam_hooked_game_running();
        if was_hooked && !self.lan.steam_hook_present {
            self.lan.check = None;
        }
        let Some(client) = &self.lan.client else { return; };
        let finished = client.is_finished();
        let snapshot = client.snapshot();
        if !self.lan.stopping {
            self.observe_lan_ports(&snapshot);
            self.observe_lan_room(&snapshot);
            let enabled = background && self.settings.notifications_enabled && self.smoke_test.is_none();
            let host_resumed = self.lan.host_resume_room.is_some();
            if let Some(notification) = self.notifications.update_lan(&snapshot, host_resumed, enabled, Instant::now()) {
                if !tray::notify(&notification) {
                    netburrow_core::diagnostics::record("WARN", "lan notification", "Tray notification could not be submitted; see application status");
                }
            }
            if snapshot.phase != LanPhase::Stopped || self.lan.snapshot.session == 0 {
                self.lan.snapshot = snapshot;
            }
        }
        if finished {
            if let Some(mut client) = self.lan.client.take() {
                client.stop();
            }
            if self.lan.stopping {
                self.finish_lan_stop();
            } else {
                self.lan.failed = true;
                self.notifications.reset_lan();
            }
        }
    }

    fn observe_lan_ports(&mut self, snapshot: &LanSnapshot) {
        let previous = &self.lan.snapshot;
        let leaving_host = matches!(previous.role, LanRole::PreparingHost | LanRole::Host | LanRole::WaitingGuestPort);
        if snapshot.role == LanRole::PreparingHost {
            self.lan.port_notice = None;
            return;
        }
        if snapshot.role == LanRole::Host {
            if let Some(port) = snapshot.host_port {
                if previous.host_port != Some(port) || previous.role != LanRole::Host {
                    self.lan.port_notice = Some(trf!("请在游戏中核对房主端口 {port}", "Check that the game uses host port {port}"));
                }
            }
            return;
        }
        let Some(port) = snapshot.guest_port.filter(|_| snapshot.guest_listening) else { return; };
        let first_display = !previous.guest_listening || previous.guest_port != Some(port);
        if !first_display {
            return;
        }
        let preferred = snapshot.preferred_port;
        let last = self.lan.settings.last_guest_port;
        if leaving_host {
            self.lan.port_notice = Some(trf!("已恢复客机端口。请先在游戏中关闭旧房间，再核对端口 {port}。", "Guest port restored. Close the old room in the game, then check that the game uses port {port}."));
        } else if port != preferred {
            self.lan.port_notice = Some(trf!("{preferred} 被占用，本次用 {port}，请在游戏里把端口改成 {port}", "Port {preferred} is in use. This session uses {port}. Set the game port to {port}."));
        } else if last.is_some_and(|last| last != port) {
            self.lan.port_notice = Some(trf!("本次客机端口改为 {port}，请更新游戏内端口", "The guest port is now {port}. Update the port in the game."));
        }
        if last != Some(port) {
            let mut next = self.lan.settings.clone();
            next.last_guest_port = Some(port);
            self.save_lan_draft(next);
        }
    }

    fn observe_lan_room(&mut self, snapshot: &LanSnapshot) {
        if matches!(snapshot.role, LanRole::Host | LanRole::PreparingHost) {
            self.lan.host_resume_room = None;
            return;
        }
        let room_id = snapshot.room.map(|room| room.id);
        if snapshot.phase == LanPhase::Connected {
            if lan_host_recovering(snapshot) {
                self.lan.host_resume_room = room_id;
            } else if self.lan.host_resume_room != room_id {
                self.lan.host_resume_room = None;
            }
        }
        if let (Some(previous), Some(room)) = (self.lan.snapshot.room, snapshot.room) {
            if previous.id != room.id && previous.host == room.host {
                self.notice = Some(tr!("房主已更新房间，请等通道就绪后在游戏中重新加入", "The host changed the room. Join again in the game once forwarding is ready.").into());
            }
        }
    }

    fn lan_request(&self) -> Result<LanStartRequest, String> {
        let settings = &self.lan.settings;
        let server = settings.server.clone().ok_or_else(|| tr!("请先导入 LAN 邀请或服务器配置", "Import a LAN invitation or server configuration first").to_owned())?;
        LanStartRequest::new(server, &settings.group, &settings.display_name, settings.preferred_port)
    }

    fn check_lan(&mut self, start_after: bool) {
        if !self.connection_editable() || !self.lan_selected() {
            return;
        }
        if self.smoke_test.is_some() {
            self.notice = Some(tr!("预览模式不执行连接检查", "Connection checks are unavailable in preview mode").into());
            return;
        }
        let request = match self.lan_request() {
            Ok(request) => request,
            Err(detail) => {
                self.notice = Some(detail.clone());
                self.lan.check = Some(PreflightReport { checks: vec![netburrow_core::Check {
                    name: tr!("LAN 连接设置", "LAN connection settings"), level: CheckLevel::Failed, detail,
                }] });
                return;
            }
        };
        self.lan.steam_hook_present = Client::steam_hooked_game_running();
        let report = netburrow_core::preflight_lan(&request, self.lan.steam_hook_present);
        let passed = report.can_start();
        self.lan.check = Some(report);
        if !passed || !start_after {
            self.notice = Some(if passed { tr!("检查完成", "Check complete") } else { tr!("检查未通过，请查看结果", "Check failed. Review the results.") }.into());
            return;
        }
        if !self.save_lan_draft(self.lan.settings.clone()) {
            return;
        }
        match LanClient::start(request) {
            Ok(client) => {
                self.lan.snapshot = LanSnapshot::default();
                self.lan.client = Some(client);
                self.lan.failed = false;
                self.lan.port_notice = None;
                self.lan.host_resume_room = None;
                self.notifications.reset_lan();
                self.notice = None;
                self.poll_lan(false);
            }
            Err(error) => self.notice = Some(error),
        }
    }

    fn lan_command(&self, action: LanAction) -> LanCommand {
        LanCommand {
            session: self.lan.snapshot.session,
            expected_room: self.lan.snapshot.room.map(|room| room.id),
            action,
        }
    }

    fn send_lan_command(&mut self, command: LanCommand) {
        if let Some(client) = &self.lan.client {
            if let Err(error) = client.command(command) {
                self.notice = Some(error);
            }
        }
    }

    fn run_lan_action(&mut self, action: LanAction) {
        self.send_lan_command(self.lan_command(action));
    }

    pub(super) fn set_lan_group(&mut self, group: String) {
        let mut next = self.lan.settings.clone();
        next.group = group;
        if self.save_lan_draft(next) {
            self.lan.check = None;
            self.lan.failed = false;
            self.notice = None;
        }
    }

    pub(super) fn try_lan_invite(&mut self, input: &str) -> bool {
        if !input.trim().starts_with("nbl1:") || !self.connection_editable() {
            return false;
        }
        match LanInvite::decode(input) {
            Ok(invite) => self.offer_lan_import(LanImport { server: invite.server, group: Some(invite.group) }),
            Err(error) => {
                self.lan.prompt = Some(LanPrompt::Invite {
                    input: if input.len() <= (SERVER_CONFIG_LIMIT * 2 + 5) as usize { input.to_owned() } else { String::new() },
                    error: Some(error),
                });
            }
        }
        true
    }

    fn paste_lan_invite(&mut self) {
        if !self.connection_editable() {
            return;
        }
        if let Ok(text) = clipboard::read_text() {
            if self.try_lan_invite(&text) {
                return;
            }
        }
        self.lan.prompt = Some(LanPrompt::Invite { input: String::new(), error: None });
    }

    fn offer_lan_import(&mut self, import: LanImport) {
        if let Some((old, new)) = self.lan.settings.server.as_ref().and_then(|server| server.certificate_change(&import.server)) {
            self.lan.prompt = Some(LanPrompt::Certificate { import, old, new });
        } else {
            self.apply_lan_import(import);
        }
    }

    fn apply_lan_import(&mut self, import: LanImport) {
        let host = import.server.host().to_owned();
        let mut next = self.lan.settings.clone();
        next.mode = ConnectionMode::Lan;
        next.server = Some(import.server);
        if let Some(group) = import.group {
            next.group = group;
        }
        if self.save_lan_draft(next) {
            self.view.history_open = false;
            self.lan.check = None;
            self.lan.failed = false;
            self.lan.steam_hook_present = Client::steam_hooked_game_running();
            self.notice = Some(trf!("已导入服务器 {host}", "Imported server {host}"));
        }
    }

    fn import_lan_config_file(&mut self) {
        use std::io::Read;

        let result = (|| {
            let Some(path) = file_picker::choose_lan_config()? else { return Ok(None); };
            let mut bytes = Vec::new();
            std::fs::File::open(path).and_then(|file| file.take(SERVER_CONFIG_LIMIT + 1).read_to_end(&mut bytes))
                .map_err(|_| tr!("无法读取 LAN 服务器配置文件", "Cannot read the LAN server configuration file").to_owned())?;
            LanServerConfig::from_json(&bytes).map(Some)
        })();
        match result {
            Ok(Some(server)) => self.offer_lan_import(LanImport { server, group: None }),
            Ok(None) => {}
            Err(error) => self.notice = Some(error),
        }
    }

    fn copy_lan_invite(&mut self, ui: &egui::Ui) {
        let Some(server) = self.lan.settings.server.clone() else { return; };
        match (LanInvite { server, group: self.lan.settings.group.trim().into() }).encode() {
            Ok(invite) => {
                ui.ctx().copy_text(invite);
                self.notice = Some(tr!("邀请已复制，含组码，只发给队友", "Invitation copied. It contains the group code. Share it only with teammates.").into());
            }
            Err(error) => self.notice = Some(error),
        }
    }

    pub(super) fn lan_group_ui(&mut self, ui: &mut egui::Ui) {
        let editable = self.connection_editable();
        let can_copy = self.lan.settings.server.is_some() && !self.lan.settings.group.trim().is_empty();
        egui::Frame::new()
            .fill(pal().field)
            .stroke(egui::Stroke::new(1.0, pal().border))
            .corner_radius(pal().control_radius)
            .inner_margin(egui::Margin::symmetric(12, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let mut input = self.lan.settings.group.clone();
                    let icons_width = 2.0 * (34.0 + ui.spacing().item_spacing.x);
                    let response = ui.add_enabled_ui(editable, |ui| {
                        ui.add_sized(
                            [(ui.available_width() - icons_width).max(80.0), 36.0],
                            egui::TextEdit::singleline(&mut input)
                                .id(egui::Id::new("lan-group-code"))
                                .font(egui::FontId::proportional(16.0))
                                .frame(egui::Frame::NONE)
                                .vertical_align(egui::Align::Center)
                                .hint_text(tr!("输入组码或 nbl1: 邀请", "Enter a group code or nbl1: invite")),
                        )
                    }).inner;
                    if response.changed() {
                        let pasted = pasted_invite(ui, &response);
                        if self.try_lan_invite(pasted.as_deref().unwrap_or(&input)) {
                            response.surrender_focus();
                        } else {
                            self.edit_lan_group(input);
                        }
                    }
                    if response.lost_focus() && self.lan.group_dirty {
                        self.save_lan_draft(self.lan.settings.clone());
                    }
                    if ui.add_enabled_ui(editable, |ui| {
                        widgets::icon_button(ui, icons::Action::Paste, tr!("粘贴组码或邀请", "Paste a group code or invite"))
                    }).inner.clicked() {
                        match clipboard::read_text() {
                            Ok(text) if !self.try_lan_invite(&text) => {
                                self.edit_lan_group(text);
                                if self.lan.group_dirty { self.save_lan_draft(self.lan.settings.clone()); }
                            }
                            Ok(_) => {}
                            Err(error) => self.notice = Some(error),
                        }
                    }
                    if ui.add_enabled_ui(can_copy, |ui| {
                        widgets::icon_button(ui, icons::Action::Copy, tr!("复制 LAN 邀请", "Copy LAN invitation"))
                    }).inner.clicked() {
                        self.copy_lan_invite(ui);
                    }
                });
            });

        let server = self.lan.settings.server.as_ref().map_or(tr!("未导入", "Not imported"), LanServerConfig::host).to_owned();
        lan_profile_row(ui, tr!("服务器", "Server"), &server, |ui| {
            ui.add_enabled_ui(editable, |ui| {
                if lan_button(ui, widgets::Kind::Ghost, tr!("更换", "Change")).clicked() {
                    self.paste_lan_invite();
                }
                if lan_button(ui, widgets::Kind::Ghost, tr!("从文件导入", "Import file")).clicked() {
                    self.import_lan_config_file();
                }
            });
        });
        let name = if self.lan.settings.display_name.trim().is_empty() { tr!("使用成员编号", "Use member number") } else { &self.lan.settings.display_name }.to_owned();
        lan_profile_row(ui, tr!("显示名", "Display name"), &name, |ui| {
            if ui.add_enabled_ui(editable, |ui| lan_button(ui, widgets::Kind::Ghost, tr!("编辑", "Edit"))).inner.clicked() {
                self.lan.prompt = Some(LanPrompt::Name(self.lan.settings.display_name.clone()));
            }
        });
        let snapshot = &self.lan.snapshot;
        let active_port = match snapshot.role {
            LanRole::Host => snapshot.host_port,
            LanRole::PreparingHost | LanRole::WaitingGuestPort => None,
            LanRole::Guest | LanRole::Pending => snapshot.guest_port.filter(|_| snapshot.guest_listening),
        };
        let port = if self.lan_busy() {
            active_port.map_or_else(|| "—".into(), |port| port.to_string())
        } else {
            self.lan.settings.preferred_port.to_string()
        };
        lan_profile_row(ui, tr!("游戏端口", "Game port"), &port, |ui| {
            if ui.add_enabled_ui(editable, |ui| lan_button(ui, widgets::Kind::Ghost, tr!("编辑", "Edit"))).inner.clicked() {
                self.lan.prompt = Some(LanPrompt::Port { input: self.lan.settings.preferred_port.to_string(), invalid: false });
            }
        });
    }

    fn edit_lan_group(&mut self, group: String) {
        if group.len() > 128 {
            self.notice = Some(tr!("LAN 组码过长，请核对组码或邀请", "The LAN group code is too long. Check the code or invitation.").into());
            return;
        }
        self.lan.settings.group = group;
        self.lan.group_dirty = true;
        self.lan.check = None;
        self.lan.failed = false;
    }
}

pub(super) fn pasted_invite(ui: &egui::Ui, response: &egui::Response) -> Option<String> {
    if !response.has_focus() && !response.lost_focus() {
        return None;
    }
    ui.input(|input| input.events.iter().find_map(|event| match event {
        egui::Event::Paste(text) if text.trim().starts_with("nbl1:") => Some(text.clone()),
        _ => None,
    }))
}

fn lan_button(ui: &mut egui::Ui, kind: widgets::Kind, label: &str) -> egui::Response {
    widgets::button(ui, kind, None, label, Vec2::new(0.0, 30.0))
}

fn lan_profile_row(ui: &mut egui::Ui, label: &str, value: &str, actions: impl FnOnce(&mut egui::Ui)) {
    ui.separator();
    ui.horizontal(|ui| {
        ui.set_min_height(34.0);
        ui.allocate_ui_with_layout(
            Vec2::new(if netburrow_core::i18n::language() == netburrow_core::i18n::Language::En { 99.0 } else { 68.0 }, 34.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| { ui.label(RichText::new(label).font(bold(15.0))); },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            actions(ui);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(egui::Label::new(value).truncate()).on_hover_text(value);
            });
        });
    });
}

impl NetBurrowApp {
    pub(super) fn lan_prompts_ui(&mut self, context: &egui::Context) {
        let Some(prompt) = self.lan.prompt.take() else { return; };
        let modal = egui::Modal::new(egui::Id::new("lan-confirmation")).show(context, |ui| {
            ui.set_width(360.0);
            match prompt {
                LanPrompt::Invite { mut input, mut error } => {
                    ui.label(RichText::new(tr!("粘贴 LAN 邀请", "Paste LAN invitation")).font(bold(15.0)));
                    if ui.add(egui::TextEdit::singleline(&mut input).hint_text("nbl1:…").desired_width(ui.available_width())).changed() {
                        error = None;
                    }
                    if let Some(error) = &error { ui.colored_label(Tone::Danger.fg(), error); }
                    let (apply, cancel) = prompt_buttons(ui, tr!("导入", "Import"));
                    if apply {
                        match LanInvite::decode(&input) {
                            Ok(invite) => self.offer_lan_import(LanImport { server: invite.server, group: Some(invite.group) }),
                            Err(message) => self.lan.prompt = Some(LanPrompt::Invite { input, error: Some(message) }),
                        }
                    } else if !cancel {
                        self.lan.prompt = Some(LanPrompt::Invite { input, error });
                    }
                }
                LanPrompt::Certificate { import, old, new } => {
                    ui.label(RichText::new(tr!("服务器证书已变化", "Server certificate changed")).font(bold(15.0)));
                    ui.label(trf!("原指纹 {old} · 新指纹 {new}。和管理员核对后再替换。", "Previous fingerprint {old} · New fingerprint {new}. Confirm it with your administrator before replacing."));
                    let (apply, cancel) = prompt_buttons(ui, tr!("替换", "Replace"));
                    if apply {
                        self.apply_lan_import(import);
                    } else if !cancel {
                        self.lan.prompt = Some(LanPrompt::Certificate { import, old, new });
                    }
                }
                LanPrompt::Name(mut name) => {
                    ui.label(RichText::new(tr!("显示名", "Display name")).font(bold(15.0)));
                    ui.add(egui::TextEdit::singleline(&mut name).char_limit(24).desired_width(ui.available_width()));
                    let (apply, cancel) = prompt_buttons(ui, tr!("保存", "Save"));
                    if apply {
                        let mut next = self.lan.settings.clone();
                        next.display_name = name.trim().into();
                        if self.save_lan_draft(next) {
                            self.lan.check = None;
                            self.notice = None;
                        }
                    } else if !cancel {
                        self.lan.prompt = Some(LanPrompt::Name(name));
                    }
                }
                LanPrompt::Port { mut input, mut invalid } => {
                    ui.label(RichText::new(tr!("首选游戏端口", "Preferred game port")).font(bold(15.0)));
                    if ui.add(egui::TextEdit::singleline(&mut input).desired_width(96.0)).changed() {
                        invalid = false;
                    }
                    if invalid {
                        ui.colored_label(Tone::Danger.fg(), tr!("端口须在 1–65535 之间", "Enter a port from 1 to 65535"));
                    }
                    let (apply, cancel) = prompt_buttons(ui, tr!("保存", "Save"));
                    if apply {
                        if let Some(number) = input.trim().parse::<u16>().ok().filter(|&port| port != 0) {
                            let mut next = self.lan.settings.clone();
                            next.preferred_port = number;
                            if self.save_lan_draft(next) {
                                self.lan.check = None;
                                self.lan.failed = false;
                                self.notice = None;
                            }
                            return;
                        } else {
                            invalid = true;
                        }
                    }
                    if !cancel {
                        self.lan.prompt = Some(LanPrompt::Port { input, invalid });
                    }
                }
                LanPrompt::HostCommand(command) => {
                    match &command.action {
                        LanAction::ChangeHostPort(port) => {
                            ui.label(RichText::new(trf!("改用房主端口 {port}？", "Use host port {port}?" )).font(bold(15.0)));
                            ui.label(tr!("确认这是游戏开房使用的端口。工具会重新建立队友的转发通道。", "Confirm this is the game's hosting port. NetBurrow will rebuild forwarding for your teammates."));
                        }
                        LanAction::RestartRoom => {
                            ui.label(RichText::new(tr!("重开房间", "Reopen room")).font(bold(15.0)));
                            ui.label(tr!("确认已在游戏中关闭旧房间并重新开房。通道更新后，请队友重新加入。", "Confirm you closed the old room and opened a new one in the game. Ask teammates to join again after forwarding updates."));
                        }
                        _ => return,
                    }
                    let (apply, cancel) = prompt_buttons(ui, tr!("确认", "Confirm"));
                    if apply {
                        self.send_lan_command(command);
                    } else if !cancel {
                        self.lan.prompt = Some(LanPrompt::HostCommand(command));
                    }
                }
            }
        });
        if modal.should_close() {
            self.lan.prompt = None;
        }
    }
}

fn prompt_buttons(ui: &mut egui::Ui, label: &str) -> (bool, bool) {
    ui.add_space(4.0);
    ui.horizontal(|ui| (
        lan_button(ui, widgets::Kind::Primary, label).clicked(),
        lan_button(ui, widgets::Kind::Ghost, tr!("取消", "Cancel")).clicked(),
    )).inner
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LanHome {
    NeedsInvite,
    Offline,
    HookPresent,
    Connecting,
    WaitingHost,
    PreparingHost,
    HostNeedsGame,
    HostObserved,
    WaitingRoute,
    GuestReady,
    Bidirectional,
    WaitingGuestPort,
    Recovering,
    HostRecovering,
    Recovered,
    Failed,
    Stopping,
}

fn bidirectional(snapshot: &LanSnapshot) -> bool {
    snapshot.observation.sent && snapshot.observation.received
}

pub(super) fn lan_host_recovering(snapshot: &LanSnapshot) -> bool {
    snapshot.room.is_some_and(|room| {
        room.state == RoomState::Suspended || snapshot.members.iter().any(|member| member.id == room.host && member.recovering)
    })
}

impl NetBurrowApp {
    fn lan_home(&self) -> LanHome {
        let snapshot = &self.lan.snapshot;
        if self.lan.stopping {
            return LanHome::Stopping;
        }
        if !self.lan_busy() {
            return if self.lan.steam_hook_present {
                LanHome::HookPresent
            } else if self.lan.failed {
                LanHome::Failed
            } else if self.lan.settings.server.is_none() {
                LanHome::NeedsInvite
            } else {
                LanHome::Offline
            };
        }
        match snapshot.phase {
            LanPhase::Failed => return LanHome::Failed,
            LanPhase::Connecting | LanPhase::Stopped => return LanHome::Connecting,
            LanPhase::Recovering => return LanHome::Recovering,
            LanPhase::Stopping => return LanHome::Stopping,
            LanPhase::Connected => {}
        }
        match snapshot.role {
            LanRole::PreparingHost => return LanHome::PreparingHost,
            LanRole::Host if bidirectional(snapshot) => return LanHome::Bidirectional,
            LanRole::Host if snapshot.recovered && snapshot.route_ready => return LanHome::Recovered,
            LanRole::Host if snapshot.game_port_observed => return LanHome::HostObserved,
            LanRole::Host => return LanHome::HostNeedsGame,
            LanRole::WaitingGuestPort => return LanHome::WaitingGuestPort,
            LanRole::Guest | LanRole::Pending => {}
        }
        let Some(room) = snapshot.room else { return LanHome::WaitingHost; };
        if lan_host_recovering(snapshot) {
            return LanHome::HostRecovering;
        }
        if !snapshot.guest_listening || !snapshot.route_ready {
            return LanHome::WaitingRoute;
        }
        if bidirectional(snapshot) { LanHome::Bidirectional }
        else if snapshot.recovered || self.lan.host_resume_room == Some(room.id) { LanHome::Recovered }
        else { LanHome::GuestReady }
    }

    fn lan_home_copy(&self, state: LanHome) -> (&'static str, String, Tone, art::Art) {
        use LanHome::*;
        let snapshot = &self.lan.snapshot;
        let port = snapshot.host_port.unwrap_or(snapshot.preferred_port);
        let (title, detail, tone, image) = match state {
            NeedsInvite => (tr!("需要邀请", "Invitation needed"), tr!("粘贴管理员给的 LAN 邀请", "Paste the LAN invitation from your administrator").into(), Tone::Neutral, art::Art::Idle),
            Offline => (tr!("联机未启用", "You're offline"), tr!("启用后，在游戏菜单选「局域网联机」", "Go online, then select LAN Multiplayer in the game menu").into(), Tone::Neutral, art::Art::Idle),
            HookPresent => (tr!("请先关闭游戏", "Close the game first"), tr!("这个游戏进程已被原版联机接入，请先退出游戏", "Original multiplayer attached to this game process. Exit the game first.").into(), Tone::Warn, art::Art::Error),
            Connecting => (tr!("正在连接服务器", "Connecting to server"), String::new(), Tone::Warn, art::Art::Connecting),
            WaitingHost => (tr!("等待房主", "Waiting for host"), tr!("开房的人先点「我来开房」，再在游戏中创建房间", "The host selects Host a room here, then creates the room in the game.").into(), Tone::Info, art::Art::Waiting),
            PreparingHost => (tr!("正在准备房主通道", "Preparing host forwarding"), tr!("正在释放本机客机监听", "Releasing the local guest listener").into(), Tone::Warn, art::Art::Connecting),
            HostNeedsGame => (tr!("在游戏里创建房间", "Create a room in the game"), trf!("局域网联机 → 端口 {port} → 创建房间", "LAN Multiplayer → Port {port} → Create Room"), Tone::Info, art::Art::Waiting),
            HostObserved => (tr!("检测到游戏占用端口", "Game is using the port"), trf!("检测到游戏占用端口 {port}。请在游戏中确认房间，队友按工具显示的地址加入。", "The game is using port {port}. Confirm the room in the game and ask teammates to join using the address shown in NetBurrow."), Tone::Info, art::Art::Connected),
            WaitingRoute => (tr!("等待转发通道", "Waiting for forwarding"), tr!("等待本地监听和房主映射就绪", "Waiting for the local listener and host mapping").into(), Tone::Info, art::Art::Waiting),
            GuestReady => (tr!("转发通道就绪", "Forwarding is ready"), tr!("房主在游戏中开房后，填下方 IP 和端口加入", "After the host opens the room in the game, join using the IP and port below.").into(), Tone::Accent, art::Art::Connected),
            Bidirectional => (tr!("已观察到双向数据", "Traffic observed in both directions"), tr!("是否加入成功以游戏画面为准", "Check the game to see whether you joined.").into(), Tone::Accent, art::Art::Connected),
            WaitingGuestPort => (tr!("等待游戏释放端口", "Waiting for the game to release the port"), tr!("先在游戏中关闭房间，再重新取得客机端口", "Close the room in the game, then reacquire the guest port.").into(), Tone::Warn, art::Art::Waiting),
            Recovering => (tr!("正在恢复连接", "Reconnecting"), recovery_text(snapshot), Tone::Warn, art::Art::Connecting),
            HostRecovering => (tr!("等待原房主恢复", "Waiting for the host to reconnect"), if snapshot.guest_listening { tr!("保留本地端口，等原房主恢复转发", "Your local port is retained while the host reconnects.").into() } else { String::new() }, Tone::Warn, art::Art::Waiting),
            Recovered => (tr!("通道已恢复", "Connection restored"), tr!("若游戏仍断线，使用「重连游戏」。提示原玩家仍在线时，稍后再试。", "If the game is still disconnected, select Reconnect Game. If the old player is still online, wait and try again.").into(), Tone::Accent, art::Art::Connected),
            Failed => (tr!("连接失败", "Connection failed"), self.lan_failure_detail(), Tone::Danger, art::Art::Error),
            Stopping => (tr!("正在断开", "Disconnecting"), tr!("正在释放联机端口和连接", "Releasing multiplayer ports and connections").into(), Tone::Neutral, art::Art::Connecting),
        };
        (title, detail, tone, image)
    }

    fn lan_failure_detail(&self) -> String {
        let snapshot = &self.lan.snapshot;
        match snapshot.error {
            Some(LanError::Network) if snapshot.recovery_remaining.is_some() => {
                tr!("自动恢复已暂停。点击「重新连接」继续尝试恢复原会话。", "Automatic recovery has paused. Select Reconnect to try to recover the original session.").into()
            }
            Some(LanError::Network) => {
                match self.lan.settings.server.as_ref().and_then(|server| server.address.rsplit_once(':')) {
                    Some((_, port)) => trf!("连不上服务器（UDP {port}），请检查网络或联系管理员", "Cannot reach the server on UDP port {port}. Check your network or contact the administrator."),
                    None => LanError::Network.message().into(),
                }
            }
            Some(error) => error.message().into(),
            None => tr!("连接已结束，请重新连接", "The connection ended. Reconnect to continue.").into(),
        }
    }

    pub(super) fn lan_status_card(&mut self, ui: &mut egui::Ui) {
        let state = self.lan_home();
        let (title, detail, tone, image) = self.lan_home_copy(state);
        let stopping = self.lan.stopping;
        let busy = self.lan_busy();
        let host = self.lan.snapshot.role == LanRole::Host;
        let editable = self.connection_editable();
        let can_edit_room = host && self.lan.snapshot.phase == LanPhase::Connected && !stopping;
        widgets::card(tone).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                art::show(ui, image, Vec2::new(92.0, 76.0), if tone == Tone::Neutral { pal().text } else { tone.fg() });
                ui.add_space(6.0);
                ui.vertical(|ui| {
                    ui.label(RichText::new(title).font(bold(19.0)));
                    if !detail.is_empty() {
                        ui.add(egui::Label::new(RichText::new(&detail).size(13.0).color(pal().muted)).wrap());
                    }
                });
            });
            if busy && !stopping && !matches!(state, LanHome::Connecting | LanHome::Failed) {
                self.lan_progress(ui);
            }
            if let Some(error) = &self.lan.config_error {
                widgets::banner(ui, Tone::Warn, error, false);
                ui.small(tr!("新导入的配置仅在本次运行使用", "Newly imported configuration is used for this run only."));
            }
            if let Some(notice) = self.lan.port_notice.clone() {
                if widgets::banner(ui, Tone::Info, &notice, true) {
                    self.lan.port_notice = None;
                }
            }
            if !host && matches!(state, LanHome::GuestReady | LanHome::Bidirectional | LanHome::Recovered) {
                if let Some(port) = self.lan.snapshot.guest_port {
                    ui.add_space(4.0);
                    ui.columns(2, |columns| {
                        copy_endpoint(&mut columns[0], "IP", "127.0.0.1");
                        copy_endpoint(&mut columns[1], tr!("端口", "Port"), &port.to_string());
                    });
                }
            }
            if can_edit_room && !self.lan.snapshot.room_has_bidirectional {
                let candidates = self.lan.snapshot.host_port_candidates.clone();
                for port in candidates {
                    ui.horizontal_wrapped(|ui| {
                        ui.small(trf!("检测到游戏占用 {port}，若这是开房端口，可改用此端口", "The game is using port {port}. Use it if this is your hosting port."));
                        if ui.add_enabled_ui(!self.lan_prompt_open(), |ui| lan_button(ui, widgets::Kind::Ghost, tr!("改用此端口", "Use this port"))).inner.clicked() {
                            self.lan.prompt = Some(LanPrompt::HostCommand(self.lan_command(LanAction::ChangeHostPort(port))));
                        }
                    });
                }
            }
            ui.add_space(6.0);
            self.lan_main_action(ui, state, editable);
            ui.horizontal_wrapped(|ui| {
                if matches!(state, LanHome::WaitingHost | LanHome::Failed) && busy
                    && lan_button(ui, widgets::Kind::Ghost, tr!("断开", "Disconnect")).clicked()
                {
                    self.stop();
                }
                if can_edit_room && ui.add_enabled_ui(!self.lan_prompt_open(), |ui| {
                    lan_button(ui, widgets::Kind::Ghost, tr!("取消开房", "Stop hosting"))
                }).inner.clicked() {
                    self.run_lan_action(LanAction::CloseRoom);
                }
                if can_edit_room && (self.lan.snapshot.game_port_observed || self.lan.snapshot.room_has_bidirectional)
                    && ui.add_enabled_ui(!self.lan_prompt_open(), |ui| lan_button(ui, widgets::Kind::Ghost, tr!("重开房间", "Reopen room"))).inner.clicked()
                {
                    self.lan.prompt = Some(LanPrompt::HostCommand(self.lan_command(LanAction::RestartRoom)));
                }
                if state == LanHome::WaitingGuestPort && lan_button(ui, widgets::Kind::Ghost, tr!("重新取得端口", "Reacquire port")).clicked() {
                    self.run_lan_action(LanAction::ReacquireGuestPort);
                }
                if state == LanHome::Failed && lan_button(ui, widgets::Kind::Ghost, tr!("查看日志", "View logs")).clicked() {
                    self.view.page = Page::Diagnostics;
                    self.view.diagnostic_tab = DiagnosticTab::Logs;
                }
            });
        });
    }

    fn lan_main_action(&mut self, ui: &mut egui::Ui, state: LanHome, editable: bool) {
        use LanHome::*;
        let busy = self.lan_busy();
        let paste = state == NeedsInvite || (state == Failed && matches!(self.lan.snapshot.error, Some(LanError::Certificate)));
        let (label, enabled, kind) = match state {
            _ if paste => (tr!("粘贴邀请", "Paste invitation"), editable, widgets::Kind::Primary),
            Offline | HookPresent | NeedsInvite => (tr!("启用联机", "Go online"), editable && state != HookPresent, widgets::Kind::Primary),
            Connecting => (tr!("取消", "Cancel"), true, widgets::Kind::Secondary),
            WaitingHost => (tr!("我来开房", "Host a room"), !self.lan_prompt_open(), widgets::Kind::Primary),
            Failed => (tr!("重新连接", "Reconnect"), busy || editable, widgets::Kind::Primary),
            Stopping => (tr!("正在断开", "Disconnecting"), false, widgets::Kind::Secondary),
            _ => (tr!("断开", "Disconnect"), true, widgets::Kind::Secondary),
        };
        if !ui.add_enabled_ui(enabled, |ui| widgets::button(ui, kind, Some(icons::Action::Power), label, Vec2::new(ui.available_width(), 46.0))).inner.clicked() {
            return;
        }
        match state {
            _ if paste => self.paste_lan_invite(),
            Offline => self.check_lan(true),
            WaitingHost => self.run_lan_action(LanAction::OpenRoom),
            Failed if busy => self.run_lan_action(LanAction::Reconnect),
            Failed => self.check_lan(true),
            _ => self.stop(),
        }
    }

    fn lan_progress(&self, ui: &mut egui::Ui) {
        let snapshot = &self.lan.snapshot;
        let host = matches!(snapshot.role, LanRole::Host | LanRole::PreparingHost);
        let connected = snapshot.phase == LanPhase::Connected;
        let ready = connected && if host { snapshot.game_port_observed } else { snapshot.route_ready && snapshot.guest_listening };
        ui.horizontal_wrapped(|ui| {
            progress_step(ui, connected, tr!("已连服务器", "Server connected"));
            progress_step(ui, ready, if host { tr!("检测到游戏占用端口", "Game port observed") } else { tr!("转发通道就绪", "Forwarding ready") });
            progress_step(ui, connected && bidirectional(snapshot), tr!("双向数据", "Two-way traffic"));
        }).response.on_hover_text(tr!("双向数据指最近 3 秒内同一路由的双向流量", "Two-way traffic is observed on the same route within the past three seconds."));
        let observation = snapshot.observation;
        let hint = if !connected {
            None
        } else if !host && !snapshot.route_ready && observation.sent {
            Some(tr!("收到本机数据，等待房主通道", "Local traffic received. Waiting for host forwarding."))
        } else if observation.unreachable {
            Some(tr!("房主本机目标端口不可达，请核对游戏端口", "The host's local target port is unreachable. Check the game's port."))
        } else if observation.sent && !observation.received {
            Some(tr!("未观察到房主游戏回包", "No reply observed from the host game."))
        } else {
            None
        };
        if let Some(hint) = hint { ui.small(hint); }
        if connected {
            if let Some(error @ (LanError::GuestPortUnavailable | LanError::RoomTaken | LanError::Stale | LanError::Capacity)) = &snapshot.error {
                ui.colored_label(Tone::Warn.fg(), error.message());
            }
        }
    }
}

fn recovery_text(snapshot: &LanSnapshot) -> String {
    let attempt = snapshot.recovery_attempt.clamp(1, 3);
    trf!("第 {attempt}/3 次尝试，恢复窗口最多 30 秒", "Attempt {attempt}/3 within a recovery window of up to 30 seconds")
}

fn progress_step(ui: &mut egui::Ui, passed: bool, label: &str) {
    ui.label(RichText::new(format!("{} {label}", if passed { "●" } else { "○" })).small().color(if passed { Tone::Accent.fg() } else { pal().muted }));
}

fn copy_endpoint(ui: &mut egui::Ui, label: &str, value: &str) {
    egui::Frame::new().fill(pal().field).corner_radius(pal().control_radius)
        .inner_margin(egui::Margin::symmetric(8, 4)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(label).small().color(pal().muted));
                ui.label(RichText::new(value).font(bold(17.0)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::icon_button(ui, icons::Action::Copy, tr!("复制", "Copy")).clicked() {
                        ui.ctx().copy_text(value.to_owned());
                    }
                });
            });
        });
}

impl NetBurrowApp {
    pub(super) fn lan_members_ui(&self, ui: &mut egui::Ui) {
        let snapshot = &self.lan.snapshot;
        let members = if self.lan_busy() && !self.lan.stopping && snapshot.error != Some(LanError::ResumeUnavailable) {
            snapshot.members.as_slice()
        } else {
            &[]
        };
        let count = members.len();
        let host = snapshot.room.filter(|_| !members.is_empty()).map(|room| room.host);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(tr!("同组成员", "Group members")).font(bold(18.0)));
            let detail = if let Some(host) = host {
                let guests = members.iter().filter(|member| member.id != host).count();
                trf!("{count}/4 · 客机席位 {guests}/3", "{count}/4 · Guest seats {guests}/3")
            } else {
                trf!("{count}/4 · 等待房主", "{count}/4 · Waiting for host")
            };
            ui.label(RichText::new(detail).size(13.0).color(pal().muted));
        });
        ui.add_space(6.0);
        widgets::card(Tone::Neutral).inner_margin(egui::Margin::symmetric(14, 8)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if members.is_empty() {
                ui.vertical_centered(|ui| {
                    art::show(ui, art::Art::EmptyMembers, Vec2::new(120.0, 76.0), pal().subtle);
                    ui.small(tr!("暂无成员", "No members"));
                    ui.small(tr!("把 LAN 邀请发给好友，即可同组联机", "Share the LAN invitation to play together."));
                });
            }
            for (index, member) in members.iter().enumerate() {
                if index != 0 { ui.separator(); }
                let is_self = snapshot.member == Some(member.id);
                let recovering = member.recovering || (is_self && snapshot.phase != LanPhase::Connected);
                let stale = snapshot.phase != LanPhase::Connected;
                lan_member_row(ui, member, host == Some(member.id), is_self, recovering, stale);
            }
        });
    }

    pub(super) fn lan_preferences_ui(&mut self, ui: &mut egui::Ui) {
        widgets::section(ui, tr!("LAN 扩展", "LAN extension"), |ui| {
            let server = self.lan.settings.server.as_ref().map_or(tr!("未导入", "Not imported"), LanServerConfig::host).to_owned();
            let removable = self.lan.settings.server.is_some() && self.connection_editable();
            lan_profile_row(ui, tr!("服务器", "Server"), &server, |ui| {
                if ui.add_enabled_ui(removable, |ui| lan_button(ui, widgets::Kind::Ghost, tr!("移除", "Remove"))).inner.clicked() {
                    let mut next = self.lan.settings.clone();
                    next.server = None;
                    if self.save_lan_draft(next) {
                        self.lan.check = None;
                        self.lan.failed = false;
                        self.notice = Some(tr!("已移除 LAN 服务器配置", "LAN server configuration removed").into());
                    }
                }
            });
            if self.lan_busy() {
                ui.small(tr!("断开后可移除服务器配置", "Disconnect to remove the server configuration."));
            }
            ui.hyperlink_to(tr!("Isaac LAN v0.7.0 安装与使用说明", "Isaac LAN v0.7.0 installation and usage"), EXTENSION_GUIDE);
        });
    }

    pub(super) fn lan_diagnostics_ui(&mut self, ui: &mut egui::Ui) {
        widgets::section(ui, tr!("连接检查", "Connection checks"), |ui| {
            let (status, detail, tone, _) = self.lan_home_copy(self.lan_home());
            ui.horizontal(|ui| {
                widgets::status_chip(ui, status, tone);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled_ui(self.connection_editable(), |ui| {
                        lan_button(ui, widgets::Kind::Secondary, tr!("重新检查", "Run check"))
                    }).inner.clicked() {
                        self.check_lan(false);
                    }
                });
            });
            if !detail.is_empty() { ui.small(detail); }
            ui.add_space(8.0);
            let config = self.lan.settings.server.as_ref();
            widgets::check_row(ui,
                if config.is_some() { widgets::Check::Pass } else { widgets::Check::Info },
                tr!("服务器配置", "Server configuration"),
                config.map_or(tr!("尚未导入", "Not imported"), LanServerConfig::host),
            );
            let snapshot = &self.lan.snapshot;
            let active = self.lan_busy() && !self.lan.stopping;
            let listening = active && snapshot.guest_listening;
            let port = match snapshot.guest_port.filter(|_| listening) {
                Some(port) => trf!("正在监听 127.0.0.1 的 {port} 端口", "Listening on 127.0.0.1 at port {port}"),
                None if !active => {
                    let preferred = self.lan.settings.preferred_port;
                    trf!("启用时尝试绑定首选端口 {preferred}", "Will try to bind preferred port {preferred} when enabling")
                }
                None => tr!("未监听", "Not listening").into(),
            };
            widgets::check_row(ui, if listening { widgets::Check::Pass } else { widgets::Check::Info }, tr!("本地代理监听", "Local proxy listener"), &port);
            let game_port = if active { snapshot.host_port } else { None };
            let observed = game_port.is_some() && snapshot.game_port_observed;
            let game_port_detail = if let Some(port) = game_port {
                if observed { trf!("检测到游戏占用 {port}", "Observed the game using port {port}") }
                else { trf!("尚未观察到游戏占用 {port}", "No game use observed on port {port}") }
            } else { tr!("当前没有房主目标端口", "No local host target port").into() };
            widgets::check_row(ui, if observed { widgets::Check::Pass } else { widgets::Check::Info }, tr!("游戏端口占用观察", "Game port observation"), &game_port_detail);
            let two_way = active && snapshot.phase == LanPhase::Connected && bidirectional(snapshot);
            widgets::check_row(ui, if two_way { widgets::Check::Pass } else { widgets::Check::Info },
                tr!("游戏数据", "Game traffic"),
                if two_way { tr!("最近 3 秒观察到双向数据", "Two-way traffic observed within the past three seconds") }
                else { tr!("未观察到双向数据", "No two-way traffic observed") },
            );
            if let Some(report) = &self.lan.check {
                for check in report.checks.iter().filter(|check| check.level == CheckLevel::Failed) {
                    widgets::check_row(ui, widgets::Check::Fail, check.name, &check.detail);
                }
            }
        });
        widgets::section(ui, tr!("连接统计", "Statistics"), |ui| {
            let snapshot = &self.lan.snapshot;
            if snapshot.session == 0 {
                ui.small(tr!("暂无 LAN 运行记录", "No LAN session recorded"));
                return;
            }
            if !self.lan_busy() || self.lan.stopping {
                ui.small(tr!("以下为上次运行记录", "Statistics from the last session"));
            }
            let stats = &snapshot.stats;
            let rtt = snapshot.rtt_ms.filter(|_| snapshot.phase == LanPhase::Connected).map_or_else(|| "—".into(), |ms| format!("{ms} ms"));
            ui.horizontal_wrapped(|ui| {
                ui.label(tr!("到服务器延迟", "Server latency"));
                ui.label(rtt).on_hover_text(lan_rtt_help());
            });
            let recovery = match snapshot.phase {
                LanPhase::Recovering => recovery_text(snapshot),
                LanPhase::Failed if snapshot.error == Some(LanError::ResumeUnavailable) => tr!("原会话已失效", "Previous session expired").into(),
                LanPhase::Failed if snapshot.recovery_remaining.is_some() => tr!("等待手动恢复", "Waiting for manual recovery").into(),
                _ if snapshot.recovered => tr!("通道已恢复", "Connection restored").into(),
                _ => tr!("未在恢复", "No recovery in progress").into(),
            };
            ui.small(recovery);
            widgets::metrics(ui, &[
                (art::Item::Coin, tr!("转发发送 · 接收", "Forwarded sent · received"), trf!("{} · {} 包", "{} · {} packets", stats.sent, stats.received)),
                (art::Item::Key, tr!("恢复成功 · 尝试", "Recoveries · attempts"), format!("{} · {}", stats.recoveries, stats.recovery_attempts)),
                (art::Item::Bomb, tr!("丢弃 · 超限", "Dropped · oversized"), stats.dropped_oversize.to_string()),
                (art::Item::SoulHeart, tr!("丢弃 · 拥塞", "Dropped · congestion"), stats.dropped_congestion.to_string()),
                (art::Item::EmptyHeart, tr!("丢弃 · 过期", "Dropped · stale"), stats.dropped_stale.to_string()),
                (art::Item::HalfHeart, tr!("丢弃 · 通道未就绪", "Dropped · route unavailable"), stats.dropped_unready.to_string()),
            ]);
        });
    }
}

fn lan_member_row(ui: &mut egui::Ui, member: &Member, host: bool, is_self: bool, recovering: bool, stale: bool) {
    ui.horizontal(|ui| {
        ui.set_min_height(40.0);
        let name = if member.name.trim().is_empty() { trf!("成员 {}", "Member {}", member.id) } else { member.name.clone() };
        widgets::avatar(ui, &name, member.id);
        ui.vertical(|ui| {
            ui.set_width((ui.available_width() * 0.47).max(95.0));
            ui.add(egui::Label::new(RichText::new(&name).font(bold(14.0))).truncate()).on_hover_text(name);
            match (host, is_self) {
                (true, true) => { ui.small(tr!("房主 · 本机", "Host · You")); }
                (true, false) => { ui.small(tr!("房主", "Host")); }
                (false, true) => { ui.small(tr!("本机", "You")); }
                (false, false) => {}
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let rtt = member.rtt_ms.filter(|_| !recovering && !stale).map_or_else(|| "—".into(), |ms| format!("{ms} ms"));
            ui.label(RichText::new(rtt).size(12.0).color(pal().muted)).on_hover_text(lan_rtt_help());
            let (label, tone) = if recovering {
                (tr!("恢复中", "Reconnecting"), Tone::Warn)
            } else {
                lan_observation_label(if stale { Observation::default() } else { member.observation })
            };
            ui.add(egui::Label::new(RichText::new(label).small().color(if tone == Tone::Neutral { pal().muted } else { tone.fg() })).truncate()).on_hover_text(label);
        });
    });
}

fn lan_observation_label(observation: Observation) -> (&'static str, Tone) {
    if observation.unreachable {
        (tr!("端口不可达", "Port unreachable"), Tone::Warn)
    } else if observation.sent && observation.received {
        (tr!("双向数据", "Two-way traffic"), Tone::Accent)
    } else if observation.sent {
        (tr!("未观察到回包", "No reply observed"), Tone::Warn)
    } else {
        (tr!("未观察到数据", "No traffic observed"), Tone::Neutral)
    }
}

fn lan_rtt_help() -> &'static str {
    tr!("到服务器的往返延迟，不代表玩家间延迟", "Round-trip time to the server. It does not measure latency between players.")
}
