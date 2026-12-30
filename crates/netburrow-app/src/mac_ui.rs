//! 同一份 Mac 设置贯穿首页和原版自检。发现只生成候选，不保存、不启动游戏。
use super::*;
use netburrow_core::{
    crossover::{self, Discovery, Environment, SteamSource},
    text as tr, text_format as trf,
};
use std::{fs, io::Read, path::PathBuf, sync::mpsc};

struct ScanResult {
    found: Discovery,
    sources: Vec<SteamSource>,
    prior: Vec<PathBuf>,
}

#[derive(Default)]
pub(super) struct MacUi {
    network: Option<tray::NetworkActivity>,
    found: Option<Discovery>,
    sources: Vec<SteamSource>,
    scan: Option<mpsc::Receiver<ScanResult>>,
    scan_error: bool,
    // 正在编辑时发现结果仅作用于草稿，不能把之前的选择写回首页。
    editing: bool,
    prior: Vec<PathBuf>,
    import: Option<Settings>,
    exit_event: Option<u64>,
}

fn short_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("—")
}

fn select(settings: &mut Settings, game: Environment) {
    settings.game_path = game.game.to_string_lossy().into_owned();
    settings.crossover = Some(game);
}

fn selected(settings: &Settings, env: &Environment) -> bool {
    settings.crossover.as_ref() == Some(env) && env.game == Path::new(settings.game_path.trim())
}

fn location(ui: &mut egui::Ui, label: &str, value: impl std::fmt::Display) {
    let line = RichText::new(format!("{label}  {value}")).small().color(pal().muted);
    ui.add(egui::Label::new(line).wrap());
}

fn prior_settings(found: &Discovery) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let files: &[&str] = if lan_ui::SHOW_LAN_EXTENSION {
        &["settings.json", "lan-settings.json"]
    } else {
        &["settings.json"]
    };
    for bottle in &found.bottles {
        let Ok(users) = fs::read_dir(bottle.join("drive_c/users")) else {
            continue;
        };
        for user in users.flatten().take(64) {
            let root = user.path().join("AppData/Local/NetBurrow");
            for &file in files {
                let path = root.join(file);
                if path.is_file() {
                    paths.push(path);
                }
            }
        }
    }
    paths.sort();
    paths
}

impl MacUi {
    pub(super) fn applied(&mut self) {
        // 取消编辑期间仍在进行的后台选择；下次首页按已应用选择复核。
        self.scan = None;
        self.found = None;
        self.sources.clear();
        self.scan_error = false;
    }

    fn scan(&mut self, ctx: &egui::Context, draft: &Settings, editing: bool) {
        self.applied();
        let preferred = draft.crossover.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        self.editing = editing;
        let context = ctx.clone();
        self.scan_error = std::thread::Builder::new()
            .name("netburrow-discovery".into())
            .spawn(move || {
                let (found, sources) = crossover::discover_with_sources(preferred.as_ref());
                let prior = prior_settings(&found);
                let _ = tx.send(ScanResult { found, sources, prior });
                context.request_repaint();
            })
            .is_err();
        self.scan = (!self.scan_error).then_some(rx);
    }

    fn available(&self, settings: &Settings) -> bool {
        self.found.as_ref().is_some_and(|found| {
            found.games.iter().any(|env| selected(settings, env))
        })
    }

    fn hint(&self, settings: &Settings) -> &'static str {
        let choice = settings.crossover.as_ref();
        if self.scan_error {
            tr!(
                "未能检查游戏环境，请重新检测。",
                "Could not check the game environment. Scan again."
            )
        } else if let Some(found) = self.found.as_ref() {
            if found.apps.is_empty() {
                tr!(
                    "没有找到 CrossOver，请选择已安装的 CrossOver.app。",
                    "CrossOver not found. Select your installed CrossOver.app."
                )
            } else if choice.is_some_and(|env| env.game != Path::new(settings.game_path.trim())) {
                tr!(
                    "游戏路径与所选环境不一致。请重新选择游戏并应用。",
                    "The game path does not match the selected environment. Select the game again and apply."
                )
            } else if choice.is_some_and(|env| {
                !env.app.as_os_str().is_empty()
                    && !env.bottle.as_os_str().is_empty()
                    && !env.game.as_os_str().is_empty()
            }) {
                tr!(
                    "原来的游戏环境不可用。请接回游戏磁盘或重新选择并应用。",
                    "The previous setup is unavailable. Reconnect the drive or choose another setup and apply."
                )
            } else if found.bottles.is_empty() {
                tr!(
                    "没有找到 Steam 容器。请选择平时启动游戏的容器文件夹。",
                    "Select the CrossOver bottle you use for Windows Steam."
                )
            } else if found.games.is_empty() {
                tr!(
                    "没有找到以撒。请检查游戏磁盘，或选择已安装的游戏。",
                    "Isaac not found. Check the drive or select your installed game."
                )
            } else {
                tr!(
                    "请选择平时启动游戏的容器和 Windows Steam 安装，再点「应用」。",
                    "Select the bottle and Windows Steam installation you use, then click Apply."
                )
            }
        } else {
            tr!("正在检查游戏环境…", "Checking the game environment…")
        }
    }

    fn source(&self, env: &Environment) -> Option<&SteamSource> {
        self.sources.iter().find(|s| s.environment == *env)
    }

    // 路径只在本机界面展开，不附加到会进入日志或诊断的连接状态中。
    fn installation_paths(&self, ui: &mut egui::Ui, env: &Environment) {
        location(ui, "CrossOver", env.app.display());
        location(ui, tr!("容器", "Bottle"), env.bottle.display());
        if let Some(source) = self.source(env) {
            for dir in &source.steam_dirs {
                location(ui, "Windows Steam", dir.display());
            }
            if source.steam_dirs.len() > 1 {
                ui.small(tr!(
                    "多份 Steam 共用这个游戏库，请核对实际启动游戏的 Steam 和登录账号。",
                    "Several Steam installations share this library. Check which one and which account you use."
                ));
            }
            location(ui, tr!("容器内游戏", "Game in bottle"), &source.windows_game);
        }
        location(ui, tr!("Mac 游戏文件", "Game on Mac"), env.game.display());
    }

    fn source_hint(&self, ui: &mut egui::Ui, env: &Environment) {
        if self.source(env).is_none() {
            ui.small(tr!(
                "未匹配到 Steam 游戏库。请确认能从这个容器的 Windows Steam 启动所选文件。",
                "No matching Steam library found. Check that Windows Steam in this bottle can launch the selected game."
            ));
        }
    }

    pub(super) fn game_settings(
        &mut self,
        ui: &mut egui::Ui,
        draft: &mut Settings,
        notice: &mut Option<String>,
    ) {
        widgets::section(
            ui,
            tr!("CrossOver 游戏环境", "CrossOver game environment"),
            |ui| {
                if self.scan.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(tr!("正在查找已安装的游戏…", "Looking for installed games…"));
                    });
                    return;
                }
                let valid = self.available(draft);
                if !valid {
                    ui.label(self.hint(draft));
                    if let Some(env) = &draft.crossover
                        && !env.game.as_os_str().is_empty()
                    {
                        location(ui, tr!("待核对的游戏", "Game to check"), env.game.display());
                    }
                }
                if let Some(found) = &self.found {
                    if valid && found.games.len() > 1 {
                        ui.small(tr!(
                            "有多个可用环境。请核对容器和游戏位置，更换后点「应用」。",
                            "Several setups found. Check the bottle and game location. Click Apply after switching."
                        ));
                    }
                    for (n, env) in found.games.iter().enumerate() {
                        ui.push_id(n, |ui| {
                            let chosen = selected(draft, env);
                            let title =
                                format!("{}  ·  {}", short_name(&env.bottle), short_name(&env.app));
                            if ui.selectable_label(chosen, title).clicked() {
                                select(draft, env.clone());
                                *notice = None;
                            }
                            if chosen {
                                self.installation_paths(ui, env);
                                self.source_hint(ui, env);
                            } else {
                                if found.apps.len() > 1 {
                                    location(ui, "CrossOver", env.app.display());
                                }
                                if found.bottles.iter().any(|other| {
                                    other != &env.bottle && short_name(other) == short_name(&env.bottle)
                                }) {
                                    location(ui, tr!("容器", "Bottle"), env.bottle.display());
                                }
                                location(ui, tr!("游戏", "Game"), env.game.display());
                            }
                        });
                    }
                }
                if ui.button(tr!("重新检测", "Scan again")).clicked() {
                    self.scan(ui.ctx(), draft, true);
                }
                egui::CollapsingHeader::new(tr!("手动选择其他位置", "Choose other locations"))
                    .default_open(!valid && self.found.as_ref().is_none_or(|d| d.games.is_empty()))
                    .show(ui, |ui| {
                        let mut manual = draft.crossover.clone().unwrap_or_default();
                        if let Some(found) = self.found.as_ref() {
                            if manual.app.as_os_str().is_empty() && found.apps.len() == 1 {
                                manual.app.clone_from(&found.apps[0]);
                            }
                            if manual.bottle.as_os_str().is_empty() && found.bottles.len() == 1 {
                                manual.bottle.clone_from(&found.bottles[0]);
                            }
                        }
                        let mut changed = false;
                        for (field, label, value) in [
                            (
                                0,
                                tr!("选择 CrossOver.app", "Select CrossOver.app"),
                                &mut manual.app,
                            ),
                            (
                                1,
                                tr!("选择 Steam 容器", "Select Steam bottle"),
                                &mut manual.bottle,
                            ),
                            (2, tr!("选择游戏文件", "Select game file"), &mut manual.game),
                        ] {
                            ui.add_space(5.0);
                            if ui.button(label).clicked() {
                                let result = match field {
                                    1 => file_picker::pick_mac_folder(label),
                                    2 => file_picker::choose_game()
                                        .map(|file| file.map(PathBuf::from)),
                                    _ => file_picker::pick_mac_file(label),
                                };
                                match result {
                                    Ok(Some(path)) => {
                                        *value = path;
                                        changed = true;
                                    }
                                    Ok(None) => {}
                                    Err(error) => *notice = Some(error),
                                }
                            }
                            if !value.as_os_str().is_empty() {
                                ui.small(value.display().to_string());
                            }
                        }
                        if let Some(found) = &self.found
                            && found.bottles.len() > 1
                        {
                            ui.horizontal_wrapped(|ui| {
                                for path in &found.bottles {
                                    if ui
                                        .selectable_label(&manual.bottle == path, short_name(path))
                                        .on_hover_text(path.display().to_string())
                                        .clicked()
                                    {
                                        manual.bottle.clone_from(path);
                                        changed = true;
                                    }
                                }
                            });
                        }
                        if changed {
                            // Z: 可让新容器看到旧容器的外置游戏。切换时先清除草稿中的旧文件，
                            // 再由后台按新容器的库匹配；重复选择同一目录或其别名时保留手选文件。
                            if let Some(old) = &draft.crossover
                                && !old.bottle.as_os_str().is_empty()
                                && old.bottle != manual.bottle
                                && old.game == manual.game
                                && !matches!(
                                    (old.bottle.canonicalize(), manual.bottle.canonicalize()),
                                    (Ok(a), Ok(b)) if a == b
                                )
                            {
                                manual.game.clear();
                            }
                            select(draft, manual);
                            *notice = None;
                            self.scan(ui.ctx(), draft, true);
                        }
                    });
            },
        );
    }

    pub(super) fn detect_exit(&mut self, enabled: bool) -> bool {
        let Some((event, code)) = netburrow_core::process::last_game_exit() else {
            return false;
        };
        if self.exit_event.replace(event) == Some(event) || !enabled || code == 0 {
            return false;
        }
        netburrow_core::diagnostics::record(
            "WARN",
            "CrossOver game exit",
            &format!("exit_code=0x{code:08X}"),
        );
        true
    }
}

impl NetBurrowApp {
    pub(super) fn poll_mac(&mut self, ctx: &egui::Context) {
        if self.smoke_test.is_some() {
            // 预览只表示未配置的机器，不读取当前用户的容器、路径或旧版设置。
            self.mac.found.get_or_insert_with(Discovery::default);
            return;
        }
        if self.lan_busy() || self.client.as_ref().is_some_and(|c| !c.is_finished()) {
            self.mac
                .network
                .get_or_insert_with(tray::NetworkActivity::begin);
        } else {
            self.mac.network = None;
        }
        // LAN 的启动、预检和转发不扫描容器，也不等待原版的发现任务。
        if !self.lan_selected()
            && self.mac.found.is_none()
            && self.mac.scan.is_none()
            && !self.mac.scan_error
        {
            self.mac.scan(ctx, &self.settings, false);
        }
        let Some(rx) = &self.mac.scan else { return };
        let ScanResult { found, sources, prior } = match rx.try_recv() {
            Ok(found) => found,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => {
                self.mac.scan_error = true;
                self.mac.scan = None;
                return;
            }
        };
        self.mac.scan = None;
        if self.mac.editing {
            if self.view.page == Page::Settings
                && let Some(draft) = &mut self.view.game_draft
            {
                let previous = draft.crossover.as_ref();
                let mut matching = found.games.iter().filter(|env| {
                    previous.is_none_or(|p| {
                        (p.app.as_os_str().is_empty() || env.app == p.app)
                            && (p.bottle.as_os_str().is_empty() || env.bottle == p.bottle)
                            && (p.game.as_os_str().is_empty() || env.game == p.game)
                    })
                });
                if let (Some(one), None) = (matching.next(), matching.next()) {
                    select(draft, one.clone());
                }
            }
        } else if self.settings.crossover.is_none() && found.games.len() == 1 {
            select(&mut self.settings, found.games[0].clone());
            if let Some(draft) = &mut self.view.game_draft
                && draft.crossover.is_none()
            {
                select(draft, found.games[0].clone());
            }
        }
        self.mac.prior = prior;
        self.mac.sources = sources;
        self.mac.found = Some(found);
    }

    pub(super) fn mac_ready(&self) -> bool {
        self.mac.available(&self.settings)
    }

    pub(super) fn mac_setup_status(&self) -> Option<(&'static str, &'static str)> {
        if self.mac.scan.is_some() {
            return Some((
                tr!("正在检查游戏环境…", "Checking game setup…"),
                tr!(
                    "正在查找 CrossOver 和已安装的游戏。",
                    "Looking for CrossOver and installed games."
                ),
            ));
        }
        if !self.mac_ready() {
            return Some((
                tr!("需要确认游戏环境", "Check game setup"),
                self.mac.hint(&self.settings),
            ));
        }
        if self.local_only() {
            return None;
        }
        if !self.p2p.entry_selected() || self.settings.server.trim().is_empty() || self.settings.group.trim().is_empty() {
            return Some((
                tr!("待配置联机", "Set up multiplayer"),
                tr!(
                    "导入可信配置或选择原有服务器，再填写完整组码。仅局域网不需要服务器。",
                    "Import a trusted entry or select a legacy server, then enter your group code. Local only needs no server."
                ),
            ));
        }
        if self.settings.allow_late_hook {
            return None;
        }
        Some((
            tr!("联机未启用", "You're offline"),
            tr!(
                "先退出游戏，再启用联机。看到「等待游戏」后，从所选容器里的 Windows Steam 启动游戏。",
                "Quit the game, then go online. At “Waiting for game”, launch it from Windows Steam in the selected bottle."
            ),
        ))
    }

    pub(super) fn mac_waiting_row(&self, ui: &mut egui::Ui) {
        if self.last_snapshot.relay_recovering || self.last_snapshot.ipc_recovering
            || self.last_snapshot.recovery.awaiting_pong()
        {
            return;
        }
        let Some(env) = self.active_settings.as_ref().and_then(|s| s.crossover.as_ref()) else {
            return;
        };
        ui.add_space(6.0);
        ui.label(trf!(
            "本次使用「{}」容器里的 Windows Steam。",
            "Use Windows Steam in the “{}” bottle for this session.",
            short_name(&env.bottle)
        ));
        ui.collapsing(tr!("核对本次安装位置", "Check this session’s installation"), |ui| {
            self.mac.installation_paths(ui, env);
            self.mac.source_hint(ui, env);
        });
        ui.small(tr!(
            "等你和朋友的游戏都接入后，再在游戏内邀请或加入。",
            "Once your game and your friends’ games are attached, invite or join in the game."
        ));
    }

    pub(super) fn mac_environment_row(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        if self.mac.scan.is_some() {
            ui.spinner();
            return;
        }
        let ready = self.mac_ready();
        if ready {
            let env = self.settings.crossover.as_ref().unwrap();
            ui.collapsing(
                trf!(
                    "CrossOver 容器：{}  ·  核对安装位置",
                    "CrossOver bottle: {}  ·  Check installation",
                    short_name(&env.bottle)
                ),
                |ui| self.mac.installation_paths(ui, env),
            );
            self.mac.source_hint(ui, env);
        } else if widgets::button(
            ui,
            widgets::Kind::Primary,
            Some(icons::Action::Settings),
            tr!("选择游戏环境", "Select game environment"),
            Vec2::new(ui.available_width(), 46.0),
        )
        .clicked()
        {
            self.open_settings();
            self.view.settings_tab = SettingsTab::Game;
        }
        ui.horizontal_wrapped(|ui| {
            if ready
                && ui
                    .link(tr!("更换游戏环境", "Change game environment"))
                    .clicked()
            {
                self.open_settings();
                self.view.settings_tab = SettingsTab::Game;
            }
            if !ready && ui.link(tr!("重新检测", "Scan again")).clicked() {
                self.mac.scan(ui.ctx(), &self.settings, false);
            }
            if !self.mac.prior.is_empty()
                && self.settings.group.is_empty()
                && ui
                    .link(tr!("导入旧版设置", "Import previous settings"))
                    .clicked()
            {
                self.open_settings();
                self.view.settings_tab = SettingsTab::General;
            }
        });
    }

    pub(super) fn mac_import_ui(&mut self, ui: &mut egui::Ui) {
        widgets::section(
            ui,
            tr!("导入 Windows 版设置", "Import Windows settings"),
            |ui| {
                ui.small(tr!(
                    "从原来的 NetBurrow 读取设置，确认后导入，原文件不变。",
                    "Review settings from your previous installation before importing. The original file is unchanged."
                ));
                if !self.connection_editable() || self.game_dirty() || self.smoke_test.is_some() {
                    ui.small(tr!(
                        "请先断开并处理未应用的更改。",
                        "Disconnect and resolve pending changes first."
                    ));
                    return;
                }
                let mut chosen = None;
                for path in &self.mac.prior {
                    let bottle = path
                        .ancestors()
                        .find(|p| short_name(p) == "drive_c")
                        .and_then(Path::parent);
                    let title = format!(
                        "{} · {}",
                        bottle.map(short_name).unwrap_or("CrossOver"),
                        short_name(path)
                    );
                    if ui
                        .button(title)
                        .on_hover_text(path.display().to_string())
                        .clicked()
                    {
                        chosen = Some(path.clone());
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button(tr!("选择设置文件…", "Choose settings file…"))
                        .clicked()
                    {
                        let title = if lan_ui::SHOW_LAN_EXTENSION {
                            tr!("选择 settings.json 或 lan-settings.json", "Choose settings.json or lan-settings.json")
                        } else {
                            tr!("选择 settings.json", "Choose settings.json")
                        };
                        match file_picker::pick_mac_file(title) {
                            Ok(path) => chosen = path,
                            Err(error) => self.notice = Some(error),
                        }
                    }
                    if self.mac.scan.is_none()
                        && ui
                            .button(tr!("查找旧版设置", "Find previous settings"))
                            .clicked()
                    {
                        self.mac.scan(ui.ctx(), &self.settings, false);
                    }
                });
                if let Some(path) = chosen
                    && let Err(error) = self.read_mac_import(&path)
                {
                    self.notice = Some(error);
                }
            },
        );
    }

    fn read_mac_import(&mut self, path: &Path) -> Result<(), String> {
        if !path.is_file() {
            return Err(tr!("请选择本地设置文件。", "Choose a local settings file.").into());
        }
        if short_name(path).eq_ignore_ascii_case("lan-settings.json") {
            if !lan_ui::SHOW_LAN_EXTENSION {
                return Err(tr!("请选择原版联机的 settings.json。", "Choose settings.json for Steam multiplayer.").into());
            }
            self.offer_lan_settings_import(netburrow_core::lan_settings::read_lan_import(path)?);
            return Ok(());
        }
        let invalid = tr!(
            "无法读取旧设置。请选择有效的 NetBurrow 设置文件。",
            "Cannot read the previous settings. Choose a valid NetBurrow settings file."
        );
        let file = fs::File::open(path).map_err(|_| invalid)?;
        let mut bytes = Vec::new();
        file.take(512 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| invalid)?;
        if bytes.len() > 512 * 1024 {
            return Err(invalid.into());
        }
        let mut incoming: Settings =
            serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes))
                .map_err(|_| invalid)?;
        incoming.validate_connection()?;
        incoming.recent_connections.truncate(5);
        self.mac.import = Some(incoming);
        Ok(())
    }

    pub(super) fn mac_import_prompt(&mut self, ctx: &egui::Context) {
        let Some(incoming) = self.mac.import.take() else {
            return;
        };
        let mut confirm = false;
        let response = egui::Modal::new("mac-import".into()).show(ctx, |ui| {
            ui.set_max_width(390.0);
            ui.heading(tr!("导入原版联机设置？", "Import Steam multiplayer settings?"));
            ui.label(trf!("服务器：{}", "Server: {}", incoming.server));
            ui.label(tr!("将替换本机原版服务器、组码、显示名、最近记录和传输方式。保留 Mac 游戏环境、实验选项和通用偏好。", "Replaces Steam server, group, display name, recent groups and transport. Keeps Mac game, experimental options and preferences."));
            if self.requires_explicit_save {
                ui.label(tr!("将先备份损坏的原版设置，再用本次导入值与当前 Mac 设置重建文件。取消则保留原文件。", "The unreadable file will be backed up, then replaced with the import and current Mac settings. Cancel to keep it unchanged."));
                if let Some(env) = &self.settings.crossover {
                    ui.label(tr!("将一并保存当前 CrossOver 环境和游戏位置，请核对：", "The current CrossOver setup and game location will also be saved. Verify:"));
                    egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| self.mac.installation_paths(ui, env));
                }
            }
            ui.horizontal(|ui| {
                let label = if self.requires_explicit_save {
                    tr!("备份并重建", "Back up and replace")
                } else { tr!("确认导入", "Import") };
                confirm = ui.button(label).clicked();
                if ui.button(tr!("取消", "Cancel")).clicked() { ui.close(); }
            });
        });
        if !confirm {
            if !response.should_close() {
                self.mac.import = Some(incoming);
            }
            return;
        }
        if !self.connection_editable() || self.game_dirty() {
            return;
        }
        let mut settings = self.settings.clone();
        settings.server = incoming.server;
        settings.group = incoming.group;
        settings.display_name = incoming.display_name;
        settings.transport = incoming.transport;
        settings.recent_connections = incoming.recent_connections;
        if let Err(error) = netburrow_core::save_settings(&settings) {
            self.notice = Some(error);
            return;
        }
        self.settings = settings;
        self.saved_settings = self.settings.clone();
        self.imported_legacy_settings();
        self.edit_name = false;
        self.edit_server = false;
        self.view.game_draft = None;
        self.view.history_undo = None;
        self.preflight_report = None;
        self.requires_explicit_save = false;
        self.config_error = None;
        self.notice = Some(
            tr!(
                "原版联机设置已导入。使用导入的服务器前，请在首页明确选择原有服务器。",
                "Steam settings imported. Select Legacy server on Home to use the imported server."
            )
            .into(),
        );
    }

    pub(super) fn crash_capture_ui(&mut self, ui: &mut egui::Ui) {
        let mut enabled = self.settings.auto_crash_capture;
        ui.horizontal_wrapped(|ui| {
            if widgets::toggle(
                ui,
                &mut enabled,
                tr!("自动记录异常退出", "Record abnormal exits"),
            )
            .changed()
            {
                if enabled && !self.settings.crash_capture_consent {
                    self.crash_capture_confirm = true;
                } else {
                    self.set_crash_capture(enabled, self.settings.crash_capture_consent);
                }
            }
            if let Some(path) = self.crash_bundle_export.clone()
                && ui.button(tr!("打开排查包", "Show report")).clicked()
            {
                self.open_folder(&path, true);
            }
        });
        ui.small(tr!("监测已接入游戏的退出码。非零退出不一定是闪退；只保留本地诊断和日志，不采集游戏内存。", "A nonzero exit code may not be a crash. Only local diagnostics and logs are captured, not game memory."));
        if self.crash_capture_confirm {
            ui.horizontal(|ui| {
                if ui
                    .button(tr!("开启本机记录", "Enable local capture"))
                    .clicked()
                {
                    self.set_crash_capture(true, true);
                }
                if ui.button(tr!("取消", "Cancel")).clicked() {
                    self.crash_capture_confirm = false;
                }
            });
        }
    }
}
