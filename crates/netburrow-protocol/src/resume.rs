//! Bounded replay state for one reliable connection direction.
//!
//! The stored bytes are already encoded inner-message frames, including their
//! four-byte length prefix. This module deliberately does not inspect them.

use std::{
    collections::VecDeque,
    io::{self, ErrorKind},
    time::{Duration, Instant},
};

const MAX_PENDING_FRAMES: usize = 4096;
const MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
struct Pending {
    sequence: u64,
    body: Vec<u8>,
    written_at: Option<Instant>,
    // 可选的 IPC 本地计量信息，不参与协议编码或网络确认。
    source: Option<((u64, u64), usize)>,
}

/// 仅含已完整写出且尚未确认的记录；字节沿用重放窗口的内帧口径。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub written_frames: u64,
    pub written_bytes: u64,
    pub oldest_ms: Option<u64>,
    pub acknowledged_through: u64,
}

/// Send replay and receive ordering state for one reliable stream.
#[derive(Debug, Default)]
pub struct Window {
    pending: VecDeque<Pending>,
    pending_bytes: usize,
    last_sent: u64,
    received_through: u64,
    written_frames: usize,
    written_bytes: usize,
    ack_peak: Option<(Instant, Duration)>,
}

impl Window {
    /// Retains a fully encoded frame and assigns its next outgoing sequence.
    pub fn retain(&mut self, body: Vec<u8>) -> io::Result<u64> {
        self.retain_tagged(body, None)
    }

    pub fn retain_tagged(
        &mut self,
        body: Vec<u8>,
        source: Option<((u64, u64), usize)>,
    ) -> io::Result<u64> {
        let sequence = self
            .last_sent
            .checked_add(1)
            .ok_or_else(|| invalid("outgoing sequence overflow"))?;
        let pending_bytes = self
            .pending_bytes
            .checked_add(body.len())
            .ok_or_else(|| capacity("resume window byte capacity exceeded"))?;
        if self.pending.len() >= MAX_PENDING_FRAMES {
            return Err(capacity("resume window frame capacity exceeded"));
        }
        if pending_bytes > MAX_PENDING_BYTES {
            return Err(capacity("resume window byte capacity exceeded"));
        }

        self.pending.push_back(Pending {
            sequence,
            body,
            written_at: None,
            source,
        });
        self.pending_bytes = pending_bytes;
        self.last_sent = sequence;
        Ok(sequence)
    }

    /// 仅在整帧写完后打点。读任务可能已经收到确认；重放也不能重置首次写出时间。
    pub fn mark_written(&mut self, sequence: u64) {
        let through = self.acknowledged_through();
        if sequence <= through || sequence > self.last_sent {
            return;
        }
        let frame = &mut self.pending[(sequence - through - 1) as usize];
        if frame.written_at.is_none() {
            frame.written_at = Some(Instant::now());
            self.written_frames += 1;
            self.written_bytes += frame.body.len();
        }
    }

    fn acknowledged_through(&self) -> u64 {
        self.last_sent - self.pending.len() as u64
    }

    pub fn snapshot(&self) -> WindowSnapshot {
        WindowSnapshot {
            written_frames: self.written_frames as u64,
            written_bytes: self.written_bytes as u64,
            // 每个方向仅有一个按序写入者，已写出记录总在窗口前端。
            oldest_ms: self.pending.front().and_then(|frame| frame.written_at)
                .map(|at| at.elapsed().as_millis() as u64),
            acknowledged_through: self.acknowledged_through(),
        }
    }

    /// 在两次采样之间已经消退的最长确认等待，以及对应的首次写出时刻。
    pub fn take_ack_peak(&mut self) -> Option<(Instant, Duration)> {
        self.ack_peak.take()
    }

    /// 普通迟到 ACK 可以忽略；恢复若要求从已释放的记录开始，已经无法连续重放。
    pub fn resume_acknowledge(&mut self, through: u64) -> io::Result<()> {
        if through < self.acknowledged_through() {
            return Err(invalid("resume point precedes acknowledged sequence"));
        }
        self.acknowledge(through)
    }

    /// Applies a cumulative acknowledgement to retained outgoing frames.
    pub fn acknowledge(&mut self, through: u64) -> io::Result<()> {
        if through > self.last_sent {
            return Err(invalid("acknowledgement exceeds sent sequence"));
        }

        if let Some(at) = self.pending.front()
            .filter(|frame| frame.sequence <= through)
            .and_then(|frame| frame.written_at)
        {
            let age = at.elapsed();
            if self.ack_peak.is_none_or(|(_, peak)| age > peak) {
                self.ack_peak = Some((at, age));
            }
        }
        while self.pending.front().is_some_and(|frame| frame.sequence <= through) {
            let frame = self.pending.pop_front().expect("front was checked");
            self.pending_bytes -= frame.body.len();
            if frame.written_at.is_some() {
                self.written_frames -= 1;
                self.written_bytes -= frame.body.len();
            }
        }
        Ok(())
    }

    /// Returns a replay snapshot in original send order.
    pub fn pending(&self) -> Vec<(u64, Vec<u8>)> {
        self.pending.iter().map(|frame| (frame.sequence, frame.body.clone())).collect()
    }

    /// Classifies a received sequence without changing receive state.
    ///
    /// `Ok(true)` is exactly the next expected sequence. `Ok(false)` is a
    /// duplicate. Gaps and zero are protocol errors.
    pub fn classify(&self, sequence: u64) -> io::Result<bool> {
        if sequence == 0 {
            return Err(invalid("zero receive sequence"));
        }
        if sequence <= self.received_through {
            return Ok(false);
        }
        let expected = self
            .received_through
            .checked_add(1)
            .ok_or_else(|| invalid("incoming sequence overflow"))?;
        if sequence == expected {
            Ok(true)
        } else {
            Err(invalid("received sequence gap"))
        }
    }

    /// Records the next incoming sequence; duplicate sequences are no-ops.
    pub fn received(&mut self, sequence: u64) -> io::Result<()> {
        if self.classify(sequence)? {
            self.received_through = sequence;
        }
        Ok(())
    }

    /// The greatest consecutive incoming sequence received so far.
    pub fn received_through(&self) -> u64 {
        self.received_through
    }

    /// Number of unacknowledged outgoing frames.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Number of bytes retained for unacknowledged outgoing frames.
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// Hook 出队前留出一个最大可靠包和控制余量。等待确认时仍能发心跳、
    /// 隔离和进度，不把一个短时积压放大成所有成员断开。
    pub fn room_for_game(&self) -> bool {
        self.pending.len() + 64 < MAX_PENDING_FRAMES
            && self.pending_bytes + crate::MAX_PAYLOAD + 128 * 1024 <= MAX_PENDING_BYTES
    }

    /// 与本地按来源的入队预算相加；字节是游戏载荷，不把封装算成第二份游戏数据。
    pub fn pending_for(&self, key: (u64, u64)) -> (usize, usize) {
        self.pending.iter().filter_map(|p| p.source)
            .filter(|(peer, _)| *peer == key)
            .fold((0, 0), |(n, b), (_, len)| (n + 1, b + len))
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn capacity(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::WouldBlock, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retain_and_cumulative_acknowledgement_preserve_order() {
        let mut window = Window::default();
        assert_eq!(window.retain(vec![0, 0, 0, 1, 1]).unwrap(), 1);
        assert_eq!(window.retain(vec![0, 0, 0, 1, 2]).unwrap(), 2);
        assert_eq!(window.pending_bytes(), 10);

        window.acknowledge(1).unwrap();
        window.acknowledge(1).unwrap();
        assert_eq!(window.pending(), vec![(2, vec![0, 0, 0, 1, 2])]);
        assert!(window.acknowledge(3).is_err());
        assert_eq!(window.pending_len(), 1);
    }

    #[test]
    fn duplicate_receive_is_a_noop_and_gaps_are_rejected() {
        let mut window = Window::default();
        assert!(window.classify(1).unwrap());
        window.received(1).unwrap();
        assert!(!window.classify(1).unwrap());
        window.received(1).unwrap();
        assert_eq!(window.received_through(), 1);

        assert!(window.classify(0).is_err());
        assert!(window.classify(3).is_err());
        assert!(window.received(3).is_err());
        assert_eq!(window.received_through(), 1);
        window.received(2).unwrap();
        assert_eq!(window.received_through(), 2);
    }

    #[test]
    fn byte_capacity_rejects_without_mutating_window() {
        let mut window = Window::default();
        window.retain(vec![0; MAX_PENDING_BYTES]).unwrap();
        assert!(window.retain(vec![1]).is_err());
        assert_eq!(window.pending_len(), 1);
        assert_eq!(window.pending_bytes(), MAX_PENDING_BYTES);

        window.acknowledge(1).unwrap();
        assert_eq!(window.retain(vec![2]).unwrap(), 2);
    }

}
