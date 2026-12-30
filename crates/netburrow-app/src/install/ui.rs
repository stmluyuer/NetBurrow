//! 更新中的窗口仍能绘制、取消和收尾，但不能在等待后台结果时再开一局。
use super::{CancelInstall, PreparedUpdate};
use crate::{NetBurrowApp, art, theme::{PAGE_MARGIN, pal}, update_check::Activity, update_package,
    widgets, window_state};
use eframe::egui::{self, Vec2, ViewportCommand};
use netburrow_core::{diagnostics, text as tr};
use std::{sync::atomic::Ordering, time::Duration};

/// 在 Preparing 只保留取消权。直到接手进程应答才拿到可提交的一次性票据。
#[derive(Default)]
pub(crate) enum Progress {
    #[default]
    Idle,
    Preparing(CancelInstall),
    Canceling,
    Stopping(PreparedUpdate),
    Committed,
}

impl Progress {
    pub(crate) fn committed(&self) -> bool { matches!(self, Self::Committed) }

    pub(crate) fn cancel(&mut self) {
        match self {
            Self::Preparing(cancel) => {
                if cancel.request().is_err() {
                    diagnostics::record("WARN", "update cancel", "Could not signal the installer");
                }
            }
            Self::Stopping(_) => {} // 丢弃票据会通知接手方退出。
            _ => return,
        }
        *self = Self::Canceling;
    }
}

impl NetBurrowApp {
    pub(crate) fn desktop_ready(&mut self, ctx: &egui::Context) -> bool {
        if self.install_progress.committed() {
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return false;
        }
        if self.startup.confirming() {
            if ctx.input(|i| i.viewport().close_requested()) || self.quit_requested.load(Ordering::Acquire) {
                ctx.send_viewport_cmd(ViewportCommand::Close);
                return false;
            }
            match self.startup.confirm(ctx.cumulative_frame_nr()) {
                Ok(false) => {
                    ctx.request_repaint_after(Duration::from_millis(30));
                    return false;
                }
                Err(_) => {
                    // 尚未取得正式运行权，即使配置可读也不能自行继续。
                    self.quit_requested.store(true, Ordering::Release);
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                    return false;
                }
                Ok(true) => {
                    diagnostics::init("client");
                    self.begin_session(ctx.clone());
                }
            }
        }
        if let Some(message) = self.startup.poll(ctx) { self.notice = Some(message); }
        true
    }

    pub(crate) fn request_install(&mut self, discard_confirmed: bool) {
        if !update_package::standard_channel() || !self.startup.can_install()
            || self.smoke_test.is_some() || self.update_check.is_busy() || !self.update_check.downloaded
        {
            return;
        }
        if self.game_dirty() {
            self.update_check.action_error = Some(tr!(
                "请先应用或放弃未保存的游戏与网络设置。",
                "Apply or discard your unsaved Game & network settings first."
            ).into());
            return;
        }
        if let Err(error) = update_package::ensure_game_exited() {
            self.update_check.action_error = Some(error);
            return;
        }
        if !discard_confirmed && (self.requires_explicit_save || self.lan.temporary_settings()
            || self.p2p.unsaved_input(&self.settings, &self.saved_settings))
        {
            self.confirm_restart = true;
            return;
        }
        match CancelInstall::new() {
            Ok(cancel) => {
                self.update_check.prepare_install(cancel.clone());
                if self.update_check.activity == Activity::Preparing {
                    self.install_progress = Progress::Preparing(cancel);
                }
            }
            Err(error) => self.update_check.action_error = Some(error),
        }
    }

    pub(crate) fn confirm_restart_ui(&mut self, ctx: &egui::Context) {
        if !self.confirm_restart { return; }
        let modal = egui::Modal::new(egui::Id::new("restart-discard")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.label(tr!(
                "重启会丢弃本次未保存的连接信息或临时设置。已保存的设置和日志会保留。",
                "Restarting discards unsaved connection details or temporary settings. Saved settings and logs are kept."
            ));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let size = Vec2::new(0.0, 34.0);
                let discard = widgets::button(ui, widgets::Kind::Primary, None,
                    tr!("放弃并重启更新", "Discard and update"), size).clicked();
                let cancel = widgets::button(ui, widgets::Kind::Ghost, None, tr!("取消", "Cancel"), size).clicked();
                (discard, cancel)
            }).inner
        });
        let (discard, cancel) = modal.inner;
        if cancel || modal.should_close() {
            self.confirm_restart = false;
        } else if discard {
            self.confirm_restart = false;
            self.request_install(true);
        }
    }

    pub(crate) fn advance_install(&mut self, ctx: &egui::Context) {
        if matches!(self.install_progress, Progress::Idle | Progress::Committed) { return; }
        let prepared = self.update_check.take_prepared();
        if ctx.input(|i| i.viewport().close_requested()) || self.quit_requested.load(Ordering::Acquire) {
            self.install_progress.cancel();
        }
        if matches!(self.install_progress, Progress::Canceling) {
            if !self.update_check.is_busy() {
                self.install_progress = Progress::Idle;
                self.update_check.activity = Activity::Idle;
                if self.update_check.downloaded {
                    self.update_check.action_error = None;
                    self.notice = Some(tr!("已取消安装，下载的更新已保留。", "Installation canceled. The download was kept.").into());
                }
            }
            return;
        }
        if let Some(prepared) = prepared {
            // 游戏可能在验包期间重新打开。旧 UI 在接手方就绪且再次检查通过后才断开。
            if let Err(error) = update_package::ensure_game_exited() {
                self.install_progress = Progress::Idle;
                self.update_check.action_error = Some(error);
                return;
            }
            self.update_check.activity = Activity::Preparing;
            self.install_progress = Progress::Stopping(prepared);
            self.stop();
            ctx.request_repaint();
            return;
        }
        if matches!(self.install_progress, Progress::Preparing(_)) {
            if !self.update_check.is_busy() { self.install_progress = Progress::Idle; }
            return;
        }
        // poll_lan、poll_crash_capture 与 poll_diagnostic_bundle 仍按帧处理最后一批结果。
        // 亦让本帧按钮松开有机会取消，不能与立即退出抢在一起。
        if self.lan_busy() || self.crash_capture.is_running() || self.diagnostic_bundle.is_some()
            || self.pending_crash_bundle
            || ctx.input(|i| i.pointer.any_down() || i.events.iter().any(|event| matches!(
                event, egui::Event::PointerButton { .. } | egui::Event::Key { .. }
            )))
        {
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }
        let Progress::Stopping(prepared) = std::mem::take(&mut self.install_progress) else { return; };
        let result = (|| {
            update_package::ensure_game_exited()?;
            if !self.requires_explicit_save && let Some(placement) = window_state::capture() {
                netburrow_core::save_window_placement(placement)?;
            }
            if self.quit_requested.load(Ordering::Acquire) {
                return Err(tr!("安装已取消。", "Installation canceled.").to_owned());
            }
            prepared.launch()
        })();
        match result {
            Ok(()) => {
                self.install_progress = Progress::Committed;
                self.quit_requested.store(true, Ordering::Release);
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Err(error) => {
                self.update_check.activity = Activity::Idle;
                self.update_check.action_error = Some(error);
            }
        }
    }

    pub(crate) fn install_progress_ui(&mut self, ui: &mut egui::Ui) -> bool {
        if self.startup.confirming() {
            // 让正式首页（包括用户所选模式和主题）实际画出来。只画等待图标无法发现
            // 首次进入首页时的失败；到安装进程确认前仍不接收输入、不启动常规任务。
            egui::Panel::top("confirm-update").resizable(false).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr!("正在确认程序启动…", "Confirming startup…"));
                });
            });
            ui.disable();
            self.main_ui(ui);
            self.startup.painted(ui.ctx());
            ui.ctx().request_repaint_after(Duration::from_millis(30));
            return true;
        }
        let message = match &self.install_progress {
            Progress::Idle => return false,
            Progress::Committed => tr!("正在重启…", "Restarting…"),
            Progress::Canceling => tr!("正在取消安装…", "Canceling installation…"),
            Progress::Stopping(_) => tr!("正在结束连接和诊断记录…", "Finishing connections and diagnostic recording…"),
            Progress::Preparing(_) => tr!("正在校验并准备更新…", "Verifying and preparing the update…"),
        };
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(pal().background).inner_margin(PAGE_MARGIN))
            .show(ui, |ui| {
                art::backdrop(ui);
                ui.add_space((ui.available_height() * 0.43).max(0.0));
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.add_space(10.0);
                    ui.label(message);
                    if matches!(self.install_progress, Progress::Preparing(_) | Progress::Stopping(_)) {
                        ui.add_space(12.0);
                        if widgets::button(ui, widgets::Kind::Secondary, None,
                            tr!("取消安装", "Cancel installation"), Vec2::new(0.0, 32.0)).clicked()
                        {
                            self.install_progress.cancel();
                        }
                    }
                });
            });
        true
    }
}
