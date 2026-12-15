//! 计数器与定时打印的一行统计。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use iroh::endpoint::Connection;

use crate::net::{PathInfo, RelayAddrs, path_info};

/// 代理的全部计数器（所有隧道连接累加）。
#[derive(Debug, Default)]
pub struct Stats {
    /// 发出的 QUIC 数据报数（含分片）。
    pub dgram_tx: AtomicU64,
    /// 收到的 QUIC 数据报数（含分片）。
    pub dgram_rx: AtomicU64,
    /// 隧道送出的 UDP 载荷字节。
    pub udp_bytes_tx: AtomicU64,
    /// 隧道收到并交付的 UDP 载荷字节。
    pub udp_bytes_rx: AtomicU64,
    /// 成功入队发出的分片数。
    pub frag_tx: AtomicU64,
    /// 需要分片的 UDP 包数。
    pub frag_msgs_tx: AtomicU64,
    /// 收到的分片数。
    pub frag_rx: AtomicU64,
    /// 重组成功的 UDP 包数。
    pub reassembled: AtomicU64,
    /// 因超时被丢弃的不完整分片组数。
    pub reasm_expired: AtomicU64,
    /// 因过大无法发送而丢弃的 UDP 包数。
    pub drop_too_large: AtomicU64,
    /// 数据报发送缓冲区已满而丢弃的数据报数（精确计数，丢的是新包）。
    pub drop_buffer_full: AtomicU64,
    /// 不允许而丢弃的数据报数：被控端是端口不在白名单内；主控端是本地入口收到了不是本机程序发来的包。
    pub drop_not_allowed: AtomicU64,
    /// 主控端还没见过 Moonlight 发来的包、不知道回给谁而丢弃的数（主控端）。
    pub drop_no_peer: AtomicU64,
    /// 其它原因丢弃（格式错误、本地套接字错误、隧道未连接等）。
    pub drop_other: AtomicU64,
    /// 累计 TCP 连接数。
    pub tcp_total: AtomicU64,
    /// 当前活动 TCP 连接数。
    pub tcp_active: AtomicU64,
    /// 被拒绝的 TCP 请求数。
    pub tcp_refused: AtomicU64,
    /// 发出的测速包数（被控端）。
    pub probe_tx: AtomicU64,
    /// 收下的测速包数（主控端）。
    pub probe_rx: AtomicU64,
    /// 拒收的测速包数（没有请求测速、测速号不对，或者是被控端收到的）。
    pub probe_rejected: AtomicU64,
    /// 平滑发送的速率（kbps，0 为不平滑）。被控端是正在用的速率；主控端是请对方使用的速率。
    pub pace_kbps: AtomicU64,
    /// 经平滑队列发出的包数（被控端）。
    pub pace_sent: AtomicU64,
    /// 平滑队列积压超过上限而丢弃的包数（被控端，丢的是新包）。
    pub pace_dropped: AtomicU64,
    /// 经平滑队列发出的包在队列里等待的总时长（微秒），与 `pace_sent` 一起算平均。
    pub pace_wait_us_sum: AtomicU64,
    /// 本统计周期内在平滑队列里等得最久的包等了多久（微秒）；每出一次统计报告清零。
    pub pace_wait_us_max: AtomicU64,
    /// 发出的麦克风包数（主控端）。
    pub mic_tx: AtomicU64,
    /// 收下交给麦克风播放的包数（被控端）。
    pub mic_rx: AtomicU64,
    /// 拒收的麦克风包数（被控端没为这台主控端打开麦克风，或者是主控端收到的）。
    pub mic_rejected: AtomicU64,
    /// 当前活动的隧道连接（用于打印路径与 RTT）。
    conns: Mutex<Vec<(Connection, Arc<AtomicU64>)>>,
    /// 最近一次算出的送达率（来自控制通道的发送计数报告）。
    pub(crate) link_quality: Arc<Mutex<Option<LinkQuality>>>,
}

/// 一条隧道连接上的数据报计数（只算 Sunshine 的数据，不含测速包），用来算送达率。
#[derive(Debug, Default)]
pub struct LinkCounters {
    /// 成功送进隧道的数据报数（一个分片算一个）。
    pub tx: AtomicU64,
    /// 因发送缓冲区满、过大等原因没送进隧道的数据报数。
    pub dropped: AtomicU64,
    /// 从隧道收到的数据报数。
    pub rx: AtomicU64,
}

/// 隧道两个方向的送达率（由双方每秒互报的发送计数算出，近几秒的平均）。
///
/// “送达”指对方送进隧道（或因本机缓冲区满没送进去）的数据报里，本端实际收到的比例；
/// 在网络上丢的、在对方本机缓冲区里丢的都算没送达。对方没有发数据时为 `None`。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkQuality {
    /// 对方发来的数据报的送达率（0～1）。主控端这边就是“画面方向”。
    pub incoming_delivery: Option<f64>,
    /// 这段时间里对方发出的、本端没收到的数据报数。
    pub incoming_lost: u64,
    /// 这段时间里对方发出的数据报数。
    pub incoming_sent: u64,
    /// 本端发出的数据报的送达率（对方算好报回来的，约晚 1 秒）。
    pub outgoing_delivery: Option<f64>,
    /// 统计窗口（秒）。
    pub window_secs: f64,
}

impl LinkQuality {
    /// 一段中文，例如“送达率 ↓99.8%（3 秒内丢 12/5000）↑100.0%”。
    pub fn text(&self, incoming: &str, outgoing: &str) -> String {
        let pct = |d: Option<f64>| d.map_or("-".to_string(), |d| format!("{:.1}%", d * 100.0));
        format!(
            "送达率 {incoming}{}（{:.0} 秒内丢 {}/{}）{outgoing}{}",
            pct(self.incoming_delivery),
            self.window_secs,
            self.incoming_lost,
            self.incoming_sent,
            pct(self.outgoing_delivery)
        )
    }
}

/// 计数器快照，测试里方便断言。
#[derive(Debug, Clone, Copy, Default)]
pub struct Snapshot {
    pub dgram_tx: u64,
    pub dgram_rx: u64,
    pub udp_bytes_tx: u64,
    pub udp_bytes_rx: u64,
    pub frag_tx: u64,
    pub frag_msgs_tx: u64,
    pub frag_rx: u64,
    pub reassembled: u64,
    pub reasm_expired: u64,
    pub drop_too_large: u64,
    pub drop_buffer_full: u64,
    pub drop_not_allowed: u64,
    pub drop_no_peer: u64,
    pub drop_other: u64,
    pub tcp_total: u64,
    pub tcp_active: u64,
    pub tcp_refused: u64,
    pub probe_tx: u64,
    pub probe_rx: u64,
    pub probe_rejected: u64,
    pub pace_kbps: u64,
    pub pace_sent: u64,
    pub pace_dropped: u64,
    pub pace_wait_us_sum: u64,
    /// 本统计周期到现在为止的最长等待（微秒）。
    pub pace_wait_us_max: u64,
    pub mic_tx: u64,
    pub mic_rx: u64,
    pub mic_rejected: u64,
}

/// 一个统计周期里的平滑发送情况。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaceStats {
    /// 速率（kbps）；0 为不平滑。
    pub kbps: u32,
    /// 这段时间经平滑队列发出的包数。
    pub sent: u32,
    /// 包在队列里等待的平均和最长时间（毫秒）；这段时间没有包经过队列时为 0。
    pub wait_avg_ms: f32,
    pub wait_max_ms: f32,
    /// 累计因积压过多丢弃的包数。
    pub dropped: u64,
}

/// 统计行里怎么显示平滑发送。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaceView {
    /// 被控端：真正在平滑的一方，显示速率、排队等待和丢弃。
    Host,
    /// 主控端：只显示请对方用的速率。
    Controller,
}

pub(crate) fn inc(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn add(c: &AtomicU64, n: u64) {
    c.fetch_add(n, Ordering::Relaxed);
}

impl Stats {
    pub fn snapshot(&self) -> Snapshot {
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        Snapshot {
            dgram_tx: g(&self.dgram_tx),
            dgram_rx: g(&self.dgram_rx),
            udp_bytes_tx: g(&self.udp_bytes_tx),
            udp_bytes_rx: g(&self.udp_bytes_rx),
            frag_tx: g(&self.frag_tx),
            frag_msgs_tx: g(&self.frag_msgs_tx),
            frag_rx: g(&self.frag_rx),
            reassembled: g(&self.reassembled),
            reasm_expired: g(&self.reasm_expired),
            drop_too_large: g(&self.drop_too_large),
            drop_buffer_full: g(&self.drop_buffer_full),
            drop_not_allowed: g(&self.drop_not_allowed),
            drop_no_peer: g(&self.drop_no_peer),
            drop_other: g(&self.drop_other),
            tcp_total: g(&self.tcp_total),
            tcp_active: g(&self.tcp_active),
            tcp_refused: g(&self.tcp_refused),
            probe_tx: g(&self.probe_tx),
            probe_rx: g(&self.probe_rx),
            probe_rejected: g(&self.probe_rejected),
            pace_kbps: g(&self.pace_kbps),
            pace_sent: g(&self.pace_sent),
            pace_dropped: g(&self.pace_dropped),
            pace_wait_us_sum: g(&self.pace_wait_us_sum),
            pace_wait_us_max: g(&self.pace_wait_us_max),
            mic_tx: g(&self.mic_tx),
            mic_rx: g(&self.mic_rx),
            mic_rejected: g(&self.mic_rejected),
        }
    }

    /// 登记一条隧道连接，返回它的“应用层已收数据报”计数器（由该连接的接收循环累加）。
    pub(crate) fn add_conn(&self, conn: &Connection) -> Arc<AtomicU64> {
        let mut v = self.conns.lock().expect("锁中毒");
        v.retain(|(c, _)| c.close_reason().is_none());
        let rx = Arc::new(AtomicU64::new(0));
        v.push((conn.clone(), rx.clone()));
        rx
    }

    /// 最近一次算出的送达率。
    pub fn link_quality(&self) -> Option<LinkQuality> {
        *self.link_quality.lock().expect("锁中毒")
    }

    fn live_conns(&self) -> Vec<(Connection, Arc<AtomicU64>)> {
        let mut v = self.conns.lock().expect("锁中毒");
        v.retain(|(c, _)| c.close_reason().is_none());
        v.clone()
    }
}

/// 一条连接的 QUIC 层统计，用于把丢包归因到具体环节。
#[derive(Debug, Clone, Copy)]
pub struct ConnLoss {
    /// noq 判定丢失的 QUIC 包（网络上丢的；打了补丁的 iroh 不再因套接字忙而丢包）。
    pub quic_lost_packets: u64,
    /// QUIC 层实际发出的数据报帧数。
    pub quic_dgram_frames_tx: u64,
    /// QUIC 层收到的数据报帧数。
    pub quic_dgram_frames_rx: u64,
    /// QUIC 层收到、但应用还没读到或已被 noq 接收缓冲区挤掉的数据报数。
    pub recv_overflow_or_queued: u64,
}

/// 读取一条连接的丢包归因数据。
pub fn conn_loss(conn: &Connection, app_rx: &AtomicU64) -> ConnLoss {
    let st = conn.stats();
    let rx_frames = st.frame_rx.datagram;
    ConnLoss {
        quic_lost_packets: st.lost_packets,
        quic_dgram_frames_tx: st.frame_tx.datagram,
        quic_dgram_frames_rx: rx_frames,
        recv_overflow_or_queued: rx_frames.saturating_sub(app_rx.load(Ordering::Relaxed)),
    }
}

/// 一次统计报告（定时通过事件发出）。
#[derive(Debug, Clone)]
pub struct StatsReport {
    /// 累计计数。
    pub counters: Snapshot,
    /// 每条活动隧道连接当前选用的路径。
    pub paths: Vec<PathInfo>,
    /// 这段时间内经隧道送出 / 收到的 UDP 载荷速率（Mbps）。
    pub up_mbps: f64,
    pub down_mbps: f64,
    /// 送达率（对方支持发送计数报告时才有）。主控端的 `incoming` 是画面方向（被控端 → 主控端）。
    pub link: Option<LinkQuality>,
    /// 平滑发送（被控端的实际情况；主控端只有速率）。
    pub pace: PaceStats,
    /// 排好版的一行中文统计，命令行直接打印。
    pub line: String,
}

/// 生成统计报告（记住上一次的计数以计算速率）。
pub(crate) struct StatsReporter {
    stats: Arc<Stats>,
    relays: RelayAddrs,
    cc: &'static str,
    /// 送达率的方向标记：（对方发来的, 本端发出的），主控端是（↓, ↑）。
    arrows: (&'static str, &'static str),
    pace_view: PaceView,
    last: Snapshot,
    last_t: Instant,
}

impl StatsReporter {
    pub fn new(
        stats: Arc<Stats>,
        relays: RelayAddrs,
        cc: &'static str,
        arrows: (&'static str, &'static str),
        pace_view: PaceView,
    ) -> Self {
        let last = stats.snapshot();
        Self {
            stats,
            relays,
            cc,
            arrows,
            pace_view,
            last,
            last_t: Instant::now(),
        }
    }

    pub fn report(&mut self) -> StatsReport {
        let now = Instant::now();
        let s = self.stats.snapshot();
        // 最长等待按统计周期算：取走并清零。
        let wait_max_us = self.stats.pace_wait_us_max.swap(0, Ordering::Relaxed);
        let pace_n = s.pace_sent.saturating_sub(self.last.pace_sent);
        let pace = PaceStats {
            kbps: s.pace_kbps as u32,
            sent: pace_n as u32,
            wait_avg_ms: if pace_n > 0 {
                (s.pace_wait_us_sum
                    .saturating_sub(self.last.pace_wait_us_sum) as f64
                    / pace_n as f64
                    / 1000.0) as f32
            } else {
                0.0
            },
            wait_max_ms: (wait_max_us as f64 / 1000.0) as f32,
            dropped: s.pace_dropped,
        };
        let pace_text = pace_text(self.pace_view, &pace);
        let dt = now.duration_since(self.last_t).as_secs_f64().max(0.001);
        let mbps = |a: u64, b: u64| (a.saturating_sub(b)) as f64 * 8.0 / dt / 1e6;
        let up = mbps(s.udp_bytes_tx, self.last.udp_bytes_tx);
        let down = mbps(s.udp_bytes_rx, self.last.udp_bytes_rx);
        let conns = self.stats.live_conns();
        let mut paths = Vec::new();
        let path_text = if conns.is_empty() {
            "隧道未连接".to_string()
        } else {
            conns
                .iter()
                .map(|(c, rx)| {
                    let l = conn_loss(c, rx);
                    let p = path_info(c, &self.relays);
                    let text = p.as_ref().map_or("暂无可用路径".to_string(), |p| p.to_string());
                    if let Some(p) = p {
                        paths.push(p);
                    }
                    format!(
                        "{text}，最大数据报 {}，QUIC 丢包 {}，QUIC 数据报帧 发 {} 收 {}，接收缓冲溢出/排队 {}",
                        c.max_datagram_size()
                            .map_or("-".to_string(), |m| m.to_string()),
                        l.quic_lost_packets,
                        l.quic_dgram_frames_tx,
                        l.quic_dgram_frames_rx,
                        l.recv_overflow_or_queued,
                    )
                })
                .collect::<Vec<_>>()
                .join(" | ")
        };
        let link = if conns.is_empty() {
            None
        } else {
            self.stats.link_quality()
        };
        let link_text = link.map_or(String::new(), |l| {
            format!(" | {}", l.text(self.arrows.0, self.arrows.1))
        });
        let probe_text = if s.probe_tx + s.probe_rx + s.probe_rejected > 0 {
            format!(
                " | 测速包 发 {} 收 {} 拒收 {}",
                s.probe_tx, s.probe_rx, s.probe_rejected
            )
        } else {
            String::new()
        };
        let line = format!(
            "[统计] {path_text} | 数据报 发 {} 收 {}（↑{up:.1} ↓{down:.1} Mbps）| 分片 发 {} 收 {} 重组 {} 超时丢 {} | 丢弃 过大 {} 缓冲满 {} 非白名单 {} 无对端 {} 其它 {} | TCP 活动 {} 累计 {} 拒绝 {}{link_text}{probe_text} | {pace_text} | 拥塞控制 {}",
            s.dgram_tx,
            s.dgram_rx,
            s.frag_tx,
            s.frag_rx,
            s.reassembled,
            s.reasm_expired,
            s.drop_too_large,
            s.drop_buffer_full,
            s.drop_not_allowed,
            s.drop_no_peer,
            s.drop_other,
            s.tcp_active,
            s.tcp_total,
            s.tcp_refused,
            self.cc,
        );
        self.last = s;
        self.last_t = now;
        StatsReport {
            counters: s,
            paths,
            up_mbps: up,
            down_mbps: down,
            link,
            pace,
            line,
        }
    }
}

/// 统计行里平滑发送的一段，例如“平滑 开 9.0 Mbps，排队等待 平均 2 / 最长 11 毫秒，平滑队列丢弃 0”。
fn pace_text(view: PaceView, p: &PaceStats) -> String {
    let rate = p.kbps as f64 / 1000.0;
    match view {
        PaceView::Controller if p.kbps > 0 => format!("平滑 已请对方按 {rate:.1} Mbps"),
        PaceView::Controller => "平滑 关".to_string(),
        PaceView::Host if p.kbps > 0 => format!(
            "平滑 开 {rate:.1} Mbps，排队等待 平均 {:.1} / 最长 {:.1} 毫秒，平滑队列丢弃 {}",
            p.wait_avg_ms, p.wait_max_ms, p.dropped
        ),
        PaceView::Host => format!("平滑 关，平滑队列丢弃 {}", p.dropped),
    }
}
