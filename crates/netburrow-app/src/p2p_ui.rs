//! 原版的两个房间入口。LAN 扩展不使用这里的授权、邀请或连接状态。
use super::*;
use netburrow_core::{
    Cancellation, Interface, LocalInvitation, Room, StartRequest, TrustedServer,
    p2p_settings::{self, Entry, Preferences},
    text as tr, text_format as trf,
};
use std::thread::JoinHandle;

mod panel;

struct Checking {
    request: StartRequest,
    cancel: Cancellation,
    worker: JoinHandle<()>,
}

enum Prompt {
    Import(TrustedServer),
    Smart(StartRequest),
    Local(StartRequest),
    Leave { switch_to_local: Option<bool>, relay_only: bool },
}

#[derive(Default)]
pub(super) struct Rooms {
    pub(super) local: bool,
    prefs: Preferences,
    legacy: Option<(String, String)>,
    // 入口变化后使用新的文本编辑状态，Ctrl+Z 不能把上个可信入口的组码带进明文表单。
    pub(super) editor_generation: u64,
    stored_error: Option<String>,
    adapters: Vec<Interface>,
    adapter_error: Option<String>,
    online_ip: Option<Interface>,
    local_ip: Option<Interface>,
    join: bool,
    invitation: String,
    prompt: Option<Prompt>,
    batch: u64,
    checking: Option<Checking>,
    awaiting_join: bool,
}

impl Rooms {
    pub(super) fn load(settings: &mut Settings, preview: bool) -> Self {
        let mut rooms = Self::default();
        if preview {
            return rooms;
        }
        match Preferences::load() {
            Ok(prefs) => {
                rooms.prefs = prefs;
                if rooms.trusted() {
                    rooms.apply_trust(settings);
                }
            }
            Err(error) => rooms.stored_error = Some(error),
        }
        rooms
    }

    pub(super) fn trusted(&self) -> bool {
        self.prefs.entry == Entry::Trusted
    }

    #[cfg(windows)]
    pub(super) fn unsaved_input(&self, current: &Settings, saved: &Settings) -> bool {
        if !self.invitation.is_empty() || self.stored_error.is_some()
            || current.display_name != saved.display_name
        {
            return true;
        }
        // 可信入口会把原有服务器和组码临时收进 legacy。不能拿可信服务器地址
        // 直接与 settings.json 中保留的旧地址比较，否则每次更新都误报未保存。
        if let Some((server, group)) = &self.legacy {
            if *server != saved.server || *group != saved.group { return true; }
            let remembered = self.prefs.server.as_ref().and_then(|s| s.history_key().ok())
                .and_then(|key| current.recent_connections.iter().find(|entry| entry.server == key))
                .map(|entry| entry.group.as_str()).unwrap_or_default();
            return current.group != remembered;
        }
        current.server != saved.server || current.group != saved.group
    }

    pub(super) fn entry_selected(&self) -> bool {
        self.prefs.entry != Entry::Choose
    }

    pub(super) fn has_legacy_server(&self) -> bool {
        !self.local && self.prefs.entry == Entry::Legacy
    }

    pub(super) fn recent_visible(&self, item: &netburrow_core::RecentConnection) -> bool {
        match self.prefs.entry {
            Entry::Trusted => {
                self.prefs.server.as_ref().and_then(|s| s.history_key().ok()).is_some_and(|key| key == item.server)
            }
            Entry::Legacy => !item.server.contains('/'),
            Entry::Choose => false,
        }
    }

    pub(super) fn recent_label<'a>(&'a self, item: &'a netburrow_core::RecentConnection) -> &'a str {
        if self.trusted()
            && let Some(server) = &self.prefs.server
        {
            &server.address
        } else {
            &item.server
        }
    }

    fn apply_trust(&mut self, settings: &mut Settings) {
        let Some(server) = &self.prefs.server else {
            return;
        };
        if self.legacy.is_none() {
            self.legacy = Some((settings.server.clone(), settings.group.clone()));
        }
        settings.server.clone_from(&server.address);
        settings.group = server
            .history_key()
            .ok()
            .and_then(|key| settings.recent_connections.iter().find(|r| r.server == key))
            .map(|r| r.group.clone())
            .unwrap_or_default();
    }

    fn refresh(&mut self) {
        self.adapter_error = None;
        self.adapters = match netburrow_core::interfaces() {
            Ok(items) => items,
            Err(error) => {
                self.adapter_error = Some(error);
                Vec::new()
            }
        };
        if self.local {
            self.adapters.retain(netburrow_core::local_eligible);
        }
        if self.local && !self.local_ip.as_ref().is_some_and(|ip| self.adapters.contains(ip)) {
            self.local_ip = match self.adapters.as_slice() {
                [only] => Some(only.clone()),
                _ => None,
            };
        }
        // 不可把失效的手选范围自动改为“全部”。
    }

    pub(super) fn begin(&mut self, request: StartRequest, cancel: Cancellation, worker: JoinHandle<()>) {
        self.checking = Some(Checking { request, cancel, worker });
    }

    pub(super) fn current(&self, snapshot: &Snapshot) -> bool {
        snapshot.batch == self.batch
    }

    pub(super) fn finish_check(&mut self) -> Option<StartRequest> {
        let checking = self.checking.take()?;
        let joined = checking.worker.join().is_ok();
        (joined && !checking.cancel.is_cancelled()).then_some(checking.request)
    }

    pub(super) fn stop(&mut self) {
        self.batch = self.batch.wrapping_add(1);
        self.prompt = None;
        self.awaiting_join = false;
        if let Some(checking) = self.checking.take() {
            // 先关闭网络等待和继续提交的权利，再回收独占 runtime 的线程。
            checking.cancel.cancel();
            let _ = checking.worker.join();
        }
    }

    fn draft(&self, source: &Settings) -> Result<StartRequest, String> {
        let mut settings = source.clone();
        settings.recent_connections.clear();
        let room = if self.local {
            settings.server.clear();
            settings.group.clear();
            settings.transport = Transport::Tcp;
            let invite = self.join.then(|| LocalInvitation::parse(&self.invitation)).transpose()?;
            let interface = self.local_ip.clone().ok_or(tr!(
                "请先选择物理或虚拟局域网的网卡。",
                "Select a physical or virtual LAN adapter first."
            ))?;
            Room::Local { interface, invite }
        } else {
            match self.prefs.entry {
                Entry::Choose => {
                    return Err(tr!(
                        "请先导入可信配置，或明确选择原有服务器。",
                        "Import a trusted configuration or choose a legacy server first."
                    )
                    .into());
                }
                Entry::Legacy => Room::Legacy,
                Entry::Trusted => {
                    let server = self
                        .prefs
                        .server
                        .clone()
                        .ok_or(tr!("请先导入可信配置。", "Import a trusted configuration first."))?;
                    let interface = self.online_ip.clone();
                    let smart = self.prefs.smart(&settings.group, interface.as_ref());
                    settings.transport = Transport::Tcp;
                    Room::Trusted { server, smart, interface }
                }
            }
        };
        Ok(StartRequest { batch: self.batch, settings, room })
    }

    pub(super) fn matches(&self, old: &StartRequest, settings: &Settings) -> bool {
        if self.batch != old.batch {
            return false;
        }
        let Ok(next) = self.draft(settings) else {
            return false;
        };
        if !old.settings.same_connection(&next.settings)
            || old.settings.group.trim() != next.settings.group.trim()
        {
            return false;
        }
        match (&old.room, &next.room) {
            (Room::Legacy, Room::Legacy) => true,
            (Room::Trusted { server, interface, smart }, Room::Trusted { server: s, interface: i, smart: p }) => {
                s == server && i == interface && p == smart
            }
            (Room::Local { interface, invite }, Room::Local { interface: i, invite: v }) => {
                interface == i && invite == v
            }
            _ => false,
        }
    }
}

impl NetBurrowApp {
    pub(super) fn check_original(&mut self, start_after: bool) {
        self.p2p.batch = self.p2p.batch.wrapping_add(1);
        self.preflight_report = None;
        match self.p2p.draft(&self.settings) {
            Ok(request) if self.local_only() && start_after => {
                self.p2p.prompt = Some(Prompt::Local(request));
            }
            Ok(request) => self.run_check(start_after, request),
            Err(error) => self.notice = Some(error),
        }
    }

    pub(super) fn activate_original(&mut self, request: StartRequest) {
        if !self.connection_editable() || self.lan_selected() || !self.p2p.matches(&request, &self.settings) {
            return;
        }
        if matches!(&request.room, Room::Legacy) && !self.requires_explicit_save {
            if let Err(error) = netburrow_core::save_settings(&self.settings) {
                self.notice =
                    Some(trf!("设置保存失败，未连接：{error}", "Could not save settings. Not connected: {error}"));
                return;
            }
            self.config_error = None;
            self.requires_explicit_save = false;
            self.saved_settings = self.settings.clone();
        }
        // 旧设置落盘时托盘线程仍可能收到停止，不能等到下帧才撤销启动权。
        if !self.connection_editable() { return; }
        match Client::start_request(request) {
            Ok(client) => {
                self.last_snapshot = client.snapshot();
                self.client = Some(client);
                self.active_settings = Some(self.settings.clone());
                self.p2p.awaiting_join = !self.p2p.local && !self.requires_explicit_save;
                self.notice = None;
                // 不在入口表单中保留已经交给本地房的入场凭据。
                if self.p2p.local {
                    self.p2p.invitation.clear();
                }
            }
            Err(error) => {
                netburrow_core::diagnostics::record("ERROR", "enable failed", "Original multiplayer did not start");
                self.notice = Some(trf!("无法连接：{error}", "Could not connect: {error}"));
            }
        }
    }

    pub(super) fn remember_original_join(&mut self) {
        if !self.p2p.awaiting_join
            || self.stop_requested.load(Ordering::Acquire)
            || self.quit_requested.load(Ordering::Acquire)
            || matches!(self.last_snapshot.phase, Phase::Stopped | Phase::Failed)
            || self.p2p.local
            || self.p2p.batch != self.last_snapshot.batch
            || !self.client.as_ref().is_some_and(|c| !c.is_finished())
            || !self.last_snapshot.peers.iter().any(|p| p.is_self)
        {
            return;
        }
        self.p2p.awaiting_join = false;
        let saved = if self.p2p.trusted() {
            let Some(server) = &self.p2p.prefs.server else {
                return;
            };
            server.remember_join(&mut self.settings)
        } else {
            let mut next = self.settings.clone();
            next.remember_connection();
            netburrow_core::save_recent_connections(&next.recent_connections)
                .map(|_| self.settings.recent_connections = next.recent_connections)
        };
        if saved.is_err() {
            self.notice = Some(
                tr!("已入组，最近记录未能保存。", "Joined the group, but recent history could not be saved.")
                    .into(),
            );
        } else if self.p2p.trusted() {
            self.saved_settings.display_name.clone_from(&self.settings.display_name);
        }
    }

    fn save_entry(&mut self, change: Option<bool>) {
        if self.smoke_test.is_some() {
            return;
        }
        self.p2p.stored_error = self.p2p.prefs.save().err().map(|error| match change {
            Some(true) => trf!("本次允许智能直连。{error}", "Smart direct is allowed this time. {error}"),
            Some(false) => trf!(
                "本次仅用中继。{error} 下次可能仍允许直连，请在连接前核对。",
                "Relay only this time. {error} Direct may still be allowed next launch. Check before connecting."
            ),
            None => error,
        });
    }

    fn select_entry(&mut self, entry: Entry, new: Option<TrustedServer>) {
        if !self.connection_editable() {
            return;
        }
        self.p2p.prefs.entry = entry;
        self.p2p.editor_generation = self.p2p.editor_generation.wrapping_add(1);
        if let Some(server) = new {
            self.p2p.prefs.replace_server(server);
        }
        if self.p2p.trusted() {
            self.p2p.apply_trust(&mut self.settings);
        } else if let Some((server, group)) = self.p2p.legacy.take() {
            self.settings.server = server;
            self.settings.group = group;
        }
        self.p2p.online_ip = None;
        self.view.history_open = false;
        self.view.history_filter.clear();
        self.view.history_selection = None;
        self.edit_server = false;
        self.preflight_report = None;
        self.notice = None;
        // 导入失败或未完成时只锁住本窗口，不要改写此前的持久配置。
        if entry != Entry::Choose { self.save_entry(None); }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn imported_legacy_settings(&mut self) {
        // 已确认导入的是旧版槽位；不要把它配到已选 TLS 身份，也不自动改走明文。
        self.p2p.legacy = None;
        self.select_entry(Entry::Choose, None);
        self.save_entry(None);
    }

    fn set_policy(&mut self, enabled: bool) {
        if !self.trusted_online() {
            return;
        }
        let mut next = self.p2p.prefs.clone();
        if let Err(error) = next.set_smart(&self.settings.group, self.p2p.online_ip.as_ref(), enabled) {
            self.notice = Some(error);
            return;
        }
        // 即使文件不可写，也不能让本次已撤回的许可继续生效。
        let mut forced_stop = false;
        if let Some(client) = &self.client {
            let revision = self.last_snapshot.policy_revision.saturating_add(1);
            if let Err(error) = client.set_smart(self.p2p.batch, revision, enabled) {
                self.notice = Some(error);
                if enabled {
                    return;
                }
                self.stop();
                forced_stop = true;
            } else {
                self.last_snapshot = client.snapshot();
            }
        }
        self.p2p.prefs = next;
        self.preflight_report = None;
        self.save_entry(Some(enabled));
        if forced_stop {
            self.notice = Some(tr!("未能向当前房间提交撤回，已停止联机。重连前请核对偏好。", "Withdrawal could not reach this room. Networking stopped. Review preferences before reconnecting.").into());
        } else if !enabled {
            self.notice = Some(
                tr!(
                    "本次仅用中继。已向队友公开的地址无法收回。",
                    "Relay only. Addresses already shared with peers cannot be withdrawn."
                )
                .into(),
            );
        } else {
            self.notice = None;
        }
    }

    pub(super) fn request_disconnect(&mut self) {
        if self.client.is_some() && Client::steam_hooked_game_running() {
            self.p2p.prompt = Some(Prompt::Leave { switch_to_local: None, relay_only: false });
        } else {
            self.stop();
        }
    }

    fn switch_room(&mut self, local: bool, relay_only: bool) {
        if self.client.is_some() || self.preflight.is_some() {
            self.stop();
        }
        self.p2p.local = local;
        self.p2p.invitation.clear();
        self.p2p.join = false;
        self.view.history_open = false;
        self.edit_server = false;
        self.preflight_report = None;
        self.notice = None;
        // 离开本地房后也要重新枚举，不能把私网过滤带到在线 ICE。
        self.p2p.refresh();
        if relay_only
            && self.trusted_online()
            && self.p2p.prefs.smart(&self.settings.group, self.p2p.online_ip.as_ref())
        {
            self.set_policy(false);
        }
    }
}
