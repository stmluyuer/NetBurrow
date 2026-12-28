//! Local support report. Never serialize Settings or peer identities into an export.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use crate::{Settings, Snapshot};

const LOG_TAIL: u64 = 128 * 1024;

fn export_error(error: io::Error) -> String {
    match error.kind() {
        io::ErrorKind::PermissionDenied => crate::text!("无法保存诊断，请检查目录写入权限。", "Cannot save diagnostics. Check folder permissions."),
        io::ErrorKind::StorageFull => crate::text!("无法保存诊断，请释放磁盘空间后重试。", "Cannot save diagnostics. Free up disk space and retry."),
        _ => crate::text!("无法保存诊断，请检查本机存储是否可用后重试。", "Cannot save diagnostics. Check local storage and retry."),
    }.into()
}

/// A user-observed stall, not an automatic assertion that the game is deadlocked.
pub fn export_freeze_report(settings: &Settings, snapshot: &Snapshot) -> Result<PathBuf, String> {
    write_freeze_report(build_report(&crate::diagnostics::directory(), settings, snapshot, true))
}

pub fn export_lan_freeze_report(snapshot: &crate::lan::LanSnapshot) -> Result<PathBuf, String> {
    write_freeze_report(build_lan_report(snapshot))
}

fn write_freeze_report(mut report: String) -> Result<PathBuf, String> {
    crate::client::client_log::record(
        "INFO",
        "freeze marker",
        "user reported gameplay not advancing; capturing diagnostics",
    );
    report.insert_str(0, crate::text!(
        "现场标记：玩家观察到对局画面不推进。尚不能据此确认死锁或断网。\n",
        "Freeze marker: gameplay was not advancing according to the player. This does not confirm a deadlock or an outage.\n"
    ));
    write_report(&crate::config_directory().join("diagnostics"), &report)
        .map_err(export_error)
}

fn report_header(mode: &str, at: SystemTime) -> String {
    let stamp = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let sec = stamp.as_secs();
    let time = format!("{:02}:{:02}:{:02}.{:03} UTC", (sec / 3600) % 24, (sec / 60) % 60,
        sec % 60, stamp.subsec_millis());
    crate::text_format!(
        "NetBurrow 诊断信息\n版本：{} · 构建：{}\n平台：{} / {}\n模式：{mode}\n导出时间：{time}（Unix 毫秒：{}）\n\n",
        "NetBurrow diagnostics\nVersion: {} · Build: {}\nPlatform: {} / {}\nMode: {mode}\nExport time: {time} (Unix milliseconds: {})\n\n",
        env!("CARGO_PKG_VERSION"), crate::BUILD_ID, std::env::consts::OS, std::env::consts::ARCH,
        stamp.as_millis()
    )
}

pub fn export_report(settings: &Settings, snapshot: &Snapshot) -> Result<PathBuf, String> {
    let destination = crate::config_directory().join("diagnostics");
    export_to(
        &destination,
        &crate::diagnostics::directory(),
        settings,
        snapshot,
    )
    .map_err(export_error)
}

pub fn export_lan_report(snapshot: &crate::lan::LanSnapshot) -> Result<PathBuf, String> {
    write_report(&crate::config_directory().join("diagnostics"), &build_lan_report(snapshot))
        .map_err(export_error)
}

fn build_lan_report(snapshot: &crate::lan::LanSnapshot) -> String {
    use std::fmt::Write as _;
    let mut report = report_header("LAN", SystemTime::now());
    for line in snapshot.source_summary() {
        let _ = writeln!(report, "{line}");
    }
    report.push_str(crate::text!("\n--- 详细记录 ---\n", "\n--- Details ---\n"));
    let _ = writeln!(
        report,
        "phase={:?} role={:?} room={:?} member={:?} connection={:?} error={:?}\npreferred_port={} guest_port={:?} host_port={:?} guest_listening={} route_ready={} game_port_observed={}\nrecovered={} recovery_attempt={} recovery_remaining_ms={:?} rtt_ms={:?}\nobservation={:?}\nroutes={:?}\nstats={:?}",
        snapshot.phase, snapshot.role, snapshot.room, snapshot.member, snapshot.connection, snapshot.error,
        snapshot.preferred_port, snapshot.guest_port, snapshot.host_port, snapshot.guest_listening,
        snapshot.route_ready, snapshot.game_port_observed, snapshot.recovered, snapshot.recovery_attempt,
        snapshot.recovery_remaining.map(|remaining| remaining.as_millis()), snapshot.rtt_ms,
        snapshot.observation, snapshot.routes, snapshot.stats,
    );
    #[cfg(target_os = "macos")]
    let _ = writeln!(report, "compatibility_port_observed={}", snapshot.compatibility_port_observed);
    for member in &snapshot.members {
        let _ = writeln!(
            report,
            "member={} role={:?} recovering={} route_ready={} observation={:?} rtt_ms={:?}",
            member.id, member.role, member.recovering, member.route_ready, member.observation, member.rtt_ms,
        );
    }
    report.push_str(crate::text!("\n最近状态\n", "\nRecent status\n"));
    for line in snapshot.logs.iter().skip(snapshot.logs.len().saturating_sub(64)) {
        let _ = writeln!(report, "{}", redact(line, &[]));
    }
    report
}

fn export_to(
    destination: &Path,
    logs: &Path,
    settings: &Settings,
    snapshot: &Snapshot,
) -> io::Result<PathBuf> {
    write_report(destination, &build_report(logs, settings, snapshot, false))
}

fn write_report(destination: &Path, report: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(destination)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = destination.join(format!("NetBurrow-diagnostics-{stamp}.txt"));
    let mut options = OpenOptions::new();
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.write(true).create_new(true).open(&path)?;
    file.write_all(report.as_bytes())?;
    Ok(path)
}

fn log_secrets(settings: &Settings, snapshot: &Snapshot) -> Vec<String> {
    let mut secrets = vec![
        settings.group.clone(),
        settings.server.clone(),
        settings.display_name.clone(),
        settings.game_path.clone(),
    ];
    if let Some(hex) = settings.group.strip_prefix("NB1-") {
        secrets.push(hex.to_owned());
    }
    for recent in &settings.recent_connections {
        secrets.push(recent.server.clone());
        secrets.push(recent.group.clone());
    }
    for peer in &snapshot.peers {
        if let Some(report) = &peer.status {
            secrets.push(report.name.clone());
        }
    }
    secrets.retain(|value| !value.is_empty());
    secrets.sort_by_key(|value| std::cmp::Reverse(value.len()));
    secrets
}

/// 归档兼容环境日志和原生日志时，与诊断报告使用相同的过滤规则。
#[cfg(target_os = "macos")]
pub fn redact_mac_log(text: &str, settings: &Settings, snapshot: &Snapshot) -> String {
    snapshot.redact_diagnostic_log(text, settings)
}

impl Snapshot {
    /// 普通归档日志与文本诊断使用完全相同的过滤口径，不处理单独授权的闪退转储。
    pub fn redact_diagnostic_log(&self, text: &str, settings: &Settings) -> String {
        redact(text, &log_secrets(settings, self))
    }
}

fn write_session_brief(out: &mut String, snapshot: &Snapshot, now: Instant, stamp: SystemTime, manual: bool, secrets: &[String]) {
    use std::fmt::Write as _;
    let brief = crate::SessionBrief::from_snapshot(snapshot, now);
    let incident = snapshot.incident_brief(now);
    if !incident.headline.is_empty() {
        let _ = writeln!(out, "{}\n{}\n{}", incident.headline, incident.first, incident.directions);
    } else if manual {
        out.push_str(crate::text!(
            "玩家手动标记。没有自动识别到等待起点，不能据此排除短卡。\n",
            "Manual marker. No wait onset was detected automatically; a brief freeze is still possible.\n"
        ));
        if !brief.traffic.is_empty() { let _ = writeln!(out, "{}", brief.traffic); }
    }
    let _ = writeln!(out, "{} · {}\n", brief.title, brief.action);
    let mode = if snapshot.local_only {
        crate::text!("原版 · 仅局域网", "Original · Local only")
    } else if snapshot.trusted && snapshot.smart {
        crate::text!("原版 · 可信入口 · 智能直连", "Original · Trusted TLS · Smart direct")
    } else if snapshot.trusted {
        crate::text!("原版 · 可信入口 · 仅用中继", "Original · Trusted TLS · Relay only")
    } else { crate::text!("原版 · 原有中继", "Original · Legacy relay") };
    out.push_str(&report_header(mode, stamp));
    let _ = writeln!(out, "{}", brief.coverage);
    for line in [&brief.relay, &brief.traffic, &brief.recovery] {
        if !line.is_empty() {
            let _ = writeln!(out, "{line}");
        }
    }
    if snapshot.phase != crate::Phase::Stopped && !snapshot.local_only {
        out.push_str(if snapshot.relay_recovery_negotiated {
            crate::text!("本次服务器会话已协商恢复能力。\n", "Relay session recovery was negotiated.\n")
        } else {
            crate::text!("本次服务器会话的恢复能力尚未确认。\n", "Relay session recovery is unconfirmed.\n")
        });
        out.push_str(if snapshot.fast_resume_negotiated {
            crate::text!("快速交接：已协商。\n", "Fast handoff: negotiated.\n")
        } else {
            crate::text!("快速交接：尚未确认，仍按普通流程恢复。\n", "Fast handoff: unconfirmed; standard recovery applies.\n")
        });
    }
    if snapshot.trusted || snapshot.local_only {
        out.push_str(crate::text!(
            "\n逐对记录 · 仅限本机相关路径。候选不等于实际选路，发送选路不等于已经发送。同路探测往返不代表单向时延。停止后仅为上次记录。\n",
            "\nPair observations · Paths involving this device only. A candidate is not a selected path; selection does not prove use. Same-path RTT is not one-way latency. Entries after stopping are historical.\n"
        ));
        for route in &snapshot.routes {
            let _ = writeln!(out, "#{} · {} · ready={} direct_allowed={}", route.client_id, route.kind.label(), route.ready, route.allowed);
            if !route.note.is_empty() { let _ = writeln!(out, "  {}", redact(&route.note, secrets)); }
            if let Some(p) = snapshot.pairs.iter().find(|p| p.member == route.client_id) {
                let age = now.saturating_duration_since(p.sampled).as_secs_f32();
                let _ = writeln!(out, "  {} · sample_age={age:.1}s", p.summary());
                let _ = writeln!(out, "  {}", p.diagnostic());
            }
        }
        out.push_str(crate::text!(
            "区间写入与逐对通道写入不同：直连按成功交给系统 UDP 的载荷计，含 ICE/STUN、DTLS、SCTP 和重传，不含本地介绍；中继按经 TLS 刷入系统 TCP 的游戏、回执与探测应用帧计，含协议头，不含 TLS/TCP/IP、握手、信令和服务器心跳。不能直接按字节数判优，也不能证明已离开网卡。\n",
            "Interval writes differ from pair channel writes: direct counts payload accepted by OS UDP including ICE/STUN, DTLS, SCTP and retries, excluding local introductions. Relay counts TLS-flushed (to OS TCP) game, acknowledgement and probe application frames with protocol headers, excluding TLS/TCP/IP, handshakes, signaling and server heartbeats. Byte counts alone do not rank paths or prove transmission by the adapter.\n"
        ));
    }
    if !brief.members.is_empty() {
        if snapshot.trusted || snapshot.local_only {
            out.push_str(crate::text!("\n本机游戏收发与读取 · 临时编号\n", "\nLocal game traffic and reads · Temporary IDs\n"));
        } else {
            out.push_str(crate::text!(
                "\n逐成员观察 · 仅使用本次临时编号。探测经 TCP，不表示游戏同步，也不能用来计算 UDP 丢包率。\n",
                "\nPeer observations · Temporary IDs only. TCP probes do not measure game sync or UDP packet loss.\n"
            ));
        }
        for member in brief.members {
            let _ = writeln!(out, "#{} · {}", member.id, member.status);
            for line in [&member.probe, &member.history, &member.activity] {
                if !line.is_empty() {
                    let _ = writeln!(out, "  {line}");
                }
            }
        }
        if brief.omitted > 0 {
            out.push_str(&crate::text_format!(
                "另有 {} 位成员未列入本摘要。\n", "{} more peers not shown in this summary.\n", brief.omitted
            ));
        }
    }
    out.push_str(crate::text!("\n--- 详细记录 ---\n", "\n--- Details ---\n"));
    snapshot.write_incident_details(out, &incident, now);
}

fn build_report(logs: &Path, settings: &Settings, snapshot: &Snapshot, manual: bool) -> String {
    // 直接调用导出 API 时也固定一次快照；后台打包已经在点击时固定，不再重复计量。
    let mut captured = snapshot.clone();
    captured.pin_diagnostics();
    let snapshot = &captured;
    let (now, stamp) = snapshot.pinned_time().expect("diagnostic snapshot pinned");
    let secrets = log_secrets(settings, snapshot);
    let mut result = String::new();
    write_session_brief(&mut result, snapshot, now, stamp, manual, &secrets);
    if snapshot.local_only || snapshot.trusted {
        result.push_str(&crate::text_format!(
            "状态：{:?} · 本机看到 {} 位工具成员 · 逻辑发送入队 / 本机游戏通信写入 {} / {}\n状态详情：{}\n仅导出本机匿名汇总和近期日志，不包含邀请、组码、网卡地址或协商原文。每份日志最多取末尾 128 KiB。\n",
            "State: {:?} · {} tool members visible locally · Logical packets queued out / written to game IPC {} / {}\nStatus details: {}\nAnonymous local summaries and recent logs only. No invitations, group codes, adapter addresses or raw signaling. Up to 128 KiB per log.\n",
            snapshot.phase, snapshot.peers.len(), snapshot.sent, snapshot.received,
            redact(&snapshot.detail, &secrets),
        ));
        if let Some(note) = &snapshot.room_notice {
            result.push_str(&redact(note, &secrets));
            result.push('\n');
        }
    } else {
        result.push_str(&crate::text_format!(
            "状态：{:?}\n成员数：{}\n发送：{}\n接收：{}\nUDP 发送：{}\nUDP 接收：{}\n延迟毫秒：{:?}\n\n仅包含状态与最近日志；未导出配置文件、组码、成员身份或数据包内容。\n疑似凭据、长标识符及包含本机路径的日志行会脱敏或省略。\n每份日志最多取末尾 128 KiB。文件仅保存在本机，不会自动上传。\n\n状态详情：{}\n\n最近状态\n",
            "State: {:?}\nMembers: {}\nSent: {}\nReceived: {}\nUDP sent: {}\nUDP received: {}\nLatency (ms): {:?}\n\nContains status and recent logs only; configuration files, group codes, member identities and packet contents are not exported.\nPossible credentials, long identifiers and log lines containing local paths are redacted or omitted.\nIncludes at most the last 128 KiB of each log. Files stay on this computer and are not uploaded automatically.\n\nStatus details: {}\n\nRecent status\n",
            snapshot.phase,
            snapshot.peers.len(),
            snapshot.sent,
            snapshot.received,
            snapshot.udp_sent,
            snapshot.udp_received,
            snapshot.ping_ms,
            redact(&snapshot.detail, &secrets),
        ));
    }
    result.push_str(crate::text!(
        "诊断说明：连接在线及持续收发不代表对局正在推进。Hook 的 game diagnostics 每约 10 秒记录累计统计；member 是临时成员编号，kind 0/1 为不可靠发送、2/3 为可靠发送，sent 表示 Hook 接受入队，不表示对端收到；received 包含被拒绝的入站包；consumed 表示从 Hook 队列取走，缓冲区截断另见 read_truncated。age_ms 表示距最近一次该事件的毫秒数，never 表示尚未发生。poll 只统计取得 Hook 锁后的查询；锁竞争、原生路径调用见 game api。省略计数非零时，细分统计不完整。\n",
        "Diagnostic notes: an active connection and ongoing traffic do not prove that gameplay is advancing. Hook game diagnostics record cumulative counters about every 10 seconds. member is a temporary peer identifier; kind 0/1 means unreliable traffic and 2/3 means reliable traffic. sent means accepted into the Hook queue, not received by the peer; received includes rejected inbound packets; consumed means removed from the Hook queue. See read_truncated for buffer truncation. age_ms is the time since the last event in milliseconds; never means it has not occurred. poll counts queries made after acquiring the Hook lock; see game api for lock contention and native-path calls. Nonzero omitted counters mean detailed statistics are incomplete.\n"
    ));
    result.push_str(&crate::text_format!(
        "本地接入：ipc_slow={} process_unknown={} peer_faults={}\n",
        "Local integration: ipc_slow={} process_unknown={} peer_faults={}\n",
        snapshot.ipc_slow, snapshot.process_unknown, snapshot.peer_faults
    ));
    result.push_str(&crate::text_format!(
        "会话恢复：relay_recovering={} relay_recoveries={} ipc_recoveries={} ipc_recovering={}\n",
        "Session recovery: relay_recovering={} relay_recoveries={} ipc_recoveries={} ipc_recovering={}\n",
        snapshot.relay_recovering, snapshot.relay_recoveries, snapshot.ipc_recoveries, snapshot.ipc_recovering
    ));
    if let Some(h) = &snapshot.hook_health {
        result.push_str(&crate::text_format!(
            "Hook：send_calls={} rejected={} read_calls={} consumed={} dropped={} lock_busy={} queue_packets={} queue_bytes={} oldest_ms={} interface_changed={}\n",
            "Hook: send_calls={} rejected={} read_calls={} consumed={} dropped={} lock_busy={} queue_packets={} queue_bytes={} oldest_ms={} interface_changed={}\n",
            h.send_calls, h.send_rejected, h.read_calls, h.consumed, h.dropped, h.lock_busy, h.queued_packets, h.queued_bytes, h.oldest_ms, h.interface_changed
        ));
    }
    if !snapshot.local_only && !snapshot.trusted {
        result.push_str(crate::text!(
            "\n分成员通信（member 为本次 Relay 临时编号；Hook 接收不代表游戏已读取，discarded 为入站会话清理/失败包数）\n",
            "\nPer-member traffic (member is a temporary identifier for this Relay session; Hook reception does not mean the game has read the packet; discarded counts packets cleared from or rejected by inbound sessions)\n"
        ));
        result.push_str(crate::text!(
            "\n端到端诊断：TCP 探测经过本机客户端 → Relay → 队友客户端 → Relay → 本机，不经过游戏 Hook，也不代表 UDP 路径或游戏逻辑正常。未协商支持时不发送扩展数据。序号在本机客户端收到 Hook 数据后、网络发送入队前分配，接收统计位于对端客户端入站队列出队后、交给 Hook 前；assigned 不代表发送完成。每个目标的可靠/不可靠数据分别编号，可靠类型 2/3 共用序号。gaps_detected 为累计观察到的跳号，乱序补到后不回减；missing_window 仅统计最近 256 个序号仍缺失的数量，too_old 无法精确区分迟到与重复。没有后续数据时不能仅凭序号发现末尾缺包。stream_changes 表示当前会话中流编号变化；成员/游戏实例或 Relay 连接变化后重置统计。最多跟踪 32 位已绑定成员，超出部分见 omitted。\n",
            "\nEnd-to-end diagnostics: TCP probes travel from this client through the Relay to the peer client and back via the Relay. They bypass the game Hook and do not verify the UDP path or game logic. Extension data is sent only after support is negotiated. Sequence numbers are assigned after this client receives Hook data and before network enqueue; receive counters are updated after dequeue at the peer client and before delivery to its Hook. assigned does not mean transmission completed. Reliable and unreliable traffic have separate sequences for each destination; reliable kinds 2/3 share one sequence. gaps_detected counts observed sequence jumps and does not decrease when late packets arrive; missing_window counts missing numbers in the latest 256-number window; too_old cannot precisely distinguish late packets from duplicates. Without later packets, sequence numbers alone cannot reveal missing tail packets. stream_changes counts stream identifier changes in the current session. Counters reset when the member, game instance or Relay connection changes. At most 32 bound members are tracked; see omitted for additional members.\n"
        ));
        for line in snapshot.path_diagnostics.lines() {
            result.push_str(&line);
            result.push('\n');
        }
    }
    for line in crate::client::peer_diagnostic_lines(snapshot) {
        result.push_str(&line);
        result.push('\n');
    }
    if let Some(h) = &snapshot.hook_health {
        if h.peers_omitted > 0 {
            result.push_str(&crate::text_format!(
                "摘要容量限制，省略 {} 个成员\n",
                "Summary capacity reached; {} members omitted\n",
                h.peers_omitted
            ));
        }
    }
    for line in snapshot
        .logs
        .iter()
        .rev()
        .take(64)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        result.push_str(&redact(line, &secrets));
        result.push('\n');
    }
    for name in [
        "client.previous.log",
        "client.log",
        #[cfg(not(target_os = "macos"))] "injector.previous.log",
        #[cfg(not(target_os = "macos"))] "injector.log",
        #[cfg(not(target_os = "macos"))] "hook.previous.log",
        #[cfg(not(target_os = "macos"))] "hook.log",
        "network.previous.log",
        "network.log",
    ] {
        result.push_str(&format!("\n--- {name} ---\n"));
        match read_tail(&logs.join(name)) {
            Ok(text) => {
                for line in text.lines() {
                    result.push_str(&redact(line, &secrets));
                    result.push('\n');
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                result.push_str(crate::text!("尚无此日志。\n", "No log available yet.\n"))
            }
            Err(error) => result.push_str(&crate::text_format!("读取失败：{:?}\n", "Read failed: {:?}\n", error.kind())),
        }
    }
    result
}

fn read_tail(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let offset = length.saturating_sub(LOG_TAIL);
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(LOG_TAIL).read_to_end(&mut bytes)?;
    // Drop the first partial line, which may start in the middle of a UTF-8 character or secret.
    let start = if offset > 0 {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |index| index + 1)
    } else {
        0
    };
    Ok(String::from_utf8_lossy(&bytes[start..]).into_owned())
}

fn redact(text: &str, secrets: &[String]) -> String {
    crate::diagnostics::redact(text, secrets, crate::i18n::language() == crate::i18n::Language::En)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_report_includes_route_counters_and_omits_member_names() {
        use crate::lan::{LanSnapshot, Member, Observation, Role, Route};
        use netburrow_protocol::lan::Flow;

        let private_name = "private-test-member";
        let route = Route { flow: Flow { room: 1, guest: 7, game: 3 }, id: 4 };
        let mut snapshot = LanSnapshot {
            routes: vec![route],
            members: vec![Member {
                id: 7,
                name: private_name.into(),
                role: Role::Guest,
                recovering: false,
                route_ready: true,
                observation: Observation::default(),
                rtt_ms: Some(2),
                route: Some(route),
            }],
            ..LanSnapshot::default()
        };
        snapshot.stats.sent = 42;
        let report = build_lan_report(&snapshot);
        assert!(report.contains("member=7"));
        assert!(report.contains("game: 3"));
        assert!(report.contains("sent: 42"));
        assert!(!report.contains(private_name));
    }

    #[test]
    fn report_masks_secrets_and_exports_without_logs() {
        let settings = Settings {
            group: format!("NB1-{}", "a1".repeat(32)),
            display_name: "Example Player".into(),
            server: "private.example:24872".into(),
            ..Settings::default()
        };
        let mut snapshot = Snapshot {
            detail: format!(
                "{} {} {}",
                settings.group, settings.display_name, settings.server
            ),
            logs: vec![
                "现场标记：用户观察到对局画面不推进；此标记不代表已确认死锁或断网。".into(),
                "flow member=7 channel=3 kind=2 sent=90 received=80 consumed=80 dropped=0 stale_received=0 cleared_in=0 cleared_out=0".into(),
                "token=never-export-me".into(),
                "old NB1-previous-secret".into(),
                "id=76561198012345678".into(),
                r"failed at D:\Private User\game.exe".into(),
                format!("raw {}", "b2".repeat(32)),
            ],
            ..Snapshot::default()
        };
        let dir = std::env::temp_dir().join(format!(
            "netburrow-export-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        snapshot.pin_diagnostics();
        let (_, captured_at) = snapshot.pinned_time().unwrap();
        let file = export_to(&dir, &dir.join("missing-logs"), &settings, &snapshot).unwrap();
        let report = fs::read_to_string(&file).unwrap();
        for private in [
            &settings.group,
            &settings.display_name,
            &settings.server,
            "never-export-me",
            "previous-secret",
            "76561198012345678",
            "Private User",
            &"b2".repeat(32),
        ] {
            assert!(!report.contains(private));
        }
        assert!(report.contains(env!("CARGO_PKG_VERSION")));
        assert!(report.contains("尚无此日志"));
        assert!(report.contains("现场标记：用户观察到对局画面不推进"));
        assert!(report.contains("flow member=7 channel=3 kind=2 sent=90 received=80 consumed=80"));
        let timestamp = captured_at.duration_since(UNIX_EPOCH).unwrap().as_millis().to_string();
        let exported = report.lines().find(|line| line.starts_with("导出时间")).unwrap();
        assert!(exported.contains("UTC") && exported.contains(&timestamp));
        fs::remove_file(file).unwrap();
        fs::remove_dir(dir).unwrap();
    }

}
