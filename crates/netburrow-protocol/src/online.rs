//! 原版在线安全入口。ALPN 和内部版本各自显式协商；旧端从不接收此格式。
//! 仅 Roster 是有序的身份屏障；一次性租约、信令及投递副本不进逐跳窗口。
use crate::{Group, Peer, Token, delivery};
use std::{
    fmt,
    io::{self, Read},
};

pub const ALPN: &[u8] = b"netburrow-steam/2";
pub const MAX_SIGNAL: usize = 64 * 1024;
pub const LEASE: std::time::Duration = std::time::Duration::from_secs(15);
const MAX_MEMBERS: usize = 1024;
const VERSION: u8 = 2;

/// 兼容逐跳窗口中已经占号、关系随后失效的记录。仅用于该序号的恢复，
/// 双方均无游戏身份；旧端会按目标校验拒绝，新端只推进逐跳水位。
pub fn retired_record() -> crate::Packet {
    crate::Packet {
        from: 0, to: 0, source_epoch: 0, target_epoch: 0, channel: 0,
        send_type: 2, delivery: None, payload: Vec::new(),
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Member {
    pub peer: Peer,
    pub secure: bool,
    pub online: bool,
    /// 许可意向用于显示及淘汰旧结果，本身不能授权连接。
    pub smart: bool,
    pub revision: u64,
    pub connection: u64,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Roster {
    pub serial: u64,
    pub members: Vec<Member>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    pub id: u64,
    pub revision: u64,
    pub connection: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Permit {
    pub endpoint: Endpoint,
    /// 此方向连续双方授权的期号。相同的连接和偏好也可能经历失效、再许可。
    pub series: u64,
    pub valid_ms: u16,
}

impl Member {
    pub fn endpoint(&self) -> Endpoint {
        Endpoint { id: self.peer.client_id, revision: self.revision, connection: self.connection }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Frame {
    Check(Group),
    Verified {
        direct: bool,
    },
    Accepted {
        own: u64,
        key: Token,
        direct: bool,
    },
    /// 与首次加入或恢复响应直接相邻，不经过旧队列。
    Current(Roster),
    Roster(Roster),
    Lease {
        nonce: u64,
        revision: u64,
        smart: bool,
        targets: Vec<Endpoint>,
    },
    Permit {
        nonce: u64,
        own: Endpoint,
        others: Vec<Permit>,
    },
    Signal {
        from: Endpoint,
        to: Endpoint,
        series: u64,
        bytes: Vec<u8>,
    },
    Ready {
        from: Peer,
        to: Peer,
    },
    Data(Vec<u8>),
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 禁止给外层 Message 的 Debug 暴露协商材料和游戏内容。
        f.write_str("Online(<redacted>)")
    }
}

impl Frame {
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let mut out = vec![VERSION];
        match self {
            Self::Check(group) => {
                out.push(1);
                out.extend_from_slice(group);
            }
            Self::Verified { direct } => out.extend([2, u8::from(*direct)]),
            Self::Accepted { own, key, direct } => {
                out.push(3);
                number(&mut out, *own);
                out.extend_from_slice(key);
                out.push(u8::from(*direct));
            }
            Self::Current(roster) | Self::Roster(roster) => {
                out.push(if matches!(self, Self::Current(_)) { 4 } else { 5 });
                number(&mut out, roster.serial);
                length(&mut out, roster.members.len())?;
                for member in &roster.members {
                    peer(&mut out, &member.peer);
                    out.push(u8::from(member.secure));
                    out.push(u8::from(member.online));
                    out.push(u8::from(member.smart));
                    number(&mut out, member.revision);
                    number(&mut out, member.connection);
                }
            }
            Self::Lease { nonce, revision, smart, targets } => {
                out.push(6);
                number(&mut out, *nonce);
                number(&mut out, *revision);
                out.push(u8::from(*smart));
                length(&mut out, targets.len())?;
                for e in targets {
                    endpoint(&mut out, e);
                }
            }
            Self::Permit { nonce, own, others } => {
                out.push(7);
                number(&mut out, *nonce);
                endpoint(&mut out, own);
                length(&mut out, others.len())?;
                for grant in others {
                    endpoint(&mut out, &grant.endpoint);
                    number(&mut out, grant.series);
                    out.extend_from_slice(&grant.valid_ms.to_be_bytes());
                }
            }
            Self::Signal { from, to, series, bytes } => {
                out.push(8);
                endpoint(&mut out, from);
                endpoint(&mut out, to);
                number(&mut out, *series);
                payload(&mut out, bytes, MAX_SIGNAL)?;
            }
            Self::Ready { from, to } => {
                out.push(9);
                peer(&mut out, from);
                peer(&mut out, to);
            }
            Self::Data(data) => {
                out.push(10);
                payload(&mut out, data, delivery::MAX_WIRE)?;
            }
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut r = Reader(bytes);
        if r.byte()? != VERSION {
            return Err(invalid());
        }
        let value = match r.byte()? {
            1 => Self::Check(r.array()?),
            2 => Self::Verified { direct: r.flag()? },
            3 => Self::Accepted { own: r.id()?, key: r.array()?, direct: r.flag()? },
            tag @ (4 | 5) => {
                let serial = r.number()?;
                let count = r.length()?;
                let mut members = Vec::with_capacity(count);
                for _ in 0..count {
                    members.push(Member {
                        peer: r.peer()?,
                        secure: r.flag()?,
                        online: r.flag()?,
                        smart: r.flag()?,
                        revision: r.number()?,
                        connection: r.number()?,
                    });
                }
                let roster = Roster { serial, members };
                if tag == 4 { Self::Current(roster) } else { Self::Roster(roster) }
            }
            6 => {
                let nonce = r.id()?;
                let revision = r.id()?;
                let smart = r.flag()?;
                let count = r.length()?;
                let mut targets = Vec::with_capacity(count);
                for _ in 0..count {
                    targets.push(r.endpoint()?);
                }
                Self::Lease { nonce, revision, smart, targets }
            }
            7 => {
                let nonce = r.id()?;
                let own = r.endpoint()?;
                let count = r.length()?;
                let mut others = Vec::with_capacity(count);
                for _ in 0..count {
                    others.push(Permit {
                        endpoint: r.endpoint()?,
                        series: r.id()?,
                        valid_ms: u16::from_be_bytes(r.array()?),
                    });
                }
                Self::Permit { nonce, own, others }
            }
            8 => Self::Signal {
                from: r.endpoint()?,
                to: r.endpoint()?,
                series: r.id()?,
                bytes: r.payload(MAX_SIGNAL)?,
            },
            9 => Self::Ready { from: r.peer()?, to: r.peer()? },
            10 => Self::Data(r.payload(delivery::MAX_WIRE)?),
            _ => return Err(invalid()),
        };
        if !r.0.is_empty() {
            return Err(invalid());
        }
        Ok(value)
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid secure session frame")
}

fn number(out: &mut Vec<u8>, n: u64) {
    out.extend_from_slice(&n.to_be_bytes());
}

fn length(out: &mut Vec<u8>, n: usize) -> io::Result<()> {
    if n > MAX_MEMBERS {
        return Err(invalid());
    }
    out.extend_from_slice(&(n as u16).to_be_bytes());
    Ok(())
}

fn peer(out: &mut Vec<u8>, p: &Peer) {
    number(out, p.client_id);
    number(out, p.steam_id);
    number(out, p.epoch);
}

fn endpoint(out: &mut Vec<u8>, e: &Endpoint) {
    number(out, e.id);
    number(out, e.revision);
    number(out, e.connection);
}

fn payload(out: &mut Vec<u8>, data: &[u8], limit: usize) -> io::Result<()> {
    if data.is_empty() || data.len() > limit {
        return Err(invalid());
    }
    out.extend_from_slice(data);
    Ok(())
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut bytes = [0; N];
        self.0.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    fn byte(&mut self) -> io::Result<u8> {
        Ok(self.array::<1>()?[0])
    }
    fn flag(&mut self) -> io::Result<bool> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(invalid()),
        }
    }
    fn number(&mut self) -> io::Result<u64> {
        Ok(u64::from_be_bytes(self.array()?))
    }
    fn id(&mut self) -> io::Result<u64> {
        let n = self.number()?;
        if n == 0 {
            return Err(invalid());
        }
        Ok(n)
    }

    fn length(&mut self) -> io::Result<usize> {
        let count = u16::from_be_bytes(self.array()?) as usize;
        if count > MAX_MEMBERS {
            return Err(invalid());
        }
        Ok(count)
    }

    fn peer(&mut self) -> io::Result<Peer> {
        let p = Peer { client_id: self.id()?, steam_id: self.number()?, epoch: self.number()? };
        if (p.steam_id == 0) != (p.epoch == 0) {
            return Err(invalid());
        }
        Ok(p)
    }

    fn endpoint(&mut self) -> io::Result<Endpoint> {
        Ok(Endpoint { id: self.id()?, revision: self.id()?, connection: self.number()? })
    }

    fn payload(&mut self, limit: usize) -> io::Result<Vec<u8>> {
        let bytes = std::mem::take(&mut self.0);
        if bytes.is_empty() || bytes.len() > limit {
            return Err(invalid());
        }
        Ok(bytes.to_vec())
    }
}
