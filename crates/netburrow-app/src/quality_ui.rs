//! 原版的即时观察只读本机快照。连接检查保留完整计数，这里优先说明玩家现在能做什么。
use super::*;
use egui::{Align2, FontId, Pos2, Rect, Stroke, pos2};
use netburrow_core::{
    Finding, IncidentBrief, MemberBrief, PeerInfo, SessionBrief, TrendPoint, text as tr, text_format as trf,
};

impl NetBurrowApp {
    pub(super) fn quality_content(&self, ui: &mut egui::Ui) {
        let snapshot = &self.last_snapshot;
        let now = Instant::now();
        let incident = snapshot.incident_brief(now);
        if self.client.is_none() {
            widgets::section(ui, tr!("本次联机", "Current session"), |ui| {
                ui.label(tr!("启用原版联机后，这里会显示本次连接的变化。", "Go online in Original mode to see this session's history."));
                note(ui, tr!("上次运行的累计数据仍可在「连接检查」中查看。", "See Checks for totals retained from the previous session."));
            });
            incident_panel(ui, &incident);
            crossplay_help(ui);
            return;
        }

        let brief = SessionBrief::from_snapshot(snapshot, now);
        let points = snapshot.trend_points(now);
        widgets::card(Tone::Neutral).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(brief.title).font(bold(17.0)).color(tone(brief.finding).fg()));
            ui.label(brief.action);
            if !brief.traffic.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(&brief.traffic).font(bold(13.0)));
            }
            note(ui, &brief.relay);
            note(ui, &brief.recovery);
            note(ui, &brief.coverage);
        });
        ui.add_space(12.0);
        incident_panel(ui, &incident);
        ui.collapsing(tr!("本机收发与排队 · 最近一分钟", "Local traffic and queues · Last minute"), |ui| {
            for line in &incident.live { ui.label(line); }
            note(ui, tr!(
                "本机写出不代表对方收到。服务器收进、出口改走 TCP 和对端观察：未提供。",
                "A local write does not prove delivery. Relay ingress, TCP fallback at the Relay and peer observations: not provided."
            ));
        });
        ui.add_space(8.0);
        if !brief.members.is_empty() {
            widgets::section(ui, tr!("好友 · 从本机观察", "Peers · From this computer"), |ui| {
                for (index, member) in brief.members.iter().enumerate() {
                    let Some(peer) = snapshot.peers.iter().find(|p| p.client_id == member.id) else {
                        continue;
                    };
                    if index > 0 {
                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);
                    }
                    ui.push_id((member.id, peer.game_epoch), |ui| {
                        peer_row(ui, member, peer, points);
                    });
                }
                if brief.omitted > 0 {
                    ui.small(trf!("摘要另省略 {} 位成员", "{} additional peers omitted", brief.omitted));
                }
                ui.add_space(6.0);
                note(ui, tr!(
                    "入队不代表好友已收到，来包也不代表游戏已读取。TCP 探测约每 5 秒一次，经服务器往返好友客户端。不能用超时或缺号计算 UDP 丢包率。",
                    "Queued does not mean delivered; incoming does not mean read. TCP probes travel via the Relay about every 5s. Timeouts and gaps do not measure UDP loss."
                ));
            });
        }
        if !points.is_empty() {
            widgets::section(ui, tr!("最近一分钟", "Last minute"), |ui| {
                if points.iter().any(|p| p.relay_ms.is_some()) {
                    plot(ui, points, Trace::Relay);
                    ui.add_space(8.0);
                } else {
                    note(ui, tr!("还没有可绘制的服务器延迟。", "No Relay readings to plot yet."));
                }
                if points.iter().any(|p| p.sent_per_sec.is_some()) {
                    plot(ui, points, Trace::Traffic);
                } else {
                    note(ui, tr!("游戏接入后，需要两次连续采样才能显示收发速度。", "Traffic rates require two consecutive samples after game attachment."));
                }
                note(ui, tr!(
                    "时间相对末次采样。悬停查看读数，空白表示无样本。重连和换局后重新记录。",
                    "Times are relative to the last sample. Hover for readings. Gaps mean no data. New sessions and reconnects start fresh."
                ));
            });
        }
        crossplay_help(ui);
    }
}

fn incident_panel(ui: &mut egui::Ui, incident: &IncidentBrief) {
    if !incident.headline.is_empty() {
        widgets::section(ui, tr!("最近一次现场", "Latest incident"), |ui| {
            ui.label(RichText::new(&incident.headline).font(bold(14.0)));
            note(ui, &incident.first);
            ui.label(&incident.directions);
            ui.collapsing(tr!("对照事件前后的本机收发", "Compare local traffic around the incident"), |ui| {
                for line in &incident.event { ui.label(line); }
                note(ui, tr!(
                    "按采样区间汇总，可能跨过实际停顿边界。消息确认不等于游戏已读取。",
                    "Sampling intervals can cross stall boundaries. Acknowledged does not mean read by the game."
                ));
            });
        });
    }
    if !incident.recovery.is_empty() {
        ui.collapsing(tr!("最近一次服务器恢复时间线", "Latest Relay recovery timeline"), |ui| {
            for line in &incident.recovery { ui.label(line); }
            note(ui, tr!(
                "时长按本机时钟计算。游戏取包只知道报告区间，网络恢复不代表对局同步。",
                "Durations use the local clock. Game reads are observed between reports. Network recovery does not prove the game is in sync."
            ));
        });
    }
}

fn note(ui: &mut egui::Ui, text: &str) {
    if !text.is_empty() {
        ui.add(egui::Label::new(RichText::new(text).size(12.5).color(pal().muted)).wrap());
    }
}

fn tone(finding: Finding) -> Tone {
    match finding {
        Finding::Info => Tone::Info,
        Finding::Activity => Tone::Accent,
        Finding::Attention => Tone::Warn,
        Finding::Interrupted => Tone::Danger,
    }
}

fn peer_row(ui: &mut egui::Ui, member: &MemberBrief, peer: &PeerInfo, points: &[TrendPoint]) {
    let id = member.id;
    let display = peer.status.as_ref().filter(|s| !s.name.is_empty()).map_or_else(
        || trf!("成员 #{id}", "Peer #{id}"),
        |s| format!("{} · #{id}", s.name),
    );
    ui.horizontal_wrapped(|ui| {
        widgets::avatar(ui, &display, id);
        ui.label(RichText::new(display).font(bold(14.0)));
        widgets::status_chip(ui, member.status, tone(member.finding));
    });
    if !member.probe.is_empty() {
        ui.label(RichText::new(&member.probe).size(13.0));
    }
    if !member.activity.is_empty() {
        ui.label(RichText::new(&member.activity).size(13.0));
    }
    if !member.history.is_empty() {
        // 标题里的读数会变化；展开状态只跟随当前成员和游戏实例。
        egui::CollapsingHeader::new(member.history.as_str()).id_salt("probe-history").show(ui, |ui| {
            plot(ui, points, Trace::Peer(peer));
            note(ui, tr!(
                "阶梯线表示最近一次有效的 TCP 往返时间，叉号表示采样时探测已超时。一次超时可能跨多个采样点。",
                "Steps show the latest valid TCP round trip. A cross marks a timed-out state, which may span multiple samples."
            ));
        });
    }
}

fn crossplay_help(ui: &mut egui::Ui) {
    ui.collapsing(tr!("都已接入，邀请仍失败或没有游戏流量？", "Attached, but invites fail or traffic is missing?"), |ui| {
        ui.label(tr!(
            "先核对正在玩游戏的 Steam 账号和游戏版本。让同一批 Steam 好友使用同一服务器，对照游戏内 Crossplay 开、关时的表现。",
            "Check the Steam accounts running the game and the game versions. Keep the same Steam players and Relay when comparing Crossplay on and off."
        ));
        ui.label(tr!(
            "在实际对局中，对照各成员的来包、游戏取包和画面进度。只看菜单、心跳或邀请成功，无法判断这局是否经过工具。",
            "During play, compare incoming packets and reads for each peer with game progress. Menus, heartbeats and accepted invites alone do not establish that this session is using the tool."
        ));
        note(ui, tr!(
            "工具不读取或更改 Crossplay 开关。Mac 上的 CrossOver 只是运行 Windows 游戏的环境。",
            "The tool does not read or change Crossplay. CrossOver on Mac is the environment running the Windows game."
        ));
    });
}

#[derive(Clone, Copy)]
enum Trace<'a> {
    Relay,
    Traffic,
    Peer(&'a PeerInfo),
}

impl Trace<'_> {
    fn values(self, p: &TrendPoint) -> Option<(f32, f32)> {
        match self {
            Self::Relay => Some((p.relay_ms? as f32, 0.0)),
            Self::Traffic => Some((p.sent_per_sec?, p.received_per_sec?)),
            Self::Peer(peer) => Some((p.member(peer)?.probe_ms? as f32, 0.0)),
        }
    }

    fn timeout(self, p: &TrendPoint) -> bool {
        matches!(self, Self::Peer(peer) if p.member(peer).is_some_and(|m| m.timed_out))
    }

    fn reading(self, p: &TrendPoint) -> String {
        match self.values(p) {
            Some((sent, received)) if matches!(self, Self::Traffic) =>
                trf!("发 ↑ {sent:.1}  收 ↓ {received:.1} 包/秒", "Out ↑ {sent:.1}  In ↓ {received:.1} pkt/s"),
            Some((value, _)) => format!("{value:.0} ms"),
            None if self.timeout(p) => tr!("超时", "Timed out").into(),
            None => tr!("无样本", "No sample").into(),
        }
    }
}

// 两个方向共用刻度，发送在零线上方，接收在下方。零值画点，无读数则留空。
fn plot(ui: &mut egui::Ui, points: &[TrendPoint], trace: Trace<'_>) {
    let (Some(first), Some(last)) = (points.first(), points.last()) else { return; };
    let title = match trace {
        Trace::Relay => tr!("本机到服务器", "Local to Relay"),
        Trace::Peer(_) => tr!("成员 TCP 往返", "Peer TCP round trip"),
        Trace::Traffic => tr!("游戏收发", "Game packets"),
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(title).font(bold(13.5)));
        ui.label(RichText::new(trace.reading(last)).size(13.0));
    });
    let split = matches!(trace, Trace::Traffic);
    let height = if split { 126.0 } else { 92.0 };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), egui::Sense::hover());
    if !ui.is_rect_visible(rect) || rect.width() < 100.0 {
        return;
    }

    let painter = ui.painter();
    painter.rect_filled(rect, pal().control_radius, pal().surface);
    let area = Rect::from_min_max(rect.min + Vec2::new(48.0, 12.0), rect.max - Vec2::new(12.0, 23.0));
    let zero = if split { area.center().y } else { area.bottom() };
    let peak = points.iter().filter_map(|p| trace.values(p)).map(|(a, b)| a.max(b))
        .fold(1.0_f32, f32::max).ceil();
    let span = match last.at.duration_since(first.at).as_secs_f32() {
        secs if secs <= 10.0 => 10.0,
        secs if secs <= 30.0 => 30.0,
        _ => 60.0,
    };
    let age = |p: &TrendPoint| last.at.duration_since(p.at).as_secs_f32();
    let x = |p: &TrendPoint| area.right() - area.width() * age(p) / span;
    let scale = (zero - area.top()) / peak;
    let font = FontId::proportional(11.0);
    let grid = Stroke::new(1.0, pal().divider);
    let tick = |y, label: String| {
        painter.line_segment([pos2(area.left(), y), pos2(area.right(), y)], grid);
        painter.text(pos2(area.left() - 7.0, y), Align2::RIGHT_CENTER, label, font.clone(), pal().muted);
    };
    tick(area.top(), format!("{peak:.0}"));
    tick(zero, "0".into());
    if split {
        tick(area.bottom(), format!("{peak:.0}"));
    }
    for (fraction, align) in [(0.0, Align2::LEFT_BOTTOM), (0.5, Align2::CENTER_BOTTOM), (1.0, Align2::RIGHT_BOTTOM)] {
        let at = area.left() + fraction * area.width();
        painter.line_segment([pos2(at, area.top()), pos2(at, area.bottom())], grid);
        let label = if fraction == 1.0 {
            tr!("末次", "Latest").into()
        } else {
            format!("-{:.0}s", span * (1.0 - fraction))
        };
        painter.text(pos2(at, rect.bottom() - 4.0), align, label, font.clone(), pal().muted);
    }
    let main = Tone::Accent.fg();
    let other = Tone::Info.fg();
    let bar = (area.width() / span * 0.55).clamp(1.5, 6.0);
    let mut previous: Option<(Instant, Pos2)> = None;
    for sample in points {
        let at = x(sample);
        let Some((a, b)) = trace.values(sample) else {
            previous = None;
            if trace.timeout(sample) {
                let center = pos2(at, area.center().y);
                for dy in [-2.5, 2.5] {
                    let d = Vec2::new(2.5, dy);
                    painter.line_segment([center - d, center + d], Stroke::new(1.5, Tone::Warn.fg()));
                }
            }
            continue;
        };
        let point = pos2(at, zero - a * scale);
        if split {
            if a > 0.0 {
                painter.line_segment([pos2(at, zero), point], Stroke::new(bar, main));
            }
            if b > 0.0 {
                painter.line_segment([pos2(at, zero), pos2(at, zero + b * scale)], Stroke::new(bar, other));
            }
            if a == 0.0 && b == 0.0 {
                painter.circle_filled(point, 1.5, pal().muted);
            }
        } else {
            if let Some((when, mut before)) = previous
                && sample.at.duration_since(when) < Duration::from_secs(2)
            {
                let stroke = Stroke::new(1.8, main);
                if matches!(trace, Trace::Peer(_)) {
                    let corner = pos2(at, before.y);
                    painter.line_segment([before, corner], stroke);
                    before = corner;
                }
                painter.line_segment([before, point], stroke);
            }
            painter.circle_filled(point, 1.8, main);
            previous = Some((sample.at, point));
        }
    }
    if let Some(mouse) = response.hover_pos().filter(|p| area.contains(*p)) {
        let distance = |p: &TrendPoint| (x(p) - mouse.x).abs();
        if let Some(sample) = points.iter().min_by(|a, b| distance(a).total_cmp(&distance(b)))
            .filter(|p| distance(p) <= area.width() / span * 0.75)
        {
            let at = x(sample);
            painter.line_segment([pos2(at, area.top()), pos2(at, area.bottom())], Stroke::new(1.0, pal().text));
            response.on_hover_text(trf!("末次采样前 {:.1} 秒 · {}", "{:.1}s before last sample · {}",
                age(sample), trace.reading(sample)));
        }
    }
}
