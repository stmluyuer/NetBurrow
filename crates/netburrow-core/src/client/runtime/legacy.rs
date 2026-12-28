//! 明确选择旧服务器时的边界。公网仍用原格式，只有给本机 Hook 的远端
//! 代次是投影；原会话恢复保留它，重新入组即使游戏未退出也必须更换。
use super::*;
use netburrow_protocol::{is_reliable, local::Admission};

#[derive(Default)]
pub(super) struct Projection {
    next: u64,
    wire: Vec<Peer>,
    shown: Vec<Peer>,
    waiting: Option<Instant>,
}

impl Projection {
    pub(super) fn waiting_for_bind(&mut self) {
        self.waiting = Some(Instant::now());
    }

    pub(super) fn timed_out(&self) -> bool {
        self.waiting
            .is_some_and(|sent| sent.elapsed() >= Duration::from_secs(12))
    }

    pub(super) fn retire(&mut self, hook: &mut Hook) -> io::Result<()> {
        self.waiting = None;
        if !self.shown.is_empty() {
            self.replace(hook, Vec::new(), Vec::new())?;
        }
        Ok(())
    }

    pub(super) fn bound(&mut self, h: &mut Hook, peers: &[Peer]) -> io::Result<()> {
        let mut shown = Vec::new();
        let mut wire = Vec::new();
        let mut seen = HashSet::new();
        for peer in peers {
            if peer.steam_id == 0 || peer.epoch == 0 {
                continue;
            }
            if !seen.insert(peer.steam_id) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ambiguous Relay binding",
                ));
            }
            let epoch = if peer.steam_id == h.steam_id {
                h.epoch
            } else if let Some(i) = self.wire.iter().position(|old| old == peer) {
                self.shown[i].epoch
            } else {
                self.next = self
                    .next
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("local binding exhausted"))?;
                self.next
            };
            wire.push(peer.clone());
            shown.push(Peer {
                epoch,
                ..peer.clone()
            });
        }
        if shown != self.shown {
            self.replace(h, wire, shown)?;
        }
        self.waiting = None;
        Ok(())
    }

    fn replace(&mut self, h: &mut Hook, wire: Vec<Peer>, shown: Vec<Peer>) -> io::Result<()> {
        // 只清尚未编号的包。IPC 窗口仍先按序重放，名单作为新关系的屏障。
        h.input.retain_bindings(&shown);
        h.writer.queue.retain_bindings(&shown);
        if !matches!(
            h.writer.send(Message::Members(shown.clone()))?,
            Admission::Queued
        ) {
            return Err(io::Error::other("IPC member barrier rejected"));
        }
        h.failed
            .retain(|&(id, epoch)| shown.iter().any(|p| (p.steam_id, p.epoch) == (id, epoch)));
        self.wire = wire;
        self.shown = shown;
        Ok(())
    }

    pub(super) fn to_wire(&self, id: u64, epoch: u64) -> Option<u64> {
        let i = self
            .shown
            .iter()
            .position(|p| (p.steam_id, p.epoch) == (id, epoch))?;
        Some(self.wire[i].epoch)
    }

    pub(super) fn to_hook(&self, id: u64, epoch: u64) -> Option<u64> {
        let i = self
            .wire
            .iter()
            .position(|p| (p.steam_id, p.epoch) == (id, epoch))?;
        Some(self.shown[i].epoch)
    }

    pub(super) fn incoming(
        &self,
        mut packet: Packet,
        udp: bool,
        hook: &mut Option<Hook>,
    ) -> io::Result<()> {
        use crate::pairs::Acceptance;
        let id = packet.from;
        let Some(epoch) = self.to_hook(id, packet.source_epoch) else {
            return Ok(());
        };
        packet.source_epoch = epoch;
        let reliable = is_reliable(packet.send_type);
        match admit_to_hook(packet, Handoff::Legacy { udp }, &self.shown, hook) {
            Acceptance::Queued | Acceptance::Expired => {}
            _ if reliable => {
                // 旧入口没有逐对补发层，接纳失败要隔离当前关系，不能当作已交付。
                if let Some(h) = hook {
                    h.fail_peer(id, epoch)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
