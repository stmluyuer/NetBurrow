//! 只有新连接证明本轮可双向往返后，才通知旧连接的唯一所有者开始观察。

use std::{
    io,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use netburrow_protocol::{Message, random_epoch};
use tokio::{io::{AsyncRead, AsyncWrite}, sync::{Mutex, Notify}};

use crate::{MAX_HANDSHAKE_BODY, State, increment, read_tcp_message_limited, write_tcp_message};

const PROOF_TIMEOUT: Duration = Duration::from_millis(1500);
const QUIET_PERIOD: Duration = Duration::from_millis(1200);

#[derive(Default, PartialEq)]
enum Phase {
    #[default]
    Ordinary,
    Offered,
    Enabled,
    Challenging(u64),
    Observing,
    Conflict,
}

#[derive(Default)]
pub(crate) struct Handover {
    phase: Phase,
    signal: Arc<Notify>,
}

impl Handover {
    pub fn offered(&mut self) {
        if self.phase == Phase::Ordinary {
            self.phase = Phase::Offered;
        }
    }

    pub fn enable(&mut self) {
        if self.phase == Phase::Offered {
            self.phase = Phase::Enabled;
        }
    }

    pub fn negotiated(&self) -> bool {
        !matches!(self.phase, Phase::Ordinary | Phase::Offered)
    }

    pub fn attached(&mut self) {
        // 代次更换后，上一读循环没有来得及消费的信号不能唤醒新连接。
        self.signal = Arc::new(Notify::new());
        if self.negotiated() {
            self.phase = Phase::Enabled;
        }
    }

    pub fn progress(&mut self) -> bool {
        if matches!(self.phase, Phase::Challenging(_) | Phase::Observing) {
            self.phase = Phase::Conflict;
            return true;
        }
        false
    }

    pub fn observe(&self) -> impl Future<Output = ()> + Send + 'static + use<> {
        let signal = self.signal.clone();
        async move {
            signal.notified().await;
            tokio::time::sleep(QUIET_PERIOD).await;
        }
    }

    // 调用者在同一次持锁中已核对凭据、连续确认窗口和 attached 状态。
    pub fn begin(&mut self, generation: u64) -> io::Result<Option<Proof>> {
        if self.phase != Phase::Enabled {
            return Ok(None);
        }
        let challenge = random_epoch()?;
        if challenge == 0 {
            return Ok(None);
        }
        self.phase = Phase::Challenging(challenge);
        Ok(Some(Proof { generation, challenge }))
    }
}

pub(crate) struct Proof {
    generation: u64,
    challenge: u64,
}

impl Proof {
    /// 返回的布尔值只表示新流可以追加完整的 pending 答复，不代表交接成功。
    pub async fn exchange(
        self,
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
        state: &Mutex<State>,
        client_id: u64,
        received: u64,
    ) -> bool {
        let challenge = self.challenge;
        let deadline = tokio::time::Instant::now() + PROOF_TIMEOUT;
        let response = tokio::time::timeout_at(deadline, async {
            write_tcp_message(stream, &Message::Ping(challenge)).await?;
            read_tcp_message_limited(stream, MAX_HANDSHAKE_BODY).await
        }).await;
        // 超时可能恰好停在 Ping 半帧或 TLS flush。即使超时后同时取到了应答，
        // 也不得把它算成本轮证明；异常流一律直接关闭，不再追加新帧。
        let can_reply = tokio::time::Instant::now() < deadline && matches!(&response, Ok(Ok(_)));
        let proved = can_reply && matches!(response, Ok(Ok(Message::Pong(reply))) if reply == challenge);
        let mut locked = state.lock().await;
        let Some(client) = locked.clients.get_mut(&client_id) else { return can_reply };
        if client.generation != self.generation || client.handover.phase != Phase::Challenging(challenge) {
            return can_reply;
        }
        if !proved
            || client.detached_until.is_some()
            || client.resume_failed.load(Ordering::Acquire)
            || *client.closing.borrow()
            || !client.window.lock().unwrap_or_else(|p| p.into_inner()).can_resume(received)
        {
            client.handover.phase = Phase::Enabled;
            increment(&locked.stats.handover_unproved);
            return can_reply;
        }
        client.handover.phase = Phase::Observing;
        client.handover.signal.notify_one();
        increment(&locked.stats.handover_confirmed);
        locked.stats.event("INFO", "handover_confirmed", move || {
            format!("client={client_id} generation={}", self.generation)
        });
        can_reply
    }
}
