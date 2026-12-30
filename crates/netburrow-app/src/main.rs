#![cfg_attr(windows, windows_subsystem = "windows")]

mod clipboard;
#[cfg(all(windows, feature = "crossover"))]
mod crossover;
mod icons;
mod notifications;
mod tray;
mod window_state;
mod startup;
mod connection_ui;
#[cfg(any(windows, target_os = "macos"))]
mod p2p_ui;
mod layout;
mod lan_ui;
mod preferences_ui;
mod pages;
mod quality_ui;
mod recent_ui;
mod file_picker;
mod preview;
mod diagnostics_bundle;
#[cfg(not(target_os = "macos"))]
mod crash_capture;
#[cfg(target_os = "macos")]
mod mac_ui;
#[cfg(target_os = "macos")]
mod mac_update;
mod update_check;
#[cfg(windows)]
mod install;
#[cfg(windows)]
mod update_package;
#[cfg(windows)]
mod update_transport;
mod theme;
mod art;
mod widgets;
use pages::{Page, SettingsTab, DiagnosticTab, ViewState};

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Vec2};
use netburrow_core::{Client, Phase, Settings, SingleInstance, Snapshot, Transport};
use theme::*;

const CROSSOVER: bool = cfg!(all(windows, feature = "crossover"));
const WINDOW_TITLE: &str = if CROSSOVER { "NetBurrow · CrossOver" } else { "NetBurrow" };

fn main() {
    let smoke_test = std::env::args_os().any(|argument| argument == "--smoke-test");
    #[cfg(windows)]
    let (instance, startup) = match install::boot(smoke_test) {
        Ok(Some(boot)) => boot,
        Ok(None) => return,
        Err(error) => {
            show_error(&error);
            return;
        }
    };
    #[cfg(windows)]
    let controlled = startup.confirming();
    #[cfg(not(windows))]
    let controlled = false;
    #[cfg(not(windows))]
    if !smoke_test {
        if let Ok(settings) = netburrow_core::load_settings() {
            netburrow_core::i18n::set_language(settings.language);
        }
    }
    #[cfg(not(windows))]
    let instance = match if smoke_test {
        Ok(None)
    } else {
        SingleInstance::acquire()
    } {
        Ok(None) if !smoke_test => return,
        Ok(instance) => instance,
        Err(_) => {
            let message = if cfg!(target_os = "macos") {
                netburrow_core::text!(
                    "无法启动 NetBurrow：无法访问设置目录或取得实例锁。请退出其他副本，检查设置目录的读写权限后重试。",
                    "NetBurrow cannot access its settings folder or lock the app instance. Quit other copies, check folder permissions and try again."
                )
            } else {
                netburrow_core::text!(
                    "无法检查或唤回已有的 NetBurrow 窗口。请先查看系统托盘，退出其他副本后重试。",
                    "NetBurrow could not check for or restore an existing window. Check the system tray, quit other copies and try again."
                )
            };
            show_error(message);
            return;
        }
    };

    if !smoke_test && !controlled {
        netburrow_core::diagnostics::init("client");
    }
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size(Vec2::new(580.0, 720.0))
        .with_min_inner_size(Vec2::new(520.0, 620.0))
        .with_title(WINDOW_TITLE).with_icon(icons::window_icon());
    let create_app = move |context: egui::Context| {
        configure_style(&context);
        let mut app = NetBurrowApp::new(context.clone(), smoke_test, instance);
        #[cfg(windows)]
        { app.startup = startup; }
        if !controlled { app.begin_session(context); }
        app
    };

    #[cfg(all(windows, feature = "crossover"))]
    let result = crossover::run(viewport, create_app);
    #[cfg(not(all(windows, feature = "crossover")))]
    let result = eframe::run_native(
        WINDOW_TITLE,
        eframe::NativeOptions { viewport, ..Default::default() },
        Box::new(move |cc| {
            #[cfg(target_os = "macos")]
            if smoke_test && preview::desktop_check() {
                let info = cc.wgpu_render_state.as_ref().ok_or("Missing wgpu device")?.adapter.get_info();
                println!("NetBurrow renderer: {:?} ({})", info.backend, info.name);
            }
            Ok(Box::new(create_app(cc.egui_ctx.clone())))
        }),
    );
    if let Err(error) = result {
        // 试启动失败由仍在等待的安装进程处理。这里阻塞弹窗会妨碍确认退出和回退。
        if controlled { return; }
        if smoke_test {
            eprintln!("NetBurrow startup failed: {error}");
            std::process::exit(1);
        }
        // 图形后端和窗口库的错误可能带有安装路径或设备信息，只在专用自检中输出原文。
        show_error(netburrow_core::text!(
            "无法打开 NetBurrow 窗口。请确认已完整解压适合本机的安装包，并检查系统图形支持后重试。",
            "Could not open the NetBurrow window. Fully extract the package for your platform, check graphics support and try again."
        ));
    }
}

struct NetBurrowApp {
    #[cfg(target_os = "macos")]
    mac: mac_ui::MacUi,
    instance: Option<SingleInstance>,
    settings: Settings,
    saved_settings: Settings,
    active_settings: Option<Settings>,
    preflight: Option<PendingPreflight>,
    preflight_report: Option<(Settings, netburrow_core::PreflightReport)>,
    #[cfg(any(windows, target_os = "macos"))]
    p2p: p2p_ui::Rooms,
    startup_enabled: bool,
    update_check: update_check::UpdateCheck,
    update_check_at: Option<Instant>,
    #[cfg(windows)]
    install_progress: install::Progress,
    #[cfg(windows)]
    startup: install::Startup,
    #[cfg(windows)]
    startup_elsewhere: bool,
    #[cfg(windows)]
    confirm_restart: bool,
    client: Option<Client>,
    lan: lan_ui::LanUi,
    last_snapshot: Snapshot,
    notice: Option<String>,
    config_error: Option<String>,
    requires_explicit_save: bool,
    view: ViewState,
    edit_server: bool,
    edit_name: bool,
    diagnostic_export: Option<std::path::PathBuf>,
    diagnostic_bundle: Option<std::sync::mpsc::Receiver<Result<diagnostics_bundle::Bundle, String>>>,
    diagnostic_bundle_automatic: bool,
    #[cfg(not(target_os = "macos"))]
    crash_capture: crash_capture::Capture,
    crash_capture_confirm: bool,
    pending_crash_bundle: bool,
    crash_bundle_export: Option<std::path::PathBuf>,
    notifications: notifications::Notifications,
    restore_window_pending: bool,
    stop_requested: Arc<AtomicBool>,
    stop_in_frame: bool,
    quit_requested: Arc<AtomicBool>,
    smoke_test: Option<Instant>,
}

struct PendingPreflight {
    settings: Settings,
    receiver: std::sync::mpsc::Receiver<netburrow_core::PreflightReport>,
    start_after: bool,
}

impl NetBurrowApp {
    fn new(context: egui::Context, smoke_test: bool, instance: Option<SingleInstance>) -> Self {
        let (mut settings, config_error, requires_explicit_save) = match if smoke_test {
            Ok(Settings::default())
        } else {
            netburrow_core::load_settings()
        } {
            Ok(settings) => (settings, None, false),
            Err(error) => (
                Settings::default(),
                Some(netburrow_core::text_format!("{error} 可在「游戏与网络」手选路径，本次使用，不覆盖原文件。", "{error} Select a game path in Game & network to use for this session. The original file will be kept."
                )),
                true,
            ),
        };
        if smoke_test && std::env::args().any(|arg| arg == "--preview-language=en") {
            settings.language = netburrow_core::i18n::Language::En;
        }
        netburrow_core::i18n::set_language(settings.language);
        if let Some(name) = std::env::args().find_map(|arg| arg.strip_prefix("--preview-theme=").map(str::to_owned)).filter(|_| smoke_test) {
            settings.theme = serde_json::from_value(serde_json::Value::String(name)).unwrap_or_default();
        }
        let chinese_font_available = theme::init_fonts();
        theme::set(&context, settings.theme);
        let font_notice = if !chinese_font_available
            && settings.language == netburrow_core::i18n::Language::ZhCn
        {
            // Keep the saved preference; only this session falls back to readable text.
            netburrow_core::i18n::set_language(netburrow_core::i18n::Language::En);
            Some("Chinese system fonts are unavailable. Using English for this session; install Simplified Chinese fonts to use Chinese.".to_owned())
        } else {
            None
        };
        let stop_requested = Arc::new(AtomicBool::new(false));
        let quit_requested = Arc::new(AtomicBool::new(false));
        let mut app = Self {
            #[cfg(target_os = "macos")]
            mac: mac_ui::MacUi::default(),
            instance,
            saved_settings: settings.clone(),
            #[cfg(any(windows, target_os = "macos"))]
            p2p: p2p_ui::Rooms::load(&mut settings, smoke_test),
            settings,
            active_settings: None,
            preflight: None,
            preflight_report: None,
            startup_enabled: false,
            update_check: update_check::UpdateCheck::default(),
            update_check_at: None,
            #[cfg(windows)]
            install_progress: install::Progress::default(),
            #[cfg(windows)]
            startup: install::Startup::default(),
            #[cfg(windows)]
            startup_elsewhere: false,
            #[cfg(windows)]
            confirm_restart: false,
            client: None,
            lan: lan_ui::LanUi::load(smoke_test),
            last_snapshot: Snapshot::default(),
            notice: font_notice,
            config_error,
            requires_explicit_save,
            view: ViewState::default(),
            edit_server: false,
            edit_name: false,
            diagnostic_export: None,
            diagnostic_bundle: None,
            diagnostic_bundle_automatic: false,
            #[cfg(not(target_os = "macos"))]
            crash_capture: crash_capture::Capture::default(),
            crash_capture_confirm: false,
            pending_crash_bundle: false,
            crash_bundle_export: None,
            notifications: notifications::Notifications::default(),
            restore_window_pending: !smoke_test,
            stop_requested,
            stop_in_frame: false,
            quit_requested,
            smoke_test: smoke_test.then(Instant::now),
        };
        // Explicit, network-free fixture for inspecting member rows in renderer screenshots.
        if smoke_test && std::env::args().any(|arg| arg == "--preview-members") {
            app.notice = Some(netburrow_core::text!("预览 · 模拟数据", "Preview · Sample data").into());
            app.last_snapshot.peers = [
                (netburrow_core::text!("玩家一", "Player one"), 3, 27, 0),
                (netburrow_core::text!("好友", "Friend"), 1, 52, 0),
                (netburrow_core::text!("玩家三", "Player three"), 3, 88, 15),
            ]
            .into_iter()
            .enumerate()
            .map(
                |(index, (name, phase, ping, age))| netburrow_core::PeerInfo {
                    client_id: index as u64 + 1,
                    game_epoch: 1,
                    steam_id: 0,
                    ready: phase == 3,
                    is_self: index == 0,
                    status: Some(netburrow_core::MemberStatus {
                        name: name.into(),
                        phase,
                        ping_ms: Some(ping),
                        transport: if index == 0 { 2 } else { 0 },
                        sent: 1248,
                        received: 1284,
                    }),
                    status_updated: Instant::now().checked_sub(Duration::from_secs(age)),
                },
            )
            .collect();
        }
        app
    }

    /// 受控启动只有在安装进程确认后才可恢复托盘、缓存及自动检查。
    fn begin_session(&mut self, context: egui::Context) {
        let smoke = self.smoke_test.is_some();
        if !smoke {
            match startup::is_enabled() {
                Ok(enabled) => self.startup_enabled = enabled,
                Err(error) => self.notice = Some(error),
            }
            #[cfg(windows)]
            if !self.startup_enabled {
                match startup::points_elsewhere() {
                    Ok(other) => self.startup_elsewhere = other,
                    Err(error) => self.notice = Some(error),
                }
            }
        }
        if !smoke || preview::desktop_check() {
            if let Err(error) = tray::install(
                context, Arc::clone(&self.stop_requested), Arc::clone(&self.quit_requested),
            ) {
                self.notice = Some(netburrow_core::text_format!("托盘不可用：{error}", "System tray unavailable: {error}"));
            }
        }
        if smoke || cfg!(test) { return; }
        #[cfg(windows)]
        {
            if !update_package::standard_channel() { return; }
            self.update_check.restore();
            if self.startup.restored { return; }
        }
        if self.settings.auto_check_updates {
            self.update_check_at = Some(Instant::now() + Duration::from_millis(500));
        }
    }

    fn start(&mut self) {
        if self.update_check.activity == update_check::Activity::Preparing { return; }
        #[cfg(windows)]
        if !self.startup.runtime_ready() {
            self.notice = Some(self.startup.problem.clone().unwrap_or_else(|| netburrow_core::text!(
                "正在检查运行组件，请稍后再试。", "Checking runtime components. Please try again shortly."
            ).into()));
            return;
        }
        self.begin_preflight(true);
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn activate_checked(&mut self) {
        if self.client.is_some() || self.update_check.activity == update_check::Activity::Preparing {
            return;
        }
        if let Err(error) = self.settings.validate() {
            netburrow_core::diagnostics::record("WARN", "settings validation", &error);
            self.notice = Some(netburrow_core::text_format!("请检查设置：{error}", "Check your settings: {error}"));
            return;
        }
        if let Err(error) = netburrow_core::save_settings(&self.settings) {
            self.notice = Some(netburrow_core::text_format!("设置保存失败，未连接：{error}", "Settings could not be saved. Not connected: {error}"));
            return;
        }
        self.config_error = None;
        self.requires_explicit_save = false;
        self.saved_settings = self.settings.clone();
        match Client::start(self.settings.clone()) {
            Ok(client) => {
                self.client = Some(client);
                self.active_settings = Some(self.settings.clone());
                self.last_snapshot = Snapshot::default();
                let previous = self.settings.recent_connections.clone();
                self.settings.remember_connection();
                self.notice = match netburrow_core::save_recent_connections(&self.settings.recent_connections) {
                    Ok(()) => None,
                    Err(error) => {
                        self.settings.recent_connections = previous;
                        Some(netburrow_core::text_format!("正在连接，最近记录保存失败：{error}", "Connecting, but recent group could not be saved: {error}"))
                    }
                };
            }
            Err(error) => {
                netburrow_core::diagnostics::record("ERROR", "enable failed", &error);
                self.notice = Some(netburrow_core::text_format!("无法连接：{error}", "Could not connect: {error}"));
            }
        }
    }

    fn stop(&mut self) {
        if self.client.is_some() && self.smoke_test.is_none() {
            // macOS 可能仍在异步等待通知授权；Windows 也要撤掉上一房的托盘气泡。
            tray::dismiss_notification();
        }
        #[cfg(any(windows, target_os = "macos"))]
        self.p2p.stop();
        self.stop_lan();
        #[cfg(not(target_os = "macos"))]
        self.crash_capture.stop();
        if self.preflight.take().is_some() { self.notice = Some(netburrow_core::text!("检查已取消", "Check canceled").into()); }
        self.active_settings = None;
        self.notifications.reset_original();
        if let Some(mut client) = self.client.take() {
            netburrow_core::diagnostics::record(
                "INFO",
                "stop",
                "user stopped networking / application exiting",
            );
            client.stop();
            // 停止过程中可能记录了取消或最后一次交接，不再沿用按钮点击前的运行态。
            self.last_snapshot = client.snapshot();
            #[cfg(any(windows, target_os = "macos"))]
            { self.last_snapshot.local_invite = None; }
            self.notice = Some(if Client::steam_hooked_game_running() {
                netburrow_core::text!("已断开。再次连接前，请从 Steam 重开已接入的游戏。", "Disconnected. Restart the attached game from Steam before reconnecting.")
            } else {
                netburrow_core::text!("已断开。", "Disconnected.")
            }.into());
        }
    }

    fn poll_core(&mut self, context: &egui::Context) {
        let background = context.input(|input| !input.focused || input.viewport().minimized == Some(true));
        self.poll_lan(background);
        if self.lan_selected() {
            return;
        }
        if let Some(client) = &self.client {
            self.last_snapshot = client.snapshot();
        }
        // 缩到托盘时可能完全没有 ui 回调，但仍需处理完成事件和断线状态。
        if background && context.input(|i| i.events.iter().all(|event| !matches!(
            event, egui::Event::PointerButton { .. } | egui::Event::Key { .. } | egui::Event::Paste(_)
        ))) {
            self.finish_original_frame(context);
        }
    }

    fn finish_original_frame(&mut self, context: &egui::Context) {
        // 可见窗口在绘制后提交：同帧取消、改选和停止始终优先。鼠标尚未释放也不换按钮。
        if self.lan_selected() || self.stop_in_frame
            || self.stop_requested.load(Ordering::Acquire) || self.quit_requested.load(Ordering::Acquire)
            || context.input(|i| i.viewport().close_requested() || (i.focused && i.pointer.any_down()))
        {
            return;
        }
        if self.preflight.is_some() && self.update_check.activity != update_check::Activity::Preparing {
            self.poll_preflight();
            if self.preflight.is_none() { context.request_repaint(); }
        }
        if self.client.is_none() || self.stop_requested.load(Ordering::Acquire)
            || self.quit_requested.load(Ordering::Acquire)
        {
            return;
        }
        #[cfg(any(windows, target_os = "macos"))]
        if !self.p2p.current(&self.last_snapshot) { return; }
        #[cfg(any(windows, target_os = "macos"))]
        self.remember_original_join();
        if let Some(notification) = self.notifications.update_original(
            self.current_phase(), &self.last_snapshot, self.settings.notifications_enabled && self.smoke_test.is_none(), Instant::now(),
        ) {
            if !self.stop_requested.load(Ordering::Acquire) && !self.quit_requested.load(Ordering::Acquire)
                && !tray::notify(&notification) {
                netburrow_core::diagnostics::record("WARN", "notification", "Tray notification could not be submitted; see application status");
            }
        }
    }

    fn export_diagnostics(&mut self) {
        self.export_diagnostics_at(false);
    }

    fn diagnostic_snapshot(&self) -> Snapshot {
        let mut snapshot = self.client.as_ref().map_or_else(
            || self.last_snapshot.clone(),
            |client| client.snapshot(),
        );
        if self.client.is_none() {
            snapshot.phase = Phase::Stopped;
            snapshot.detail = netburrow_core::text!("未连接；以下可能包含上次记录", "Disconnected. Data below may be from the previous session.").into();
        }
        #[cfg(any(windows, target_os = "macos"))]
        { snapshot.local_invite = None; }
        snapshot.pin_diagnostics();
        snapshot
    }

    fn export_diagnostics_at(&mut self, freeze: bool) {
        let report = if self.lan_selected() {
            let snapshot = self.lan_diagnostic_snapshot();
            if freeze {
                netburrow_core::export_lan_freeze_report(&snapshot)
            } else {
                netburrow_core::export_lan_report(&snapshot)
            }
        } else {
            let snapshot = self.diagnostic_snapshot();
            if freeze {
                netburrow_core::export_freeze_report(&self.settings, &snapshot)
            } else {
                netburrow_core::export_report(&self.settings, &snapshot)
            }
        };
        match report {
            Ok(path) => {
                self.notice = Some(if freeze {
                    netburrow_core::text!("现场已记录，文件开头有当时的观察结果和建议。", "Freeze recorded. See the start of the report for observations and next steps.")
                } else {
                    netburrow_core::text!("诊断已导出", "Diagnostics exported")
                }.into());
                self.diagnostic_export = Some(path);
            }
            Err(error) => self.notice = Some(error),
        }
    }

    fn current_phase(&self) -> Phase {
        self.client.as_ref().map_or(
            self.view.preview_phase.unwrap_or(Phase::Stopped),
            |_| self.last_snapshot.phase,
        )
    }

    fn local_only(&self) -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        { !self.lan_selected() && self.p2p.local }
        #[cfg(not(any(windows, target_os = "macos")))]
        { false }
    }

    fn trusted_online(&self) -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        { !self.lan_selected() && !self.p2p.local && self.p2p.trusted() }
        #[cfg(not(any(windows, target_os = "macos")))]
        { false }
    }

    fn status_label(&self) -> (&'static str, Tone) {
        if self.client.is_some()
            && let Some((finding, title, _)) = self.last_snapshot.home_notice(Instant::now())
        {
            return (title, match finding {
                netburrow_core::Finding::Info => Tone::Info,
                netburrow_core::Finding::Activity => Tone::Accent,
                netburrow_core::Finding::Attention | netburrow_core::Finding::Interrupted => Tone::Warn,
            });
        }
        match self.current_phase() {
            Phase::Stopped => (netburrow_core::text!("未启用", "Offline"), Tone::Neutral),
            Phase::Connecting => (netburrow_core::text!("连接中", "Connecting"), Tone::Warn),
            Phase::WaitingForGame => (netburrow_core::text!("等待游戏", "Waiting for game"), Tone::Info),
            Phase::Attaching => (netburrow_core::text!("接入中", "Attaching"), Tone::Warn),
            Phase::Ready => (netburrow_core::text!("本机已接入", "Game attached"), Tone::Accent),
            Phase::RestartRequired => (netburrow_core::text!("需重开游戏", "Restart game"), Tone::Warn),
            Phase::Failed => (netburrow_core::text!("连接失败", "Connection failed"), Tone::Danger),
        }
    }
}

impl eframe::App for NetBurrowApp {
    #[cfg(not(target_os = "macos"))]
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shutdown_ui();
    }
    #[cfg(target_os = "macos")]
    fn on_exit(&mut self) {
        self.shutdown_ui();
    }

    fn logic(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        self.tick(context);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw_ui(ui);
    }
}

impl NetBurrowApp {
    fn shutdown_ui(&mut self) {
        #[cfg(windows)]
        if self.startup.confirming() { return; }
        #[cfg(windows)]
        self.install_progress.cancel();
        self.stop();
        self.wait_for_lan_stop();
        #[cfg(windows)]
        let save_placement = !self.install_progress.committed() && !self.requires_explicit_save;
        #[cfg(not(windows))]
        let save_placement = true;
        if self.smoke_test.is_none() && save_placement {
            if let Some(placement) = window_state::capture() {
                if let Err(error) = netburrow_core::save_window_placement(placement) {
                    netburrow_core::diagnostics::record("WARN", "window placement", &error);
                }
            }
        }
        if self.smoke_test.is_none() || preview::desktop_check() {
            tray::shutdown();
        }
    }
    fn tick(&mut self, context: &egui::Context) {
        #[cfg(windows)]
        if !self.desktop_ready(context) { return; }
        if std::mem::take(&mut self.restore_window_pending) {
            netburrow_core::diagnostics::record("INFO", "window", "restoring saved placement");
            if let Some(placement) = &self.settings.window_placement {
                if let Err(error) = window_state::restore(placement) {
                    netburrow_core::diagnostics::record("WARN", "window restore", &error);
                    self.notice = Some(error);
                }
            }
            netburrow_core::diagnostics::record("INFO", "window", "placement initialization complete");
            if self.settings.start_minimized { context.send_viewport_cmd(egui::ViewportCommand::Minimized(true)); }
        }
        if self.instance.as_ref().is_some_and(SingleInstance::activation_requested) {
            context.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            context.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            context.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        // 菜单栏/托盘的停止可能与上一帧「取消」按钮的松开同时到达，不能把它当重新开始。
        self.stop_in_frame = self.stop_requested.swap(false, Ordering::AcqRel);
        if self.stop_in_frame {
            self.stop();
        }
        if self.quit_requested.load(Ordering::Acquire) {
            self.stop();
        }
        self.poll_core(context);
        #[cfg(target_os = "macos")]
        self.poll_mac(context);
        self.poll_diagnostic_bundle();
        self.poll_crash_capture(context);
        if !self.local_only() && self.update_check_at.is_some_and(|at| Instant::now() >= at)
            && !self.update_check.is_busy() && self.update_check.activity != update_check::Activity::Preparing
        {
            self.update_check_at = None;
            self.update_check.begin();
        }
        self.update_check.poll();
        #[cfg(windows)]
        self.advance_install(context);
        self.preview_tick(context);

        if self
            .smoke_test
            .is_some_and(|started| started.elapsed() >= Duration::from_secs(if preview::desktop_check() { 15 } else { 3 }))
        {
            self.quit_requested.store(true, Ordering::Release);
            context.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if context.input(|input| input.viewport().close_requested()) {
            if self.settings.minimize_on_close
                && !self.quit_requested.load(Ordering::Acquire)
                && self.smoke_test.is_none()
            {
                context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                context.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            } else if self.lan_busy() {
                context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.quit_requested.store(true, Ordering::Release);
                self.stop();
            }
        }
        if self.quit_requested.load(Ordering::Acquire) && !self.lan_busy() {
            context.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        context.request_repaint_after(Duration::from_millis(400));
    }

    fn draw_ui(&mut self, ui: &mut egui::Ui) {
        #[cfg(windows)]
        if self.install_progress_ui(ui) { return; }
        self.main_ui(ui);
        #[cfg(windows)]
        self.confirm_restart_ui(ui.ctx());
        self.lan_prompts_ui(ui.ctx());
        #[cfg(any(windows, target_os = "macos"))]
        self.original_prompt(ui.ctx());
        #[cfg(target_os = "macos")]
        self.mac_import_prompt(ui.ctx());
        self.finish_original_frame(ui.ctx());
        #[cfg(windows)]
        self.startup.painted(ui.ctx());
    }
}

impl Drop for NetBurrowApp {
    fn drop(&mut self) {
        self.stop();
        self.wait_for_lan_stop();
    }
}

fn member_phase(phase: u8) -> (&'static str, Tone) {
    match phase {
        0 => (netburrow_core::text!("连接中", "Connecting"), Tone::Neutral),
        1 => (netburrow_core::text!("等待游戏", "Waiting for game"), Tone::Info),
        2 => (netburrow_core::text!("接入中", "Attaching"), Tone::Warn),
        3 => (netburrow_core::text!("已接入", "Attached"), Tone::Accent),
        4 => (netburrow_core::text!("需重开", "Restart needed"), Tone::Warn),
        5 => (netburrow_core::text!("连接失败", "Connection failed"), Tone::Danger),
        _ => (netburrow_core::text!("未连接", "Disconnected"), Tone::Neutral),
    }
}
#[cfg(windows)]
fn system_font_directory() -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

    let mut buffer = vec![0u16; 260];
    let mut length = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    if length as usize >= buffer.len() {
        buffer.resize(length as usize, 0);
        length = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    }
    if length == 0 || length as usize >= buffer.len() {
        return None;
    }
    Some(std::path::PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length as usize])).join("Fonts"))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn system_font_directory() -> Option<std::path::PathBuf> {
    None
}

#[cfg(windows)]
fn show_error(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let title: Vec<u16> = WINDOW_TITLE.encode_utf16().chain(Some(0)).collect();
    let body: Vec<u16> = message.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = MessageBoxW(
            std::ptr::null_mut(),
            body.as_ptr(),
            title.as_ptr(),
            MB_ICONERROR | MB_OK,
        );
    }
}

#[cfg(target_os = "macos")]
fn show_error(message: &str) {
    tray::show_error(message);
}
#[cfg(not(any(windows, target_os = "macos")))]
fn show_error(message: &str) {
    eprintln!("{message}");
}
