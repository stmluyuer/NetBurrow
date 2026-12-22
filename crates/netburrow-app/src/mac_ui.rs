//! 同一份 Mac 设置贯穿首页和原版自检。发现只生成候选，不保存、不启动游戏。
use super::*;
use netburrow_core::{
    crossover::{self, Discovery, Environment},
    text as tr, text_format as trf,
};
use std::{fs, io::Read, path::PathBuf, sync::mpsc};

#[derive(Default)]
pub(super) struct MacUi {
    network: Option<tray::NetworkActivity>,
    found: Option<Discovery>,
    scan: Option<mpsc::Receiver<(Discovery, Vec<PathBuf>)>>,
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

fn prior_settings(found: &Discovery) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for bottle in &found.bottles {
        let Ok(users) = fs::read_dir(bottle.join("drive_c/users")) else {
            continue;
        };
        for user in users.flatten().take(64) {
            let root = user.path().join("AppData/Local/NetBurrow");
            for file in ["settings.json", "lan-settings.json"] {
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
        self.scan_error = false;
    }

    fn scan(&mut self, ctx: &egui::Context, draft: &Settings, editing: bool) {
        let preferred = draft.crossover.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        self.editing = editing;
        let context = ctx.clone();
        self.scan_error = std::thread::Builder::new()
            .name("netburrow-discovery".into())
            .spawn(move || {
                let found = crossover::discover(preferred.as_ref());
                let prior = prior_settings(&found);
                let _ = tx.send((found, prior));
                context.request_repaint();
            })
            .is_err();
        self.scan = (!self.scan_error).then_some(rx);
    }

    fn hint(&self, choice: Option<&Environment>) -> &'static str {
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
            } else if choice.is_some() && !found.games.iter().any(|g| Some(g) == choice) {
                tr!(
                    "原位置不可用。请接回游戏磁盘或重新选择。",
                    "Saved location unavailable. Reconnect the drive or choose again."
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
                    "请选择平时从 Steam 启动的那份游戏。",
                    "Choose the installation you normally launch from Steam."
                )
            }
        } else {
            tr!("正在检查游戏环境…", "Checking the game environment…")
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
                let selected = draft.crossover.as_ref();
                let found = self.found.as_ref();
                let valid =
                    selected.is_some_and(|env| found.is_some_and(|d| d.games.contains(env)));
                if !valid {
                    ui.label(self.hint(selected));
                }
                if let Some(found) = found {
                    for (n, env) in found.games.iter().enumerate() {
                        ui.push_id(n, |ui| {
                            let chosen = Some(env) == draft.crossover.as_ref();
                            let title =
                                format!("{}  ·  {}", short_name(&env.bottle), short_name(&env.app));
                            if ui.selectable_label(chosen, title).clicked() {
                                select(draft, env.clone());
                                *notice = None;
                            }
                            ui.small(env.game.display().to_string());
                            if found.bottles.iter().any(|other| {
                                other != &env.bottle && short_name(other) == short_name(&env.bottle)
                            }) {
                                ui.small(env.bottle.display().to_string());
                            }
                            if found.apps.len() > 1 {
                                ui.small(env.app.display().to_string());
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
        let (found, prior) = match rx.try_recv() {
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
        self.mac.found = Some(found);
    }

    pub(super) fn mac_ready(&self) -> bool {
        self.mac.scan.is_none()
            && !self.mac.scan_error
            && self
                .mac
                .found
                .as_ref()
                .zip(self.settings.crossover.as_ref())
                .is_some_and(|(d, env)| d.games.contains(env))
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
                self.mac.hint(self.settings.crossover.as_ref()),
            ));
        }
        if self.settings.server.trim().is_empty() || self.settings.group.trim().is_empty() {
            return Some((
                tr!("待配置联机", "Set up multiplayer"),
                tr!(
                    "请在下方填写服务器地址和完整组码，或导入旧版设置。",
                    "Enter the server and full group code below, or import previous settings."
                ),
            ));
        }
        None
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
            ui.label(
                egui::RichText::new(format!("CrossOver  ·  {}", short_name(&env.bottle))).small(),
            )
            .on_hover_text(env.game.display().to_string());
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
                    "从原来的 NetBurrow 读取。原版和 LAN 分开确认，原文件不变。",
                    "Import Steam and LAN settings separately. The original files are unchanged."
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
                        match file_picker::pick_mac_file(tr!(
                            "选择 settings.json 或 lan-settings.json",
                            "Choose settings.json or lan-settings.json"
                        )) {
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
            self.offer_lan_settings_import(netburrow_core::lan_settings::read_lan_import(path)?);
            return Ok(());
        }
        let invalid = tr!(
            "无法读取旧设置。请选择原版 settings.json 或 LAN 的 lan-settings.json。",
            "Choose the original settings.json or lan-settings.json file."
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
            ui.label(tr!("将替换本机原版服务器、组码、显示名、最近记录和传输方式。保留 Mac 游戏环境、实验选项和通用偏好，不改 LAN。", "Replaces Steam server, group, display name, recent groups and transport. Keeps Mac game, experimental options, preferences and LAN."));
            if self.config_error.is_some() {
                ui.label(tr!("会先备份无法读取的原版设置。", "Unreadable settings will be backed up first."));
            }
            ui.horizontal(|ui| {
                confirm = ui.button(tr!("确认导入", "Import")).clicked();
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
        self.edit_name = false;
        self.edit_server = false;
        self.view.game_draft = None;
        self.view.history_undo = None;
        self.preflight_report = None;
        self.requires_explicit_save = false;
        self.config_error = None;
        self.notice = Some(
            tr!(
                "原版联机设置已导入。",
                "Steam multiplayer settings imported."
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
