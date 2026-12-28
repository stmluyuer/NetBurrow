//! 原版组：协调链只发布成员事实、短许可和有界帧，不拥有逐对交付进度。
use crate::{LocalInvitation, RouteKind};
use netburrow_protocol::{MemberStatus, Packet, Peer, PeerStatus, delivery::Lane};
use std::{
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Policy {
    pub revision: u64,
    pub smart: bool,
}

/// 每个双方许可期的通信门。控制读任务在发现断线、退出或撤销的当刻收紧，
/// 不必排在旧 IPC / 兼容消息后等主循环。此门只能单向收紧，恢复必须换门。
#[derive(Default)]
struct Gate {
    state: AtomicU8,
    commit: Mutex<()>,
}

#[derive(Clone, Default)]
pub(crate) struct Authority(Arc<Gate>);

impl Authority {
    /// 撤权与最终非阻塞发送必须有确定的先后；不持此锁等待网络可写。
    pub fn sending(&self) -> MutexGuard<'_, ()> {
        self.0.commit.lock().unwrap_or_else(|p| p.into_inner())
    }
    pub fn freeze(&self) {
        let _commit = self.sending();
        self.0.state.fetch_max(1, Ordering::AcqRel);
    }
    pub fn close(&self) {
        let _commit = self.sending();
        self.0.state.store(2, Ordering::Release);
    }
    pub fn open(&self) -> bool {
        self.0.state.load(Ordering::Acquire) == 0
    }
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// 比较“含休眠”与“仅唤醒”两只系统时钟的差值。短暂休眠也要重新确认许可，
/// 而非仅以 15 秒墙钟兜底；取样跨时钟跳变或无法确定时一律不沿用之前的许可。
#[derive(Clone, Copy)]
pub(crate) struct Awake(Option<i128>);

impl Awake {
    pub fn now() -> Self {
        for _ in 0..3 {
            let Some((before, awake, after)) = Self::read() else { break };
            if after >= before && after - before <= 500_000 {
                return Self(Some(before + (after - before) / 2 - awake));
            }
        }
        Self(None)
    }

    pub fn valid(&self) -> bool {
        matches!((self.0, Self::now().0), (Some(a), Some(b)) if a.abs_diff(b) <= 1_000_000)
    }

    #[cfg(windows)]
    fn read() -> Option<(i128, i128, i128)> {
        use windows_sys::Win32::System::WindowsProgramming::{QueryInterruptTime, QueryUnbiasedInterruptTime};
        let (mut before, mut awake, mut after) = (0, 0, 0);
        // 两者分别返回计入和扣除休眠的同一中断计数，单位为 100 ns。
        unsafe {
            QueryInterruptTime(&mut before);
            if QueryUnbiasedInterruptTime(&mut awake) == 0 { return None; }
            QueryInterruptTime(&mut after);
        }
        Some((i128::from(before) * 100, i128::from(awake) * 100, i128::from(after) * 100))
    }

    #[cfg(target_os = "macos")]
    fn read() -> Option<(i128, i128, i128)> {
        fn nanos(clock: libc::clockid_t) -> Option<i128> {
            let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            if unsafe { libc::clock_gettime(clock, &mut ts) } != 0 { return None; }
            Some(i128::from(ts.tv_sec) * 1_000_000_000 + i128::from(ts.tv_nsec))
        }
        Some((nanos(libc::CLOCK_MONOTONIC_RAW)?, nanos(libc::CLOCK_UPTIME_RAW)?,
              nanos(libc::CLOCK_MONOTONIC_RAW)?))
    }
}

#[derive(Clone)]
pub(crate) struct Grant {
    pub local: u64,
    pub remote: u64,
    pub expires: Instant,
    pub authority: Authority,
    issued: SystemTime,
    remaining: Duration,
    awake: Awake,
}

impl Grant {
    pub fn new(local: u64, remote: u64, expires: Instant, authority: Authority) -> Self {
        // expires 已从请求发送时算起。把墙钟上限也固定在受保护应答的接收时刻，
        // 不能在主循环取到事件时重新起算，尤其不能把休眠算成额外的协商时间。
        let issued = SystemTime::now();
        let remaining = expires.saturating_duration_since(Instant::now());
        Self { local, remote, expires, authority, issued, remaining, awake: Awake::now() }
    }

    pub fn live(&self) -> bool {
        self.authority.0.state.load(Ordering::Acquire) != 2
            && self.remaining <= Duration::from_secs(15)
            && Instant::now() < self.expires
            && self.issued.elapsed().is_ok_and(|age| age < self.remaining)
            && self.awake.valid()
    }

    pub fn negotiable(&self) -> bool {
        self.authority.open() && self.live()
    }
}

#[derive(Clone)]
pub(crate) struct RoomMember {
    pub peer: Peer,
    /// 只用于淘汰该方向旧控制任务和中继质量样本，不用于逐对编号。
    pub connection: u64,
    /// 旧端仅用兼容中继；本地房恒为 false。
    pub compatible: bool,
    pub online: bool,
    pub smart: bool,
}

pub(crate) enum RoomCommand {
    Bind { steam_id: u64, epoch: u64 },
    Status(MemberStatus),
    Ready { from: Peer, to: Peer },
    Signal { peer: u64, local: u64, remote: u64, grant: Grant, bytes: Vec<u8> },
    Data { peer: u64, lane: Lane, bytes: Vec<u8>, proof: crate::pairs::WriteProof },
    Compat(Packet),
    RenewInvite,
}

pub(crate) enum RoomEvent {
    Members { own: u64, peers: Vec<RoomMember> },
    Statuses(Vec<PeerStatus>),
    Grant { peer: u64, grant: Option<Grant> },
    Ready { from: Peer, to: Peer },
    Signal { peer: u64, local: u64, remote: u64, bytes: Vec<u8> },
    Data { peer: u64, bytes: Vec<u8> },
    Compat(Packet),
    Invitation(LocalInvitation),
    InvitationUnavailable(String),
    Notice { peer: Option<u64>, detail: String },
    Ping(u64),
    Written { packets: u64, bytes: u64 },
    Disconnected,
    Recovered,
    Rejoined,
    Failed(String),
}

pub(crate) enum DirectCommand {
    Grant { own: u64, peer: u64, grant: Option<Grant> },
    Offline(bool),
    PeerOffline { peer: u64, offline: bool },
    Signal { peer: u64, local: u64, remote: u64, bytes: Vec<u8> },
    Data { peer: u64, generation: u64, lane: Lane, bytes: Vec<u8>, proof: crate::pairs::WriteProof },
}

pub(crate) enum DirectEvent {
    Up { peer: u64, local: u64, remote: u64, generation: u64, kind: RouteKind },
    Down { peer: u64, generation: u64 },
    Signal { peer: u64, local: u64, remote: u64, grant: Grant, bytes: Vec<u8> },
    Data { peer: u64, generation: u64, bytes: Vec<u8> },
    Notice { peer: u64, local: u64, remote: u64, detail: String },
}
