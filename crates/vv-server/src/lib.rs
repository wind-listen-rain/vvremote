//! vv-server：vv远程 的自建会合服务器。
//!
//! 职责：
//! 1. 用 HTTP + JSON 维护“9 位设备码 -> 被控端 iroh `EndpointAddr`”的映射（全部在内存里）；
//! 2. （可选）开一个 iroh 端点做“地址反射”：告诉代理它在公网上看起来是什么 IP:端口，
//!    作用类似 STUN，用于打洞。这样就完全不依赖 n0 的公共中继和 DNS；
//!    （可选）在另一个 UDP 端口上再开一个反射端点，代理比较两次看到的外部端口，判断 NAT 是否为对称型；
//! 3. （可选）UDP 端口对中转（见 [`relay`]）：打洞失败时转发双方的 QUIC 密文；
//! 4. （可选）访问密钥：只有知道密钥的代理才能注册、查询、分配中转（见 [`vv_proto::auth`]）。
//!
//! 画面数据只在走中转时经过本服务器，而且只是转发端到端加密的 QUIC 包。

pub mod relay;

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode};
use rand::Rng;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use vv_proto::api::*;
use vv_proto::auth;

pub use relay::{Relay, RelayConfig, RelayStats};

/// 服务器配置。
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// HTTP 监听地址。
    pub http_bind: SocketAddr,
    /// 地址反射端点的 UDP 监听地址；`None` 表示不开启反射。
    pub reflect_bind: Option<SocketAddr>,
    /// 多久不刷新就过期。
    pub ttl: Duration,
    /// 每个 IP（IPv6 按 /64 归组）在 `fail_window` 内允许的查询失败次数。
    pub fail_limit: usize,
    pub fail_window: Duration,
    /// 每次查询失败后额外等待的时间（拖慢猜码）。
    pub fail_delay: Duration,
    /// 长轮询最长等待时间。
    pub max_poll_wait: Duration,
    /// 签发令牌用的服务器密钥。持久化到文件后，服务器重启也能验证旧令牌。
    pub secret: [u8; 32],
    /// 每个设备码在 `punch_window` 内最多转交多少个打洞请求（防止借被控端向任意地址发包）。
    pub punch_limit: usize,
    pub punch_window: Duration,
    /// 访问密钥；`None` 表示不要求。
    pub access_key: Option<String>,
    /// UDP 端口对中转；`None` 表示不开启。
    pub relay: Option<RelayConfig>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            http_bind: "0.0.0.0:7843".parse().expect("常量地址"),
            reflect_bind: Some("0.0.0.0:7843".parse().expect("常量地址")),
            ttl: Duration::from_secs(60),
            fail_limit: 20,
            fail_window: Duration::from_secs(600),
            fail_delay: Duration::from_millis(500),
            max_poll_wait: Duration::from_secs(25),
            secret: rand::random(),
            punch_limit: 6,
            punch_window: Duration::from_secs(60),
            access_key: None,
            relay: None,
        }
    }
}

/// [`ServerConfig`] 之外后加的选项。
///
/// 单独放一个结构体，是为了不改动 [`ServerConfig`] 的字段：别处（包括其它 crate 的测试）用结构体字面量
/// 构造 `ServerConfig`，加字段会让它们编译不过。用 [`start_ext`] 传入；[`start`] 等于全部取默认值。
/// 构造时请写 `..Default::default()`，以后再加字段也不用改调用处。
#[derive(Debug, Clone, Default)]
pub struct ExtraConfig {
    /// 第二个地址反射端点的 UDP 监听地址；`None` 表示不开启（代理就无法判断 NAT 映射方式）。
    /// 必须与 [`ServerConfig::reflect_bind`] 的端口不同。没开启主反射端点时忽略。
    pub reflect_alt_bind: Option<SocketAddr>,
    /// 同时接受 IPv4 和 IPv6：HTTP 和反射端点的监听地址是 `0.0.0.0` 时，另外（或改为双栈）在 `[::]`
    /// 的同一端口上监听。本机没有 IPv6 时自动退回只用 IPv4。中转的双栈由 [`RelayConfig::bind_ip`] 决定（填 `::`）。
    /// 桌面程序的“内置服务器”用；命令行的 vv-server 不开（行为不变）。
    pub dual_stack: bool,
    /// `/v1/info` 里告诉客户端的候选地址（见 [`InfoResponse::addresses`]）；运行中可以用
    /// [`RunningServer::set_advertised`] 更新。
    pub advertised: Vec<String>,
    /// 判断“来自外网”时，另外把这些来源当作局域网（例如与本机同一网段的 IPv6 地址）。
    /// 默认规则见 [`is_public_source`]。
    pub local_filter: Option<LocalFilter>,
}

/// 额外的“这个来源算局域网”判断（见 [`ExtraConfig::local_filter`]）。
#[derive(Clone)]
pub struct LocalFilter(pub Arc<dyn Fn(IpAddr) -> bool + Send + Sync>);

impl std::fmt::Debug for LocalFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LocalFilter(..)")
    }
}

/// 最近一次有外网的设备成功用到本服务器的时间（只记时间，不记对方是谁、在哪）。
///
/// 桌面程序据此告诉用户“已确认在外面也能用”。`http` 是带正确访问密钥的请求（服务器没设密钥时是除
/// `/v1/info` 外的任何请求）；`udp` 是一次地址反射（说明 UDP 也通）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PublicSeen {
    pub http: Option<SystemTime>,
    pub udp: Option<SystemTime>,
}

/// 一个来源地址算不算“外网”（默认规则）：IPv4 的私有、回环、链路本地、运营商共享（100.64/10）都不算；
/// IPv6 只有全球单播（`2000::/3`）才算。文档示例段（`203.0.113.0/24`、`2001:db8::/32` 等）现实中不会出现，
/// 按外网处理，方便测试。
pub fn is_public_source(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => {
            let o = a.octets();
            !(a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_unspecified()
                || a.is_broadcast()
                || a.is_multicast()
                || (o[0] == 100 && (o[1] & 0xC0) == 64)
                || o[0] == 0)
        }
        IpAddr::V6(a) => (a.segments()[0] & 0xE000) == 0x2000,
    }
}

/// 记录“外网来过”的时间。
#[derive(Debug, Default)]
struct Observer {
    http: AtomicU64,
    udp: AtomicU64,
    filter: Option<LocalFilter>,
}

impl Observer {
    fn public(&self, ip: IpAddr) -> bool {
        is_public_source(ip)
            && !self
                .filter
                .as_ref()
                .is_some_and(|f| (f.0)(ip.to_canonical()))
    }

    fn note(&self, slot: &AtomicU64, ip: IpAddr) {
        if self.public(ip) {
            slot.store(now_unix().max(1), Ordering::Relaxed);
        }
    }

    fn seen(&self) -> PublicSeen {
        let t = |v: u64| (v > 0).then(|| std::time::UNIX_EPOCH + Duration::from_secs(v));
        PublicSeen {
            http: t(self.http.load(Ordering::Relaxed)),
            udp: t(self.udp.load(Ordering::Relaxed)),
        }
    }
}

/// 重放检查记住的 MAC 数量上限；超过后拒绝新请求（只有持有密钥的人才能制造这么多请求）。
const MAX_SEEN_MACS: usize = 200_000;

/// 每个被控端最多排队的打洞请求数。
const MAX_PENDING_PUNCHES: usize = 8;

#[derive(Debug)]
struct HostEntry {
    addr: EndpointAddr,
    base_port: u16,
    last_seen: Instant,
    /// 被控端最近一次访问 HTTP 接口时的源 IP（中转据此锁定被控端一侧的地址）。
    http_ip: IpAddr,
    punches: Vec<Punch>,
    /// 最近转交打洞请求的时间，用于按设备码限流。
    punch_times: VecDeque<Instant>,
    notify: Arc<Notify>,
}

#[derive(Debug)]
struct Inner {
    hosts: HashMap<String, HostEntry>,
    /// 按 IP 组记录的查询失败时间。
    failures: HashMap<IpAddr, VecDeque<Instant>>,
    /// 访问密钥：最近见过的请求 MAC 及其过期时间（防重放）。
    seen_macs: HashMap<[u8; 32], Instant>,
}

#[derive(Debug, Clone)]
struct AppState {
    cfg: Arc<ServerConfig>,
    inner: Arc<Mutex<Inner>>,
    reflect: Option<(iroh::EndpointId, u16)>,
    reflect_alt: Option<(iroh::EndpointId, u16)>,
    access_key: Option<[u8; 32]>,
    relay: Option<Relay>,
    advertised: Arc<RwLock<Vec<String>>>,
    observer: Arc<Observer>,
}

/// 正在运行的服务器。drop 时停止。
#[derive(Debug)]
pub struct RunningServer {
    pub http_addr: SocketAddr,
    pub reflect_addr: Option<SocketAddr>,
    /// 第二个地址反射端点实际监听的地址（没开启时为 `None`）。
    pub reflect_alt_addr: Option<SocketAddr>,
    relay: Option<Relay>,
    tasks: Vec<JoinHandle<()>>,
    endpoints: Vec<Endpoint>,
    advertised: Arc<RwLock<Vec<String>>>,
    observer: Arc<Observer>,
}

impl RunningServer {
    /// 更新 `/v1/info` 里告诉客户端的候选地址。
    pub fn set_advertised(&self, addrs: Vec<String>) {
        *self.advertised.write().expect("锁中毒") = addrs;
    }

    /// 现在告诉客户端的候选地址。
    pub fn advertised(&self) -> Vec<String> {
        self.advertised.read().expect("锁中毒").clone()
    }

    /// 最近一次有外网的设备成功用到本服务器的时间（见 [`PublicSeen`]）。
    pub fn public_seen(&self) -> PublicSeen {
        self.observer.seen()
    }

    /// 客户端应使用的 HTTP 基础地址（把 0.0.0.0 换成 127.0.0.1，方便本机测试）。
    pub fn url(&self) -> String {
        let mut a = self.http_addr;
        if a.ip().is_unspecified() {
            a.set_ip(IpAddr::from([127, 0, 0, 1]));
        }
        format!("http://{a}")
    }

    /// UDP 中转（没开启时为 `None`），测试与监控用。
    pub fn relay(&self) -> Option<&Relay> {
        self.relay.as_ref()
    }

    /// 停止服务器。
    pub async fn shutdown(mut self) {
        for t in self.tasks.drain(..) {
            t.abort();
        }
        for ep in self.endpoints.drain(..) {
            ep.close().await;
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// 在 `bind` 上启动一个地址反射端点，返回端点、实际监听的地址。`dual_stack` 且 `bind` 是 `0.0.0.0` 时，
/// 另外在 `[::]` 的同一端口上监听（绑不上就算了）。
async fn start_reflector(
    bind: SocketAddr,
    dual_stack: bool,
    observer: Arc<Observer>,
    tasks: &mut Vec<JoinHandle<()>>,
) -> anyhow::Result<(Endpoint, SocketAddr)> {
    let mut b = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr(bind)
        .map_err(|e| anyhow::anyhow!("反射端点地址无效：{e}"))?;
    if dual_stack && bind.is_ipv4() && bind.ip().is_unspecified() {
        b = b
            .bind_addr_with_opts(
                SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), bind.port()),
                iroh::endpoint::BindOpts::default().set_is_required(false),
            )
            .map_err(|e| anyhow::anyhow!("反射端点地址无效：{e}"))?;
    }
    let ep = b
        .alpns(vec![vv_proto::ALPN_REFLECT.to_vec()])
        .bind()
        .await
        .with_context(|| format!("无法在 UDP {bind} 上启动地址反射端点"))?;
    let local = ep
        .bound_sockets()
        .into_iter()
        .find(|a| a.is_ipv4() == bind.is_ipv4())
        .context("反射端点没有绑定到任何地址")?;
    let ep2 = ep.clone();
    tasks.push(tokio::spawn(
        async move { reflect_loop(ep2, observer).await },
    ));
    Ok((ep, local))
}

/// 监听 HTTP。`dual_stack` 且地址是 `0.0.0.0` 时改为在 `[::]` 上双栈监听（同时收 IPv4 和 IPv6）；
/// 本机没有 IPv6 时退回原地址。
async fn bind_http(bind: SocketAddr, dual_stack: bool) -> anyhow::Result<tokio::net::TcpListener> {
    if dual_stack && bind.is_ipv4() && bind.ip().is_unspecified() {
        let v6 = SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), bind.port());
        let made = (|| -> std::io::Result<std::net::TcpListener> {
            use socket2::{Domain, Protocol, Socket, Type};
            let s = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
            s.set_only_v6(false)?;
            // 与 tokio 的 TcpListener::bind 一样：Unix 上允许重用刚关闭的端口；Windows 上不设（那里的含义不同）。
            #[cfg(unix)]
            s.set_reuse_address(true)?;
            s.bind(&v6.into())?;
            s.listen(1024)?;
            s.set_nonblocking(true)?;
            Ok(s.into())
        })();
        match made {
            Ok(l) => return Ok(tokio::net::TcpListener::from_std(l)?),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                return Err(anyhow::Error::new(e).context(format!("无法监听 HTTP {bind}")));
            }
            Err(e) => debug!("没能双栈监听 HTTP（{e}），只用 IPv4"),
        }
    }
    tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("无法监听 HTTP {bind}"))
}

/// 启动服务器（HTTP + 可选的地址反射端点），返回后已在监听。
pub async fn start(cfg: ServerConfig) -> anyhow::Result<RunningServer> {
    start_ext(cfg, ExtraConfig::default()).await
}

/// 同 [`start`]，另外接受 [`ExtraConfig`] 里的选项。
pub async fn start_ext(cfg: ServerConfig, extra: ExtraConfig) -> anyhow::Result<RunningServer> {
    let mut tasks = Vec::new();
    let mut endpoints = Vec::new();

    let observer = Arc::new(Observer {
        filter: extra.local_filter.clone(),
        ..Default::default()
    });
    let advertised = Arc::new(RwLock::new(extra.advertised.clone()));
    // 先占 HTTP 端口：端口被占时尽早报错（不留下已启动的反射端点）。
    let listener = bind_http(cfg.http_bind, extra.dual_stack).await?;
    let http_addr = listener.local_addr()?;

    let mut reflect = None;
    let mut reflect_addr = None;
    let mut reflect_alt = None;
    let mut reflect_alt_addr = None;
    if let Some(bind) = cfg.reflect_bind {
        let (ep, local) =
            start_reflector(bind, extra.dual_stack, observer.clone(), &mut tasks).await?;
        reflect = Some((ep.id(), local.port()));
        reflect_addr = Some(local);
        endpoints.push(ep);
        if let Some(alt) = extra.reflect_alt_bind {
            // 两个反射端点用各自随机生成的密钥（端点 ID 不同）：代理那边的 iroh 按端点 ID 管理对端，
            // ID 相同会被当成同一个对端的两条路径，查不出“访问另一个端口时外部端口是否变化”。
            let (ep, local) =
                start_reflector(alt, extra.dual_stack, observer.clone(), &mut tasks).await?;
            anyhow::ensure!(
                Some(local.port()) != reflect_addr.map(|a| a.port()),
                "第二个反射端点的端口不能与主反射端点相同"
            );
            reflect_alt = Some((ep.id(), local.port()));
            reflect_alt_addr = Some(local);
            endpoints.push(ep);
        }
    }

    let relay = cfg.relay.clone().map(Relay::new);
    let state = AppState {
        cfg: Arc::new(cfg.clone()),
        inner: Arc::new(Mutex::new(Inner {
            hosts: HashMap::new(),
            failures: HashMap::new(),
            seen_macs: HashMap::new(),
        })),
        reflect,
        reflect_alt,
        access_key: cfg.access_key.as_deref().map(auth::derive_key),
        relay: relay.clone(),
        advertised: advertised.clone(),
        observer: observer.clone(),
    };

    // 定期清理过期条目。
    {
        let state = state.clone();
        tasks.push(tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(5));
            loop {
                iv.tick().await;
                let now = Instant::now();
                let mut inner = state.inner.lock().expect("锁中毒");
                let ttl = state.cfg.ttl;
                inner
                    .hosts
                    .retain(|_, h| now.duration_since(h.last_seen) <= ttl);
                let window = state.cfg.fail_window;
                inner.failures.retain(|_, q| {
                    while q.front().is_some_and(|t| now.duration_since(*t) > window) {
                        q.pop_front();
                    }
                    !q.is_empty()
                });
                inner.seen_macs.retain(|_, exp| *exp > now);
            }
        }));
    }

    let app = Router::new()
        .route("/v1/info", get(info_handler))
        .route("/v1/host/register", post(register_handler))
        .route("/v1/host/poll", post(poll_handler))
        .route("/v1/lookup", post(lookup_handler))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            access_key_layer,
        ))
        .with_state(state);

    tasks.push(tokio::spawn(async move {
        if let Err(e) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        {
            warn!("HTTP 服务退出：{e}");
        }
    }));

    Ok(RunningServer {
        http_addr,
        reflect_addr,
        reflect_alt_addr,
        relay,
        tasks,
        endpoints,
        advertised,
        observer,
    })
}

/// 决定第二个反射端点用哪个端口，以及中转实际使用的端口段（命令行用）。
///
/// - `wanted` 给了端口：用它；它在中转端口段里时只允许是段内最后一个（中转改用其余端口），
///   否则报错（会和中转抢端口）。
/// - 没给：开了中转、且端口段至少有 3 个端口时，取最后一个端口，中转用其余的；
///   这样云主机防火墙放行的中转端口段已经覆盖它，升级服务器不用改防火墙。没开中转就不开启。
/// - `enabled` 为 `false`（关闭了反射或第二反射端点）时总是不开启，中转端口段不变。
pub fn plan_reflect_alt(
    relay: Option<std::ops::RangeInclusive<u16>>,
    wanted: Option<u16>,
    enabled: bool,
) -> anyhow::Result<(Option<std::ops::RangeInclusive<u16>>, Option<u16>)> {
    if !enabled {
        return Ok((relay, None));
    }
    match (relay, wanted) {
        (Some(r), Some(p)) if r.contains(&p) => {
            anyhow::ensure!(
                p == *r.end() && r.clone().count() >= 3,
                "第二反射端点的端口 {p} 在中转端口段 {}-{} 里，只能用段内最后一个端口（且端口段至少 3 个端口）",
                r.start(),
                r.end()
            );
            Ok((Some(*r.start()..=p - 1), Some(p)))
        }
        (r, Some(p)) => Ok((r, Some(p))),
        (Some(r), None) if r.clone().count() >= 3 => {
            let p = *r.end();
            Ok((Some(*r.start()..=p - 1), Some(p)))
        }
        (r, None) => Ok((r, None)),
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 访问密钥检查：除 `/v1/info` 外，要求请求带有效、未过期、未重放的 MAC。
/// 缺失、错误、过期、重放一律返回同样的 401。
async fn access_key_layer(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    if req.uri().path() == "/v1/info" {
        return next.run(req).await;
    }
    let Some(key) = st.access_key else {
        if let Some(ip) = peer {
            st.observer.note(&st.observer.http, ip);
        }
        return next.run(req).await;
    };
    let denied = || err(StatusCode::UNAUTHORIZED, auth::ACCESS_DENIED_MSG);
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024).await else {
        return denied();
    };
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let (Some(time), Some(nonce), Some(mac)) = (
        header(auth::HDR_TIME),
        header(auth::HDR_NONCE),
        header(auth::HDR_MAC),
    ) else {
        return denied();
    };
    let Ok(time) = time.parse::<u64>() else {
        return denied();
    };
    if !auth::nonce_valid(&nonce) || now_unix().abs_diff(time) > auth::MAX_SKEW_SECS {
        return denied();
    }
    let Some(tag) = auth::verify(
        &key,
        parts.method.as_str(),
        parts.uri.path(),
        time,
        &nonce,
        &bytes,
        &mac,
    ) else {
        return denied();
    };
    {
        let mut inner = st.inner.lock().expect("锁中毒");
        let now = Instant::now();
        if inner.seen_macs.get(&tag).is_some_and(|exp| *exp > now) {
            warn!("拒绝重放的请求");
            return denied();
        }
        if inner.seen_macs.len() >= MAX_SEEN_MACS {
            inner.seen_macs.retain(|_, exp| *exp > now);
            if inner.seen_macs.len() >= MAX_SEEN_MACS {
                warn!("防重放表已满，暂时拒绝请求");
                return denied();
            }
        }
        // 时间戳在 ±MAX_SKEW 内都有效，所以至少要记住 2×MAX_SKEW。
        inner
            .seen_macs
            .insert(tag, now + Duration::from_secs(2 * auth::MAX_SKEW_SECS + 5));
    }
    if let Some(ip) = peer {
        st.observer.note(&st.observer.http, ip);
    }
    next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
        .await
}

/// 地址反射：每条连接上，对方每开一条双向流，就回写对方的公网地址（文本）。
async fn reflect_loop(ep: Endpoint, observer: Arc<Observer>) {
    while let Some(incoming) = ep.accept().await {
        let observer = observer.clone();
        tokio::spawn(async move {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => {
                    debug!("反射连接握手失败：{e}");
                    return;
                }
            };
            loop {
                let Ok((mut send, mut recv)) = conn.accept_bi().await else {
                    break;
                };
                let mut b = [0u8; 1];
                if recv.read_exact(&mut b).await.is_err() {
                    break;
                }
                let observed = {
                    let paths = conn.paths();
                    let p = paths
                        .iter()
                        .find(|p| p.is_selected())
                        .or_else(|| paths.iter().next());
                    p.map(|p| p.remote_addr().clone())
                };
                let text = match observed {
                    Some(iroh::TransportAddr::Ip(a)) => {
                        observer.note(&observer.udp, a.ip());
                        a.to_string()
                    }
                    _ => String::new(),
                };
                let _ = send.write_all(text.as_bytes()).await;
                let _ = send.finish();
            }
        });
    }
}

fn err(status: StatusCode, msg: &str) -> Response {
    (
        status,
        Json(ErrorResponse {
            error: msg.to_string(),
        }),
    )
        .into_response()
}

/// IPv6 按 /64 归组，IPv4 按单个地址。
fn ip_group(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            let s = v6.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

fn random_code(rng: &mut impl Rng) -> String {
    rng.random_range(100_000_000u32..=999_999_999).to_string()
}

/// 读取服务器密钥文件；不存在就生成并保存（权限 0600）。
pub fn load_or_create_secret(path: &Path) -> anyhow::Result<[u8; 32]> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let text = text.trim();
            if text.len() != 64 {
                anyhow::bail!(
                    "密钥文件 {} 格式不对（应为 64 个十六进制字符）",
                    path.display()
                );
            }
            let mut out = [0u8; 32];
            for (i, b) in out.iter_mut().enumerate() {
                *b = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)
                    .with_context(|| format!("密钥文件 {} 不是十六进制", path.display()))?;
            }
            Ok(out)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let secret: [u8; 32] = rand::random();
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("无法创建目录 {}", dir.display()))?;
            }
            let hex: String = secret.iter().map(|b| format!("{b:02x}")).collect();
            std::fs::write(path, hex).with_context(|| format!("无法写入 {}", path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
            Ok(secret)
        }
        Err(e) => Err(anyhow::anyhow!("无法读取密钥文件 {}：{e}", path.display())),
    }
}

/// 令牌 = BLAKE3 带密钥哈希（一种 MAC）(服务器密钥, 设备码 + 被控端 iroh 身份)。
///
/// 服务器不需要保存令牌：重启后只要密钥文件不变，就能验证旧令牌。
/// 把被控端身份也算进去，是为了防止设备码被重新分配给另一台机器后，两台机器拿着各自
/// “合法”的令牌互相抢同一个码。
fn issue_token(secret: &[u8; 32], code: &str, id: &EndpointId) -> String {
    let mut h = blake3::Hasher::new_keyed(secret);
    h.update(b"vv-token-v1|");
    h.update(code.as_bytes());
    h.update(b"|");
    h.update(id.as_bytes());
    h.finalize().to_hex().to_string()
}

/// 常数时间比较令牌。
fn verify_token(secret: &[u8; 32], code: &str, id: &EndpointId, token: &str) -> bool {
    let Ok(given) = blake3::Hash::from_hex(token) else {
        return false;
    };
    let mut h = blake3::Hasher::new_keyed(secret);
    h.update(b"vv-token-v1|");
    h.update(code.as_bytes());
    h.update(b"|");
    h.update(id.as_bytes());
    // blake3::Hash 的 == 是常数时间比较。
    h.finalize() == given
}

fn valid_code(code: &str) -> bool {
    code.len() == 9 && code.bytes().all(|b| b.is_ascii_digit())
}

async fn info_handler(State(st): State<AppState>) -> Json<InfoResponse> {
    Json(InfoResponse {
        version: env!("CARGO_PKG_VERSION").to_string(),
        reflect_id: st.reflect.map(|r| r.0),
        reflect_port: st.reflect.map(|r| r.1),
        relay: st.relay.is_some(),
        reflect_alt_id: st.reflect_alt.map(|r| r.0),
        reflect_alt_port: st.reflect_alt.map(|r| r.1),
        addresses: st.advertised.read().expect("锁中毒").clone(),
    })
}

async fn register_handler(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(req): Json<RegisterRequest>,
) -> Response {
    if !vv_proto::ports::base_port_valid(req.base_port) {
        return err(StatusCode::BAD_REQUEST, "基准端口无效");
    }
    let now = Instant::now();
    let id = req.addr.id;
    let mut inner = st.inner.lock().expect("锁中毒");
    let ttl = st.cfg.ttl;

    // 带旧设备码 + 令牌重新注册：只有令牌能用服务器密钥验证通过（即确实是本服务器签发给
    // 这台被控端的），而且这个码眼下没有被另一台在线的被控端占用，才沿用旧码。
    // 码过期了或服务器重启过都没关系；伪造的令牌一律换发新码。
    if let (Some(code), Some(token)) = (&req.code, &req.token)
        && valid_code(code)
        && verify_token(&st.cfg.secret, code, &id, token)
    {
        let occupied_by_other = inner
            .hosts
            .get(code)
            .is_some_and(|h| h.addr.id != id && now.duration_since(h.last_seen) <= ttl);
        if !occupied_by_other {
            // 同一台被控端（同一身份）重新注册时保留还没领走的打洞请求：被控端重启（例如画面服务重启时
            // 桌面程序会重建被控端）的那几秒里，主控端查到的还是旧地址，只能靠被控端领到打洞请求后
            // 反向拨号才连得上。以前这里把它们清空了，主控端要等满 20 秒超时再重试。
            let (notify, punch_times, punches) = match inner.hosts.remove(code) {
                Some(h) if h.addr.id == id => (h.notify, h.punch_times, h.punches),
                Some(h) => (h.notify, VecDeque::new(), Vec::new()),
                None => (Arc::default(), VecDeque::new(), Vec::new()),
            };
            let has_punches = !punches.is_empty();
            inner.hosts.insert(
                code.clone(),
                HostEntry {
                    addr: req.addr,
                    base_port: req.base_port,
                    last_seen: now,
                    http_ip: peer.ip().to_canonical(),
                    punches,
                    punch_times,
                    notify: notify.clone(),
                },
            );
            if has_punches {
                notify.notify_waiters();
            }
            info!("被控端重新注册：{} 来自 {}", code, peer.ip());
            return Json(RegisterResponse {
                code: code.clone(),
                token: token.clone(),
                ttl_secs: ttl.as_secs(),
            })
            .into_response();
        }
    }

    let mut rng = rand::rng();
    let code = loop {
        let c = random_code(&mut rng);
        // 已过期但还没清理的码也避开，减少把码转给另一台机器的机会。
        if !inner.hosts.contains_key(&c) {
            break c;
        }
    };
    let token = issue_token(&st.cfg.secret, &code, &id);
    inner.hosts.insert(
        code.clone(),
        HostEntry {
            addr: req.addr,
            base_port: req.base_port,
            last_seen: now,
            http_ip: peer.ip().to_canonical(),
            punches: Vec::new(),
            punch_times: VecDeque::new(),
            notify: Arc::default(),
        },
    );
    info!("新被控端注册：{} 来自 {}", code, peer.ip());
    Json(RegisterResponse {
        code,
        token,
        ttl_secs: ttl.as_secs(),
    })
    .into_response()
}

async fn poll_handler(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(req): Json<PollRequest>,
) -> Response {
    let wait = Duration::from_secs(req.wait_secs).min(st.cfg.max_poll_wait);
    let notify;
    let notified;
    {
        let now = Instant::now();
        let mut inner = st.inner.lock().expect("锁中毒");
        let Some(h) = inner.hosts.get_mut(&req.code) else {
            return err(StatusCode::NOT_FOUND, "设备码未注册或已过期，请重新注册");
        };
        if h.addr.id != req.addr.id
            || !verify_token(&st.cfg.secret, &req.code, &req.addr.id, &req.token)
        {
            return err(StatusCode::FORBIDDEN, "令牌不匹配");
        }
        h.last_seen = now;
        h.http_ip = peer.ip().to_canonical();
        h.addr = req.addr.clone();
        h.base_port = req.base_port;
        if !h.punches.is_empty() {
            let punches = std::mem::take(&mut h.punches);
            return Json(PollResponse { punches }).into_response();
        }
        notify = h.notify.clone();
        // 在持锁期间创建 Notified：tokio 保证它创建后就能收到 notify_waiters，不会漏掉唤醒。
        notified = notify.notified();
    }
    let _ = tokio::time::timeout(wait, notified).await;
    let now = Instant::now();
    let mut inner = st.inner.lock().expect("锁中毒");
    let punches = match inner.hosts.get_mut(&req.code) {
        Some(h) if h.addr.id == req.addr.id => {
            h.last_seen = now;
            std::mem::take(&mut h.punches)
        }
        _ => Vec::new(),
    };
    Json(PollResponse { punches }).into_response()
}

async fn lookup_handler(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(req): Json<LookupRequest>,
) -> Response {
    let group = ip_group(peer.ip());
    let now = Instant::now();
    let ctl_ip = peer.ip().to_canonical();
    let result = {
        let mut inner = st.inner.lock().expect("锁中毒");
        let window = st.cfg.fail_window;
        let limited = inner.failures.get_mut(&group).is_some_and(|q| {
            while q.front().is_some_and(|t| now.duration_since(*t) > window) {
                q.pop_front();
            }
            q.len() >= st.cfg.fail_limit
        });
        if limited {
            Err(true)
        } else {
            let code = vv_proto::normalize_code(&req.code).unwrap_or_default();
            let ttl = st.cfg.ttl;
            match inner.hosts.get_mut(&code) {
                Some(h) if now.duration_since(h.last_seen) <= ttl => {
                    let mut relay_port = None;
                    if let Some(ca) = req.controller_addr.clone() {
                        // 按设备码限流：窗口内超过上限后，查询照常回答，但不再转交打洞请求。
                        let pw = st.cfg.punch_window;
                        while h
                            .punch_times
                            .front()
                            .is_some_and(|t| now.duration_since(*t) > pw)
                        {
                            h.punch_times.pop_front();
                        }
                        if h.punch_times.len() < st.cfg.punch_limit {
                            h.punch_times.push_back(now);
                            // 只有转交打洞请求时才分配中转，所以中转分配也受上面的限流约束。
                            let alloc = match (&st.relay, req.relay) {
                                (Some(r), true) => r.allocate(ctl_ip, h.http_ip),
                                _ => None,
                            };
                            relay_port = alloc.map(|a| a.controller_port);
                            if h.punches.len() >= MAX_PENDING_PUNCHES {
                                h.punches.remove(0);
                            }
                            h.punches.push(Punch {
                                addr: ca,
                                relay_port: alloc.map(|a| a.host_port),
                            });
                            h.notify.notify_waiters();
                        } else {
                            warn!(
                                "设备码 {code} 的打洞请求过于频繁，本次不转交（来自 {}）",
                                peer.ip()
                            );
                        }
                    }
                    Ok(LookupResponse {
                        addr: h.addr.clone(),
                        base_port: h.base_port,
                        relay_port,
                    })
                }
                _ => {
                    inner.failures.entry(group).or_default().push_back(now);
                    Err(false)
                }
            }
        }
    };
    match result {
        Ok(resp) => {
            info!("查询成功：来自 {}", peer.ip());
            Json(resp).into_response()
        }
        Err(true) => {
            warn!("查询被限流：{}", group);
            tokio::time::sleep(st.cfg.fail_delay).await;
            err(StatusCode::TOO_MANY_REQUESTS, LOOKUP_RATE_LIMITED_MSG)
        }
        Err(false) => {
            debug!("查询失败：来自 {}", peer.ip());
            tokio::time::sleep(st.cfg.fail_delay).await;
            err(StatusCode::NOT_FOUND, LOOKUP_NOT_FOUND_MSG)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_grouped_by_64() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::2".parse().unwrap();
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(ip_group(a), ip_group(b));
        assert_ne!(ip_group(a), ip_group(c));
        let m: IpAddr = "::ffff:1.2.3.4".parse().unwrap();
        assert_eq!(ip_group(m), "1.2.3.4".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn tokens_bind_code_and_identity() {
        let secret = [7u8; 32];
        let id = iroh::SecretKey::generate().public();
        let other = iroh::SecretKey::generate().public();
        let t = issue_token(&secret, "123456789", &id);
        assert!(verify_token(&secret, "123456789", &id, &t));
        assert!(!verify_token(&secret, "123456788", &id, &t));
        assert!(!verify_token(&secret, "123456789", &other, &t));
        assert!(!verify_token(&[8u8; 32], "123456789", &id, &t));
        assert!(!verify_token(&secret, "123456789", &id, "00"));
    }

    #[test]
    fn reflect_alt_port_planning() {
        let r = Some(7900..=7999);
        // 默认：取中转端口段的最后一个。
        assert_eq!(
            plan_reflect_alt(r.clone(), None, true).unwrap(),
            (Some(7900..=7998), Some(7999))
        );
        // 关闭时中转端口段不变。
        assert_eq!(
            plan_reflect_alt(r.clone(), None, false).unwrap(),
            (r.clone(), None)
        );
        // 指定段外端口。
        assert_eq!(
            plan_reflect_alt(r.clone(), Some(7844), true).unwrap(),
            (r.clone(), Some(7844))
        );
        // 指定段内最后一个。
        assert_eq!(
            plan_reflect_alt(r.clone(), Some(7999), true).unwrap(),
            (Some(7900..=7998), Some(7999))
        );
        // 段内其它端口：报错。
        assert!(plan_reflect_alt(r.clone(), Some(7950), true).is_err());
        // 没开中转、也没指定：不开启。
        assert_eq!(plan_reflect_alt(None, None, true).unwrap(), (None, None));
        // 端口段太短：不从里面取。
        assert_eq!(
            plan_reflect_alt(Some(7900..=7901), None, true).unwrap(),
            (Some(7900..=7901), None)
        );
    }

    #[test]
    fn public_sources() {
        let p = |s: &str| is_public_source(s.parse().unwrap());
        for s in [
            "192.168.1.2",
            "10.1.2.3",
            "172.16.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.1",
            "::1",
            "fe80::1",
            "fd00::1",
            "::ffff:192.168.1.2",
        ] {
            assert!(!p(s), "{s} 不该算外网");
        }
        for s in [
            "203.0.113.5",
            "100.128.0.1",
            "2001:db8::1",
            "::ffff:198.51.100.8",
        ] {
            assert!(p(s), "{s} 应该算外网");
        }
        // 额外的过滤（例如与本机同网段的 IPv6）。
        let o = Observer {
            filter: Some(LocalFilter(Arc::new(|ip: IpAddr| {
                ip.to_string().starts_with("2001:db8:1:")
            }))),
            ..Default::default()
        };
        o.note(&o.http, "2001:db8:1::9".parse().unwrap());
        assert_eq!(o.seen(), PublicSeen::default());
        o.note(&o.http, "2001:db8:2::9".parse().unwrap());
        o.note(&o.udp, "192.168.1.9".parse().unwrap());
        let seen = o.seen();
        assert!(seen.http.is_some() && seen.udp.is_none());
    }

    #[test]
    fn codes_are_nine_digits() {
        let mut rng = rand::rng();
        for _ in 0..1000 {
            let c = random_code(&mut rng);
            assert!(valid_code(&c), "{c}");
        }
    }
}
