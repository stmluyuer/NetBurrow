use super::*;
use netburrow_core::{CheckLevel, PreflightReport, text as tr, text_format as trf};
use netburrow_core::lan::{LanAction, LanClient, LanCommand, LanError, LanPhase, LanRole, LanSnapshot, LanStartRequest, RoomState};
use netburrow_core::lan_settings::{ConnectionMode, LanInvite, LanServerConfig, LanSettings, load_lan_settings, save_lan_settings};

// 暂时收起独立扩展，不影响原版的「仅局域网」。恢复入口时沿用原来的设置。
pub(super) const SHOW_LAN_EXTENSION: bool = false;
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
}

struct LanImport {
    server: LanServerConfig,
    group: Option<String>,
}

enum LanPrompt {
    #[cfg(target_os = "macos")]
    ImportSettings(LanSettings),
    Invite { input: String, error: Option<String> },
    Certificate { import: LanImport, old: String, new: String },
    Authorization { input: String, error: Option<String> },
    Port { input: String, invalid: bool },
    HostCommand(LanCommand),
}

impl LanUi {
    #[cfg(windows)]
    pub(super) fn temporary_settings(&self) -> bool { self.config_error.is_some() }

    pub(super) fn load(preview: bool) -> Self {
        let stored = if SHOW_LAN_EXTENSION && !preview {
            load_lan_settings()
        } else {
            Ok(LanSettings::default())
        };
        let (mut settings, config_error) = match stored {
            Ok(settings) => (settings, None),
            Err(error) => (LanSettings::default(), Some(error)),
        };
        if preview && std::env::args().any(|arg| arg == "--preview-page=lan") {
            settings.mode = ConnectionMode::Lan;
        }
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
        }
    }
}

impl NetBurrowApp {
    pub(super) fn lan_selected(&self) -> bool {
        SHOW_LAN_EXTENSION && self.lan.settings.mode == ConnectionMode::Lan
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
        snapshot.historical = snapshot.session != 0;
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
        true
    }

    #[cfg(target_os = "macos")]
    pub(super) fn offer_lan_settings_import(&mut self, mut incoming: LanSettings) {
        if !self.connection_editable() || self.smoke_test.is_some() {
            self.notice = Some(tr!("请先断开，再导入 LAN 设置", "Disconnect before importing LAN settings.").into());
            return;
        }
        incoming.mode = ConnectionMode::Lan;
        self.lan.prompt = Some(LanPrompt::ImportSettings(incoming));
    }

    #[cfg(target_os = "macos")]
    fn confirm_lan_settings(&mut self, ui: &mut egui::Ui, incoming: LanSettings) {
        let Some(server) = &incoming.server else { return; };
        ui.label(RichText::new(tr!("使用这份 LAN 设置？", "Use these LAN settings?")).font(bold(15.0)));
        ui.label(trf!("服务器 {} · 游戏端口 {}", "Server {} · Game port {}", server.address, incoming.preferred_port));
        if let Some((old, new)) = self.lan.settings.server.as_ref().and_then(|previous| previous.certificate_change(server)) {
            ui.colored_label(Tone::Warn.fg(), trf!("证书已变化：{old} → {new}。请先和管理员核对。", "The certificate changed: {old} → {new}. Check with the administrator first."));
        }
        if incoming.group.trim().is_empty() {
            ui.small(tr!("此配置不含授权码，导入后需要另行填写。", "This file has no access code. Enter one after importing."));
        }
        let repair = self.lan.config_error.is_some();
        if repair {
            ui.label(tr!("先备份损坏文件，再保存这份 LAN 设置。", "The damaged file will be backed up before saving these LAN settings."));
        } else {
            ui.label(tr!("替换本机 LAN 设置及房主授权，不更改原版联机或来源文件。", "Replace local LAN settings and host access. Original multiplayer and the source file are unchanged."));
        }
        let (apply, cancel) = prompt_buttons(ui, if repair { tr!("备份并保存", "Back up and save") } else { tr!("导入", "Import") });
        if !apply {
            if !cancel {
                self.lan.prompt = Some(LanPrompt::ImportSettings(incoming));
            }
            return;
        }
        if !self.connection_editable() { return; }
        let result = if repair {
            netburrow_core::lan_settings::repair_lan_settings(&incoming)
        } else {
            save_lan_settings(&incoming)
        };
        if let Err(error) = result {
            self.notice = Some(error);
            return;
        }
        self.lan.settings = incoming;
        self.lan.config_error = None;
        self.lan.check = None;
        self.lan.failed = false;
        self.lan.steam_hook_present = Client::steam_hooked_game_running();
        self.view.history_open = false;
        self.notice = Some(tr!("LAN 设置已保存", "LAN settings saved").into());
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
                // 停止后保留最后一份有效观察，不把它当成新房间或当前游戏的状态。
                self.lan.snapshot = client.snapshot();
                self.lan.snapshot.historical = true;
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
        self.lan.snapshot.historical = true;
        self.lan.stopping = false;
        self.lan.failed = false;
        self.notifications.reset_lan();
        self.notice = Some(tr!("已停止公网转发", "Public forwarding stopped").into());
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
            let enabled = background && self.settings.notifications_enabled && self.smoke_test.is_none();
            if let Some(notification) = self.notifications.update_lan(&snapshot, false, enabled, Instant::now()) {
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
                self.lan.snapshot.historical = true;
                self.notifications.reset_lan();
            }
        }
    }

    fn lan_request(&self) -> Result<LanStartRequest, String> {
        let settings = &self.lan.settings;
        let server = settings.server.clone().filter(|_| !settings.group.trim().is_empty())
            .ok_or_else(|| tr!("请先导入房主授权", "Import host access first").to_owned())?;
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(hint) = netburrow_core::p2p_settings::profile_code(&settings.display_name)
            .or_else(|| netburrow_core::p2p_settings::profile_code(&server.address))
        {
            return Err(hint.into());
        }
        LanStartRequest::new_direct(server, &settings.group, &settings.display_name, settings.preferred_port)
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
            self.notice = Some(if passed {
                tr!("本机检查通过。开启转发时才会确认服务器身份、授权和公网入口。", "Local checks passed. Server identity, access and the public endpoint are checked when you start forwarding.")
            } else {
                tr!("检查未通过，请查看结果", "Check failed. Review the results.")
            }.into());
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
        if !SHOW_LAN_EXTENSION {
            self.notice = Some(tr!("房主授权不能用作联机组码。", "Host access cannot be used as a group code.").into());
            return true;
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
            #[cfg(any(windows, target_os = "macos"))]
            if let Some(hint) = wrong_host_invite(&text) {
                self.lan.prompt = Some(LanPrompt::Invite { input: String::new(), error: Some(hint.into()) });
                return;
            }
        }
        self.lan.prompt = Some(LanPrompt::Invite { input: String::new(), error: None });
    }

    fn offer_lan_import(&mut self, import: LanImport) {
        #[cfg(target_os = "macos")]
        if self.lan.settings.server.is_some()
            && (self.lan.settings.server.as_ref() != Some(&import.server)
                || import.group.as_ref().is_some_and(|group| *group != self.lan.settings.group))
        {
            // 覆盖已有 LAN 联机组前先确认；切换服务器时不能沿用前一台的授权。
            self.offer_lan_settings_import(LanSettings {
                server: Some(import.server),
                group: import.group.unwrap_or_default(),
                ..self.lan.settings.clone()
            });
            return;
        }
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
        #[cfg(target_os = "macos")]
        if next.server.as_ref() != Some(&import.server) && import.group.is_none() {
            // 单独导入另一台服务器的公开配置时，不把旧服务器的组码发给它。
            next.group.clear();
        }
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

    fn lan_game_port_ui(&mut self, ui: &mut egui::Ui) {
        let editable = self.connection_editable();
        let preferred = self.lan.settings.preferred_port;
        let port = if self.lan_busy() {
            self.lan.snapshot.host_port.unwrap_or(preferred)
        } else {
            preferred
        };
        lan_profile_row(ui, tr!("游戏端口", "Game port"), &port.to_string(), |ui| {
            if ui.add_enabled_ui(editable, |ui| lan_button(ui, widgets::Kind::Ghost, tr!("编辑", "Edit"))).inner.clicked() {
                self.lan.prompt = Some(LanPrompt::Port { input: preferred.to_string(), invalid: false });
            }
        });
    }
}

pub(super) fn pasted_invite(ui: &egui::Ui, response: &egui::Response) -> Option<String> {
    if !response.has_focus() && !response.lost_focus() {
        return None;
    }
    ui.input(|input| input.events.iter().find_map(|event| match event {
        egui::Event::Paste(text) if text.trim().starts_with("nbl1:")
            || (cfg!(any(windows, target_os = "macos")) && (text.trim().starts_with("nbp") || text.trim().starts_with("nbt"))) => Some(text.clone()),
        _ => None,
    }))
}

#[cfg(any(windows, target_os = "macos"))]
fn wrong_host_invite(text: &str) -> Option<&'static str> {
    if text.trim().starts_with("nbl1:") { return None; }
    if text.trim().starts_with("NB1-") {
        return Some(tr!("这是单独的组码。原版请选择「在线组队」；LAN 房主请向管理员索取 nbl1: 授权邀请。", "This is a standalone group code. Choose Online for Original, or get an nbl1: host invitation from the LAN administrator."));
    }
    netburrow_core::p2p_settings::misplaced(text)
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
                #[cfg(target_os = "macos")]
                LanPrompt::ImportSettings(incoming) => self.confirm_lan_settings(ui, incoming),
                LanPrompt::Invite { mut input, mut error } => {
                    ui.label(RichText::new(tr!("粘贴管理员提供的房主授权", "Paste host access from your administrator")).font(bold(15.0)));
                    if ui.add(egui::TextEdit::singleline(&mut input).password(true).hint_text("nbl1:…").desired_width(ui.available_width())).changed() {
                        error = None;
                    }
                    if let Some(error) = &error { ui.colored_label(Tone::Danger.fg(), error); }
                    let (apply, cancel) = prompt_buttons(ui, tr!("导入", "Import"));
                    if apply {
                        #[cfg(any(windows, target_os = "macos"))]
                        if let Some(hint) = wrong_host_invite(&input) {
                            self.lan.prompt = Some(LanPrompt::Invite { input: String::new(), error: Some(hint.into()) });
                            return;
                        }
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
                LanPrompt::Authorization { mut input, mut error } => {
                    ui.label(RichText::new(tr!("房主授权码", "Host access code")).font(bold(15.0)));
                    if ui.add(egui::TextEdit::singleline(&mut input)
                        .password(true).char_limit(128).hint_text("NB1-…")
                        .desired_width(ui.available_width())).changed()
                    {
                        error = None;
                    }
                    if let Some(error) = &error { ui.colored_label(Tone::Danger.fg(), error); }
                    let (apply, cancel) = prompt_buttons(ui, tr!("保存", "Save"));
                    if apply {
                        let settings = &self.lan.settings;
                        let Some(server) = settings.server.clone() else { return; };
                        match LanStartRequest::new_direct(server, &input, &settings.display_name, settings.preferred_port) {
                            Ok(_) => {
                                self.set_lan_group(input.trim().to_owned());
                                return;
                            }
                            Err(_) => {
                                let hint = tr!("授权码无效，请核对管理员提供的完整授权码", "Invalid access code. Check the full code from your administrator.");
                                #[cfg(any(windows, target_os = "macos"))]
                                let hint = netburrow_core::p2p_settings::misplaced(&input).unwrap_or(hint);
                                error = Some(hint.into());
                            }
                        }
                    }
                    if !cancel {
                        self.lan.prompt = Some(LanPrompt::Authorization { input, error });
                    }
                }
                LanPrompt::Port { mut input, mut invalid } => {
                    ui.label(RichText::new(tr!("游戏端口", "Game port")).font(bold(15.0)));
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
                            ui.label(tr!("确认这是游戏开房使用的端口。转发更新后，请朋友按当前公网地址重新加入。", "Confirm this is the game's hosting port. When forwarding updates, ask friends to rejoin using the current public address."));
                        }
                        LanAction::RestartRoom => {
                            ui.label(RichText::new(tr!("重开房间", "Reopen room")).font(bold(15.0)));
                            ui.label(tr!("确认已在游戏中关闭旧房间并重新开房。转发更新后，请朋友按当前公网地址重新加入。", "Confirm you closed the old room and opened a new one in the game. When forwarding updates, ask friends to rejoin using the current public address."));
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
    NeedsAccess,
    Offline,
    HookPresent,
    Connecting,
    Opening,
    Ready,
    Recovering,
    Failed,
    Stopping,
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
            } else if self.lan.settings.server.is_none() || self.lan.settings.group.trim().is_empty() {
                LanHome::NeedsAccess
            } else {
                LanHome::Offline
            };
        }
        match snapshot.phase {
            LanPhase::Failed => LanHome::Failed,
            LanPhase::Connecting | LanPhase::Stopped => LanHome::Connecting,
            LanPhase::Recovering => LanHome::Recovering,
            LanPhase::Stopping => LanHome::Stopping,
            LanPhase::Connected if snapshot.public_endpoint.is_some() => LanHome::Ready,
            LanPhase::Connected if snapshot.error.is_some() => LanHome::Failed,
            LanPhase::Connected => LanHome::Opening,
        }
    }

    fn lan_home_copy(&self, state: LanHome) -> (&'static str, String, Tone, art::Art) {
        use LanHome::*;
        let snapshot = &self.lan.snapshot;
        match state {
            NeedsAccess => (tr!("需要房主授权", "Host access required"), tr!("首次使用时，导入管理员提供的房主授权。", "Import host access from your administrator before hosting.").into(), Tone::Neutral, art::Art::Idle),
            Offline => (tr!("公网转发未开启", "Public forwarding is off"), tr!("在游戏的「局域网联机」菜单开房。开启转发后可分享公网地址。", "Host a room from the game's LAN Multiplayer menu. Turn on forwarding to get a public address to share.").into(), Tone::Neutral, art::Art::Idle),
            HookPresent => (tr!("请先关闭游戏", "Close the game first"), netburrow_core::steam_hook_lan_error().into(), Tone::Warn, art::Art::Error),
            Connecting => (tr!("正在连接服务器", "Connecting to server"), String::new(), Tone::Warn, art::Art::Connecting),
            Opening => (tr!("正在申请公网端口", "Requesting a public port"), String::new(), Tone::Info, art::Art::Waiting),
            Ready => {
                let port = snapshot.host_port.unwrap_or(snapshot.preferred_port);
                let detail = trf!("请在游戏的「局域网联机」菜单确认已用端口 {port} 开房。", "Check LAN Multiplayer in the game to confirm you opened a room on port {port}.");
                #[cfg(target_os = "macos")]
                let detail = if snapshot.game_port_observed {
                    trf!("检测到游戏占用端口 {port}，请在游戏内确认已开房。", "Game bound to port {port}. Confirm your room is open in the game.")
                } else if snapshot.compatibility_port_observed {
                    trf!("兼容环境占用了端口 {port}。请在游戏内确认开房端口。", "The compatibility environment is using port {port}. Check the room port in the game.")
                } else {
                    detail
                };
                (
                    tr!("公网转发已开启", "Public forwarding is on"),
                    detail,
                    Tone::Accent,
                    art::Art::Connected,
                )
            }
            Recovering => (tr!("正在恢复公网转发", "Restoring public forwarding"), recovery_text(snapshot), Tone::Warn, art::Art::Connecting),
            Failed => (tr!("公网转发失败", "Public forwarding failed"), self.lan_failure_detail(), Tone::Danger, art::Art::Error),
            Stopping => (tr!("正在停止转发", "Stopping forwarding"), String::new(), Tone::Neutral, art::Art::Connecting),
        }
    }

    fn lan_failure_detail(&self) -> String {
        let snapshot = &self.lan.snapshot;
        match snapshot.error {
            Some(LanError::Network) if snapshot.recovery_remaining.is_some() => {
                tr!("自动恢复已暂停。点击「继续恢复」可尝试恢复原转发。", "Automatic recovery has paused. Select Resume forwarding to try to restore it.").into()
            }
            Some(LanError::Network) => {
                match self.lan.settings.server.as_ref().and_then(|server| server.address.rsplit_once(':')) {
                    Some((_, port)) => trf!("连不上服务器（UDP {port}），请检查网络或联系管理员", "Cannot reach the server on UDP port {port}. Check your network or contact the administrator."),
                    None => LanError::Network.message().into(),
                }
            }
            Some(LanError::Certificate) => tr!("无法确认服务器身份，请向管理员索取新的房主授权", "Cannot verify the server identity. Ask your administrator for new host access.").into(),
            Some(LanError::Unauthorized) => tr!("服务器拒绝了房主授权。请核对服务器和授权码，或向管理员索取新的房主授权。", "The server denied host access. Check the server and access code, or ask the administrator for new host access.").into(),
            Some(LanError::ResumeUnavailable) => tr!("原转发已失效，请重新开启转发", "The previous session expired. Start forwarding again.").into(),
            Some(error) => error.message().into(),
            None => tr!("连接已结束，请重新开启转发", "The connection ended. Start forwarding again.").into(),
        }
    }

    pub(super) fn lan_status_card(&mut self, ui: &mut egui::Ui) {
        let state = self.lan_home();
        let (title, detail, tone, image) = self.lan_home_copy(state);
        let can_edit_room = state == LanHome::Ready && self.lan.snapshot.role == LanRole::Host;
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
            if let Some(error) = &self.lan.config_error {
                widgets::banner(ui, Tone::Warn, error, false);
                ui.small(tr!("新导入的配置仅在本次运行使用", "Newly imported configuration is used for this run only."));
                #[cfg(target_os = "macos")]
                if self.lan.settings.server.is_some() && self.connection_editable()
                    && lan_button(ui, widgets::Kind::Secondary, tr!("备份原文件并保存", "Back up original and save")).clicked()
                {
                    self.offer_lan_settings_import(self.lan.settings.clone());
                }
            }
            if state == LanHome::Ready {
                if let Some(endpoint) = self.lan.snapshot.public_endpoint {
                    ui.columns(2, |columns| {
                        copy_endpoint(&mut columns[0], tr!("公网 IP", "Public IP"), &endpoint.ip().to_string());
                        copy_endpoint(&mut columns[1], tr!("公网端口", "Public port"), &endpoint.port().to_string());
                    });
                    ui.small(tr!("把公网 IP 和端口发给朋友，朋友在游戏里加入，无需运行 NetBurrow。", "Send the public IP and port to your friends. They can join in the game without running NetBurrow."));
                }
                let summary = self.lan.snapshot.source_summary();
                ui.horizontal_wrapped(|ui| {
                    ui.small(&summary[0]);
                    if lan_button(ui, widgets::Kind::Ghost, tr!("按来源查看", "View sources")).clicked() {
                        self.view.page = Page::Diagnostics;
                        self.view.diagnostic_tab = DiagnosticTab::Checks;
                    }
                });
                if self.lan.snapshot.observation.unreachable {
                    ui.colored_label(Tone::Warn.fg(), tr!("本机游戏端口曾不可达，请核对开房端口。", "The local game port was unreachable. Check the hosting port."));
                } else if self.lan.snapshot.observation.sent && !self.lan.snapshot.observation.received {
                    ui.small(tr!("已向本机转发，最近 3 秒未见同一路径的双向数据。", "Forwarded to the local game, but no source showed two-way traffic in the last 3 seconds."));
                }
                if let Some(error) = self.lan.snapshot.error {
                    ui.colored_label(Tone::Warn.fg(), error.message());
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
            self.lan_game_port_ui(ui);
            ui.add_space(6.0);
            self.lan_main_action(ui, state);
            ui.horizontal_wrapped(|ui| {
                if can_edit_room && (self.lan.snapshot.game_port_observed || self.lan.snapshot.compatibility_port_observed || self.lan.snapshot.room_has_bidirectional)
                    && ui.add_enabled_ui(!self.lan_prompt_open(), |ui| lan_button(ui, widgets::Kind::Ghost, tr!("重开房间", "Reopen room"))).inner.clicked()
                {
                    self.lan.prompt = Some(LanPrompt::HostCommand(self.lan_command(LanAction::RestartRoom)));
                }
                if state == LanHome::Failed {
                    if self.lan_busy() && self.lan.snapshot.phase == LanPhase::Failed
                        && self.lan.snapshot.recovery_remaining.is_some()
                        && lan_button(ui, widgets::Kind::Ghost, tr!("继续恢复", "Resume forwarding")).clicked()
                    {
                        self.run_lan_action(LanAction::Reconnect);
                    }
                    if self.lan_busy() && self.lan.snapshot.phase == LanPhase::Connected
                        && self.lan.snapshot.room.is_none()
                        && matches!(self.lan.snapshot.error, Some(LanError::PublicBusy | LanError::PublicUnavailable))
                        && lan_button(ui, widgets::Kind::Ghost, tr!("重新申请公网端口", "Request a public port again")).clicked()
                    {
                        self.run_lan_action(LanAction::OpenRoom);
                    }
                    if lan_button(ui, widgets::Kind::Ghost, tr!("查看日志", "View logs")).clicked() {
                        self.view.page = Page::Diagnostics;
                        self.view.diagnostic_tab = DiagnosticTab::Logs;
                    }
                }
            });
        });
    }

    fn lan_main_action(&mut self, ui: &mut egui::Ui, state: LanHome) {
        let busy = self.lan_busy();
        let import = state == LanHome::NeedsAccess || (state == LanHome::Failed
            && matches!(self.lan.snapshot.error, Some(LanError::Certificate | LanError::Unauthorized)));
        let (label, enabled, kind) = if state == LanHome::Stopping {
            (tr!("正在停止", "Stopping"), false, widgets::Kind::Secondary)
        } else if busy {
            (tr!("停止转发", "Stop forwarding"), !self.lan_prompt_open(), widgets::Kind::Secondary)
        } else if import {
            (tr!("导入房主授权", "Import host access"), self.connection_editable(), widgets::Kind::Primary)
        } else {
            (tr!("开启转发", "Start forwarding"), self.connection_editable() && state != LanHome::HookPresent, widgets::Kind::Primary)
        };
        if !ui.add_enabled_ui(enabled, |ui| widgets::button(ui, kind, Some(icons::Action::Power), label, Vec2::new(ui.available_width(), 46.0))).inner.clicked() {
            return;
        }
        if busy {
            self.stop_lan();
        } else if import {
            self.paste_lan_invite();
        } else {
            self.check_lan(true);
        }
    }
}

fn recovery_text(snapshot: &LanSnapshot) -> String {
    let attempt = snapshot.recovery_attempt.clamp(1, 3);
    trf!("第 {attempt}/3 次尝试，恢复窗口最多 30 秒", "Attempt {attempt}/3 within a recovery window of up to 30 seconds")
}

fn copy_endpoint(ui: &mut egui::Ui, label: &str, value: &str) {
    egui::Frame::new().fill(pal().field).corner_radius(pal().control_radius)
        .inner_margin(egui::Margin::symmetric(8, 4)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if widgets::icon_button(ui, icons::Action::Copy, tr!("复制", "Copy")).clicked() {
                    ui.ctx().copy_text(value.to_owned());
                }
                ui.vertical(|ui| {
                    ui.label(RichText::new(label).small().color(pal().muted));
                    ui.add(egui::Label::new(RichText::new(value).font(bold(17.0))).truncate()).on_hover_text(value);
                });
            });
        });
}

impl NetBurrowApp {
    pub(super) fn lan_preferences_ui(&mut self, ui: &mut egui::Ui) {
        widgets::section(ui, tr!("LAN 扩展", "LAN extension"), |ui| {
            let configured = self.lan.settings.server.is_some();
            let editable = self.connection_editable();
            let server = self.lan.settings.server.as_ref().map_or(tr!("未导入", "Not imported"), LanServerConfig::host).to_owned();
            lan_profile_row(ui, tr!("服务器", "Server"), &server, |ui| {
                if ui.add_enabled_ui(configured && editable, |ui| lan_button(ui, widgets::Kind::Ghost, tr!("移除", "Remove"))).inner.clicked() {
                    let mut next = self.lan.settings.clone();
                    next.server = None;
                    #[cfg(target_os = "macos")]
                    next.group.clear();
                    if self.save_lan_draft(next) {
                        self.lan.check = None;
                        self.lan.failed = false;
                        self.notice = Some(tr!("已移除 LAN 服务器配置", "LAN server configuration removed").into());
                    }
                }
            });
            let access = if configured && !self.lan.settings.group.trim().is_empty() {
                tr!("已设置", "Configured")
            } else {
                tr!("未设置", "Not configured")
            };
            lan_profile_row(ui, tr!("房主授权", "Host access"), access, |ui| {
                if ui.add_enabled_ui(configured && editable, |ui| lan_button(ui, widgets::Kind::Ghost, tr!("编辑授权码", "Edit access code"))).inner.clicked() {
                    self.lan.prompt = Some(LanPrompt::Authorization { input: self.lan.settings.group.clone(), error: None });
                }
            });
            ui.add_enabled_ui(editable, |ui| ui.horizontal_wrapped(|ui| {
                if lan_button(ui, widgets::Kind::Secondary, tr!("导入房主授权", "Import host access")).clicked() {
                    self.paste_lan_invite();
                }
                if lan_button(ui, widgets::Kind::Ghost, tr!("导入服务器文件", "Import server file")).clicked() {
                    self.import_lan_config_file();
                }
            }));
            if self.lan_busy() {
                ui.small(tr!("停止转发后可修改服务器配置", "Stop forwarding to change the server configuration."));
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
            if snapshot.direct || !active {
                let public_ready = active && snapshot.phase == LanPhase::Connected && snapshot.public_endpoint.is_some();
                widgets::check_row(ui, if public_ready { widgets::Check::Pass } else { widgets::Check::Info },
                    tr!("公网入口", "Public endpoint"),
                    if public_ready { tr!("已就绪", "Ready") } else { tr!("未就绪", "Not ready") },
                );
            }
            let game_port = if active { snapshot.host_port } else { None };
            let observed = game_port.is_some() && snapshot.game_port_observed;
            let game_port_detail = if let Some(port) = game_port {
                if observed { trf!("检测到游戏占用 {port}", "Observed the game using port {port}") }
                else if snapshot.compatibility_port_observed { trf!("检测到兼容环境占用 {port}，不确定是否为游戏。", "Port {port} is in use by the compatibility environment. Game ownership is unknown.") }
                else { trf!("尚未观察到游戏占用 {port}", "No game use observed on port {port}") }
            } else { tr!("当前没有房主目标端口", "No local host target port").into() };
            widgets::check_row(ui, if observed { widgets::Check::Pass } else { widgets::Check::Info }, tr!("游戏端口占用观察", "Game port observation"), &game_port_detail);
            if let Some(report) = &self.lan.check {
                for check in report.checks.iter().filter(|check| check.level == CheckLevel::Failed) {
                    widgets::check_row(ui, widgets::Check::Fail, check.name, &check.detail);
                }
            }
        });
        if self.lan.snapshot.session != 0 {
            widgets::section(ui, tr!("游戏数据", "Game traffic"), |ui| {
                let summary = self.lan.snapshot.source_summary();
                ui.add(egui::Label::new(RichText::new(&summary[0]).font(bold(14.0))).wrap());
                if let Some(advice) = summary.get(1) {
                    ui.add(egui::Label::new(RichText::new(advice).size(13.0).color(pal().muted)).wrap());
                }
                for source in summary.iter().skip(2) {
                    ui.add_space(4.0);
                    ui.separator();
                    ui.add(egui::Label::new(source.as_str()).wrap());
                }
            });
        }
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
            if !snapshot.historical {
                ui.small(recovery);
            }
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

fn lan_rtt_help() -> &'static str {
    tr!("到服务器的往返延迟，不代表玩家间延迟", "Round-trip time to the server. It does not measure latency between players.")
}
