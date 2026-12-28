use netburrow_core::Phase;
use netburrow_core::lan::{LanPhase, LanRole, LanSnapshot};
use crate::lan_ui::lan_host_recovering;
use std::time::{Duration, Instant};

pub struct Notification {
    pub title: &'static str,
    pub body: &'static str,
    pub warning: bool,
}

#[derive(Default)]
pub struct Notifications {
    previous: Phase,
    last_ready: Option<Instant>,
    last_warning: Option<Instant>,
    original_recovery: Option<netburrow_core::Finding>,
    lan: LanFacts,
    lan_warning: Option<Instant>,
}

impl Notifications {
    pub fn reset_original(&mut self) {
        self.previous = Phase::Stopped;
        self.original_recovery = None;
        self.last_ready = None;
        self.last_warning = None;
    }

    pub fn reset_lan(&mut self) {
        self.lan = LanFacts::default();
        self.lan_warning = None;
    }

    pub fn update_lan(&mut self, snapshot: &LanSnapshot, host_resumed: bool, enabled: bool, now: Instant) -> Option<Notification> {
        let connected = snapshot.phase == LanPhase::Connected;
        let hosting = snapshot.role == LanRole::Host;
        let direct = snapshot.direct;
        let host_recovering = !direct && !hosting && lan_host_recovering(snapshot);
        let public_ready = direct && connected && snapshot.public_endpoint.is_some();
        let forwarding_ready = public_ready || (!direct && connected && snapshot.route_ready && !host_recovering);
        let facts = LanFacts {
            phase: snapshot.phase,
            hosting,
            has_host: snapshot.room.is_some(),
            host_recovering,
            guest_ready: !direct && forwarding_ready && !hosting && snapshot.guest_listening,
            public_ready,
            recovered: forwarding_ready && (snapshot.recovered || host_resumed),
            members: snapshot.members.len(),
            no_reply: connected && hosting && snapshot.observation.sent && !snapshot.observation.received,
            unreachable: connected && hosting && snapshot.observation.unreachable,
        };
        let previous = std::mem::replace(&mut self.lan, facts);
        if !enabled {
            return None;
        }

        let (body, warning) = if (facts.phase == LanPhase::Recovering || facts.phase == LanPhase::Failed)
            && previous.phase == LanPhase::Connected
        {
            (netburrow_core::text!("转发通道中断，请打开 NetBurrow 查看恢复进度。", "Forwarding was interrupted. Open NetBurrow to check recovery."), true)
        } else if facts.recovered && !previous.recovered {
            let message = if direct {
                netburrow_core::text!("公网转发已恢复。若游戏已断线，请朋友按当前公网地址重新加入。", "Public forwarding was restored. If the game disconnected, ask friends to rejoin using the current public address.")
            } else {
                netburrow_core::text!("通道已恢复。若游戏仍断线，使用「重连游戏」。", "Forwarding was restored. If the game is still disconnected, select Reconnect Game.")
            };
            (message, false)
        } else if facts.public_ready && !previous.public_ready {
            (netburrow_core::text!("公网转发已开启，可在 NetBurrow 复制公网 IP 和端口。", "Public forwarding is on. Copy the public IP and port in NetBurrow."), false)
        } else if connected && facts.host_recovering && !previous.host_recovering {
            if snapshot.guest_listening {
                (netburrow_core::text!("等待原房主恢复连接，已保留本地端口。", "Waiting for the original host to reconnect. Your local port is retained."), true)
            } else {
                (netburrow_core::text!("等待原房主恢复连接。", "Waiting for the original host to reconnect."), true)
            }
        } else if !direct && connected && !facts.hosting && !previous.hosting && previous.has_host && !facts.has_host {
            (netburrow_core::text!("房主已离开，仍在联机组内等待开房。", "The host left. You are still in the group, waiting for a host."), true)
        } else if facts.guest_ready && !previous.guest_ready {
            (netburrow_core::text!("房主转发通道就绪。待房主在游戏中开房后加入。", "Host forwarding is ready. Join after the host opens the room in the game."), false)
        } else if !direct && connected && facts.hosting && facts.members > previous.members {
            (netburrow_core::text!("有队友加入 LAN 联机组。", "A teammate joined the LAN group."), false)
        } else if (facts.unreachable && !previous.unreachable) || (facts.no_reply && !previous.no_reply) {
            if self.lan_warning.is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(30)) {
                return None;
            }
            self.lan_warning = Some(now);
            if facts.unreachable {
                (netburrow_core::text!("房主目标端口不可达，请核对游戏端口。", "The host target port is unreachable. Check the game port."), true)
            } else if direct {
                (netburrow_core::text!("收到公网数据，尚未观察到游戏回包。", "Public traffic arrived. No game reply has been observed yet."), true)
            } else {
                (netburrow_core::text!("已收到队友数据，尚未观察到游戏回包。", "Teammate traffic arrived, with no game reply observed yet."), true)
            }
        } else {
            return None;
        };
        Some(Notification { title: netburrow_core::text!("NetBurrow LAN 扩展", "NetBurrow LAN extension"), body, warning })
    }

    pub fn update_original(&mut self, phase: Phase, snapshot: &netburrow_core::Snapshot, enabled: bool, now: Instant) -> Option<Notification> {
        if phase != Phase::Stopped && let Some((finding, title, body)) = snapshot.trusted_recovery_notice(now) {
            // 游戏可一直处于 Ready。独立观察中继失联和最后一条短授权直连的失效，
            // 避免反复提示或恢复后再弹一次“本机游戏已接入”。
            self.previous = phase;
            let previous = self.original_recovery.replace(finding);
            if !enabled || previous == Some(finding) { return None; }
            let escalated = previous == Some(netburrow_core::Finding::Attention)
                && finding == netburrow_core::Finding::Interrupted;
            if !escalated && self.last_warning.is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(30)) {
                return None;
            }
            self.last_warning = Some(now);
            return Some(Notification { title, body, warning: true });
        }
        if self.original_recovery.is_some() && snapshot.trusted
            && matches!(phase, Phase::Ready | Phase::WaitingForGame | Phase::Attaching)
        {
            // 确认重新入组和实际收到新心跳是两步；都不能直接宣告对局恢复。
            self.previous = phase;
            if snapshot.recovery.awaiting_pong() || snapshot.relay_recovering { return None; }
            self.original_recovery = None;
            if enabled && snapshot.last_pong_at.is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(3)) {
                return Some(Notification {
                    title: netburrow_core::text!("NetBurrow · 安全中继已恢复", "NetBurrow · Secure relay restored"),
                    body: if snapshot.ipc_recovering {
                        netburrow_core::text!("本机游戏通信仍在恢复，请先保留游戏。", "Your local game link is still recovering. Keep the game open.")
                    } else {
                        netburrow_core::text!("请在工具中核对各成员的路径，再在游戏内确认进度。", "Check each peer’s path in NetBurrow and confirm progress in the game.")
                    },
                    warning: false,
                });
            }
            return None;
        }
        self.update(phase, enabled, now)
    }

    pub fn update(&mut self, phase: Phase, enabled: bool, now: Instant) -> Option<Notification> {
        self.original_recovery = None;
        let previous = std::mem::replace(&mut self.previous, phase);
        if !enabled || previous == phase {
            return None;
        }
        let notice = if phase == Phase::Ready {
            Notification {
                title: netburrow_core::text!("NetBurrow · 本机游戏已接入", "NetBurrow · Your game is attached"),
                body: netburrow_core::text!("在同组成员中确认好友也已接入，再到游戏里邀请。", "Check that your friends are attached in Group members, then invite them in the game."),
                warning: false,
            }
        } else if phase == Phase::Failed {
            Notification {
                title: netburrow_core::text!("NetBurrow 连接失败", "NetBurrow connection failed"),
                body: netburrow_core::text!("打开 NetBurrow 查看原因和处理步骤。", "Open NetBurrow for details and next steps."),
                warning: true,
            }
        } else if phase == Phase::Connecting
            && matches!(
                previous,
                Phase::Ready | Phase::WaitingForGame | Phase::Attaching | Phase::RestartRequired
            )
        {
            Notification {
                title: netburrow_core::text!("NetBurrow 连接中断", "NetBurrow disconnected"),
                body: netburrow_core::text!("正在重连。请保留游戏，打开 NetBurrow 查看进度。", "Reconnecting. Keep the game open and check NetBurrow for progress."),
                warning: true,
            }
        } else if phase == Phase::RestartRequired
            && matches!(previous, Phase::Ready | Phase::Attaching)
        {
            Notification {
                title: netburrow_core::text!("NetBurrow 游戏接入异常", "NetBurrow game attachment failed"),
                body: netburrow_core::text!("打开 NetBurrow 查看原因，处理后从 Steam 重开游戏。", "Open NetBurrow for details, resolve the issue, then restart the game from Steam."),
                warning: true,
            }
        } else {
            return None;
        };
        let last = if notice.warning {
            &mut self.last_warning
        } else {
            &mut self.last_ready
        };
        if last.is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(30)) {
            return None;
        }
        *last = Some(now);
        Some(notice)
    }
}

#[derive(Clone, Copy, Default)]
struct LanFacts {
    phase: LanPhase,
    hosting: bool,
    has_host: bool,
    host_recovering: bool,
    guest_ready: bool,
    public_ready: bool,
    recovered: bool,
    members: usize,
    no_reply: bool,
    unreachable: bool,
}
