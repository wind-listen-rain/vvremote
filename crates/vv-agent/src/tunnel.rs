//! 隧道转发逻辑：TCP 流拼接、UDP 数据报（含分片）收发，以及被控端的端口白名单校验。

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::Bytes;
use iroh::endpoint::{Connection, RecvStream, SendDatagramError, SendStream};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpStream, UdpSocket};
use tokio::task::JoinSet;
use tracing::{debug, warn};
use vv_proto::frame::{self, Datagram, Encoded, MicPacket, Reassembler, TcpRequest, TcpStatus};
use vv_proto::ports::{self, Proto};

use crate::pacer::Pacer;
use crate::probe::ProbeSlot;
use crate::stats::{LinkCounters, Stats, add, inc};

/// 不完整分片组的保留时间。视频帧间隔约 16 ms，100 ms 已经足够宽松。
pub const REASSEMBLY_TIMEOUT: Duration = Duration::from_millis(100);
/// 同时保留的不完整分片组上限。
pub const REASSEMBLY_MAX_PENDING: usize = 512;
/// 本地 UDP 套接字的收发缓冲区大小（Windows 默认只有 64 KB，突发视频帧容易被丢）。
const UDP_SOCKET_BUF: usize = 4 * 1024 * 1024;
/// 单个 UDP 包的最大长度。
const MAX_UDP: usize = 65536;

/// 创建一个大缓冲区的非阻塞 UDP 套接字。
pub fn bind_udp(addr: SocketAddr) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    // 缓冲区设置失败不致命。
    let _ = sock.set_recv_buffer_size(UDP_SOCKET_BUF);
    let _ = sock.set_send_buffer_size(UDP_SOCKET_BUF);
    // 仅 Unix：允许在 Sunshine 已经用通配地址占着同一端口时，再绑定到某个具体的本机地址
    // （同一台机器上既跑 Sunshine 又跑主控端代理时需要，TCP 监听由 tokio 默认设置了同样的选项）。
    // Windows 上这个选项的含义不同（会允许别的程序抢占端口），所以不设置。
    #[cfg(unix)]
    let _ = sock.set_reuse_address(true);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())?;
    UdpSocket::from_std(sock.into())
}

/// 立即发送一个 UDP 包，不等待、不阻塞。
///
/// 不用 tokio 的 `try_send_to`：它依赖 tokio 记录的“可写”状态，新建的套接字在事件循环
/// 轮询之前会被当作不可写而直接返回 WouldBlock，导致开头的包被白白丢掉。
/// 这里直接对非阻塞套接字做系统调用，只有内核缓冲区真满时才失败。
pub fn send_now(sock: &UdpSocket, buf: &[u8], to: SocketAddr) -> io::Result<usize> {
    socket2::SockRef::from(sock).send_to(buf, &to.into())
}

/// 数据报发送器：负责加头、按当前 `max_datagram_size` 分片、统计丢弃。
#[derive(Debug)]
pub struct DatagramSender {
    next_msg_id: AtomicU16,
    stats: Arc<Stats>,
}

impl DatagramSender {
    pub fn new(stats: Arc<Stats>) -> Self {
        Self {
            next_msg_id: AtomicU16::new(rand::random()),
            stats,
        }
    }

    /// 发送一个 UDP 载荷（`port` 为被控端一侧的端口）。永不阻塞：发不出去就丢。
    /// `link` 是这条连接的计数（每个数据报计一次，送进隧道的计 `tx`，丢掉的计 `dropped`）。
    pub fn send(&self, conn: &Connection, link: &LinkCounters, port: u16, payload: &[u8]) {
        let s = &self.stats;
        // 每次都重新读取：路径 MTU 探测会让它变化。
        let Some(max) = conn.max_datagram_size() else {
            inc(&s.drop_other);
            inc(&link.dropped);
            return;
        };
        match frame::encode(port, payload, max, 0) {
            Encoded::Single(b) => {
                if self.send_one(conn, link, b) {
                    add(&s.udp_bytes_tx, payload.len() as u64);
                }
            }
            Encoded::Fragments(_) => {
                let id = self.next_msg_id.fetch_add(1, Ordering::Relaxed);
                let Encoded::Fragments(frags) = frame::encode(port, payload, max, id) else {
                    unreachable!("同样的输入必然同样分片")
                };
                inc(&s.frag_msgs_tx);
                let mut ok = true;
                for f in frags {
                    if self.send_one(conn, link, f) {
                        inc(&s.frag_tx);
                    } else {
                        ok = false;
                    }
                }
                if ok {
                    add(&s.udp_bytes_tx, payload.len() as u64);
                }
            }
            Encoded::TooLarge => {
                inc(&s.drop_too_large);
                inc(&link.dropped);
            }
        }
    }

    fn send_one(&self, conn: &Connection, link: &LinkCounters, b: Bytes) -> bool {
        let ok = self.enqueue(conn, b);
        inc(if ok { &link.tx } else { &link.dropped });
        ok
    }

    fn enqueue(&self, conn: &Connection, b: Bytes) -> bool {
        let s = &self.stats;
        // 先用“不挤占”的方式尝试入队：只轮询一次 `send_datagram_wait`。
        // 缓冲区已满时它返回 Pending（数据报不入队），我们就丢掉这个新包并精确计数。
        // 这样“缓冲满”计数与实际丢弃的数据报一一对应；排队时延上限仍是 缓冲区大小 / 发送速率。
        let mut cx = Context::from_waker(Waker::noop());
        let mut fut = std::pin::pin!(conn.send_datagram_wait(b));
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(Ok(())) => {
                inc(&s.dgram_tx);
                true
            }
            Poll::Pending => {
                inc(&s.drop_buffer_full);
                false
            }
            Poll::Ready(Err(SendDatagramError::TooLarge)) => {
                // 读取 max 与发送之间 MTU 变小了。
                inc(&s.drop_too_large);
                false
            }
            Poll::Ready(Err(e)) => {
                debug!("发送数据报失败：{e}");
                inc(&s.drop_other);
                false
            }
        }
    }
}

/// 立即把一个数据报送进隧道（不等待；缓冲区满时丢掉这一个，不挤掉已经排队的）。送进去了返回 `true`。
pub(crate) fn send_datagram_now(conn: &Connection, b: Bytes) -> bool {
    let mut cx = Context::from_waker(Waker::noop());
    let mut fut = std::pin::pin!(conn.send_datagram_wait(b));
    matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(())))
}

/// 收到麦克风包时交给谁（被控端）；返回是否收下了。
pub(crate) type MicRx = Arc<dyn Fn(MicPacket, Bytes) -> bool + Send + Sync>;

/// 解析收到的数据报，处理分片；返回 `(端口, 完整载荷)`。
///
/// 测速包交给 `probe`（主控端正在测速时）；被控端（`probe` 为 `None`）或没有在测速时一律拒收，
/// 从不当作 Sunshine 的数据转发。测速包不计入 `link`（送达率只看 Sunshine 的数据）。
///
/// 麦克风包交给 `mic`（被控端）；主控端（`mic` 为 `None`）一律拒收。麦克风包计入 `link`（发送方也计了）。
pub(crate) fn receive_datagram(
    dg: Bytes,
    reasm: &mut Reassembler,
    stats: &Stats,
    conn_rx: &AtomicU64,
    link: &LinkCounters,
    probe: Option<&ProbeSlot>,
    mic: Option<&MicRx>,
) -> Option<(u16, Bytes)> {
    inc(&stats.dgram_rx);
    inc(conn_rx);
    let before = reasm.expired;
    let out = match Datagram::decode(dg) {
        None => {
            inc(&stats.drop_other);
            None
        }
        Some(Datagram::Probe { packet, len }) => {
            if probe.is_some_and(|p| p.accept(packet, len)) {
                inc(&stats.probe_rx);
            } else {
                inc(&stats.probe_rejected);
            }
            return None;
        }
        Some(Datagram::Mic { packet, opus }) => {
            inc(&link.rx);
            if mic.is_some_and(|m| m(packet, opus)) {
                inc(&stats.mic_rx);
            } else {
                inc(&stats.mic_rejected);
            }
            return None;
        }
        Some(Datagram::Whole { port, payload }) => {
            inc(&link.rx);
            Some((port, payload))
        }
        Some(Datagram::Fragment {
            port,
            msg_id,
            index,
            count,
            payload,
        }) => {
            inc(&stats.frag_rx);
            inc(&link.rx);
            let r = reasm.push(
                port,
                msg_id,
                index,
                count,
                payload,
                std::time::Instant::now(),
            );
            if r.is_some() {
                inc(&stats.reassembled);
            }
            r
        }
    };
    add(&stats.reasm_expired, reasm.expired - before);
    out
}

/// 在 TCP 与 QUIC 流之间双向拷贝，正确处理半关闭；任一方向出错则整条连接放弃。
pub async fn splice(tcp: TcpStream, mut send: SendStream, mut recv: RecvStream) {
    let (mut tr, mut tw) = tcp.into_split();
    let up = async {
        match tokio::io::copy(&mut tr, &mut send).await {
            Ok(_) => {
                let _ = send.finish();
                Ok(())
            }
            Err(e) => {
                let _ = send.reset(1u32.into());
                Err(e)
            }
        }
    };
    let down = async {
        match tokio::io::copy(&mut recv, &mut tw).await {
            Ok(_) => {
                let _ = tw.shutdown().await;
                Ok(())
            }
            Err(e) => {
                let _ = recv.stop(1u32.into());
                Err(e)
            }
        }
    };
    tokio::pin!(up, down);
    let (mut up_done, mut down_done) = (false, false);
    while !(up_done && down_done) {
        tokio::select! {
            r = &mut up, if !up_done => {
                up_done = true;
                if let Err(e) = r { debug!("TCP->隧道 方向出错：{e}"); break; }
            }
            r = &mut down, if !down_done => {
                down_done = true;
                if let Err(e) = r { debug!("隧道->TCP 方向出错：{e}"); break; }
            }
        }
    }
}

/// 打开 TCP 流失败的原因。
#[derive(Debug)]
pub enum OpenTcpError {
    /// 被控端明确回复了失败状态。
    Status(TcpStatus),
    /// 隧道层错误或超时。
    Other(anyhow::Error),
}

impl std::fmt::Display for OpenTcpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(s) => write!(f, "{}", s.describe()),
            Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for OpenTcpError {}

/// 主控端：为一条 TCP 连接打开 QUIC 流并请求被控端的 `port`。
pub async fn open_tcp(
    conn: &Connection,
    port: u16,
) -> Result<(SendStream, RecvStream), OpenTcpError> {
    let fut = async {
        let (mut send, mut recv) = conn.open_bi().await.map_err(anyhow::Error::from)?;
        send.write_all(&TcpRequest { port }.encode())
            .await
            .map_err(anyhow::Error::from)?;
        let mut st = [0u8; 1];
        recv.read_exact(&mut st)
            .await
            .map_err(anyhow::Error::from)?;
        anyhow::Ok((send, recv, st[0]))
    };
    let (send, recv, st) = tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .map_err(|_| OpenTcpError::Other(anyhow::anyhow!("等待被控端回复超时")))?
        .map_err(OpenTcpError::Other)?;
    match TcpStatus::from_u8(st) {
        Some(TcpStatus::Ok) => Ok((send, recv)),
        Some(s) => Err(OpenTcpError::Status(s)),
        None => Err(OpenTcpError::Other(anyhow::anyhow!("未知的状态码 {st}"))),
    }
}

/// 被控端的隧道上下文。
#[derive(Debug, Clone)]
pub struct HostCtx {
    pub base_port: u16,
    /// Sunshine 所在地址，固定为本机回环。
    pub target_ip: IpAddr,
    pub stats: Arc<Stats>,
}

/// 被控端：处理一条（已信任的）隧道连接上的数据报，直到连接关闭。
/// TCP 流由调用方按流类型分发给 [`host_tcp_stream`]。
///
/// Sunshine 发回的画面端口（基准端口 + [`ports::VIDEO_OFFSET`]）的包交给 `pacer`（主控端下发了平滑速率时
/// 按速率均匀发出，否则立即发）；其它端口的包立即发。麦克风包交给 `mic`。
pub(crate) async fn host_datagram_loop(
    conn: Connection,
    ctx: HostCtx,
    conn_rx: Arc<AtomicU64>,
    link: Arc<LinkCounters>,
    sender: Arc<DatagramSender>,
    pacer: Arc<Pacer>,
    mic: MicRx,
) {
    let mut tasks = JoinSet::new();
    let video = ports::video_port(ctx.base_port);

    // UDP：每个通道（端口）一个固定的本地套接字，整个隧道连接期间不变，
    // 这样 Sunshine 看到的源端口不会中途改变。
    let mut sockets: HashMap<u16, Arc<UdpSocket>> = HashMap::new();
    let mut reasm = Reassembler::new(REASSEMBLY_TIMEOUT, REASSEMBLY_MAX_PENDING);
    // 回环目标就绑回环地址，避免对外暴露这些转发用的套接字。
    let local_any: IpAddr = match (ctx.target_ip.is_loopback(), ctx.target_ip.is_ipv4()) {
        (true, true) => IpAddr::from([127, 0, 0, 1]),
        (true, false) => IpAddr::from(std::net::Ipv6Addr::LOCALHOST),
        (false, true) => IpAddr::from([0, 0, 0, 0]),
        (false, false) => IpAddr::from(std::net::Ipv6Addr::UNSPECIFIED),
    };

    // 批量取数据报：一次加锁取走一整批，突发视频帧时开销更小。
    let mut batch = vec![Bytes::new(); 64];
    while let Ok(n) = conn.read_many_datagrams(&mut batch).await {
        for dg in batch[..n].iter_mut().map(std::mem::take) {
            let Some((port, payload)) = receive_datagram(
                dg,
                &mut reasm,
                &ctx.stats,
                &conn_rx,
                &link,
                None,
                Some(&mic),
            ) else {
                continue;
            };
            if !ports::is_allowed(ctx.base_port, Proto::Udp, port) {
                inc(&ctx.stats.drop_not_allowed);
                continue;
            }
            let sock = match sockets.get(&port) {
                Some(s) => s.clone(),
                None => {
                    let s = match bind_udp(SocketAddr::new(local_any, 0)) {
                        Ok(s) => Arc::new(s),
                        Err(e) => {
                            warn!("无法创建 UDP 套接字：{e}");
                            inc(&ctx.stats.drop_other);
                            continue;
                        }
                    };
                    let target = SocketAddr::new(ctx.target_ip, port);
                    tasks.spawn(host_udp_reader(
                        s.clone(),
                        target,
                        conn.clone(),
                        sender.clone(),
                        link.clone(),
                        (Some(port) == video).then(|| pacer.clone()),
                    ));
                    sockets.insert(port, s.clone());
                    s
                }
            };
            let target = SocketAddr::new(ctx.target_ip, port);
            match send_now(&sock, &payload, target) {
                Ok(_) => add(&ctx.stats.udp_bytes_rx, payload.len() as u64),
                Err(_) => inc(&ctx.stats.drop_other),
            }
        }
    }
    tasks.abort_all();
}

/// 被控端：把 Sunshine 回给某个通道套接字的 UDP 包送回隧道。画面端口的包经 `pacer`。
async fn host_udp_reader(
    sock: Arc<UdpSocket>,
    target: SocketAddr,
    conn: Connection,
    sender: Arc<DatagramSender>,
    link: Arc<LinkCounters>,
    pacer: Option<Arc<Pacer>>,
) {
    let mut buf = vec![0u8; MAX_UDP];
    let mut errors = 0u32;
    loop {
        match sock.recv_from(&mut buf).await {
            Ok((n, src)) => {
                errors = 0;
                if src != target {
                    continue; // 只接受 Sunshine 那个端口发回来的包
                }
                match &pacer {
                    Some(p) => p.send_udp(target.port(), &buf[..n]),
                    None => sender.send(&conn, &link, target.port(), &buf[..n]),
                }
            }
            Err(e) => {
                // Windows 上对方端口未开放时会收到 ICMP 导致的 WSAECONNRESET，忽略即可。
                debug!("UDP 接收出错：{e}");
                errors += 1;
                if errors > 100 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    }
}

/// 被控端：处理一条 TCP 转发流。`first` 是调用方已经读走的第一个字节（流类型/魔数）。
pub async fn host_tcp_stream(mut send: SendStream, mut recv: RecvStream, ctx: HostCtx, first: u8) {
    let mut hdr = [0u8; frame::TCP_REQUEST_LEN];
    hdr[0] = first;
    match tokio::time::timeout(Duration::from_secs(10), recv.read_exact(&mut hdr[1..])).await {
        Ok(Ok(())) => {}
        _ => return,
    }
    let reply = |status: TcpStatus| [status as u8];
    let Some(req) = TcpRequest::decode(&hdr) else {
        let _ = send.write_all(&reply(TcpStatus::BadRequest)).await;
        let _ = send.finish();
        return;
    };
    if !ports::is_allowed(ctx.base_port, Proto::Tcp, req.port) {
        inc(&ctx.stats.tcp_refused);
        warn!("主控端请求了白名单以外的 TCP 端口 {}，已拒绝", req.port);
        let _ = send.write_all(&reply(TcpStatus::NotAllowed)).await;
        let _ = send.finish();
        return;
    }
    let target = SocketAddr::new(ctx.target_ip, req.port);
    let tcp = match tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(target)).await {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => {
            warn!("连接本机 Sunshine {target} 失败：{e}");
            let _ = send.write_all(&reply(TcpStatus::ConnectFailed)).await;
            let _ = send.finish();
            return;
        }
        Err(_) => {
            warn!("连接本机 Sunshine {target} 超时");
            let _ = send.write_all(&reply(TcpStatus::ConnectFailed)).await;
            let _ = send.finish();
            return;
        }
    };
    let _ = tcp.set_nodelay(true);
    if send.write_all(&reply(TcpStatus::Ok)).await.is_err() {
        return;
    }
    inc(&ctx.stats.tcp_total);
    inc(&ctx.stats.tcp_active);
    splice(tcp, send, recv).await;
    ctx.stats
        .tcp_active
        .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
}

/// 主控端的一个本地 UDP 通道。
#[derive(Debug)]
pub struct LocalUdpChannel {
    pub socket: Arc<UdpSocket>,
    /// 最近一次看到的 Moonlight 源地址；回包发往这里。
    pub peer: Mutex<Option<SocketAddr>>,
}

/// 主控端：从隧道收数据报，转发给本地 Moonlight。`channels` 的键是被控端端口。
pub(crate) async fn controller_datagram_loop(
    conn: Connection,
    channels: Arc<HashMap<u16, Arc<LocalUdpChannel>>>,
    stats: Arc<Stats>,
    conn_rx: Arc<AtomicU64>,
    link: Arc<LinkCounters>,
    probe: Arc<ProbeSlot>,
) {
    let mut reasm = Reassembler::new(REASSEMBLY_TIMEOUT, REASSEMBLY_MAX_PENDING);
    let mut batch = vec![Bytes::new(); 64];
    while let Ok(n) = conn.read_many_datagrams(&mut batch).await {
        for dg in batch[..n].iter_mut().map(std::mem::take) {
            let Some((port, payload)) =
                receive_datagram(dg, &mut reasm, &stats, &conn_rx, &link, Some(&probe), None)
            else {
                continue;
            };
            let Some(ch) = channels.get(&port) else {
                inc(&stats.drop_other);
                continue;
            };
            let peer = *ch.peer.lock().expect("锁中毒");
            let Some(peer) = peer else {
                inc(&stats.drop_no_peer);
                continue;
            };
            match send_now(&ch.socket, &payload, peer) {
                Ok(_) => add(&stats.udp_bytes_rx, payload.len() as u64),
                Err(_) => inc(&stats.drop_other),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 麦克风包：被控端交给麦克风（收下或拒收都计数）；主控端一律拒收；都不当作 Sunshine 的数据转发。
    /// 不认识的新类型（以后的版本）丢弃，计入“其它原因”，不出错。
    #[test]
    fn mic_and_unknown_datagrams() {
        let stats = Stats::default();
        let rx = AtomicU64::new(0);
        let link = LinkCounters::default();
        let mut reasm = Reassembler::new(REASSEMBLY_TIMEOUT, REASSEMBLY_MAX_PENDING);
        let got: Arc<Mutex<Vec<(u16, u32, usize)>>> = Arc::default();
        let g = got.clone();
        let accept = std::sync::atomic::AtomicBool::new(true);
        let accept = Arc::new(accept);
        let a2 = accept.clone();
        let mic: MicRx = Arc::new(move |p, opus| {
            g.lock().unwrap().push((p.seq, p.ts, opus.len()));
            a2.load(Ordering::SeqCst)
        });
        let dg = MicPacket { seq: 7, ts: 960 }.encode(&[1, 2, 3]);
        // 被控端：交给麦克风，不转发。
        assert!(
            receive_datagram(dg.clone(), &mut reasm, &stats, &rx, &link, None, Some(&mic))
                .is_none()
        );
        accept.store(false, Ordering::SeqCst);
        assert!(
            receive_datagram(dg.clone(), &mut reasm, &stats, &rx, &link, None, Some(&mic))
                .is_none()
        );
        assert_eq!(got.lock().unwrap().as_slice(), &[(7, 960, 3), (7, 960, 3)]);
        // 主控端：拒收。
        assert!(receive_datagram(dg, &mut reasm, &stats, &rx, &link, None, None).is_none());
        let s = stats.snapshot();
        assert_eq!((s.mic_rx, s.mic_rejected), (1, 2));
        assert_eq!(link.rx.load(Ordering::Relaxed), 3);
        // 以后的新类型：丢弃。
        let before = stats.snapshot().drop_other;
        for kind in [4u8, 9, 0xff] {
            let b = Bytes::from(vec![kind, 0xbe, 0xef, 1, 2, 3, 4, 5]);
            assert!(
                receive_datagram(b, &mut reasm, &stats, &rx, &link, None, Some(&mic)).is_none()
            );
        }
        assert_eq!(stats.snapshot().drop_other, before + 3);
        // 普通的 Sunshine 包照常。
        let Encoded::Single(b) = frame::encode(48000, &[9; 20], 1200, 0) else {
            panic!()
        };
        assert_eq!(
            receive_datagram(b, &mut reasm, &stats, &rx, &link, None, Some(&mic)).map(|x| x.0),
            Some(48000)
        );
    }
}
