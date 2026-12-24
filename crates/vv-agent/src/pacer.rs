//! 被控端隧道出口的“平滑发送”：把画面数据按速率均匀地送进隧道。
//!
//! ## 为什么要平滑
//!
//! Sunshine 发每一帧时几乎不控制节奏（源码 `src/stream.cpp` 按千兆的 80% 限速），一帧几十个包在不到 1 毫秒里
//! 全部发出，瞬时速率几百 Mbps；隧道原样转发。2026-12-03 在一条真实的跨境线路（往返约 290 毫秒，直连）上实测：
//! 均匀发送 8 Mbps 丢 0/7664 个包，同样的平均速率改成成批突发（每 100 毫秒里 20 毫秒按 40 Mbps 发约 95 个包）丢 23%；
//! 瞬时速率越高丢得越多（突发 47 个包丢 5.8%，100 Mbps 突发丢 28%）。丢的是每一帧的尾巴，超过纠错能力就整帧作废，
//! 于是实际码率只有 5～9 Mbps 时画面就丢帧 30%～84%。
//!
//! ## 做法
//!
//! 只对画面端口（Sunshine 基准端口 + [`vv_proto::ports::VIDEO_OFFSET`]）的包排队，按主控端下发的速率 R
//! （见控制消息 `PaceSet`，主控端取画面码率的 1.5 倍）用令牌桶发出；音频、控制等其它端口的包不排队、立即发。
//! 持续发送测试的“按帧突发”模式（`sustain … frames`）也走这同一条路径。没有收到速率（旧版本的主控端，或速率为 0）
//! 时不平滑，和以前完全一样。
//!
//! - **突发额度**很小：[`BURST_PACKETS`]（8）个包或 [`BURST_TIME`]（2 毫秒）的量，取较大者。依据：上面那条线路上
//!   47 个包的突发已经丢 5.8%，8 个包远小于它；又至少能容下 1 毫秒节拍里应发的量，节拍稍有延迟时不至于少发。
//! - **节拍**：队列不空时每 [`TICK`]（1 毫秒）左右醒来一次，按“经过的时间 × 速率”补发；每次补发的量封顶在
//!   突发额度 + 这段时间应得的量，不会把积压一次倒出去。计时器偶尔睡过头（例如 Windows 默认约 15.6 毫秒的精度）时
//!   只是变成一小批一小批，平均速率不变。Windows 上平滑开启期间用 `timeBeginPeriod(1)` 把系统计时精度提到 1 毫秒。
//! - **队列上限**按时间算：最多积压 R × [`QUEUE_TIME`]（250 毫秒）的字节，至少 [`QUEUE_MIN_BYTES`]（256 KB，
//!   与 QUIC 数据报发送缓冲区相同，能放下一个高码率的关键帧）。超出时丢新包并计数（“平滑队列丢弃”）；
//!   这些丢弃也算进发送计数里的“没送进隧道”，主控端算出的送达率会反映出来。
//! - 统计：平滑是否开启、当前速率、每个统计周期里包在队列里等待的平均和最长时间、平滑队列丢弃（见 [`crate::stats`]）。

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use iroh::endpoint::Connection;
use tokio::sync::Notify;
use vv_proto::frame::ProbePacket;

use crate::probe::{ProbeSent, try_send_datagram};
use crate::stats::{LinkCounters, Stats, add, inc};
use crate::tunnel::DatagramSender;

/// 突发额度：至少这么多个包……
pub const BURST_PACKETS: usize = 8;
/// ……或这么长时间的量，取较大者。
pub const BURST_TIME: Duration = Duration::from_millis(2);
/// 算“8 个包”用的包长（字节）：Moonlight 用 `--packet-size 1024` 时一个画面包约 1040 字节，留些余量。
const PACKET_BYTES: usize = 1100;
/// 队列最多积压多长时间的量。
pub const QUEUE_TIME: Duration = Duration::from_millis(250);
/// 队列上限至少这么多字节。
pub const QUEUE_MIN_BYTES: usize = 256 * 1024;
/// 队列不空时的节拍（最短睡眠）。
pub const TICK: Duration = Duration::from_millis(1);

/// 速率 `rate`（字节/秒）下的突发额度（字节）。
pub fn burst_bytes(rate: f64) -> f64 {
    ((BURST_PACKETS * PACKET_BYTES) as f64).max(rate * BURST_TIME.as_secs_f64())
}

/// 速率 `rate`（字节/秒）下的队列上限（字节）。
pub fn queue_cap(rate: f64) -> usize {
    ((rate * QUEUE_TIME.as_secs_f64()) as usize).max(QUEUE_MIN_BYTES)
}

fn rate_of(kbps: u32) -> f64 {
    kbps as f64 * 1000.0 / 8.0
}

/// 令牌桶（纯计算，便于测试）。单位：字节、字节/秒。
#[derive(Debug, Clone)]
pub(crate) struct Bucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
    /// 上次处理完之后队列里还有没有包。有包时这段时间“应得的量”全都可以补发；
    /// 没包（空闲）时令牌只攒到突发额度为止。
    busy: bool,
}

impl Bucket {
    pub fn new(rate: f64, now: Instant) -> Self {
        let burst = burst_bytes(rate);
        Self {
            rate,
            burst,
            tokens: burst,
            last: now,
            busy: false,
        }
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// 改速率（先按旧速率结算到现在）。
    pub fn set_rate(&mut self, rate: f64, now: Instant) {
        self.refill(now);
        self.rate = rate;
        self.burst = burst_bytes(rate);
        self.tokens = self.tokens.min(self.burst);
    }

    /// 按经过的时间补充令牌：忙时为 min(剩余, 突发额度) + 这段时间应得的量；空闲时最多攒到突发额度。
    pub fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = if self.busy {
            self.tokens.min(self.burst) + dt * self.rate
        } else {
            (self.tokens + dt * self.rate).min(self.burst)
        };
    }

    /// 能发 `len` 字节就扣掉并返回 `true`。比突发额度还大的包（不应出现）只要求攒满额度，允许欠账。
    pub fn try_take(&mut self, len: usize) -> bool {
        let need = (len as f64).min(self.burst);
        if self.tokens >= need {
            self.tokens -= len as f64;
            true
        } else {
            false
        }
    }

    /// 还要等多久才能发 `len` 字节（至少一个节拍）。
    pub fn wait_for(&self, len: usize) -> Duration {
        let need = (len as f64).min(self.burst) - self.tokens;
        let secs = if need <= 0.0 { 0.0 } else { need / self.rate };
        Duration::from_secs_f64(secs).max(TICK)
    }

    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }
}

/// 一个测速包（持续发送测试的“按帧突发”模式）：序号在真正送进隧道时才定。
#[derive(Debug, Clone)]
pub(crate) struct ProbeItem {
    pub id: u32,
    pub step: u8,
    pub send_us: u32,
    pub size: usize,
    pub sink: Arc<ProbeSink>,
}

/// 按帧突发的持续发送测试的发送记录：序号、每秒发出 / 没发出的包数、还在队列里的包数。
#[derive(Debug, Default)]
pub(crate) struct ProbeSink(Mutex<SinkState>);

#[derive(Debug, Default)]
struct SinkState {
    seq: u32,
    out: ProbeSent,
    pending: u32,
}

impl ProbeSink {
    fn with<R>(&self, f: impl FnOnce(&mut SinkState) -> R) -> R {
        f(&mut self.0.lock().expect("锁中毒"))
    }

    /// 开始第 `step` 秒（之前没开始过的秒补成 0）。
    pub fn start_step(&self, step: usize) {
        self.with(|s| {
            while s.out.sent.len() <= step {
                s.out.sent.push(0);
                s.out.dropped.push(0);
            }
        });
    }

    fn queued(&self, n: u32) {
        self.with(|s| s.pending += n);
    }

    /// 成功送进隧道时取序号。
    fn next_seq(&self) -> u32 {
        self.with(|s| s.seq)
    }

    fn done(&self, step: u8, ok: bool) {
        self.with(|s| {
            let k = step as usize;
            if k < s.out.sent.len() {
                if ok {
                    s.out.sent[k] += 1;
                } else {
                    s.out.dropped[k] += 1;
                }
            }
            if ok {
                s.seq += 1;
            }
            s.pending = s.pending.saturating_sub(1);
        });
    }

    /// 等队列里属于这次测试的包都发完（或丢掉），最多等 `max`。
    pub async fn wait_idle(&self, max: Duration) {
        let t = Instant::now();
        while self.with(|s| s.pending) > 0 && t.elapsed() < max {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub fn take(&self) -> ProbeSent {
        self.with(|s| std::mem::take(&mut s.out))
    }
}

/// 要送进隧道的东西。
#[derive(Debug)]
pub(crate) enum Item {
    /// Sunshine 的一个 UDP 包（被控端一侧的端口）。
    Udp { port: u16, data: Bytes },
    /// 测速包。
    Probe(ProbeItem),
}

impl Item {
    fn len(&self) -> usize {
        match self {
            Item::Udp { data, .. } => data.len(),
            Item::Probe(p) => p.size,
        }
    }
}

#[derive(Debug)]
struct Queued {
    at: Instant,
    len: usize,
    item: Item,
}

#[derive(Debug, Default)]
struct State {
    /// 平滑速率（kbps），0 为不平滑。
    kbps: u32,
    q: VecDeque<Queued>,
    q_bytes: usize,
}

/// 一条隧道连接上的平滑发送器（被控端）。
#[derive(Debug)]
pub(crate) struct Pacer {
    conn: Connection,
    sender: Arc<DatagramSender>,
    link: Arc<LinkCounters>,
    stats: Arc<Stats>,
    st: Mutex<State>,
    wake: Notify,
}

impl Pacer {
    pub fn new(
        conn: Connection,
        sender: Arc<DatagramSender>,
        link: Arc<LinkCounters>,
        stats: Arc<Stats>,
    ) -> Self {
        Self {
            conn,
            sender,
            link,
            stats,
            st: Mutex::new(State::default()),
            wake: Notify::new(),
        }
    }

    /// 当前速率（kbps，0 为不平滑）。
    pub fn kbps(&self) -> u32 {
        self.st.lock().expect("锁中毒").kbps
    }

    /// 设置平滑速率（kbps），0 关闭（队列里剩下的立即发出）。
    pub fn set_kbps(&self, kbps: u32) {
        let kbps = kbps.min(vv_proto::session::PACE_MAX_KBPS);
        self.st.lock().expect("锁中毒").kbps = kbps;
        self.stats.pace_kbps.store(kbps as u64, Ordering::Relaxed);
        self.wake.notify_one();
    }

    /// 送一个画面 UDP 包：不平滑且队列为空时直接发（不复制），否则排队。
    pub fn send_udp(&self, port: u16, payload: &[u8]) {
        {
            let st = self.st.lock().expect("锁中毒");
            if st.kbps == 0 && st.q.is_empty() {
                drop(st);
                self.sender.send(&self.conn, &self.link, port, payload);
                return;
            }
        }
        self.push(Item::Udp {
            port,
            data: Bytes::copy_from_slice(payload),
        });
    }

    /// 一次交进一批测速包（一帧）。不平滑时立即全部发出（模拟 Sunshine）。
    pub fn send_probes(&self, items: Vec<ProbeItem>) {
        if let Some(p) = items.first() {
            p.sink.queued(items.len() as u32);
        }
        for p in items {
            self.push(Item::Probe(p));
        }
    }

    fn push(&self, item: Item) {
        let len = item.len();
        let mut st = self.st.lock().expect("锁中毒");
        if st.kbps == 0 && st.q.is_empty() {
            drop(st);
            self.send_item(item);
            return;
        }
        if st.kbps > 0 && st.q_bytes + len > queue_cap(rate_of(st.kbps)) {
            drop(st);
            self.drop_item(item);
            return;
        }
        let was_empty = st.q.is_empty();
        st.q_bytes += len;
        st.q.push_back(Queued {
            at: Instant::now(),
            len,
            item,
        });
        drop(st);
        if was_empty {
            self.wake.notify_one();
        }
    }

    fn drop_item(&self, item: Item) {
        inc(&self.stats.pace_dropped);
        match item {
            Item::Udp { .. } => inc(&self.link.dropped),
            Item::Probe(p) => p.sink.done(p.step, false),
        }
    }

    fn send_item(&self, item: Item) {
        match item {
            Item::Udp { port, data } => self.sender.send(&self.conn, &self.link, port, &data),
            Item::Probe(p) => {
                let size = self
                    .conn
                    .max_datagram_size()
                    .map_or(p.size, |m| m.min(p.size));
                let pkt = ProbePacket {
                    id: p.id,
                    step: p.step,
                    seq: p.sink.next_seq(),
                    send_us: p.send_us,
                };
                let ok = try_send_datagram(&self.conn, pkt.encode(size));
                if ok {
                    inc(&self.stats.probe_tx);
                }
                p.sink.done(p.step, ok);
            }
        }
    }

    /// 发送循环：直到任务被取消（连接结束时）。
    pub async fn run(self: Arc<Self>) {
        let mut bucket: Option<Bucket> = None;
        let mut _hires: Option<HighResTimer> = None;
        loop {
            let mut out: Vec<Queued> = Vec::new();
            let paced;
            let wait = {
                let mut st = self.st.lock().expect("锁中毒");
                let now = Instant::now();
                if st.kbps == 0 {
                    bucket = None;
                    _hires = None;
                    paced = false;
                    out.extend(st.q.drain(..));
                    st.q_bytes = 0;
                    None
                } else {
                    paced = true;
                    if _hires.is_none() {
                        _hires = Some(HighResTimer::begin());
                    }
                    let rate = rate_of(st.kbps);
                    let b = bucket.get_or_insert_with(|| Bucket::new(rate, now));
                    if b.rate() != rate {
                        b.set_rate(rate, now);
                    }
                    b.refill(now);
                    while let Some(f) = st.q.front() {
                        if !b.try_take(f.len) {
                            break;
                        }
                        let x = st.q.pop_front().expect("刚看过");
                        st.q_bytes -= x.len;
                        out.push(x);
                    }
                    b.set_busy(!st.q.is_empty());
                    st.q.front().map(|f| b.wait_for(f.len))
                }
            };
            let now = Instant::now();
            for x in out {
                if paced {
                    let us = now.saturating_duration_since(x.at).as_micros() as u64;
                    inc(&self.stats.pace_sent);
                    add(&self.stats.pace_wait_us_sum, us);
                    self.stats.pace_wait_us_max.fetch_max(us, Ordering::Relaxed);
                }
                self.send_item(x.item);
            }
            match wait {
                None => self.wake.notified().await,
                Some(d) => {
                    tokio::select! {
                        _ = tokio::time::sleep(d) => {}
                        _ = self.wake.notified() => {}
                    }
                }
            }
        }
    }
}

/// Windows 上把系统计时精度提到 1 毫秒（默认约 15.6 毫秒，1 毫秒的节拍会变成 15 毫秒一批），
/// drop 时恢复。其它系统本来就是毫秒级，什么也不做。
///
/// Windows 11 起，有窗口的进程在窗口被最小化、完全遮住时，系统默认可能不理会这个请求（微软
/// `timeBeginPeriod`、`SetProcessInformation` 的文档），而“在后台运行”正是最小化。所以第一次用时另外声明
/// “始终遵守本进程的计时精度请求”；旧系统不认识这个开关，调用失败，也没有这个问题，忽略。
pub(crate) struct HighResTimer(());

#[cfg(windows)]
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};

/// 要求系统始终遵守本进程的计时精度请求（整个进程只需要说一次；没有精度请求时没有影响）。
#[cfg(windows)]
fn honor_timer_resolution() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
        ProcessPowerThrottling, SetProcessInformation,
    };
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // 控制掩码选中“忽略计时精度请求”这个机制，状态掩码为 0 表示关掉它。
        let st = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        // SAFETY: 句柄是当前进程的伪句柄；指针指向活着的局部变量，大小与类型一致，系统只读它。
        let ok = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                std::ptr::from_ref(&st).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        };
        if ok == 0 {
            tracing::debug!("系统不支持“始终遵守计时精度请求”（旧版 Windows），忽略");
        }
    });
}

impl HighResTimer {
    pub fn begin() -> Self {
        #[cfg(windows)]
        honor_timer_resolution();
        #[cfg(windows)]
        // SAFETY: 只传常数 1；与 drop 里的 timeEndPeriod(1) 一一配对（系统按进程计数）。
        unsafe {
            timeBeginPeriod(1);
        }
        Self(())
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        #[cfg(windows)]
        // SAFETY: 与 begin 里的 timeBeginPeriod(1) 配对。
        unsafe {
            timeEndPeriod(1);
        }
    }
}

impl std::fmt::Debug for HighResTimer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HighResTimer")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PKT: usize = 1040;

    /// 一帧 40 个包同时到达（9 Mbps）：先放出突发额度那么多，之后每毫秒约 1 个，平均速率等于设定值。
    #[test]
    fn frame_is_spread_at_rate() {
        let t0 = Instant::now();
        let rate = rate_of(9000);
        let mut b = Bucket::new(rate, t0);
        let mut left = 40usize;
        let mut first = 0;
        while left > 0 && b.try_take(PKT) {
            left -= 1;
            first += 1;
        }
        assert_eq!(first, 8, "突发额度约 8 个包");
        b.set_busy(true);
        // 每 1 毫秒醒来一次补发。
        let mut t = t0;
        let mut sent_at = Vec::new();
        while left > 0 {
            t += Duration::from_millis(1);
            b.refill(t);
            while left > 0 && b.try_take(PKT) {
                left -= 1;
                sent_at.push(t);
            }
            b.set_busy(left > 0);
        }
        // 剩下 32 个包 × 1040 字节 ÷ 1.125 MB/s ≈ 29.6 毫秒。
        let took = sent_at.last().unwrap().duration_since(t0);
        assert!(
            (Duration::from_millis(28)..=Duration::from_millis(32)).contains(&took),
            "{took:?}"
        );
        // 任何 1 毫秒里不超过 2 个包。
        let mut per_ms = std::collections::HashMap::new();
        for s in &sent_at {
            *per_ms.entry(*s).or_insert(0) += 1;
        }
        assert!(per_ms.values().all(|&n| n <= 2), "{per_ms:?}");
    }

    /// 计时器睡过头 15 毫秒（Windows 默认精度）：只补发这段时间应得的量（加上剩余的突发额度），不把积压全倒出去。
    #[test]
    fn oversleep_releases_only_what_is_due() {
        let t0 = Instant::now();
        let rate = rate_of(9000);
        let mut b = Bucket::new(rate, t0);
        for _ in 0..8 {
            assert!(b.try_take(PKT));
        }
        assert!(!b.try_take(PKT));
        b.set_busy(true);
        b.refill(t0 + Duration::from_millis(15));
        let mut n = 0;
        while b.try_take(PKT) {
            n += 1;
        }
        // 15 毫秒 × 1.125 MB/s ≈ 16.9 KB ≈ 16 个包。
        assert!((15..=17).contains(&n), "{n}");
    }

    /// 空闲很久之后，令牌只攒到突发额度，不会让下一帧整帧冲出去。
    #[test]
    fn idle_accumulates_only_burst() {
        let t0 = Instant::now();
        let mut b = Bucket::new(rate_of(9000), t0);
        b.refill(t0 + Duration::from_secs(5));
        let mut n = 0;
        while b.try_take(PKT) {
            n += 1;
        }
        assert_eq!(n, 8);
        // 高速率时突发额度按 2 毫秒算。
        let fast = rate_of(100_000);
        assert!((burst_bytes(fast) - 25_000.0).abs() < 1.0);
        assert_eq!(queue_cap(rate_of(4000)), QUEUE_MIN_BYTES);
        assert_eq!(queue_cap(rate_of(9000)), 281_250);
        assert_eq!(queue_cap(fast), 3_125_000);
        // 下一个包要等多久：至少一个节拍。
        assert_eq!(b.wait_for(PKT), TICK);
    }
}
