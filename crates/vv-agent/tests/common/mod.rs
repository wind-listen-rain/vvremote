//! 集成测试共用的工具：进程内的会合服务器、假的 Sunshine、临时数据目录、启动两端。
//!
//! 全部在回环地址上、用随机端口，多个测试可以并行。

#![allow(dead_code)]

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use vv_agent::{
    ConnectedInfo, Controller, ControllerConfig, ControllerEvent, ControllerEvents, Host,
    HostConfig, HostEvent, HostEvents, PathMode, TransportOptions,
};
use vv_proto::ports;
use vv_server::{RelayConfig, RunningServer, ServerConfig};

pub const LOCALHOST: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

/// 服务器参数。
pub struct ServerOpts {
    pub http_bind: SocketAddr,
    pub reflect: bool,
    pub ttl: Duration,
    pub fail_limit: usize,
    pub secret: [u8; 32],
    pub access_key: Option<String>,
    pub relay: Option<RelayConfig>,
}

impl Default for ServerOpts {
    fn default() -> Self {
        Self {
            http_bind: "127.0.0.1:0".parse().unwrap(),
            reflect: true,
            ttl: Duration::from_secs(60),
            fail_limit: 20,
            secret: rand::random(),
            access_key: None,
            relay: None,
        }
    }
}

/// 在随机位置挑一段端口给中转用（避开常见的临时端口范围）。
pub fn relay_range() -> std::ops::RangeInclusive<u16> {
    // 与 random_base 的范围（20000～43981）错开，也避开系统的临时端口。
    let start = rand::random_range(44000u16..48000) / 50 * 50;
    start..=start + 49
}

pub fn relay_cfg(bind_ip: &str) -> RelayConfig {
    RelayConfig::new(relay_range(), bind_ip.parse().unwrap())
}

pub async fn start_server(o: ServerOpts) -> RunningServer {
    let reflect_ip = o.http_bind.ip();
    vv_server::start(ServerConfig {
        http_bind: o.http_bind,
        reflect_bind: o.reflect.then(|| SocketAddr::new(reflect_ip, 0)),
        ttl: o.ttl,
        fail_limit: o.fail_limit,
        fail_window: Duration::from_secs(600),
        fail_delay: Duration::from_millis(20),
        max_poll_wait: Duration::from_secs(25),
        secret: o.secret,
        punch_limit: 6,
        punch_window: Duration::from_secs(60),
        access_key: o.access_key,
        relay: o.relay,
    })
    .await
    .expect("启动服务器")
}

/// 用指定的主机地址拼出服务器 URL（例如 `[::1]` 访问双栈服务器）。
pub fn url_with_host(server: &RunningServer, host: &str) -> String {
    format!("http://{host}:{}", server.http_addr.port())
}

/// 测试用的基准端口：随机起点，之后每次加 40（一组端口占 基准−5 到 基准+21），
/// 同一个测试进程里的并行测试不会互相撞上；上限避开 macOS（49152 起）的临时端口范围。
/// 以前纯随机挑选时，偶尔会和并行测试已占用的端口重复，表现为 LocalPortInUse 或等待事件超时。
pub fn random_base() -> u16 {
    static START: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    let start = *START.get_or_init(|| rand::random_range(0u16..600)) as u32;
    let n = NEXT.fetch_add(1, Ordering::Relaxed) as u32;
    (20000 + ((start + n) % 600) * 40) as u16
}

/// 一个用完自动删除的临时数据目录。
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let p = std::env::temp_dir().join(format!("vv-it-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 假扮 Sunshine：所有白名单端口上的回显服务器，外加 base+1（网页管理端口）上的“金丝雀”。
pub struct FakeSunshine {
    pub base: u16,
    /// base+1 上的 TCP 监听收到的连接数（应始终为 0）。
    pub canary_tcp_hits: Arc<AtomicUsize>,
    /// base+1 上的 UDP 套接字收到的包数（应始终为 0）。
    pub canary_udp_hits: Arc<AtomicUsize>,
    /// 白名单端口上收到的 TCP 连接数。
    pub tcp_hits: Arc<AtomicUsize>,
    /// 白名单端口上收到的 UDP 包数。
    pub udp_hits: Arc<AtomicUsize>,
}

pub async fn start_fake_sunshine() -> FakeSunshine {
    'retry: loop {
        let base = random_base();
        let mut tcps = Vec::new();
        for p in ports::tcp_ports(base).into_iter().chain([base + 1]) {
            match TcpListener::bind((LOCALHOST, p)).await {
                Ok(l) => tcps.push((p, l)),
                Err(_) => continue 'retry,
            }
        }
        let mut udps = Vec::new();
        for p in ports::udp_ports(base).into_iter().chain([base + 1]) {
            match UdpSocket::bind((LOCALHOST, p)).await {
                Ok(s) => udps.push((p, s)),
                Err(_) => continue 'retry,
            }
        }
        let canary_tcp_hits = Arc::new(AtomicUsize::new(0));
        let canary_udp_hits = Arc::new(AtomicUsize::new(0));
        let tcp_hits = Arc::new(AtomicUsize::new(0));
        let udp_hits = Arc::new(AtomicUsize::new(0));
        for (p, l) in tcps {
            let canary = canary_tcp_hits.clone();
            let hits = tcp_hits.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = l.accept().await else {
                        return;
                    };
                    if p == base + 1 {
                        canary.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    // 回显：读到对方半关闭（EOF）为止，再把数据全部写回并关闭，验证半关闭能穿过隧道。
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
        for (p, s) in udps {
            let canary = canary_udp_hits.clone();
            let hits = udp_hits.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                loop {
                    let Ok((n, from)) = s.recv_from(&mut buf).await else {
                        return;
                    };
                    if p == base + 1 {
                        canary.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let _ = s.send_to(&buf[..n], from).await;
                }
            });
        }
        return FakeSunshine {
            base,
            canary_tcp_hits,
            canary_udp_hits,
            tcp_hits,
            udp_hits,
        };
    }
}

pub fn transport() -> TransportOptions {
    TransportOptions {
        // 关闭 MTU 探测，让 max_datagram_size 停在初始值（约 1150），1408 字节必然分片。
        pmtud: false,
        ..Default::default()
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
        transport: transport(),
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

pub fn ctl_cfg(server_url: &str, dir: &TempDir) -> ControllerConfig {
    ControllerConfig {
        server: server_url.to_string(),
        server_candidates: Vec::new(),
        access_key: None,
        device_name: "测试主控端".into(),
        data_dir: dir.0.clone(),
        listen_ip: LOCALHOST,
        local_base: Some(random_base()),
        path_mode: PathMode::Auto,
        transport: transport(),
        iroh_relay_url: None,
        stats_interval: None,
        clipboard: None,
        transfer: None,
        mic: false,
    }
}

/// 读主机事件，直到满足条件（超时则失败）。
pub async fn wait_host_event(
    ev: &mut HostEvents,
    secs: u64,
    mut f: impl FnMut(&HostEvent) -> bool,
) -> HostEvent {
    tokio::time::timeout(Duration::from_secs(secs), async {
        loop {
            let e = ev.recv().await.expect("事件流结束");
            if f(&e) {
                return e;
            }
        }
    })
    .await
    .expect("等待被控端事件超时")
}

/// 读主控端事件，直到满足条件（超时则失败）。
pub async fn wait_ctl_event(
    ev: &mut ControllerEvents,
    secs: u64,
    mut f: impl FnMut(&ControllerEvent) -> bool,
) -> ControllerEvent {
    tokio::time::timeout(Duration::from_secs(secs), async {
        loop {
            let e = ev.recv().await.expect("事件流结束");
            if f(&e) {
                return e;
            }
        }
    })
    .await
    .expect("等待主控端事件超时")
}

/// 启动主控端并等它连上；本地端口冲突时换端口重试。
pub async fn connect(
    mut cfg: ControllerConfig,
    code: &str,
    pairing: Option<&str>,
) -> (Controller, ControllerEvents, ConnectedInfo) {
    let mut tries = 0;
    loop {
        tries += 1;
        let (c, mut ev) = Controller::start(cfg.clone(), code, pairing);
        match tokio::time::timeout(Duration::from_secs(30), ev.wait_connected()).await {
            Ok(Ok(info)) => return (c, ev, info),
            Ok(Err(vv_agent::Error::LocalPortInUse { .. })) if tries < 5 => {
                cfg.local_base = Some(random_base());
            }
            Ok(Err(e)) => panic!("主控端连接失败：{e}"),
            Err(_) => panic!("主控端连接超时"),
        }
    }
}

/// 一整套：服务器、假 Sunshine、被控端、已配对并连上的主控端。
pub struct Setup {
    pub server: RunningServer,
    pub sunshine: FakeSunshine,
    pub host: Host,
    pub host_events: HostEvents,
    pub host_dir: TempDir,
    pub ctl: Controller,
    pub ctl_events: ControllerEvents,
    pub ctl_dir: TempDir,
    pub info: ConnectedInfo,
}

pub async fn setup_with(server: RunningServer, mode: PathMode) -> Setup {
    let sunshine = start_fake_sunshine().await;
    let host_dir = TempDir::new();
    let mut hc = host_cfg(&server.url(), &host_dir, sunshine.base);
    hc.path_mode = mode;
    let (host, host_events) = Host::start(hc).await.expect("启动被控端");
    let ctl_dir = TempDir::new();
    let mut cc = ctl_cfg(&server.url(), &ctl_dir);
    cc.path_mode = mode;
    let code = host.device_code();
    let pcode = host.pairing_code();
    let (ctl, ctl_events, info) = connect(cc, &code, Some(&pcode)).await;
    Setup {
        server,
        sunshine,
        host,
        host_events,
        host_dir,
        ctl,
        ctl_events,
        ctl_dir,
        info,
    }
}

pub async fn setup() -> Setup {
    setup_with(start_server(ServerOpts::default()).await, PathMode::Auto).await
}

/// 经本地端口做一次 TCP 回显（含半关闭），检查数据一致。
pub async fn tcp_echo(local: SocketAddr, len: usize) {
    let mut c = TcpStream::connect(local).await.expect("连接本地端口");
    let data: Vec<u8> = (0..len as u32).map(|i| (i % 253) as u8).collect();
    c.write_all(&data).await.unwrap();
    // 半关闭：只关写方向。回显服务器要读到 EOF 才会回写，所以 EOF 必须穿过隧道。
    c.shutdown().await.unwrap();
    let mut back = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), c.read_to_end(&mut back))
        .await
        .expect("回显超时")
        .unwrap();
    assert_eq!(back.len(), data.len(), "{local}");
    assert!(back == data, "{local} 数据不一致");
}

/// 经本地端口发 `n` 个 UDP 包并收回显，返回收到的个数。
pub async fn udp_echo(local: SocketAddr, size: usize, n: u32) -> usize {
    let sock = UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
    let mut got = std::collections::HashSet::new();
    for i in 0..n {
        let mut p = vec![(i % 251) as u8; size];
        p[..4].copy_from_slice(&i.to_be_bytes());
        sock.send_to(&p, local).await.unwrap();
        if i % 20 == 19 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    let mut buf = vec![0u8; 65536];
    while let Ok(Ok((len, _))) =
        tokio::time::timeout(Duration::from_millis(1500), sock.recv_from(&mut buf)).await
    {
        assert_eq!(len, size, "回显长度不对");
        let i = u32::from_be_bytes(buf[..4].try_into().unwrap());
        assert!(
            buf[4..len].iter().all(|b| *b == (i % 251) as u8),
            "回显内容不对"
        );
        got.insert(i);
        if got.len() == n as usize {
            break;
        }
    }
    got.len()
}

/// 读取数据目录里的密钥文件（例如主控端的 controller.key）。
pub fn read_key(dir: &TempDir, file: &str) -> iroh::SecretKey {
    let s = std::fs::read_to_string(dir.0.join(file)).unwrap();
    let b = vv_proto::session::from_hex(&s).unwrap();
    iroh::SecretKey::from_bytes(&b.try_into().unwrap())
}

/// 不经过 vv_agent 的主控端逻辑，直接用 iroh 连到被控端（模拟未配对的攻击者，或复用已信任的密钥）。
pub async fn raw_connect(
    server_url: &str,
    code: &str,
    key: iroh::SecretKey,
) -> (iroh::Endpoint, iroh::endpoint::Connection) {
    let ep = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .relay_mode(iroh::RelayMode::Disabled)
        .secret_key(key)
        .bind()
        .await
        .unwrap();
    let client = vv_agent::rendezvous::Client::new(server_url, None)
        .await
        .unwrap();
    let resp = client
        .lookup(&vv_proto::api::LookupRequest {
            code: code.into(),
            controller_addr: None,
            relay: false,
        })
        .await
        .unwrap();
    let conn = ep.connect(resp.addr, vv_proto::ALPN_TUNNEL).await.unwrap();
    (ep, conn)
}
