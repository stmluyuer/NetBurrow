//! 受保护中继与数据通道公用的逐对封装，不走 SessionFrame。
//! 成员实例在每次入组时更换，游戏绑定在每次游戏接入时更换。
//! 一条消息在两种通道上始终使用相同序号和分块边界。
use crate::{MAX_PAYLOAD, Peer, SliceReader, invalid, is_reliable, put_u16, put_u32, put_u64};
use std::io;

pub const MAX_WIRE: usize = 16 * 1024;
pub const CHUNK: usize = 15 * 1024;
pub const MAX_PROBE: usize = 4096;
const MAGIC: &[u8; 4] = b"NBD5";
const DATA: u8 = 1;
const RECEIPT: u8 = 2;
const PING: u8 = 3;
const ECHO: u8 = 4;
const FAULT: u8 = 5;
const BLOCKED: u8 = 6;
const FAULT_RECEIPT: u8 = 7;

// 帧头、路由封装和计量都不能改变片长；最大包也能使用一个 u128 片位图。
const _: () = assert!(CHUNK + 72 <= MAX_WIRE && MAX_PAYLOAD.div_ceil(CHUNK) <= 128);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    Control,
    Reliable,
    Realtime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fragment {
    pub number: u64,
    pub channel: i32,
    pub send_type: u8,
    pub length: u32,
    pub index: u16,
}

impl Fragment {
    pub fn count(self) -> usize {
        (self.length as usize).div_ceil(CHUNK).max(1)
    }

    pub fn offset(self) -> usize {
        self.index as usize * CHUNK
    }

    fn check(self, size: usize) -> io::Result<()> {
        if self.number == 0
            || self.send_type > 3
            || self.length as usize > MAX_PAYLOAD
            || self.index as usize >= self.count()
            || size != (self.length as usize - self.offset()).min(CHUNK)
        {
            return Err(invalid("invalid delivery fragment"));
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Body {
    Data(Fragment, Vec<u8>),
    Receipt(u64),
    /// 仅说明 IPC 暂不可接纳；不得用于推进确认号或延长投递总期限。
    Blocked(u64),
    Probe {
        nonce: u64,
        reply: bool,
        padding: u16,
    },
    Fault,
    /// 同一游戏关系只能进入一次终止状态；这不是对任何游戏数据的接纳确认。
    FaultReceipt,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub source: Peer,
    pub target: Peer,
    pub body: Body,
}

fn validate(source: &Peer, target: &Peer) -> io::Result<()> {
    if source.client_id == target.client_id
        || source.steam_id == target.steam_id
        || [source, target].iter().any(|p| p.client_id == 0 || p.epoch == 0 || p.steam_id == 0)
    {
        return Err(invalid("invalid delivery binding"));
    }
    Ok(())
}

fn read_peer(input: &mut SliceReader<'_>) -> io::Result<Peer> {
    Ok(Peer { client_id: input.u64()?, steam_id: input.u64()?, epoch: input.u64()? })
}

impl Frame {
    pub fn from(&self) -> &Peer {
        &self.source
    }
    pub fn to(&self) -> &Peer {
        &self.target
    }

    pub fn lane(&self) -> Lane {
        match &self.body {
            Body::Data(f, _) if is_reliable(f.send_type) => Lane::Reliable,
            Body::Data(..) => Lane::Realtime,
            _ => Lane::Control,
        }
    }

    pub fn encode(&self) -> io::Result<Vec<u8>> {
        validate(&self.source, &self.target)?;
        let (kind, len) = match &self.body {
            Body::Data(meta, data) => {
                meta.check(data.len())?;
                (DATA, 72 + data.len())
            }
            Body::Receipt(n) if *n != 0 => (RECEIPT, 61),
            Body::Blocked(n) if *n != 0 => (BLOCKED, 61),
            Body::Probe { nonce, reply, padding } if *nonce != 0 && *padding as usize <= MAX_PROBE => {
                (if *reply { ECHO } else { PING }, 61 + *padding as usize)
            }
            Body::Fault => (FAULT, 53),
            Body::FaultReceipt => (FAULT_RECEIPT, 53),
            _ => return Err(invalid("invalid delivery control")),
        };
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(MAGIC);
        out.push(kind);
        for peer in [&self.source, &self.target] {
            put_u64(&mut out, peer.client_id);
            put_u64(&mut out, peer.steam_id);
            put_u64(&mut out, peer.epoch);
        }
        match &self.body {
            Body::Data(f, data) => {
                put_u64(&mut out, f.number);
                out.extend_from_slice(&f.channel.to_be_bytes());
                out.push(f.send_type);
                put_u32(&mut out, f.length);
                put_u16(&mut out, f.index);
                out.extend_from_slice(data);
            }
            Body::Receipt(n) | Body::Blocked(n) => put_u64(&mut out, *n),
            Body::Probe { nonce, .. } => {
                put_u64(&mut out, *nonce);
                out.resize(len, 0);
            }
            Body::Fault | Body::FaultReceipt => {}
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() > MAX_WIRE || !bytes.starts_with(MAGIC) {
            return Err(invalid("invalid delivery envelope"));
        }
        let mut input = SliceReader::new(&bytes[4..]);
        let kind = input.u8()?;
        let source = read_peer(&mut input)?;
        let target = read_peer(&mut input)?;
        validate(&source, &target)?;
        let body = match kind {
            DATA => {
                let meta = Fragment {
                    number: input.u64()?,
                    channel: i32::from_be_bytes(input.take_array()?),
                    send_type: input.u8()?,
                    length: input.u32()?,
                    index: input.u16()?,
                };
                let rest = &input.bytes[input.position..];
                meta.check(rest.len())?;
                Body::Data(meta, rest.to_vec())
            }
            RECEIPT | BLOCKED if bytes.len() == 61 => {
                let n = input.u64()?;
                if n == 0 {
                    return Err(invalid("invalid delivery receipt"));
                }
                if kind == RECEIPT { Body::Receipt(n) } else { Body::Blocked(n) }
            }
            PING | ECHO => {
                let nonce = input.u64()?;
                let rest = &input.bytes[input.position..];
                if nonce == 0 || rest.len() > MAX_PROBE || rest.iter().any(|b| *b != 0) {
                    return Err(invalid("invalid delivery probe"));
                }
                Body::Probe { nonce, reply: kind == ECHO, padding: rest.len() as u16 }
            }
            FAULT if bytes.len() == 53 => Body::Fault,
            FAULT_RECEIPT if bytes.len() == 53 => Body::FaultReceipt,
            _ => return Err(invalid("invalid delivery body")),
        };
        Ok(Self { source, target, body })
    }
}
