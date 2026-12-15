//! 集成测试共用的工具：进程内的会合服务器、假的 Sunshine、被控端、临时数据目录、收集会话事件。
//! 手法照 vv-agent 的 `tests/common`（全部在回环地址上、用随机端口，多个测试可以并行）。

#![allow(dead_code)]

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use vv_agent::{Host, HostConfig, HostEvents, PathMode, TransportOptions};
use vv_client::{Event, MobileConfig, MobileSession};
use vv_proto::ports;
use vv_server::{RunningServer, ServerConfig};

pub const LOCALHOST: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

pub async fn start_server() -> RunningServer {
    let http_bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    vv_server::start(ServerConfig {
        http_bind,
        reflect_bind: Some(SocketAddr::new(http_bind.ip(), 0)),
        ttl: Duration::from_secs(60),
        fail_limit: 20,
        fail_window: Duration::from_secs(600),
        fail_delay: Duration::from_millis(20),
        max_poll_wait: Duration::from_secs(25),
        secret: rand::random(),
        punch_limit: 6,
        punch_window: Duration::from_secs(60),
        access_key: None,
        relay: None,
    })
    .await
    .expect("启动服务器")
}

/// 测试用的基准端口（随机起点，每次加 40，同一进程里的并行测试不会撞上；与 vv-agent 测试的做法相同）。
pub fn random_base() -> u16 {
    static START: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    let start = *START.get_or_init(|| rand::random_range(0u16..600)) as u32;
    let n = NEXT.fetch_add(1, Ordering::Relaxed) as u32;
    (20000 + ((start + n) % 600) * 40) as u16
}

/// 一个当前所有端口（TCP 和 UDP）都能绑定的基准端口，给会话的本地监听用。
/// 本机可能有别的程序（例如以前留下的 `nc -l`）占着某个端口，直接用 [`random_base`] 偶尔会撞上。
pub fn free_base() -> u16 {
    loop {
        let base = random_base();
        let tcp_ok = ports::tcp_ports(base)
            .into_iter()
            .all(|p| std::net::TcpListener::bind((LOCALHOST, p)).is_ok());
        let udp_ok = ports::udp_ports(base)
            .into_iter()
            .all(|p| std::net::UdpSocket::bind((LOCALHOST, p)).is_ok());
        if tcp_ok && udp_ok {
            return base;
        }
    }
}

/// 一个用完自动删除的临时数据目录。
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let p = std::env::temp_dir().join(format!("vv-client-it-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 假扮 Sunshine：白名单端口上的回显服务器。
pub struct FakeSunshine {
    pub base: u16,
}

pub async fn start_fake_sunshine() -> FakeSunshine {
    'retry: loop {
        let base = random_base();
        let mut tcps = Vec::new();
        for p in ports::tcp_ports(base) {
            match TcpListener::bind((LOCALHOST, p)).await {
                Ok(l) => tcps.push(l),
                Err(_) => continue 'retry,
            }
        }
        let mut udps = Vec::new();
        for p in ports::udp_ports(base) {
            match UdpSocket::bind((LOCALHOST, p)).await {
                Ok(s) => udps.push(s),
                Err(_) => continue 'retry,
            }
        }
        for l in tcps {
            tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = l.accept().await else {
                        return;
                    };
                    tokio::spawn(async move {
                        let mut data = Vec::new();
                        if s.read_to_end(&mut data).await.is_ok() {
                            let _ = s.write_all(&data).await;
                            let _ = s.shutdown().await;
                        }
                    });
                }
            });
        }
        for s in udps {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                loop {
                    let Ok((n, from)) = s.recv_from(&mut buf).await else {
                        return;
                    };
                    let _ = s.send_to(&buf[..n], from).await;
                }
            });
        }
        return FakeSunshine { base };
    }
}

pub fn host_cfg(server_url: &str, dir: &TempDir, base: u16) -> HostConfig {
    HostConfig {
        server: server_url.to_string(),
        server_candidates: Vec::new(),
        access_key: None,
        device_name: "测试被控端".into(),
        data_dir: dir.0.clone(),
        base_port: base,
        path_mode: PathMode::Auto,
        transport: TransportOptions::default(),
        iroh_relay_url: None,
        stats_interval: None,
        pairing_limits: Default::default(),
        accept_controllers: true,
        clipboard: None,
        transfer: None,
        mic: None,
        extend_display: false,
        legacy_peer: false,
    }
}

/// 服务器、假 Sunshine 和被控端。
pub struct World {
    pub server: RunningServer,
    pub sunshine: FakeSunshine,
    pub host: Host,
    pub host_events: HostEvents,
    pub host_dir: TempDir,
}

pub async fn world() -> World {
    world_with_mic(None).await
}

/// 被控端带麦克风出口（`None` 时不支持麦克风）。
pub async fn world_with_mic(mic: Option<std::sync::Arc<dyn vv_agent::MicBackend>>) -> World {
    world_with(|hc| hc.mic = mic).await
}

/// 被控端的配置按 `f` 改过。
pub async fn world_with(f: impl FnOnce(&mut HostConfig)) -> World {
    let server = start_server().await;
    let sunshine = start_fake_sunshine().await;
    let host_dir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &host_dir, sunshine.base);
    f(&mut hc);
    let (host, host_events) = Host::start(hc).await.expect("启动被控端");
    World {
        server,
        sunshine,
        host,
        host_events,
        host_dir,
    }
}

/// 会话配置（本地基准端口随机，免得与同机的假 Sunshine 冲突）。
pub fn mobile_cfg(w: &World, dir: &TempDir) -> MobileConfig {
    let mut c = MobileConfig::new(w.server.url(), dir.0.clone(), w.host.device_code());
    c.device_name = "测试平板".into();
    c.local_base_port = Some(free_base());
    c
}

/// 一个会话和它的事件。
pub struct Sess {
    pub session: MobileSession,
    pub events: mpsc::UnboundedReceiver<Event>,
}

pub fn start(cfg: MobileConfig) -> Sess {
    let (tx, rx) = mpsc::unbounded_channel();
    let session = MobileSession::start(cfg, move |e| {
        let _ = tx.send(e);
    })
    .expect("创建会话");
    Sess {
        session,
        events: rx,
    }
}

impl Sess {
    /// 读事件直到满足条件（超时则失败）；顺带检查 `ended` 之后不再有事件。
    pub async fn wait(&mut self, secs: u64, mut f: impl FnMut(&Event) -> bool) -> Event {
        tokio::time::timeout(Duration::from_secs(secs), async {
            loop {
                let e = self.events.recv().await.expect("事件流已结束");
                if f(&e) {
                    return e;
                }
                if let Event::Ended { .. } = e {
                    panic!("会话提前结束：{e:?}");
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("等待事件超时（{secs} 秒）"))
    }

    /// 读事件直到 `ended`，返回之前的所有事件和 `ended` 本身。
    pub async fn until_end(&mut self, secs: u64) -> (Vec<Event>, Event) {
        let mut seen = Vec::new();
        tokio::time::timeout(Duration::from_secs(secs), async {
            loop {
                let e = self
                    .events
                    .recv()
                    .await
                    .expect("事件流在 ended 之前就结束了");
                if e.is_end() {
                    // ended 之后不再有事件（发送端已被丢弃，接收端很快读到结束）。
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    assert!(self.events.try_recv().is_err(), "ended 之后还有事件");
                    return (seen, e);
                }
                seen.push(e);
            }
        })
        .await
        .unwrap_or_else(|_| panic!("等待 ended 超时（{secs} 秒）"))
    }
}

/// 经本地端口做一次 TCP 回显（含半关闭），检查数据一致。
pub async fn tcp_echo(local: SocketAddr, len: usize) {
    let mut c = TcpStream::connect(local).await.expect("连接本地端口");
    let data: Vec<u8> = (0..len as u32).map(|i| (i % 253) as u8).collect();
    c.write_all(&data).await.unwrap();
    c.shutdown().await.unwrap();
    let mut back = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), c.read_to_end(&mut back))
        .await
        .expect("回显超时")
        .unwrap();
    assert!(back == data, "{local} 数据不一致");
}
