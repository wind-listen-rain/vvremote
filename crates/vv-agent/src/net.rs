//! 与 iroh 打交道的部分：创建端点、路径选择（直连 / 中转）、路径描述。
//!
//! 对外只暴露 [`PathMode`]、[`PathKind`]、[`PathInfo`] 这些与 iroh 无关的类型。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use iroh::endpoint::transports::{Addr, PathSelection, PathSelectionContext, PathSelector};
use iroh::endpoint::{Connection, PathEvent, presets};
use iroh::{Endpoint, RelayMode, RelayUrl, SecretKey, TransportAddr};
use n0_future::StreamExt;

use crate::error::Error;
use crate::transport::TransportOptions;

/// 路径策略（测试用；正常使用 `Auto`）。两端应设成一样。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum PathMode {
    /// 打洞成功走直连，否则走中转（默认）。
    #[default]
    Auto,
    /// 只走直连，不申请中转。
    Direct,
    /// 只走中转（需要会合服务器开启 `--relay-ports`）。
    Relay,
}

impl PathMode {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Direct => "direct",
            Self::Relay => "relay",
        }
    }
}

/// 一条路径的类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// 点对点直连。
    Direct,
    /// 经会合服务器的 UDP 端口对中转。
    Relay,
    /// 经 iroh 中继（`--relay-url`，走 TCP，不推荐）。
    IrohRelay,
}

impl PathKind {
    /// 中文名称：直连 / 中转 / iroh中继。
    pub fn label(&self) -> &'static str {
        match self {
            Self::Direct => "直连",
            Self::Relay => "中转",
            Self::IrohRelay => "iroh中继",
        }
    }
}

/// 一条路径的描述。
#[derive(Debug, Clone, PartialEq)]
pub struct PathInfo {
    pub kind: PathKind,
    /// 对端地址（文本）。
    pub remote: String,
    /// 往返时延（毫秒）。
    pub rtt_ms: f64,
    /// 这条连接上共有几条路径。
    pub path_count: usize,
}

impl std::fmt::Display for PathInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {}，RTT {:.1} ms（共 {} 条路径）",
            self.kind.label(),
            self.remote,
            self.rtt_ms,
            self.path_count
        )
    }
}

/// 本端知道的中转地址（`服务器IP:端口`），用于路径选择和标注“中转”。
#[derive(Debug, Clone, Default)]
pub(crate) struct RelayAddrs(Arc<RwLock<HashMap<SocketAddr, Instant>>>);

/// 中转地址记录的保留时间（服务器上的会话空闲 30 秒就会结束，这里留足余量）。
const RELAY_ADDR_KEEP: Duration = Duration::from_secs(600);

fn canonical(a: SocketAddr) -> SocketAddr {
    SocketAddr::new(a.ip().to_canonical(), a.port())
}

impl RelayAddrs {
    pub fn insert(&self, a: SocketAddr) {
        let now = Instant::now();
        let mut m = self.0.write().expect("锁中毒");
        m.retain(|_, t| now.duration_since(*t) < RELAY_ADDR_KEEP);
        m.insert(canonical(a), now);
    }

    pub fn contains(&self, a: &SocketAddr) -> bool {
        self.0.read().expect("锁中毒").contains_key(&canonical(*a))
    }

    pub fn kind_of(&self, a: &TransportAddr) -> PathKind {
        match a {
            TransportAddr::Ip(ip) if self.contains(ip) => PathKind::Relay,
            TransportAddr::Ip(_) => PathKind::Direct,
            TransportAddr::Relay(_) => PathKind::IrohRelay,
            _ => PathKind::Direct,
        }
    }
}

/// 我们的路径选择器。
///
/// iroh 自带的选择器把所有 IP 路径视为同一档、只看 RTT（差 5 ms 以上才切换），
/// 而中转地址对 iroh 来说也只是一个普通 IP。这里把路径分成三档：直连 > 端口对中转 > iroh 中继，
/// 有直连就用直连；同一档内选 RTT 最低的，并保留 iroh 的 5 ms 防抖。
/// `PathMode::Relay` / `Direct` 只在对应的那一档里选。
#[derive(Debug)]
pub(crate) struct VvPathSelector {
    mode: PathMode,
    relays: RelayAddrs,
}

const RTT_SWITCH_MIN: Duration = Duration::from_millis(5);

impl VvPathSelector {
    fn tier(&self, addr: &Addr) -> Option<u8> {
        let t = match addr {
            Addr::Ip(a) if self.relays.contains(a) => 1,
            Addr::Ip(_) => 0,
            Addr::Relay(..) => 2,
            Addr::Custom(_) => 3,
        };
        match self.mode {
            PathMode::Auto => Some(t),
            PathMode::Direct => (t != 1).then_some(t),
            PathMode::Relay => (t == 1).then_some(t),
        }
    }
}

impl PathSelector for VvPathSelector {
    fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
        let current = ctx.current();
        let mut best = None;
        let mut best_key = None;
        let mut current_key = None;
        for p in ctx.paths() {
            let Some(stats) = p.stats() else { continue };
            let Some(tier) = self.tier(&p.network_path().remote()) else {
                continue;
            };
            let key = (tier, stats.rtt);
            if Some(p.network_path()) == current && current_key.is_none_or(|c| key < c) {
                current_key = Some(key);
            }
            if best_key.is_none_or(|b| key < b) {
                best_key = Some(key);
                best = Some(p);
            }
        }
        let mut sel = PathSelection::none();
        let (Some(p), Some(bk)) = (best, best_key) else {
            return sel;
        };
        match current_key {
            Some(ck) if ck.0 == bk.0 && bk.1 + RTT_SWITCH_MIN > ck.1 => {}
            _ => sel.set(&p),
        }
        sel
    }
}

/// 用给定的中转地址构造路径选择器（只给测试用，用来直接验证 iroh 的行为）。
#[doc(hidden)]
pub fn new_path_selector(mode: PathMode, relays: &[SocketAddr]) -> Arc<dyn PathSelector> {
    let r = RelayAddrs::default();
    for a in relays {
        r.insert(*a);
    }
    Arc::new(VvPathSelector { mode, relays: r })
}

/// 创建端点用的选项。
#[derive(Debug, Clone)]
pub(crate) struct EndpointOptions {
    pub transport: TransportOptions,
    pub iroh_relay: Option<String>,
    pub path_mode: PathMode,
    pub relays: RelayAddrs,
}

/// 按我们的规则创建 iroh 端点：Minimal 预设、无地址发现、中继默认关闭、自定义路径选择。
pub(crate) async fn build_endpoint(
    secret: SecretKey,
    alpns: Vec<Vec<u8>>,
    o: &EndpointOptions,
) -> Result<Endpoint, Error> {
    let mut b = Endpoint::builder(presets::Minimal)
        .secret_key(secret)
        .alpns(alpns)
        .transport_config(o.transport.build())
        .path_selector(Arc::new(VvPathSelector {
            mode: o.path_mode,
            relays: o.relays.clone(),
        }));
    b = match &o.iroh_relay {
        Some(u) => {
            let url: RelayUrl = u
                .parse()
                .map_err(|e| Error::InvalidConfig(format!("iroh 中继地址 {u} 格式不对：{e}")))?;
            b.relay_mode(RelayMode::custom([url]))
        }
        None => b.relay_mode(RelayMode::Disabled),
    };
    if let Some(bind) = o.transport.bind {
        b = b
            .clear_ip_transports()
            .bind_addr(bind)
            .map_err(|e| Error::InvalidConfig(format!("绑定地址 {bind} 无效：{e}")))?;
    }
    let ep = b
        .bind()
        .await
        .map_err(|e| Error::Network(format!("创建 iroh 端点失败：{e}")))?;
    if o.iroh_relay.is_some() {
        // 等待连上中继（不成功也继续，只能尝试直连）。
        let _ = tokio::time::timeout(Duration::from_secs(10), ep.online()).await;
    }
    Ok(ep)
}

/// 对端身份（不透明字符串）。
pub(crate) fn peer_id(conn: &Connection) -> String {
    conn.remote_id().to_string()
}

/// 连接当前选用的路径。
pub(crate) fn path_info(conn: &Connection, relays: &RelayAddrs) -> Option<PathInfo> {
    let paths = conn.paths();
    let n = paths.len();
    let p = paths
        .iter()
        .find(|p| p.is_selected())
        .or_else(|| paths.iter().next())?;
    Some(PathInfo {
        kind: relays.kind_of(p.remote_addr()),
        remote: describe_remote(p.remote_addr()),
        rtt_ms: p.rtt().as_secs_f64() * 1000.0,
        path_count: n,
    })
}

fn describe_remote(a: &TransportAddr) -> String {
    match a {
        TransportAddr::Ip(ip) => ip.to_string(),
        TransportAddr::Relay(u) => u.to_string(),
        other => format!("{other:?}"),
    }
}

/// 监视连接的“选中路径”变化，每次变化调用 `f`；连接关闭时结束。
///
/// 同时把路径的打开、关闭、选用写进日志（`[路径]`）：直连路径被打开，说明打洞（QNT 探测）成功过；
/// 一直只有中转路径，说明各个候选地址都没探测通。同一个对端地址只记第一次打开和关闭，
/// 免得 iroh 每分钟重新打洞时反复刷屏。
pub(crate) async fn watch_selected_path(
    conn: Connection,
    relays: RelayAddrs,
    mut f: impl FnMut(PathInfo) + Send,
) {
    let mut ev = conn.path_events();
    let peer = conn.remote_id().fmt_short().to_string();
    let mut opened_logged = std::collections::HashSet::new();
    let mut closed_logged = std::collections::HashSet::new();
    while let Some(e) = ev.next().await {
        match e {
            PathEvent::Selected { remote_addr, .. } => {
                let paths = conn.paths();
                let rtt = paths
                    .iter()
                    .find(|p| p.remote_addr() == &remote_addr)
                    .map_or(0.0, |p| p.rtt().as_secs_f64() * 1000.0);
                let info = PathInfo {
                    kind: relays.kind_of(&remote_addr),
                    remote: describe_remote(&remote_addr),
                    rtt_ms: rtt,
                    path_count: paths.len(),
                };
                tracing::info!("[路径] 与 {peer} 的连接改用 {info}");
                f(info);
            }
            PathEvent::Opened { remote_addr, .. } if opened_logged.insert(remote_addr.clone()) => {
                tracing::info!(
                    "[路径] 与 {peer} 打开了{}路径 {}",
                    relays.kind_of(&remote_addr).label(),
                    describe_remote(&remote_addr)
                );
            }
            PathEvent::Closed { remote_addr, .. } if closed_logged.insert(remote_addr.clone()) => {
                tracing::info!(
                    "[路径] 与 {peer} 关闭了{}路径 {}",
                    relays.kind_of(&remote_addr).label(),
                    describe_remote(&remote_addr)
                );
            }
            _ => {}
        }
    }
}

/// 监视连接的“选中路径”变化，每次变化调用 `f(是否经中转)`；连接关闭时结束。不写日志
/// （传文件的连接用；路径的详细情况已由隧道连接的 [`watch_selected_path`] 记下）。
pub(crate) async fn watch_relayed(
    conn: Connection,
    relays: RelayAddrs,
    mut f: impl FnMut(bool) + Send,
) {
    let mut ev = conn.path_events();
    while let Some(e) = ev.next().await {
        if let PathEvent::Selected { remote_addr, .. } = e {
            f(relays.kind_of(&remote_addr) == PathKind::Relay);
        }
    }
}

/// 连接当前是否经会合服务器的中转。
pub(crate) fn is_relayed(conn: &Connection, relays: &RelayAddrs) -> bool {
    path_info(conn, relays).is_some_and(|p| p.kind == PathKind::Relay)
}
