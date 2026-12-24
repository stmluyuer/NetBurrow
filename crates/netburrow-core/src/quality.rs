use crate::{Finding, Phase, Snapshot, text};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    Pending,
    Normal,
    Unstable,
    Abnormal,
}

impl Snapshot {
    /// 首页、质量页和报告采用同一优先级。已停止或已确定失败时保留原有的接入操作指引。
    pub fn recovery_notice(&self, now: Instant) -> Option<(Finding, &'static str, &'static str)> {
        if matches!(self.phase, Phase::Stopped | Phase::Failed | Phase::RestartRequired) {
            return None;
        }
        if self.current_hook_health(now).is_some_and(|h| h.interface_changed) {
            return Some((Finding::Interrupted, text!("游戏接口发生变化", "Game interface changed"),
                text!("请保存诊断并核对游戏版本。", "Save diagnostics and check the game version.")));
        }
        if self.ipc_recovering {
            let title = if self.relay_recovering {
                text!("服务器和本机接入均在恢复", "Restoring both connections")
            } else if self.recovery.recently_restored(now) {
                text!("服务器已连上，正在恢复本机接入", "Relay back; restoring game link")
            } else {
                text!("正在恢复本机游戏接入", "Restoring the local game link")
            };
            return Some((Finding::Attention, title,
                text!("请先保留游戏，等待本机通信恢复。", "Keep the game open while the local link recovers.")));
        }
        if self.relay_recovering {
            let title = if self.recovery.waiting_for_release() {
                text!("已联系到服务器，等待原连接释放", "Relay reached; waiting for handoff")
            } else {
                text!("正在恢复服务器连接", "Reconnecting to the Relay")
            };
            return Some((Finding::Interrupted, title,
                text!("请先保留游戏，不必反复退组。", "Keep the game open. No need to leave the group.")));
        }
        if self.recovery.awaiting_pong()
            || self.last_pong_at.is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(5))
        {
            return Some((Finding::Attention, text!("正在确认服务器连接", "Checking the Relay connection"),
                text!("请先保留游戏，等待新的往返回复。", "Keep the game open while waiting for a fresh reply.")));
        }
        if self.phase == Phase::Attaching && self.recovery.recently_restored(now) {
            return Some((Finding::Info, text!("服务器已连上，正在恢复本机接入", "Relay back; restoring game link"),
                text!("请等待本机接入完成。", "Wait for the local game to attach.")));
        }
        None
    }
}

pub fn connection_quality(snapshot: &Snapshot, now: Instant) -> (Quality, &'static str) {
    if snapshot.phase == Phase::Stopped {
        return (Quality::Pending, crate::text!("启用后开始测量", "Measurement starts when you go online"));
    }
    if snapshot.phase == Phase::Failed {
        return (Quality::Abnormal, crate::text!("连接失败", "Connection failed"));
    }
    if snapshot.phase == Phase::RestartRequired {
        return (Quality::Abnormal, text!("本机游戏接入已停止，请按接入提示处理", "Local game link stopped. Follow the attachment instructions"));
    }
    if let Some((finding, title, _)) = snapshot.recovery_notice(now) {
        return (if finding == Finding::Info { Quality::Pending } else { Quality::Abnormal }, title);
    }
    if snapshot.phase == Phase::Connecting {
        return if snapshot.last_disconnect_at.is_some() {
            (Quality::Abnormal, crate::text!("连接中断，正在重连", "Disconnected. Reconnecting…"))
        } else {
            (Quality::Pending, crate::text!("等待连接", "Waiting for connection"))
        };
    }
    if snapshot.peer_faults > 0 {
        return (
            Quality::Abnormal,
            crate::text!("部分成员会话失败，请查看成员状态", "Some peer sessions failed. Check peer status"),
        );
    }
    if snapshot.ipc_slow {
        return (Quality::Unstable, crate::text!("游戏接入响应较慢，等待恢复", "Game connection is slow. Waiting for recovery"));
    }
    if snapshot.process_unknown {
        return (Quality::Unstable, crate::text!("暂时无法检查游戏状态，连接保持", "Game status unavailable; connection retained"));
    }
    if let Some(h) = snapshot.current_hook_health(now) {
        if h.queued_packets > 0
            && (h.oldest_ms >= 2000
                || h.queued_packets >= 3072
                || h.queued_bytes >= 6 * 1024 * 1024)
        {
            return (Quality::Unstable, crate::text!("游戏待读队列有积压", "Packets are queued for the game"));
        }
    }
    let Some(last_pong) = snapshot.last_pong_at else {
        return (Quality::Pending, crate::text!("等待延迟数据", "Waiting for latency data"));
    };
    let age = now.saturating_duration_since(last_pong);
    let Some(ping) = snapshot.ping_ms else {
        return (Quality::Pending, text!("等待延迟数据", "Waiting for latency data"));
    };
    if ping >= 300 {
        return (Quality::Abnormal, crate::text!("服务器延迟高", "High server latency"));
    }
    let spread = snapshot
        .rtt_samples
        .iter()
        .max()
        .copied()
        .unwrap_or(0)
        .saturating_sub(snapshot.rtt_samples.iter().min().copied().unwrap_or(0));
    if age >= Duration::from_secs(3) || ping >= 150 || spread >= 80 {
        return (Quality::Unstable, crate::text!("延迟偏高或波动较大", "Latency is high or unstable"));
    }
    if snapshot
        .last_disconnect_at
        .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(60))
    {
        return (Quality::Unstable, crate::text!("最近 60 秒内发生过断线", "Disconnected within the last 60 seconds"));
    }
    if snapshot.phase == Phase::Ready && snapshot.path_diagnostics.relay_supported
        && snapshot.path_diagnostics.peers.iter().any(|path| {
            path.supported && path.probe_timed_out && snapshot.peers.iter().any(|peer|
                !peer.is_self && peer.ready && peer.client_id == path.member)
        })
    {
        return (Quality::Unstable, crate::text!("有成员探测超时，请查看联机质量", "A peer probe timed out. See Quality"));
    }
    (Quality::Normal, crate::text!("本机到服务器的心跳与延迟正常", "Local Relay heartbeat and latency are normal"))
}
