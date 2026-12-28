use super::*;
use netburrow_core::CheckLevel;

#[cfg(test)]
mod tests {
    use super::*;

    fn passed() -> netburrow_core::PreflightReport {
        netburrow_core::PreflightReport {
            checks: vec![netburrow_core::Check {
                name: "fixture",
                level: CheckLevel::Passed,
                detail: "test result".into(),
            }],
        }
    }

    #[test]
    fn changed_settings_and_manual_checks_never_auto_start() {
        for changed in [false, true] {
            let mut app = NetBurrowApp::new(egui::Context::default(), true, None);
            let checked = app.settings.clone();
            if changed {
                app.settings.server = "changed.example:24872".into();
            }
            let (sender, receiver) = std::sync::mpsc::channel();
            app.preflight = Some(PendingPreflight {
                settings: checked,
                receiver,
                start_after: changed,
            });
            sender.send(passed()).unwrap();
            app.poll_preflight();
            assert!(app.client.is_none());
            assert!(app.preflight.is_none());
            assert!(app.preflight_report.is_some());
            if changed {
                assert!(app.notice.as_ref().unwrap().contains("已修改"));
            }
        }
    }

    #[test]
    fn cancelled_preflight_cannot_deliver_a_late_start() {
        let mut app = NetBurrowApp::new(egui::Context::default(), true, None);
        let (sender, receiver) = std::sync::mpsc::channel();
        app.preflight = Some(PendingPreflight {
            settings: app.settings.clone(),
            receiver,
            start_after: true,
        });
        app.stop();
        assert!(sender.send(passed()).is_err());
        app.poll_preflight();
        assert!(app.client.is_none());
        assert!(app.preflight_report.is_none());
    }
}

impl NetBurrowApp {
    pub(super) fn begin_preflight(&mut self, start_after: bool) {
        if !self.connection_editable() || self.lan_selected() {
            return;
        }
        if self.smoke_test.is_some() {
            self.notice = Some(netburrow_core::text!("预览模式不执行连接检查", "Connection checks are unavailable in preview mode").into());
            return;
        }
        #[cfg(any(windows, target_os = "macos"))]
        self.check_original(start_after);
        #[cfg(not(any(windows, target_os = "macos")))]
        self.run_check(start_after);
    }

    pub(super) fn run_check(&mut self, start_after: bool, #[cfg(any(windows, target_os = "macos"))] request: netburrow_core::StartRequest) {
        let settings = self.settings.clone();
        #[cfg(not(any(windows, target_os = "macos")))]
        let work = settings.clone();
        #[cfg(any(windows, target_os = "macos"))]
        let (cancel, work) = (netburrow_core::Cancellation::default(), request.clone());
        #[cfg(any(windows, target_os = "macos"))]
        let worker_cancel = cancel.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        match std::thread::Builder::new()
            .name("netburrow-preflight".into())
            .spawn(move || {
                #[cfg(any(windows, target_os = "macos"))]
                let _ = sender.send(netburrow_core::preflight_request(&work, &worker_cancel));
                #[cfg(not(any(windows, target_os = "macos")))]
                let _ = sender.send(netburrow_core::preflight(&work));
            }) {
            Ok(_worker) => {
                #[cfg(any(windows, target_os = "macos"))]
                self.p2p.begin(request, cancel, _worker);
                self.preflight = Some(PendingPreflight {
                    settings,
                    receiver,
                    start_after,
                });
                self.preflight_report = None;
                self.notice = None;
            }
            Err(_) => self.notice = Some(netburrow_core::text!("无法启动检查任务。请稍后重试或重启应用。", "Could not start the check. Try again later or restart the app.").into()),
        }
    }

    pub(super) fn poll_preflight(&mut self) {
        let Some(pending) = &self.preflight else {
            return;
        };
        match pending.receiver.try_recv() {
            Ok(report) => {
                let pending = self.preflight.take().unwrap();
                let unchanged = pending.settings.same_connection(&self.settings);
                #[cfg(any(windows, target_os = "macos"))]
                let request = self.p2p.finish_check();
                if self.stop_requested.load(Ordering::Acquire) || self.quit_requested.load(Ordering::Acquire) {
                    self.stop();
                    self.notice = Some(netburrow_core::text!("检查已取消", "Check canceled").into());
                    return;
                }
                #[cfg(any(windows, target_os = "macos"))]
                let unchanged = unchanged && request.as_ref().is_some_and(|r| self.p2p.matches(r, &self.settings));
                let start = pending.start_after && unchanged && report.can_start();
                self.notice = Some(if !unchanged {
                    netburrow_core::text!("设置已修改，请重新检查", "Settings changed. Run the check again.").into()
                } else if let Some(check) = report.checks.iter().find(|c| c.level == CheckLevel::Failed) {
                    // 首页就能看到明确的拒绝或超时原因，不用先展开整份检查结果。
                    #[cfg(target_os = "macos")]
                    if pending.settings.validate_game().is_err() { self.mac.applied(); }
                    check.detail.clone()
                } else if report.can_start() {
                    netburrow_core::text!("检查完成", "Check complete").into()
                } else {
                    netburrow_core::text!("检查未完成，请重试", "Check interrupted. Try again.").into()
                });
                self.preflight_report = Some((pending.settings, report));
                if start {
                    #[cfg(any(windows, target_os = "macos"))]
                    if let Some(request) = request { self.activate_original(request); }
                    #[cfg(not(any(windows, target_os = "macos")))]
                    self.activate_checked();
                }
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.preflight = None;
                #[cfg(any(windows, target_os = "macos"))]
                let _ = self.p2p.finish_check();
                self.notice = Some(netburrow_core::text!("检查未完成，请重试", "Check interrupted. Try again.").into());
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    pub(super) fn preflight_ui(&self, ui: &mut egui::Ui) {
        if self.preflight.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(netburrow_core::text!("正在检查…", "Checking…"));
            });
            ui.add_space(8.0);
        }
        if let Some((settings, report)) = &self.preflight_report {
            if !settings.same_connection(&self.settings) {
                widgets::banner(ui, Tone::Warn, netburrow_core::text!("设置已修改。以下是上次检查结果，请重新检查当前设置。", "Settings changed. The results below are from a previous check. Run a new check."), false);
                ui.add_space(6.0);
            }
            for check in &report.checks {
                let level = match check.level {
                    CheckLevel::Passed => widgets::Check::Pass,
                    CheckLevel::Info => widgets::Check::Info,
                    CheckLevel::Warning => widgets::Check::Warn,
                    CheckLevel::Failed => widgets::Check::Fail,
                };
                widgets::check_row(ui, level, &check.name, &check.detail);
            }
        }
    }

}
