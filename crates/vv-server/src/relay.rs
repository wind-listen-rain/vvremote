//! UDP “端口对中转”。
//!
//! 每个会话占用两个 UDP 端口 X、Y：
//! - 从 X 收到的包，从 Y 发给被控端已锁定的地址；
//! - 从 Y 收到的包，从 X 发给主控端已锁定的地址。
//!
//! 所以主控端看到被控端在 `服务器:X`，被控端看到主控端在 `服务器:Y`。中转不拆包、不加封装，
//! 只转发不透明的 QUIC 包，端到端加密和 iroh 的身份验证都不受影响。
//!
//! 地址锁定：每一侧的地址取自该侧端口收到的第一个包，而且只接受源 IP 等于这一侧访问 HTTP 接口时
//! 所用 IP 的包；同一 IP 的新端口可以重新锁定（应对 NAT 重新映射）。会话空闲超过 `idle_timeout`
//! 后结束并归还端口。

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::Instant;
use tracing::{debug, info};

/// 中转配置。
#[derive(Debug, Clone)]
pub struct RelayConfig {
    /// 可用的 UDP 端口范围（每个会话占两个）。
    pub ports: RangeInclusive<u16>,
    /// 绑定的本机 IP（`0.0.0.0` 只收 IPv4；`::` 同时收 IPv4 和 IPv6）。
    pub bind_ip: IpAddr,
    /// 同时存在的会话上限。
    pub max_sessions: usize,
    /// 会话空闲多久后结束。
    pub idle_timeout: Duration,
    /// 每个会话、每个方向的带宽上限（Mbps）；`None` 不限。超出的包直接丢弃。
    ///
    /// 实现是令牌桶：允许约 100 毫秒、至少 256 KB 的突发，之后超出的包立即丢弃（不排队）。
    /// 所以刚开始的一小段时间里能短暂超过上限，测速和串流都要考虑这一点。
    pub max_mbps: Option<f64>,
    /// 测试用：按这个比例（0～1）随机丢包，两个方向都丢。默认 0。
    pub test_loss: f64,
    /// 测试用：按**瞬时**速率丢包（Mbps，每个会话、每个方向）；`None` 不用。
    ///
    /// 令牌桶的突发额度很小（[`TEST_BURST_WINDOW`]，约 10 毫秒的量），超出的包直接丢弃。均匀发送时只要平均速率
    /// 低于它就不丢；一次涌出几十个包（例如 Sunshine 发一帧）时尾巴被丢。用来在一台机器上复现
    /// 2026-12-03 在一条跨境线路上看到的“丢包取决于瞬时速率”的情况。可与 `max_mbps`、`test_loss` 同时用。
    pub test_burst_mbps: Option<f64>,
    /// 测试用：模拟一条“带宽有限、有排队缓冲”的线路（例如家用宽带的上行）：每个会话、每个方向按
    /// （Mbps, 最长排队时间）排队转发——包按这个速率依次发出，排队超过这个时间的新包被丢弃。`None` 不用。
    /// 和 `max_mbps`（超出立即丢、不排队）不同，这种线路上排队时延会随流量上升。
    pub test_queue: Option<(f64, Duration)>,
    /// 测试用：每个包额外延迟这么久再转发（两个方向都加，模拟远距离线路的传播时延）。默认 0。
    pub test_latency: Duration,
}

/// 测试用瞬时限速（`test_burst_mbps`）的突发额度：这么长时间的量。
pub const TEST_BURST_WINDOW: Duration = Duration::from_millis(10);

impl RelayConfig {
    /// 默认参数下的中转配置。
    pub fn new(ports: RangeInclusive<u16>, bind_ip: IpAddr) -> Self {
        let n = ports.clone().count();
        Self {
            ports,
            bind_ip,
            max_sessions: (n / 2).max(1),
            idle_timeout: Duration::from_secs(30),
            max_mbps: None,
            test_loss: 0.0,
            test_burst_mbps: None,
            test_queue: None,
            test_latency: Duration::ZERO,
        }
    }
}

/// 解析 `7900-7999` 形式的端口范围。
pub fn parse_port_range(s: &str) -> Result<RangeInclusive<u16>, String> {
    let (a, b) = s
        .split_once('-')
        .ok_or_else(|| format!("端口范围格式应为“起-止”，例如 7900-7999：{s}"))?;
    let a: u16 = a.trim().parse().map_err(|_| format!("端口不是数字：{a}"))?;
    let b: u16 = b.trim().parse().map_err(|_| format!("端口不是数字：{b}"))?;
    if a == 0 || b < a + 1 {
        return Err(format!("端口范围至少要有 2 个端口，且不能含 0：{s}"));
    }
    Ok(a..=b)
}

/// 中转的累计计数（测试和日志用）。
#[derive(Debug, Default)]
pub struct RelayStats {
    pub sessions_created: AtomicU64,
    pub sessions_expired: AtomicU64,
    /// 因会话已满或端口不够而分配失败的次数。
    pub alloc_failed: AtomicU64,
    pub forwarded_packets: AtomicU64,
    pub forwarded_bytes: AtomicU64,
    /// 源 IP 不符而丢弃的包。
    pub rejected_source: AtomicU64,
    /// 对面一侧还没锁定地址而丢弃的包。
    pub dropped_unlatched: AtomicU64,
    /// 超过带宽上限而丢弃的包。
    pub dropped_rate: AtomicU64,
    /// 测试用的随机丢包。
    pub dropped_test_loss: AtomicU64,
    /// 测试用的瞬时限速丢掉的包。
    pub dropped_test_burst: AtomicU64,
    /// 测试用的排队线路排满丢掉的包。
    pub dropped_test_queue: AtomicU64,
    /// 发送失败的包。
    pub dropped_send: AtomicU64,
}

fn inc(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

#[derive(Debug, Default)]
struct Inner {
    in_use: HashSet<u16>,
    sessions: usize,
    cursor: usize,
}

/// 一次分配的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allocation {
    /// 主控端一侧的端口 X（主控端往这里发，看到被控端在这里）。
    pub controller_port: u16,
    /// 被控端一侧的端口 Y。
    pub host_port: u16,
}

/// UDP 端口对中转。
#[derive(Debug, Clone)]
pub struct Relay {
    cfg: Arc<RelayConfig>,
    inner: Arc<Mutex<Inner>>,
    stats: Arc<RelayStats>,
}

impl Relay {
    pub fn new(cfg: RelayConfig) -> Self {
        Self {
            cfg: Arc::new(cfg),
            inner: Arc::default(),
            stats: Arc::default(),
        }
    }

    pub fn stats(&self) -> &Arc<RelayStats> {
        &self.stats
    }

    /// 当前会话数。
    pub fn active_sessions(&self) -> usize {
        self.inner.lock().expect("锁中毒").sessions
    }

    /// 当前占用的端口数。
    pub fn ports_in_use(&self) -> usize {
        self.inner.lock().expect("锁中毒").in_use.len()
    }

    /// 为一对主控端/被控端分配会话。`controller_ip`、`host_ip` 是两边访问 HTTP 接口时的源 IP。
    /// 会话已满或找不到空闲端口时返回 `None`。必须在 tokio 运行时里调用。
    pub fn allocate(&self, controller_ip: IpAddr, host_ip: IpAddr) -> Option<Allocation> {
        let (sx, sy, alloc) = {
            let mut inner = self.inner.lock().expect("锁中毒");
            if inner.sessions >= self.cfg.max_sessions {
                inc(&self.stats.alloc_failed);
                return None;
            }
            let start = *self.cfg.ports.start() as usize;
            let n = self.cfg.ports.clone().count();
            let mut got: Vec<(u16, UdpSocket)> = Vec::with_capacity(2);
            for i in 0..n {
                let port = (start + (inner.cursor + i) % n) as u16;
                if inner.in_use.contains(&port) {
                    continue;
                }
                match bind(SocketAddr::new(self.cfg.bind_ip, port)) {
                    Ok(s) => got.push((port, s)),
                    Err(e) => debug!("中转端口 {port} 无法绑定：{e}"),
                }
                if got.len() == 2 {
                    inner.cursor = (inner.cursor + i + 1) % n;
                    break;
                }
            }
            if got.len() < 2 {
                inc(&self.stats.alloc_failed);
                return None;
            }
            let (py, sy) = got.pop().expect("有两个");
            let (px, sx) = got.pop().expect("有两个");
            inner.in_use.insert(px);
            inner.in_use.insert(py);
            inner.sessions += 1;
            (
                sx,
                sy,
                Allocation {
                    controller_port: px,
                    host_port: py,
                },
            )
        };
        inc(&self.stats.sessions_created);
        info!(
            "分配中转会话：主控端 {controller_ip} → 端口 {}，被控端 {host_ip} → 端口 {}",
            alloc.controller_port, alloc.host_port
        );
        let guard = SessionGuard {
            relay: self.clone(),
            ports: [alloc.controller_port, alloc.host_port],
        };
        let session = Session {
            ctl_ip: controller_ip.to_canonical(),
            host_ip: host_ip.to_canonical(),
            idle: self.cfg.idle_timeout,
            rate: self.cfg.max_mbps.map(|m| m * 1e6 / 8.0),
            test_loss: self.cfg.test_loss,
            test_burst: self.cfg.test_burst_mbps.map(|m| m * 1e6 / 8.0),
            test_queue: self.cfg.test_queue.map(|(m, d)| (m * 1e6 / 8.0, d)),
            test_latency: self.cfg.test_latency,
            stats: self.stats.clone(),
        };
        tokio::spawn(async move {
            session.run(sx, sy).await;
            drop(guard);
        });
        Some(alloc)
    }
}

struct SessionGuard {
    relay: Relay,
    ports: [u16; 2],
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut inner = self.relay.inner.lock().expect("锁中毒");
        for p in self.ports {
            inner.in_use.remove(&p);
        }
        inner.sessions = inner.sessions.saturating_sub(1);
        inc(&self.relay.stats.sessions_expired);
        info!(
            "中转会话结束，归还端口 {} 和 {}",
            self.ports[0], self.ports[1]
        );
    }
}

/// 绑定一个大缓冲区的 UDP 套接字；绑定 `::` 时同时接受 IPv4（Windows 默认只收 IPv6，要显式关掉）。
fn bind(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() && addr.ip().is_unspecified() {
        let _ = s.set_only_v6(false);
    }
    let _ = s.set_recv_buffer_size(4 * 1024 * 1024);
    let _ = s.set_send_buffer_size(4 * 1024 * 1024);
    s.set_nonblocking(true)?;
    s.bind(&addr.into())?;
    UdpSocket::from_std(s.into())
}

/// 令牌桶：超出就丢（实时视频宁丢不排队）。
struct Bucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl Bucket {
    fn new(rate: f64) -> Self {
        // 允许 100 ms 的突发，但至少 256 KB（一帧高码率视频可能一次性到达）。
        Self::with_burst(rate, (rate * 0.1).max(256.0 * 1024.0))
    }

    /// 测试用的瞬时限速：突发额度只有 [`TEST_BURST_WINDOW`] 的量（但至少能放过一个最大的 UDP 包）。
    fn instantaneous(rate: f64) -> Self {
        Self::with_burst(rate, (rate * TEST_BURST_WINDOW.as_secs_f64()).max(1500.0))
    }

    fn with_burst(rate: f64, burst: f64) -> Self {
        Self {
            rate,
            burst,
            tokens: burst,
            last: Instant::now(),
        }
    }

    fn allow(&mut self, n: usize, now: Instant) -> bool {
        let dt = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * self.rate).min(self.burst);
        if self.tokens >= n as f64 {
            self.tokens -= n as f64;
            true
        } else {
            false
        }
    }
}

struct Session {
    ctl_ip: IpAddr,
    host_ip: IpAddr,
    idle: Duration,
    rate: Option<f64>,
    test_loss: f64,
    test_burst: Option<f64>,
    /// 测试用排队线路：（字节/秒，最长排队时间）。
    test_queue: Option<(f64, Duration)>,
    test_latency: Duration,
    stats: Arc<RelayStats>,
}

/// 测试用的排队线路（一个方向）：包按速率依次“发完”，发完的时刻才真正转发出去。
struct Queue {
    rate: f64,
    max_delay: Duration,
    /// 发完之后再等这么久才转发（传播时延）。
    latency: Duration,
    /// 队列里最后一个包发完的时刻。
    until: Instant,
    tx: tokio::sync::mpsc::UnboundedSender<(Vec<u8>, SocketAddr, Instant)>,
}

impl Queue {
    fn start(
        rate: f64,
        max_delay: Duration,
        latency: Duration,
        out: Arc<UdpSocket>,
        stats: Arc<RelayStats>,
    ) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Vec<u8>, SocketAddr, Instant)>();
        tokio::spawn(async move {
            while let Some((d, dst, at)) = rx.recv().await {
                tokio::time::sleep_until(at).await;
                match out.send_to(&d, dst).await {
                    Ok(_) => {
                        inc(&stats.forwarded_packets);
                        stats
                            .forwarded_bytes
                            .fetch_add(d.len() as u64, Ordering::Relaxed);
                    }
                    Err(_) => inc(&stats.dropped_send),
                }
            }
        });
        Self {
            rate,
            max_delay,
            latency,
            until: Instant::now(),
            tx,
        }
    }

    /// 排进队列；排队太久时返回 `false`（丢弃）。
    fn push(&mut self, data: &[u8], dst: SocketAddr) -> bool {
        let now = Instant::now();
        let start = self.until.max(now);
        if start.duration_since(now) > self.max_delay {
            return false;
        }
        if self.rate.is_finite() {
            self.until = start + Duration::from_secs_f64(data.len() as f64 / self.rate);
        }
        self.tx
            .send((data.to_vec(), dst, self.until.max(now) + self.latency))
            .is_ok()
    }
}

/// 一侧的状态。
struct Side {
    /// 允许的源 IP。
    ip: IpAddr,
    /// 已锁定的地址（按收到时的原样保存，回发时直接用）。
    latched: Option<SocketAddr>,
    /// 从这一侧收、发往另一侧方向的限速。
    bucket: Option<Bucket>,
    /// 同一方向的测试用瞬时限速。
    burst: Option<Bucket>,
    /// 同一方向的测试用排队线路。
    queue: Option<Queue>,
}

impl Session {
    async fn run(self, sx: UdpSocket, sy: UdpSocket) {
        let (sx, sy) = (Arc::new(sx), Arc::new(sy));
        let queue = |out: &Arc<UdpSocket>| {
            let (r, d) = self.test_queue.unwrap_or((f64::INFINITY, Duration::MAX));
            (self.test_queue.is_some() || !self.test_latency.is_zero())
                .then(|| Queue::start(r, d, self.test_latency, out.clone(), self.stats.clone()))
        };
        let mut ctl = Side {
            ip: self.ctl_ip,
            latched: None,
            bucket: self.rate.map(Bucket::new),
            burst: self.test_burst.map(Bucket::instantaneous),
            // 从主控端一侧收到的包从 Y 发给被控端。
            queue: queue(&sy),
        };
        let mut host = Side {
            ip: self.host_ip,
            latched: None,
            bucket: self.rate.map(Bucket::new),
            burst: self.test_burst.map(Bucket::instantaneous),
            queue: queue(&sx),
        };
        let mut bx = vec![0u8; 65536];
        let mut by = vec![0u8; 65536];
        let mut deadline = Instant::now() + self.idle;
        loop {
            tokio::select! {
                r = sx.recv_from(&mut bx) => {
                    let Ok((n, src)) = r else { continue };
                    if self.handle(&mut ctl, &host, src, &bx[..n], &sy).await {
                        deadline = Instant::now() + self.idle;
                    }
                }
                r = sy.recv_from(&mut by) => {
                    let Ok((n, src)) = r else { continue };
                    if self.handle(&mut host, &ctl, src, &by[..n], &sx).await {
                        deadline = Instant::now() + self.idle;
                    }
                }
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
    }

    /// 处理从 `from` 一侧收到的包；返回这个包是否来自合法来源（用于刷新空闲计时）。
    async fn handle(
        &self,
        from: &mut Side,
        to: &Side,
        src: SocketAddr,
        data: &[u8],
        out: &UdpSocket,
    ) -> bool {
        let st = &self.stats;
        if src.ip().to_canonical() != from.ip {
            inc(&st.rejected_source);
            return false;
        }
        from.latched = Some(src);
        let Some(dst) = to.latched else {
            inc(&st.dropped_unlatched);
            return true;
        };
        if self.test_loss > 0.0 && rand::random::<f64>() < self.test_loss {
            inc(&st.dropped_test_loss);
            return true;
        }
        if let Some(b) = &mut from.burst
            && !b.allow(data.len(), Instant::now())
        {
            inc(&st.dropped_test_burst);
            return true;
        }
        if let Some(b) = &mut from.bucket
            && !b.allow(data.len(), Instant::now())
        {
            inc(&st.dropped_rate);
            return true;
        }
        if let Some(q) = &mut from.queue {
            if !q.push(data, dst) {
                inc(&st.dropped_test_queue);
            }
            return true;
        }
        match out.send_to(data, dst).await {
            Ok(_) => {
                inc(&st.forwarded_packets);
                st.forwarded_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            Err(_) => inc(&st.dropped_send),
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_range() {
        assert_eq!(parse_port_range("7900-7999").unwrap(), 7900..=7999);
        assert!(parse_port_range("7900").is_err());
        assert!(parse_port_range("7900-7900").is_err());
        assert!(parse_port_range("0-10").is_err());
        assert!(parse_port_range("a-b").is_err());
    }

    #[test]
    fn bucket_limits_rate() {
        let t0 = Instant::now();
        let mut b = Bucket::new(1_000_000.0);
        // 突发上限 256 KB。
        let mut sent = 0;
        while b.allow(1000, t0) {
            sent += 1000;
        }
        assert!((256_000..=263_000).contains(&sent), "{sent}");
        // 过 0.1 秒补充约 100 KB。
        let t1 = t0 + Duration::from_millis(100);
        let mut more = 0;
        while b.allow(1000, t1) {
            more += 1000;
        }
        assert!((99_000..=101_000).contains(&more), "{more}");
    }

    /// 测试用的瞬时限速（8 Mbps，额度 10 毫秒 = 10 KB）：一次涌来 20 个 1 KB 的包只放过约 10 个；
    /// 同样的量每毫秒 1 个（8 Mbps）均匀到达则全部放过。
    #[test]
    fn instantaneous_bucket_drops_bursts_only() {
        let t0 = Instant::now();
        let mut b = Bucket::instantaneous(8e6 / 8.0);
        let burst = (0..20).filter(|_| b.allow(1000, t0)).count();
        assert_eq!(burst, 10);
        let mut b = Bucket::instantaneous(8e6 / 8.0);
        let even = (0..200)
            .filter(|i| b.allow(1000, t0 + Duration::from_millis(*i)))
            .count();
        assert_eq!(even, 200);
    }

    /// 测试用排队线路：按速率依次转发，排队超过上限的新包丢弃；转发出去的包之间隔着“发一个包的时间”。
    #[tokio::test]
    async fn test_queue_paces_and_drops_when_full() {
        let out = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sink = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let stats = Arc::new(RelayStats::default());
        // 100 KB/s：1000 字节的包每个 10 毫秒；最多排 50 毫秒。
        let mut q = Queue::start(
            100_000.0,
            Duration::from_millis(50),
            Duration::ZERO,
            out,
            stats.clone(),
        );
        let dst = sink.local_addr().unwrap();
        let accepted = (0..20).filter(|_| q.push(&[7u8; 1000], dst)).count();
        assert!((5..=7).contains(&accepted), "{accepted}");
        let t0 = Instant::now();
        let mut buf = [0u8; 2000];
        for _ in 0..accepted {
            sink.recv_from(&mut buf).await.unwrap();
        }
        let took = t0.elapsed();
        assert!(
            took >= Duration::from_millis(45) && took < Duration::from_millis(200),
            "{took:?}"
        );
    }

    #[tokio::test]
    async fn forwards_and_checks_source_ip() {
        let relay = Relay::new(RelayConfig {
            idle_timeout: Duration::from_millis(300),
            ..RelayConfig::new(41000..=41100, "127.0.0.1".parse().unwrap())
        });
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let a = relay.allocate(lo, lo).unwrap();
        assert_eq!(relay.ports_in_use(), 2);
        let ctl = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let x = SocketAddr::new(lo, a.controller_port);
        let y = SocketAddr::new(lo, a.host_port);
        // 被控端先发，锁定地址（主控端还没锁定，这个包被丢弃）。
        host.send_to(b"h0", y).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        ctl.send_to(b"c1", x).await.unwrap();
        let mut buf = [0u8; 16];
        let (n, from) = host.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"c1");
        assert_eq!(from, y, "被控端应当看到主控端在 服务器:Y");
        host.send_to(b"h1", y).await.unwrap();
        let (n, from) = ctl.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"h1");
        assert_eq!(from, x, "主控端应当看到被控端在 服务器:X");
        // 空闲后会话结束，端口归还。
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(relay.active_sessions(), 0);
        assert_eq!(relay.ports_in_use(), 0);
    }
}
