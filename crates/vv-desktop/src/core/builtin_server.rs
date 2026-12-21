//! 内置服务器：“把这台电脑当服务器”。
//!
//! 在程序自己的 tokio 运行时里启动 `vv-server`（作为库，见 [`vv_server::start_ext`]），让家里一台常开的电脑
//! 代替云主机。打开后：
//!
//! - 访问密钥和令牌密钥自动生成，存在数据目录的 `server/` 子目录（Unix 上目录 0700、文件 0600）；
//! - 端口沿用 vv-server 的默认：HTTP 与地址反射 7843，中转 7900 起 20 个（最后一个给第二个反射端点，见
//!   [`vv_server::plan_reflect_alt`]）；端口被占时给出明白的提示，可以一键换成空闲的端口；
//! - 本机自己用 `http://127.0.0.1:端口` 加密钥连接，不用用户再填；
//! - 别的设备用的候选地址：本机各网卡的局域网 IPv4、网卡上直接拿到的公网 IPv4、全球可达的 IPv6（稳定地址优先，
//!   不用临时地址和链路本地地址），加上用户手填的“对外地址”；在 `/v1/info` 里告诉客户端，客户端据此刷新自己保存的候选地址；
//! - “在外面能不能用”如实分三档（见 [`Reach`]）：有外网来源的设备成功用过本服务器（vv-server 只记时间，
//!   不记对方是谁）才算“已确认”。
//!
//! 这一轮不做（以后可以加在这里）：路由器自动端口映射（UPnP / NAT-PMP / PCP）、局域网自动发现、一键装到云主机。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use super::app::Inner;
use super::settings::{BuiltinServerSettings, Settings, now_unix, write_private};
use super::state::{ServerPhase, ServerView};

/// 默认端口（与 vv-server 命令行的默认相同）。
pub const DEFAULT_PORT: u16 = 7843;
/// 中转端口段默认从这里开始。
pub const DEFAULT_RELAY_START: u16 = 7900;
/// 中转端口段一共几个端口（最后一个给第二个反射端点，其余每两个一组，约 9 个同时中转的会话；家用足够）。
pub const RELAY_PORT_COUNT: u16 = 20;
/// 数据目录下放内置服务器文件的子目录。
pub const SERVER_DIR: &str = "server";
/// 访问密钥文件。
pub const ACCESS_KEY_FILE: &str = "access.key";
/// 令牌密钥文件（服务器重启后被控端能保留设备码）。
pub const SECRET_FILE: &str = "token.secret";
/// 多久重新看一次本机网卡地址、外网来访情况。
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// “已确认在外面也能用”多久内有效（家用宽带的地址会变，太久以前的确认不再算数）。
pub const CONFIRM_VALID_SECS: u64 = 30 * 86_400;
/// 最多告诉别的设备几个局域网地址、几个 IPv6 地址。
const MAX_LAN: usize = 3;
const MAX_V6: usize = 2;

/// 内置服务器的文件放在哪里。
pub fn server_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(SERVER_DIR)
}

/// 本机自己连接内置服务器用的地址。
pub fn local_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

fn private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("无法创建 {}：{e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// 读访问密钥；没有就生成一个（32 个小写十六进制字符，128 位随机数）并保存（只有本人可读写）。
pub fn load_or_create_access_key(dir: &Path) -> Result<String, String> {
    let path = dir.join(ACCESS_KEY_FILE);
    if let Ok(t) = std::fs::read_to_string(&path) {
        let k = t.trim();
        if !k.is_empty()
            && k.len() <= vv_proto::joincode::MAX_KEY_BYTES
            && !k.contains(char::is_control)
        {
            return Ok(k.to_string());
        }
        tracing::warn!("[服务器] 访问密钥文件格式不对，重新生成");
    }
    private_dir(dir)?;
    let key: String = rand::random::<[u8; 16]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    write_private(&path, key.as_bytes())
        .map_err(|e| format!("无法保存访问密钥到 {}：{e}", path.display()))?;
    Ok(key)
}

/// 读（或生成）令牌密钥。
pub fn load_or_create_secret(dir: &Path) -> Result<[u8; 32], String> {
    private_dir(dir)?;
    vv_server::load_or_create_secret(&dir.join(SECRET_FILE)).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- 端口

/// 内置服务器用的端口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ports {
    /// HTTP（TCP）和地址反射（UDP）用同一个端口号。
    pub http: u16,
    /// 中转端口段（UDP，最后一个给第二个反射端点）。
    pub relay: RangeInclusive<u16>,
}

impl Ports {
    pub fn from_settings(b: &BuiltinServerSettings) -> Self {
        let start = b.relay_start.max(1);
        Self {
            http: b.port.max(1),
            relay: start..=start.saturating_add(RELAY_PORT_COUNT - 1),
        }
    }
}

/// 端口被占用时的说明（给用户看）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortBusy {
    pub port: u16,
}

impl PortBusy {
    pub fn message(&self) -> String {
        format!(
            "服务器没能启动：这台电脑上有别的程序（可能是另一个 vv远程 服务器）正在用同一个位置（端口 {}）。点“自动换一个”就能解决；换了之后，之前发给别人的连接码要重新发一次。",
            self.port
        )
    }
}

/// 看看这些端口现在是不是空闲的（试着绑定一下再放开）。
pub fn check_ports(p: &Ports) -> Result<(), PortBusy> {
    let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let busy = |port| PortBusy { port };
    TcpListener::bind(SocketAddr::new(any, p.http)).map_err(|_| busy(p.http))?;
    UdpSocket::bind(SocketAddr::new(any, p.http)).map_err(|_| busy(p.http))?;
    for port in p.relay.clone() {
        UdpSocket::bind(SocketAddr::new(any, port)).map_err(|_| busy(port))?;
    }
    Ok(())
}

/// 从 `from` 往后找一组空闲的端口（HTTP 端口逐个往后试，中转端口段按 20 个一段往后挪）。
pub fn find_free_ports(from: &Ports) -> Option<Ports> {
    let mut http = from.http;
    let mut relay_start = *from.relay.start();
    for _ in 0..200 {
        let relay = relay_start..=relay_start.checked_add(RELAY_PORT_COUNT - 1)?;
        if relay.contains(&http) {
            http = relay.end().checked_add(1)?;
            continue;
        }
        let p = Ports { http, relay };
        match check_ports(&p) {
            Ok(()) => return Some(p),
            Err(b) if b.port == http => http = http.checked_add(1)?,
            Err(_) => relay_start = relay_start.checked_add(RELAY_PORT_COUNT)?,
        }
    }
    None
}

// ---------------------------------------------------------------- 本机地址

/// 本机网卡上的一个 IPv6 地址。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V6Addr {
    pub addr: Ipv6Addr,
    /// 隐私用的临时地址（几小时到一天就换，不适合告诉别人）。
    pub temporary: bool,
    /// 已经过了首选期（快要失效）。
    pub deprecated: bool,
}

/// 一块网卡的地址（只取用得上的部分）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IfaceAddrs {
    pub is_default: bool,
    /// 这块网卡有没有 IPv4 默认网关。VMware、Hyper-V/WSL、VirtualBox 在本机上建的虚拟网卡（仅主机、NAT 网段）
    /// 没有网关，上面的地址别的设备连不到。
    pub has_gateway: bool,
    pub v4: Vec<Ipv4Addr>,
    pub v6: Vec<V6Addr>,
}

/// 本机可以告诉别的设备的地址。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalAddrs {
    /// 局域网 IPv4（默认网卡的排在前面）。
    pub lan_v4: Vec<Ipv4Addr>,
    /// 网卡上直接拿到的公网 IPv4（少见：光猫桥接、拨号直接在电脑上、云主机）。
    pub public_v4: Vec<Ipv4Addr>,
    /// 全球可达的 IPv6（稳定地址优先）。
    pub v6: Vec<Ipv6Addr>,
    /// 本机所有全球 IPv6 的 /64 前缀（含临时地址的）：同一前缀来的设备算局域网。
    pub v6_prefixes: Vec<[u16; 4]>,
}

fn is_global_v6(a: &Ipv6Addr) -> bool {
    let s = a.segments();
    (s[0] & 0xE000) == 0x2000
}

fn is_lan_v4(a: &Ipv4Addr) -> bool {
    let o = a.octets();
    a.is_private() || (o[0] == 100 && (o[1] & 0xC0) == 64)
}

/// 从各网卡的地址里挑出能告诉别的设备的（纯计算，便于测试）。
///
/// IPv4 只取有默认网关的网卡（或系统的默认网卡）上的，去掉虚拟机、WSL 那类虚拟网卡的地址；这样一个都不剩时
/// （例如网关信息读不出来）退回原来的做法，全部列出。IPv6 的规则不变。
pub fn pick_addrs(ifaces: &[IfaceAddrs]) -> LocalAddrs {
    let gw = pick_addrs_from(ifaces, true);
    if !gw.lan_v4.is_empty() || !gw.public_v4.is_empty() {
        return gw;
    }
    pick_addrs_from(ifaces, false)
}

fn pick_addrs_from(ifaces: &[IfaceAddrs], gateway_only: bool) -> LocalAddrs {
    let mut out = LocalAddrs::default();
    let mut order: Vec<&IfaceAddrs> = ifaces.iter().collect();
    order.sort_by_key(|i| !i.is_default);
    for i in &order {
        let v4_ok = !gateway_only || i.has_gateway || i.is_default;
        for a in i.v4.iter().filter(|_| v4_ok) {
            if a.is_loopback() || a.is_link_local() || a.is_unspecified() {
                continue;
            }
            let list = if is_lan_v4(a) {
                &mut out.lan_v4
            } else if vv_server::is_public_source(IpAddr::V4(*a)) {
                &mut out.public_v4
            } else {
                continue;
            };
            if !list.contains(a) {
                list.push(*a);
            }
        }
        // IPv6：每个 /64 前缀挑一个：先挑稳定的；只有临时地址时（Windows 上随机生成的稳定地址也被标成“临时”）
        // 挑一个没过首选期的。
        let mut by_prefix: Vec<([u16; 4], Vec<V6Addr>)> = Vec::new();
        for a in &i.v6 {
            if !is_global_v6(&a.addr) || !vv_server::is_public_source(IpAddr::V6(a.addr)) {
                continue;
            }
            let s = a.addr.segments();
            let p = [s[0], s[1], s[2], s[3]];
            if !out.v6_prefixes.contains(&p) {
                out.v6_prefixes.push(p);
            }
            match by_prefix.iter_mut().find(|(q, _)| *q == p) {
                Some((_, v)) => v.push(*a),
                None => by_prefix.push((p, vec![*a])),
            }
        }
        for (_, v) in by_prefix {
            let best = v
                .iter()
                .find(|a| !a.temporary && !a.deprecated)
                .or_else(|| v.iter().find(|a| !a.deprecated));
            if let Some(b) = best
                && !out.v6.contains(&b.addr)
            {
                out.v6.push(b.addr);
            }
        }
    }
    out.lan_v4.truncate(MAX_LAN);
    out.public_v4.truncate(MAX_LAN);
    out.v6.truncate(MAX_V6);
    out
}

/// 读本机网卡的地址。
pub fn scan_local_addrs() -> LocalAddrs {
    let default_index = netdev::get_default_interface().ok().map(|i| i.index);
    let ifaces: Vec<IfaceAddrs> = netdev::get_interfaces()
        .into_iter()
        .filter(|i| i.is_up() && !i.is_loopback())
        .map(|i| IfaceAddrs {
            is_default: Some(i.index) == default_index,
            has_gateway: i.gateway.as_ref().is_some_and(|g| !g.ipv4.is_empty()),
            v4: i.ipv4.iter().map(|n| n.addr()).collect(),
            v6: i
                .ipv6
                .iter()
                .enumerate()
                .map(|(k, n)| {
                    let f = i.ipv6_addr_flags.get(k).copied().unwrap_or_default();
                    V6Addr {
                        addr: n.addr(),
                        temporary: f.temporary,
                        deprecated: f.deprecated || f.tentative || f.duplicated,
                    }
                })
                .collect(),
        })
        .collect();
    pick_addrs(&ifaces)
}

/// 把用户手填的“对外地址”规范成 `http://主机:端口`（没写端口时用服务器的端口）；格式不对时为 `None`。
pub fn normalize_public_address(s: &str, port: u16) -> Option<String> {
    let s = s.trim().trim_end_matches('/');
    if s.is_empty() {
        return None;
    }
    let rest = s.split_once("://").map_or(s, |x| x.1);
    let has_port = if let Some(r) = rest.strip_prefix('[') {
        r.split_once(']').is_some_and(|(_, t)| t.starts_with(':'))
    } else {
        rest.contains(':')
    };
    let with_port = if rest.parse::<Ipv6Addr>().is_ok() {
        format!("[{rest}]:{port}")
    } else if has_port {
        rest.to_string()
    } else {
        format!("{rest}:{port}")
    };
    vv_proto::joincode::canonical_server(&with_port)
}

/// 告诉别的设备的候选地址（按优先顺序）：局域网 IPv4、网卡上的公网 IPv4、手填的对外地址、IPv6。最多 8 个。
pub fn candidate_urls(addrs: &LocalAddrs, port: u16, public_address: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: String| {
        if !out.contains(&s) && out.len() < vv_proto::joincode::MAX_ADDRS {
            out.push(s);
        }
    };
    for a in addrs.lan_v4.iter().chain(&addrs.public_v4) {
        push(format!("http://{a}:{port}"));
    }
    if let Some(p) = normalize_public_address(public_address, port) {
        push(p);
    }
    for a in &addrs.v6 {
        push(format!("http://[{a}]:{port}"));
    }
    out
}

// ---------------------------------------------------------------- 在外面能不能用

/// 在外面（不在同一个 Wi-Fi 里）能不能用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Reach {
    /// 没有任何可能从外网到达的地址。
    #[default]
    LanOnly,
    /// 有公网 IPv6、网卡上的公网 IPv4，或用户填了对外地址，但还没有外面的设备连上来过。
    Maybe,
    /// 有外网来源的设备成功连上来过。
    Confirmed,
}

impl Reach {
    /// 给普通用户看的一句话。
    pub fn sentence(self) -> &'static str {
        match self {
            Reach::LanOnly => "只能在同一个 Wi-Fi 里用",
            Reach::Maybe => "在外面可能也能用，还没验证",
            Reach::Confirmed => "已确认在外面也能用",
        }
    }

    /// 补充说明。
    pub fn hint(self) -> &'static str {
        match self {
            Reach::LanOnly => {
                "别的设备要和这台电脑连在同一个 Wi-Fi（或同一个路由器）上才能找到它。想在外面也能用，可以在“详细信息”里填一个对外地址（需要路由器做端口转发或有动态域名），或者改用一台云主机当服务器。"
            }
            Reach::Maybe => {
                "验证办法：让另一台设备关掉 Wi-Fi、改用手机流量，用连接码连一次。连上了这里就会变成“已确认”。家里宽带的地址过几天可能会变，设备回到家里连上一次就会自动更新。"
            }
            Reach::Confirmed => {
                "有不在这个网络里的设备成功连上过。家里宽带的地址过几天可能会变，设备回到家里连上一次就会自动更新；路由器也可能拦外来的连接，连不上时请看详细信息。"
            }
        }
    }
}

/// 判断“在外面能不能用”。`confirmed_at` 是最近一次外网设备连上来的时间（Unix 秒，0 为没有）。
pub fn reach(
    addrs: &LocalAddrs,
    public_address: &str,
    port: u16,
    confirmed_at: u64,
    now: u64,
) -> Reach {
    if confirmed_at > 0 && now.saturating_sub(confirmed_at) <= CONFIRM_VALID_SECS {
        return Reach::Confirmed;
    }
    if !addrs.v6.is_empty()
        || !addrs.public_v4.is_empty()
        || normalize_public_address(public_address, port).is_some()
    {
        Reach::Maybe
    } else {
        Reach::LanOnly
    }
}

/// 内置服务器把这些来源当作局域网（不算“外网来过”）：与本机同一个 /64 的 IPv6、本机自己的公网 IPv4。
fn local_filter(addrs: Arc<RwLock<LocalAddrs>>) -> vv_server::LocalFilter {
    vv_server::LocalFilter(Arc::new(move |ip: IpAddr| {
        let a = addrs.read().expect("锁中毒");
        match ip {
            IpAddr::V6(v6) => {
                let s = v6.segments();
                a.v6_prefixes.contains(&[s[0], s[1], s[2], s[3]])
            }
            IpAddr::V4(v4) => a.public_v4.contains(&v4),
        }
    }))
}

// ---------------------------------------------------------------- 连接码

/// “添加设备”里显示的连接码：本机正当服务器时用内置服务器的候选地址和本机名称，否则用设置里的服务器。
pub fn join_code(st: &super::state::CoreState) -> Result<String, String> {
    let s = &st.settings;
    let (servers, name) = if s.builtin_server.enabled {
        if st.builtin.addresses.is_empty() {
            return Err(match &st.builtin.phase {
                ServerPhase::Failed(m) => m.clone(),
                ServerPhase::Running => {
                    "这台电脑现在没有连着任何网络，别的设备找不到它。请先连上 Wi-Fi 或网线。".into()
                }
                _ => "服务器还在启动，请稍等几秒。".into(),
            });
        }
        (st.builtin.addresses.clone(), Some(st.device_name.as_str()))
    } else {
        (
            s.servers(),
            Some(s.server_name.as_str()).filter(|n| !n.is_empty()),
        )
    };
    vv_client::servers::join_code_for(&servers, s.access_key_opt().as_deref(), name).map_err(|e| {
        match e {
            vv_proto::joincode::JoinCodeError::NoServer => {
                "现在的服务器地址只能在这台电脑上用（127.0.0.1），生成不了给别的设备用的连接码。"
                    .into()
            }
            e => e.to_string(),
        }
    })
}

/// 把连接码的内容写进设置：服务器地址、访问密钥、服务器显示名。不改别的；不动内置服务器的开关（调用方负责）。
pub fn apply_join_code(s: &mut Settings, c: &vv_proto::joincode::JoinCode) {
    s.set_servers(&c.servers);
    s.access_key = c.access_key.clone().unwrap_or_default();
    s.server_name = c.name.clone().unwrap_or_default();
}

// ---------------------------------------------------------------- 运行

/// 给内置服务器任务的指令。
pub(crate) enum ServerCmd {
    Stop(oneshot::Sender<()>),
    /// 设置（例如对外地址）变了：马上重新算一次候选地址。
    Refresh,
}

/// 启动失败的原因。
#[derive(Debug)]
enum StartError {
    Busy(PortBusy),
    Other(String),
}

impl StartError {
    fn message(&self) -> String {
        match self {
            StartError::Busy(b) => b.message(),
            StartError::Other(m) => m.clone(),
        }
    }
}

/// 中转绑定在哪里：本机能用 IPv6 时 `::`（同时收 IPv4 和 IPv6），否则 `0.0.0.0`。
fn relay_bind_ip() -> IpAddr {
    if UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).is_ok() {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    }
}

/// 启动 vv-server。
async fn start_server(
    dir: &Path,
    b: &BuiltinServerSettings,
    key: &str,
    addrs: Arc<RwLock<LocalAddrs>>,
) -> Result<vv_server::RunningServer, StartError> {
    let ports = Ports::from_settings(b);
    check_ports(&ports).map_err(StartError::Busy)?;
    let secret = load_or_create_secret(dir).map_err(StartError::Other)?;
    let (relay_ports, alt) = vv_server::plan_reflect_alt(Some(ports.relay.clone()), None, true)
        .map_err(|e| StartError::Other(e.to_string()))?;
    let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let relay = relay_ports.map(|r| vv_server::RelayConfig::new(r, relay_bind_ip()));
    let advertised = candidate_urls(
        &addrs.read().expect("锁中毒"),
        ports.http,
        &b.public_address,
    );
    let cfg = vv_server::ServerConfig {
        http_bind: SocketAddr::new(any, ports.http),
        reflect_bind: Some(SocketAddr::new(any, ports.http)),
        secret,
        access_key: Some(key.to_string()),
        relay,
        ..Default::default()
    };
    let extra = vv_server::ExtraConfig {
        reflect_alt_bind: alt.map(|p| SocketAddr::new(any, p)),
        dual_stack: true,
        advertised,
        local_filter: Some(local_filter(addrs)),
    };
    vv_server::start_ext(cfg, extra).await.map_err(|e| {
        let busy = e.chain().any(|c| {
            c.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
        }) || e.to_string().contains("in use");
        if busy {
            StartError::Busy(PortBusy { port: ports.http })
        } else {
            StartError::Other(format!("服务器没能启动：{e}"))
        }
    })
}

/// 内置服务器的状态（写进界面状态）。
fn view(b: &BuiltinServerSettings, phase: ServerPhase, addrs: &LocalAddrs) -> ServerView {
    let now = now_unix();
    let running = matches!(phase, ServerPhase::Running);
    ServerView {
        port: b.port,
        addresses: if running {
            candidate_urls(addrs, b.port, &b.public_address)
        } else {
            Vec::new()
        },
        reach: reach(
            addrs,
            &b.public_address,
            b.port,
            b.outside_confirmed_at,
            now,
        ),
        confirmed_at: (b.outside_confirmed_at > 0).then_some(b.outside_confirmed_at),
        port_busy: false,
        phase,
    }
}

/// 内置服务器任务：启动、定期刷新候选地址和“外网来过”的记录，收到停止指令时关闭。
pub(crate) async fn run(inner: Arc<Inner>, mut rx: mpsc::UnboundedReceiver<ServerCmd>) {
    let b = inner.settings().builtin_server;
    inner.update(|s| {
        s.builtin = ServerView {
            phase: ServerPhase::Starting,
            port: b.port,
            ..s.builtin.clone()
        }
    });
    let dir = server_dir(&inner.cfg.data_dir);
    let key = match load_or_create_access_key(&dir) {
        Ok(k) => k,
        Err(m) => return failed(&inner, &b, StartError::Other(m)),
    };
    let addrs = Arc::new(RwLock::new(
        tokio::task::spawn_blocking(scan_local_addrs)
            .await
            .unwrap_or_default(),
    ));
    let server = match start_server(&dir, &b, &key, addrs.clone()).await {
        Ok(s) => s,
        Err(e) => return failed(&inner, &b, e),
    };
    let ports = Ports::from_settings(&b);
    inner.progress(format!(
        "[服务器] 内置服务器已启动：端口 {}（中转 {}-{}）",
        ports.http,
        ports.relay.start(),
        ports.relay.end()
    ));
    let first = addrs.read().expect("锁中毒").clone();
    log_addrs(&first, &b);
    inner.update(|s| s.builtin = view(&b, ServerPhase::Running, &first));

    let mut iv = tokio::time::interval(REFRESH_INTERVAL);
    iv.tick().await;
    loop {
        let refresh = tokio::select! {
            _ = iv.tick() => true,
            c = rx.recv() => match c {
                Some(ServerCmd::Refresh) => true,
                other => {
                    stop(&inner, server, other).await;
                    return;
                }
            },
        };
        if refresh {
            let now_addrs = tokio::task::spawn_blocking(scan_local_addrs)
                .await
                .unwrap_or_default();
            let b = inner.settings().builtin_server;
            let changed = *addrs.read().expect("锁中毒") != now_addrs;
            if changed {
                log_addrs(&now_addrs, &b);
                *addrs.write().expect("锁中毒") = now_addrs.clone();
            }
            server.set_advertised(candidate_urls(&now_addrs, b.port, &b.public_address));
            note_outside(&inner, &server);
            let b = inner.settings().builtin_server;
            inner.update(|s| s.builtin = view(&b, ServerPhase::Running, &now_addrs));
        }
    }
}

async fn stop(inner: &Inner, server: vv_server::RunningServer, c: Option<ServerCmd>) {
    {
        {
            note_outside(inner, &server);
            server.shutdown().await;
            inner.update(|s| {
                s.builtin.phase = ServerPhase::Off;
                s.builtin.addresses.clear();
            });
            inner.progress("[服务器] 内置服务器已关闭");
            if let Some(ServerCmd::Stop(done)) = c {
                let _ = done.send(());
            }
        }
    }
}

/// 有外网的设备用过本服务器（HTTP 和打洞用的 UDP 都通）：记下时间（变化超过一小时才写设置文件）。
fn note_outside(inner: &Inner, server: &vv_server::RunningServer) {
    let seen = server.public_seen();
    let (Some(h), Some(u)) = (seen.http, seen.udp) else {
        return;
    };
    let secs = |t: std::time::SystemTime| {
        t.duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    };
    let at = secs(h).min(secs(u));
    let old = inner.settings().builtin_server.outside_confirmed_at;
    if at > old.saturating_add(3600) {
        if old == 0 {
            inner.progress("[服务器] 有不在这个网络里的设备成功连上来了：已确认在外面也能用");
        }
        if let Err(e) = inner.modify_settings(|s| s.builtin_server.outside_confirmed_at = at) {
            tracing::warn!("{e}");
        }
    }
}

/// 写日志：本机有几类地址（不写具体地址，导出日志时也不会泄露）。
fn log_addrs(a: &LocalAddrs, b: &BuiltinServerSettings) {
    tracing::info!(
        "[服务器] 本机地址：局域网 IPv4 {} 个，网卡上的公网 IPv4 {} 个，IPv6 {} 个；{}；在外面：{}",
        a.lan_v4.len(),
        a.public_v4.len(),
        a.v6.len(),
        if b.public_address.trim().is_empty() {
            "没有填对外地址"
        } else {
            "填了对外地址"
        },
        reach(
            a,
            &b.public_address,
            b.port,
            b.outside_confirmed_at,
            now_unix()
        )
        .sentence()
    );
}

fn failed(inner: &Inner, b: &BuiltinServerSettings, e: StartError) {
    let msg = e.message();
    tracing::warn!("[服务器] 内置服务器没能启动：{msg}");
    inner.progress(format!("[服务器] {msg}"));
    let busy = matches!(e, StartError::Busy(_));
    inner.update(|s| {
        s.builtin = ServerView {
            phase: ServerPhase::Failed(msg.clone()),
            port: b.port,
            port_busy: busy,
            ..Default::default()
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v6(s: &str, temporary: bool, deprecated: bool) -> V6Addr {
        V6Addr {
            addr: s.parse().unwrap(),
            temporary,
            deprecated,
        }
    }

    #[test]
    fn picks_useful_addresses() {
        let wifi = IfaceAddrs {
            is_default: true,
            has_gateway: true,
            v4: vec![
                "192.168.1.23".parse().unwrap(),
                "169.254.3.4".parse().unwrap(),
            ],
            v6: vec![
                v6("fe80::1", false, false),
                v6("2001:db8:1:2::aaaa", true, false),
                v6("2001:db8:1:2::23", false, false),
                v6("fd00::23", false, false),
            ],
        };
        let ethernet = IfaceAddrs {
            is_default: false,
            has_gateway: true,
            v4: vec!["10.20.0.8".parse().unwrap()],
            v6: vec![],
        };
        let a = pick_addrs(&[ethernet.clone(), wifi.clone()]);
        // 默认网卡的在前；链路本地、ULA、临时地址都不要。
        assert_eq!(
            a.lan_v4,
            vec![
                "192.168.1.23".parse::<Ipv4Addr>().unwrap(),
                "10.20.0.8".parse().unwrap()
            ]
        );
        assert_eq!(a.v6, vec!["2001:db8:1:2::23".parse::<Ipv6Addr>().unwrap()]);
        assert_eq!(a.v6_prefixes, vec![[0x2001, 0xdb8, 1, 2]]);
        assert!(a.public_v4.is_empty());
        // 只有临时地址（Windows 上常见）：取一个没过首选期的。
        let win = IfaceAddrs {
            is_default: true,
            has_gateway: true,
            v4: vec![],
            v6: vec![
                v6("2001:db8:1:2::1", true, true),
                v6("2001:db8:1:2::2", true, false),
            ],
        };
        assert_eq!(
            pick_addrs(&[win]).v6,
            vec!["2001:db8:1:2::2".parse::<Ipv6Addr>().unwrap()]
        );
        // 网卡上直接拿到的公网 IPv4（示例段）。
        let wan = IfaceAddrs {
            is_default: true,
            has_gateway: true,
            v4: vec!["203.0.113.23".parse().unwrap()],
            v6: vec![],
        };
        let d = pick_addrs(&[wan]);
        assert!(d.lan_v4.is_empty());
        assert_eq!(
            d.public_v4,
            vec!["203.0.113.23".parse::<Ipv4Addr>().unwrap()]
        );
        assert_eq!(reach(&d, "", 7843, 0, 1000), Reach::Maybe);
    }

    #[test]
    fn skips_virtual_adapters() {
        // 用户遇到的情形：笔记本连着手机热点，另有 VMware 和 WSL 的虚拟网卡（没有网关）。
        let hotspot = IfaceAddrs {
            is_default: true,
            has_gateway: true,
            v4: vec!["192.168.43.20".parse().unwrap()],
            v6: vec![v6("2001:db8:9:9::20", false, false)],
        };
        let vmware = IfaceAddrs {
            is_default: false,
            has_gateway: false,
            v4: vec!["192.168.150.1".parse().unwrap()],
            v6: vec![],
        };
        let wsl = IfaceAddrs {
            is_default: false,
            has_gateway: false,
            v4: vec!["172.24.16.1".parse().unwrap()],
            v6: vec![],
        };
        let a = pick_addrs(&[vmware.clone(), hotspot.clone(), wsl.clone()]);
        assert_eq!(a.lan_v4, vec!["192.168.43.20".parse::<Ipv4Addr>().unwrap()]);
        assert_eq!(
            a.v6,
            vec!["2001:db8:9:9::20".parse::<Ipv6Addr>().unwrap()],
            "IPv6 规则不变"
        );
        assert_eq!(
            candidate_urls(&a, 7843, ""),
            vec![
                "http://192.168.43.20:7843",
                "http://[2001:db8:9:9::20]:7843"
            ]
        );
        // 有网关但不是默认网卡（例如同时插着网线）的照样要。
        let lan2 = IfaceAddrs {
            is_default: false,
            has_gateway: true,
            v4: vec!["10.1.2.3".parse().unwrap()],
            v6: vec![],
        };
        assert_eq!(
            pick_addrs(&[wsl.clone(), lan2.clone(), hotspot.clone()]).lan_v4,
            vec![
                "192.168.43.20".parse::<Ipv4Addr>().unwrap(),
                "10.1.2.3".parse().unwrap()
            ]
        );
        // 一个有网关的都没有（读不出网关、没有默认网卡）：退回全部列出。
        let no_gw = |mut i: IfaceAddrs| {
            i.is_default = false;
            i.has_gateway = false;
            i
        };
        let all = pick_addrs(&[no_gw(hotspot), vmware, wsl]);
        assert_eq!(all.lan_v4.len(), 3, "{all:?}");
    }

    #[test]
    fn candidates_and_reach() {
        let mut a = LocalAddrs {
            lan_v4: vec!["192.168.1.23".parse().unwrap()],
            ..Default::default()
        };
        assert_eq!(
            candidate_urls(&a, 7843, ""),
            vec!["http://192.168.1.23:7843"]
        );
        assert_eq!(reach(&a, "", 7843, 0, 1000), Reach::LanOnly);
        // 手填的对外地址：没写端口时用服务器的端口。
        assert_eq!(
            candidate_urls(&a, 7850, "home.example.com"),
            vec!["http://192.168.1.23:7850", "http://home.example.com:7850"]
        );
        assert_eq!(reach(&a, "home.example.com", 7850, 0, 1000), Reach::Maybe);
        assert_eq!(reach(&a, "不是地址 ", 7850, 0, 1000), Reach::LanOnly);
        a.v6 = vec!["2001:db8:1:2::23".parse().unwrap()];
        assert_eq!(
            candidate_urls(&a, 7843, "203.0.113.9:9000"),
            vec![
                "http://192.168.1.23:7843",
                "http://203.0.113.9:9000",
                "http://[2001:db8:1:2::23]:7843"
            ]
        );
        assert_eq!(reach(&a, "", 7843, 0, 1000), Reach::Maybe);
        // 外网来过：已确认；太久以前的不算。
        let now = 10 * CONFIRM_VALID_SECS;
        assert_eq!(reach(&a, "", 7843, now - 100, now), Reach::Confirmed);
        assert_eq!(
            reach(&a, "", 7843, now - CONFIRM_VALID_SECS - 1, now),
            Reach::Maybe
        );
        assert_eq!(
            normalize_public_address("2001:db8::5", 7843).as_deref(),
            Some("http://[2001:db8::5]:7843")
        );
        // 说的话不出现技术词。
        for r in [Reach::LanOnly, Reach::Maybe, Reach::Confirmed] {
            for t in [r.sentence(), r.hint()] {
                assert!(
                    !t.contains("NAT") && !t.contains("IPv6") && !t.contains("端口 "),
                    "{t}"
                );
            }
        }
    }

    #[test]
    fn keys_are_created_once_and_private() {
        let dir = std::env::temp_dir().join(format!("vv-bs-{:x}", rand::random::<u64>()));
        let sd = server_dir(&dir);
        let k1 = load_or_create_access_key(&sd).unwrap();
        assert_eq!(k1.len(), 32);
        assert!(
            k1.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_eq!(load_or_create_access_key(&sd).unwrap(), k1);
        let s1 = load_or_create_secret(&sd).unwrap();
        assert_eq!(load_or_create_secret(&sd).unwrap(), s1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(m(&sd), 0o700);
            assert_eq!(m(&sd.join(ACCESS_KEY_FILE)), 0o600);
            assert_eq!(m(&sd.join(SECRET_FILE)), 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn busy_ports_are_reported_and_avoided() {
        // 占住一个端口，再让它当 HTTP 端口。都在系统临时端口范围（49152 起）以下挑，免得和并行的测试撞上。
        let (hold, start) = (0..50)
            .find_map(|_| {
                let start = 30_000 + (rand::random::<u16>() % 900) * 20;
                TcpListener::bind(("0.0.0.0", start + RELAY_PORT_COUNT))
                    .ok()
                    .map(|h| (h, start))
            })
            .unwrap();
        let port = hold.local_addr().unwrap().port();
        let p = Ports {
            http: port,
            relay: start..=start + RELAY_PORT_COUNT - 1,
        };
        assert_eq!(check_ports(&p), Err(PortBusy { port }));
        assert!(PortBusy { port }.message().contains("自动换一个"));
        // “找到一组空闲端口”和“再查一遍”之间，别的程序（包括并行的测试）可能正好占走其中一个，所以多试几次。
        let free = (0..5)
            .find_map(|_| find_free_ports(&p).filter(|f| check_ports(f).is_ok()))
            .expect("连续 5 次都没找到空闲端口");
        assert_ne!(free.http, port);
        assert!(!free.relay.contains(&free.http));
    }
}
