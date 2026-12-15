//! 传文件连接的拥塞控制：“让路”（scavenger，思路来自 LEDBAT / LEDBAT++，RFC 6817）。
//!
//! 远程画面走的隧道连接用固定的大窗口、不因丢包退让（见 [`crate::transport`]）。文件如果也这样发，
//! 会把线路的排队缓冲区灌满，画面的包跟着排长队、被挤掉。所以文件走一条**单独的连接**，用这里的算法：
//!
//! - 盯着排队时延（这一轮确认的最小往返时间 − 一段时间内见过的最小往返时间）。排队超过目标
//!   [`TARGET_DELAY`] 就按超出的比例成倍减窗；低于目标的一半时较快地加窗，接近目标时慢慢加。
//!   线路上只有文件时它能跑满线路（排队约为目标值）；画面数据一来、排队一涨，它立刻让开。
//! - 丢包时减半（每个往返最多一次），持续拥塞时退到最小窗口——在没有排队、超了就丢的限速器
//!   （例如中转服务器的令牌桶）上，也不会越传越堵。
//! - 可以设一个速率上限（[`RateCap`]，字节/秒，0 为不限）：经服务器中转时用它保护服务器流量。
//!   上限通过 noq 的 pacer 生效（`pacing_rate`），均匀发出、不成批涌出。上限随时可以改，下一个包就生效。
//!
//! 只依赖 noq 的拥塞控制接口，与画面、隧道无关。

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use noq_proto::RttEstimator;
use noq_proto::congestion::{Controller, ControllerFactory, ControllerMetrics};

/// 目标排队时延。画面数据在这个量级的额外排队下不会明显变卡；太小则在抖动大的线路（无线网）上
/// 文件跑不快（文件本来就是让路的一方，这可以接受）。
pub const TARGET_DELAY: Duration = Duration::from_millis(20);
/// 基准时延按多长的时间段记最小值、记几段（最近约 5 分钟里的最小往返时间当作“没有排队时”的往返时间）。
const BASE_BUCKET: Duration = Duration::from_secs(30);
const BASE_BUCKETS: usize = 10;
/// “当前时延”取最近几轮确认的最小值（滤掉确认延迟和单个包的抖动）。
const CURRENT_ROUNDS: usize = 4;
/// 最小窗口：2 个包。
const MIN_WINDOW_PACKETS: u64 = 2;
/// 初始窗口：10 个包（与常见 TCP/QUIC 相同）。
const INITIAL_WINDOW_PACKETS: u64 = 10;
/// 窗口上限（字节）。
const MAX_WINDOW: u64 = 64 * 1024 * 1024;
/// 丢包之后这么久之内只慢慢加窗（每个往返最多 1 个包）。在超出即丢、不排队的限速线路上看不到排队时延，
/// 只能靠丢包发现超了；加窗慢一些，撞线（连带画面丢包）的次数就少很多。
const LOSS_CALM: Duration = Duration::from_secs(10);

/// 速率上限（字节/秒，0 为不限），可以在连接进行中随时修改。克隆共享同一个值。
#[derive(Debug, Clone, Default)]
pub struct RateCap(Arc<AtomicU64>);

impl RateCap {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self(Arc::new(AtomicU64::new(bytes_per_sec)))
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    pub fn set(&self, bytes_per_sec: u64) {
        self.0.store(bytes_per_sec, Ordering::Relaxed);
    }
}

/// 拥塞控制的工厂（每条路径一个控制器，共用同一个速率上限）。
#[derive(Debug, Clone)]
pub struct ScavengerConfig {
    pub cap: RateCap,
    pub target: Duration,
}

impl ScavengerConfig {
    pub fn new(cap: RateCap) -> Self {
        Self {
            cap,
            target: TARGET_DELAY,
        }
    }
}

impl ControllerFactory for ScavengerConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Scavenger::new(
            now,
            current_mtu,
            self.cap.clone(),
            self.target,
        ))
    }
}

/// 一段时间内的最小往返时间（分段记，过期的段丢掉）。
#[derive(Debug, Clone, Default)]
struct BaseDelay {
    buckets: VecDeque<(Instant, Duration)>,
}

impl BaseDelay {
    fn push(&mut self, now: Instant, d: Duration) {
        match self.buckets.back_mut() {
            Some((start, min)) if now.saturating_duration_since(*start) < BASE_BUCKET => {
                *min = (*min).min(d);
            }
            _ => {
                self.buckets.push_back((now, d));
                while self.buckets.len() > BASE_BUCKETS {
                    self.buckets.pop_front();
                }
            }
        }
    }

    fn get(&self) -> Option<Duration> {
        self.buckets.iter().map(|(_, d)| *d).min()
    }
}

/// 让路的拥塞控制器。
#[derive(Debug, Clone)]
pub struct Scavenger {
    mtu: u64,
    window: u64,
    /// 慢启动阈值：窗口低于它时按慢启动加窗。
    ssthresh: u64,
    target: Duration,
    cap: RateCap,
    base: BaseDelay,
    /// 这一轮确认里最小的“发出到确认”时间。
    round_min: Option<Duration>,
    /// 这一轮确认的字节数。
    round_acked: u64,
    /// 最近几轮的最小值。
    recent: VecDeque<Duration>,
    /// 平滑往返时间（算速率上限对应的窗口用）。
    srtt: Duration,
    /// 上一次因丢包减窗的时刻（这之前发出的包再丢不重复减）。
    recovery_start: Option<Instant>,
    /// 最近一次算出的排队时延（统计用）。
    last_queue: Duration,
}

impl Scavenger {
    pub fn new(_now: Instant, mtu: u16, cap: RateCap, target: Duration) -> Self {
        let mtu = u64::from(mtu.max(1200));
        Self {
            mtu,
            window: INITIAL_WINDOW_PACKETS * mtu,
            ssthresh: u64::MAX,
            target,
            cap,
            base: BaseDelay::default(),
            round_min: None,
            round_acked: 0,
            recent: VecDeque::new(),
            srtt: Duration::from_millis(100),
            recovery_start: None,
            last_queue: Duration::ZERO,
        }
    }

    fn min_window(&self) -> u64 {
        MIN_WINDOW_PACKETS * self.mtu
    }

    /// 有速率上限时，窗口也不必超过“上限 × 往返时间”的两倍（多了只会让 pacer 之外的突发变大）。
    fn max_window(&self) -> u64 {
        match self.cap.get() {
            0 => MAX_WINDOW,
            c => {
                let rtt = self.srtt.max(Duration::from_millis(10)).as_secs_f64();
                ((c as f64 * rtt * 2.0) as u64)
                    .max(4 * self.mtu)
                    .min(MAX_WINDOW)
            }
        }
    }

    /// 确认了一个包（`srtt` 是当时的平滑往返时间）。
    fn ack(&mut self, now: Instant, sent: Instant, bytes: u64, srtt: Duration) {
        let sample = now.saturating_duration_since(sent);
        self.round_min = Some(self.round_min.map_or(sample, |m| m.min(sample)));
        self.round_acked += bytes;
        self.srtt = srtt;
    }

    /// 一轮确认结束：按排队时延调整窗口。
    fn end_round(&mut self, now: Instant, app_limited: bool) {
        let acked = std::mem::take(&mut self.round_acked);
        let Some(sample) = self.round_min.take() else {
            return;
        };
        self.base.push(now, sample);
        self.recent.push_back(sample);
        while self.recent.len() > CURRENT_ROUNDS {
            self.recent.pop_front();
        }
        let current = self.recent.iter().copied().min().unwrap_or(sample);
        let base = self.base.get().unwrap_or(current);
        let queue = current.saturating_sub(base);
        self.last_queue = queue;
        if acked == 0 {
            return;
        }
        let target = self.target.as_secs_f64().max(1e-3);
        let q = queue.as_secs_f64();
        let w = self.window as f64;
        let mut next = w;
        if q > target {
            // 超过目标：按超出的比例成倍减（每个往返最多减一半）。
            let over = ((q - target) / target).min(0.5);
            next = w - acked as f64 * over;
            self.ssthresh = self.ssthresh.min(next as u64);
        } else if !app_limited {
            if self.window < self.ssthresh {
                // 慢启动：排队到目标的一半就停。
                if q > target / 2.0 {
                    self.ssthresh = self.window;
                } else {
                    next = w + acked as f64;
                }
            } else if q < target / 2.0
                && self
                    .recovery_start
                    .is_none_or(|t| now.saturating_duration_since(t) >= LOSS_CALM)
            {
                // 离目标还远：每个往返最多加约 1/8 个窗口，越接近目标加得越少。
                let room = 1.0 - 2.0 * q / target;
                next = w + acked as f64 / 8.0 * room + self.mtu as f64 * acked as f64 / w;
            } else {
                // 接近目标：每个往返最多加 1 个包。
                let room = (target - q) / target;
                next = w + self.mtu as f64 * acked as f64 / w * room;
            }
        }
        self.window = (next.max(0.0) as u64).clamp(self.min_window(), self.max_window());
    }
}

impl Controller for Scavenger {
    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        _pn: u64,
        _app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.ack(now, sent, bytes, rtt.get());
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        _in_flight: u64,
        app_limited: bool,
        _largest_packet_num_acked: Option<u64>,
    ) {
        self.end_round(now, app_limited);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        _is_ecn: bool,
        _lost_bytes: u64,
        _largest_lost_pn: u64,
    ) {
        if is_persistent_congestion {
            self.window = self.min_window();
            self.ssthresh = self.window;
            self.recovery_start = Some(now);
            return;
        }
        if self.recovery_start.is_some_and(|r| sent <= r) {
            return;
        }
        self.recovery_start = Some(now);
        self.window = (self.window / 2).max(self.min_window());
        self.ssthresh = self.window;
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = u64::from(new_mtu.max(1200));
        self.window = self.window.max(self.min_window());
    }

    fn window(&self) -> u64 {
        self.window
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut m = ControllerMetrics::default();
        m.congestion_window = self.window;
        m.ssthresh = (self.ssthresh != u64::MAX).then_some(self.ssthresh);
        let cap = self.cap.get();
        if cap > 0 {
            // 有上限时由我们给出发送速率：窗口对应的速率和上限取小。
            let rtt = self.srtt.max(Duration::from_millis(1)).as_secs_f64();
            let by_window = (self.window as f64 / rtt * 1.25) as u64;
            m.pacing_rate = Some(by_window.min(cap).max(1));
        }
        m
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        INITIAL_WINDOW_PACKETS * self.mtu
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 不经网络，直接喂确认：模拟“发一个窗口、过一个往返、全部确认”。
    struct Sim {
        c: Scavenger,
        now: Instant,
    }

    impl Sim {
        fn new(cap: u64) -> Self {
            let now = Instant::now();
            Self {
                c: Scavenger::new(now, 1200, RateCap::new(cap), TARGET_DELAY),
                now,
            }
        }

        /// 一个往返：窗口全部发出，`rtt` 后全部确认。
        fn round(&mut self, rtt: Duration) {
            let sent = self.now;
            self.now += rtt;
            let n = (self.c.window() / 1200).max(1);
            for _ in 0..n {
                self.c.ack(self.now, sent, 1200, rtt);
            }
            self.c.on_end_acks(self.now, 0, false, Some(n));
        }
    }

    #[test]
    fn grows_without_queue_and_yields_to_queue() {
        let mut s = Sim::new(0);
        let base = Duration::from_millis(40);
        for _ in 0..20 {
            s.round(base);
        }
        let big = s.c.window();
        assert!(big > 100 * 1200, "没有排队时应当长大：{big}");
        // 排队时延 60 毫秒（目标的 3 倍）：每个往返减一半，很快退到很小
        // （“当前时延”取最近几轮确认的最小值，头几轮还看不到排队）。
        for _ in 0..12 {
            s.round(base + Duration::from_millis(60));
        }
        let small = s.c.window();
        assert!(small < big / 50, "{big} → {small}");
        // 排队消失后重新长大。
        for _ in 0..40 {
            s.round(base);
        }
        assert!(s.c.window() > small * 4);
    }

    #[test]
    fn loss_halves_once_per_round_and_cap_limits_rate() {
        let mut s = Sim::new(0);
        for _ in 0..10 {
            s.round(Duration::from_millis(30));
        }
        let w = s.c.window();
        let t = s.now;
        s.c.on_congestion_event(t, t - Duration::from_millis(1), false, false, 1200, 1);
        assert_eq!(s.c.window(), w / 2);
        // 同一轮里更早发出的包再丢，不重复减。
        s.c.on_congestion_event(t, t - Duration::from_millis(2), false, false, 1200, 2);
        assert_eq!(s.c.window(), w / 2);
        s.c.on_congestion_event(t, t, true, false, 1200, 3);
        assert_eq!(s.c.window(), 2 * 1200);
        // 丢包之后的一段时间里只慢慢加窗（每个往返最多 1 个包）。
        let w0 = s.c.window();
        for _ in 0..5 {
            s.round(Duration::from_millis(30));
        }
        assert!(s.c.window() <= w0 + 5 * 1200, "{}", s.c.window());
        // 速率上限：pacing_rate 不超过上限；改了立即生效。
        let mut s = Sim::new(1_000_000);
        for _ in 0..30 {
            s.round(Duration::from_millis(30));
        }
        let r = s.c.metrics().pacing_rate.unwrap();
        assert!(r <= 1_000_000, "{r}");
        s.c.cap.set(0);
        assert!(s.c.metrics().pacing_rate.is_none());
    }
}
