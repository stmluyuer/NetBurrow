//! 每次启动冻结入组和网络边界；实时设置只有许可撤回/重授和本地邀请更新。
use super::*;
use crate::{Interface, LocalInvitation, TrustedServer, mesh::Policy, text};
use tokio::sync::{mpsc, watch};

#[derive(Clone)]
pub enum Room {
    Legacy,
    Trusted { server: TrustedServer, interface: Option<Interface>, smart: bool },
    Local { interface: Interface, invite: Option<LocalInvitation> },
}

#[derive(Clone)]
pub struct StartRequest {
    pub settings: Settings,
    pub batch: u64,
    pub room: Room,
}

impl StartRequest {
    pub fn validate(&self) -> Result<(), String> {
        match &self.room {
            Room::Legacy => self.settings.validate(),
            Room::Trusted { server, .. } => {
                self.settings.validate_local()?;
                crate::settings::parse_group(&self.settings.group)?;
                server.validate()
            }
            Room::Local { invite, interface } => {
                self.settings.validate_local()?;
                if !crate::local_eligible(interface) || !interface.present() {
                    return Err(text!("所选局域网接口已不可用，请刷新并重新选择。",
                        "The selected local adapter is unavailable. Refresh and select it again.").into());
                }
                if let Some(invitation) = invite {
                    invitation.validate()?;
                    if !interface.permits_local(invitation.endpoint) {
                        return Err(text!("邀请入口不在所选局域网的允许范围内。请核对双方网卡和路由。",
                            "The invitation is outside this local network. Check both adapters and routes.").into());
                    }
                }
                Ok(())
            }
        }
    }

    pub(super) fn policy(&self) -> Policy {
        let smart = match &self.room {
            Room::Trusted { smart, .. } => *smart,
            Room::Local { .. } => true,
            Room::Legacy => false,
        };
        Policy { revision: 1, smart }
    }
}

#[derive(Clone)]
pub struct Cancellation(watch::Sender<bool>);

impl Default for Cancellation {
    fn default() -> Self {
        Self(watch::channel(false).0)
    }
}

impl Cancellation {
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        let _ = receiver.wait_for(|cancelled| *cancelled).await;
    }
}

pub(crate) fn probe_request(request: &StartRequest, cancel: &Cancellation) -> Result<(), String> {
    let cancelled = || text!("已取消本次检查。", "Checks cancelled.").to_owned();
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let network = async {
        match &request.room {
            Room::Local { .. } => Ok(()),
            Room::Trusted { .. } => crate::online::probe(request).await,
            Room::Legacy => runtime::probe(&request.settings).await,
        }
    };
    // 取消网络 future 和它独占的 runtime，不留后台 Join / Status 任务再提交组码。
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| text!("无法启动自检。", "Cannot start checks.").to_owned())?;
    let result = rt.block_on(async {
        let mut network = std::pin::pin!(network);
        // 仅 biased select 不能阻止“取消已返回、先前一轮 poll 却刚解析完 DNS”
        // 后的 TCP 建连或组码写入。一次非阻塞推进与 cancel 在同一个门上排序；
        // Pending 立即放锁，取消不等网络到达，也不留自主发送组码的后台任务。
        let guarded = std::future::poll_fn(|cx| {
            let revoked = cancel.0.borrow();
            if *revoked {
                return std::task::Poll::Ready(Err(cancelled()));
            }
            std::future::Future::poll(network.as_mut(), cx)
        });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(cancelled()),
            result = tokio::time::timeout(std::time::Duration::from_secs(10), guarded) =>
                result.unwrap_or_else(|_| Err(text!("检查超时，请核对服务器和网络。", "Check timed out. Verify the server and network.").to_owned())),
        }
    });
    // 系统 DNS 解析可能仍在结束，放弃结果，不允许据此再启动 TCP。
    rt.shutdown_background();
    result
}

pub(super) struct Changes {
    pub policy: watch::Receiver<Policy>,
    pub renew: mpsc::Receiver<()>,
}

impl Client {
    pub fn start_request(request: StartRequest) -> Result<Self, String> {
        Self::start_inner(request.settings.clone(), Some(request))
    }

    /// watch 直达网络出口；不等磁盘写入、对端授权应答或主循环出队。
    pub fn set_smart(&self, batch: u64, revision: u64, smart: bool) -> Result<(), String> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !state.trusted
            || batch != state.batch
            || revision <= state.policy_revision
            || *self.stop.borrow()
            || self.is_finished()
        {
            return Err(text!(
                "当前房间或授权已变化，请重新查看。",
                "Room or permission changed. Check the current session."
            )
            .into());
        }
        self.policy.send_replace(Policy { revision, smart });
        state.policy_revision = revision;
        state.smart = smart;
        state.pairs.clear();
        let recovering = state.relay_recovering;
        for route in &mut state.routes {
            if route.kind != RouteKind::Compatible {
                route.allowed = false;
                route.kind = if recovering { RouteKind::Missing } else { RouteKind::Relay };
                route.note.clear();
            }
        }
        Ok(())
    }

    pub fn renew_invite(&self, batch: u64) -> Result<(), String> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.local_only
            && batch == state.batch
            && !*self.stop.borrow()
            && !self.is_finished()
            && self.renew.try_send(()).is_ok()
        {
            return Ok(());
        }
        Err(text!(
            "当前无法更新邀请，请确认房间仍可用。",
            "Cannot renew invitation. Check that the room is available."
        )
        .into())
    }
}
