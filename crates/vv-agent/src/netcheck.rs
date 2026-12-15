//! 本机网络情况诊断：NAT 的映射方式（决定两台都在 NAT 后面的电脑能否打洞）和有没有全球 IPv6。
//!
//! 判断方法：从 iroh 端点的**同一个本地 UDP 端口**，分别访问会合服务器上的两个地址反射端点
//! （同一个 IP、两个端口），比较服务器看到的外部地址：
//! - 第一次看到的 IP 就是本机网卡上的地址：没有 NAT（公网地址），对方能直接发过来；
//! - 两次相同：端点无关映射（锥形 NAT），对方往这个地址发包就能进来（双方同时发时），打洞多半能成；
//! - 两次不同：端点相关映射（对称型 NAT），对方从服务器知道的地址是“访问服务器时”的映射，
//!   访问对方时 NAT 会换一个端口，对方猜不到，和另一台也在 NAT 后面的电脑基本打不通；
//! - 服务器是旧版本（没有第二个反射端点）或反射失败：无法判断。
//!
//! IPv6 一般没有地址转换，只要两端同时往对方发包就能穿过各自的状态防火墙，所以单独列出来。
//! 本机全球 IPv6 地址直接取自 iroh 的候选地址（网卡上的 2000::/3 地址；链路本地地址不报，
//! 已弃用的临时地址 iroh 已经去掉），不需要服务器有 IPv6。
//!
//! 这里的结论只用于日志和界面提示，连接逻辑不依赖它（打洞照样尝试，失败了照样走中转）。
//!
//! 服务器就在本机（地址是回环地址，例如“把这台电脑当服务器”）时，服务器看到的是本机回环地址，
//! 说明不了本机在外面的样子，所以不做判断，一律报“无法判断”（见 [`NetworkReport::self_hosted`]）。

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use iroh::{Endpoint, EndpointAddr, TransportAddr};
use vv_proto::session::nat_kind;

use crate::error::Error;
use crate::net::RelayAddrs;

/// NAT 的映射方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatMapping {
    /// 没有地址转换：服务器看到的就是本机网卡上的地址。
    None,
    /// 端点无关映射（锥形 NAT）：同一个本地端口访问不同目的地，外部地址不变。
    EndpointIndependent,
    /// 端点相关映射（对称型 NAT）：外部端口随目的地变化。
    EndpointDependent,
    /// 无法判断（原因见 [`NetworkReport::note`]）。
    Unknown,
}

impl NatMapping {
    /// 中文名称。
    pub fn label(&self) -> &'static str {
        match self {
            Self::None => "没有 NAT（公网地址）",
            Self::EndpointIndependent => "锥形 NAT（端点无关映射）",
            Self::EndpointDependent => "对称型 NAT（端点相关映射）",
            Self::Unknown => "NAT 类型无法判断",
        }
    }

    pub(crate) fn wire(&self) -> &'static str {
        match self {
            Self::None => nat_kind::NONE,
            Self::EndpointIndependent => nat_kind::INDEPENDENT,
            Self::EndpointDependent => nat_kind::DEPENDENT,
            Self::Unknown => nat_kind::UNKNOWN,
        }
    }

    pub(crate) fn from_wire(s: &str) -> Self {
        match s {
            nat_kind::NONE => Self::None,
            nat_kind::INDEPENDENT => Self::EndpointIndependent,
            nat_kind::DEPENDENT => Self::EndpointDependent,
            _ => Self::Unknown,
        }
    }
}

/// 直连的前景。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectOutlook {
    /// 很可能直连。
    Good,
    /// 有机会直连，也可能走中转。
    Fair,
    /// 不容易直连，多半走中转。
    Poor,
    /// 不确定。
    Unknown,
}

impl DirectOutlook {
    /// 中文名称。
    pub fn label(&self) -> &'static str {
        match self {
            Self::Good => "容易直连",
            Self::Fair => "可能直连",
            Self::Poor => "不容易直连",
            Self::Unknown => "不确定能否直连",
        }
    }
}

/// 本机网络情况。
#[derive(Debug, Clone, PartialEq)]
pub struct NetworkReport {
    /// NAT 映射方式。
    pub nat: NatMapping,
    /// 主反射端点看到的本机外部地址（IPv4，打洞用的就是它）。
    pub public_addr: Option<SocketAddr>,
    /// 从同一个本地端口访问第二个反射端点时，服务器看到的外部地址（服务器支持时才有）。
    pub public_addr_alt: Option<SocketAddr>,
    /// 访问服务器时本机用的网卡地址（由系统路由决定，没有真的发包）。
    pub local_ip: Option<IpAddr>,
    /// 本机网卡上的全球 IPv6 地址。
    pub ipv6: Vec<Ipv6Addr>,
    /// 补充说明（例如无法判断 NAT 类型的原因）。
    pub note: Option<String>,
    /// 服务器就在本机（回环地址），没法判断：`nat` 为“无法判断”，没有外部地址。
    pub self_hosted: bool,
}

/// 本机自己当服务器时 NAT 类型那一项的说明。
pub const SELF_HOSTED_NOTE: &str = "本机自己当服务器，没法通过它看到本机在外面的地址";

/// 测试用：服务器在回环地址上时也照常判断（测试里的服务器都在本机）。
static LOOPBACK_CHECK: AtomicBool = AtomicBool::new(false);

/// 测试用：让服务器在回环地址上时也照常做网络诊断（默认不做，报“本机自己当服务器”）。
#[doc(hidden)]
pub fn allow_loopback_netcheck(on: bool) {
    LOOPBACK_CHECK.store(on, Ordering::Relaxed);
}

/// 反射端点是不是在本机（本机自己当服务器）。
pub(crate) fn is_self_hosted(server: Option<SocketAddr>) -> bool {
    server.is_some_and(|s| s.ip().to_canonical().is_loopback())
        && !LOOPBACK_CHECK.load(Ordering::Relaxed)
}

/// 本机自己当服务器时的报告：不判断 NAT 类型，只列出本机的全球 IPv6。
pub(crate) fn self_hosted_report(ipv6: Vec<Ipv6Addr>) -> NetworkReport {
    NetworkReport {
        nat: NatMapping::Unknown,
        public_addr: None,
        public_addr_alt: None,
        local_ip: None,
        ipv6,
        note: Some(SELF_HOSTED_NOTE.into()),
        self_hosted: true,
    }
}

impl NetworkReport {
    /// 本机是否有全球 IPv6 地址（只说明网卡上有，没有验证能否经 IPv6 上网）。
    pub fn has_ipv6(&self) -> bool {
        !self.ipv6.is_empty()
    }

    /// 只看本机时，直连的前景（对方的情况未知）。
    pub fn outlook(&self) -> DirectOutlook {
        match self.nat {
            NatMapping::None => DirectOutlook::Good,
            NatMapping::EndpointIndependent => DirectOutlook::Fair,
            NatMapping::EndpointDependent if self.has_ipv6() => DirectOutlook::Fair,
            NatMapping::EndpointDependent => DirectOutlook::Poor,
            NatMapping::Unknown => DirectOutlook::Unknown,
        }
    }

    /// 给用户看的一句话。
    pub fn summary(&self) -> String {
        let v6 = if self.has_ipv6() {
            "；本机有 IPv6，对方也有 IPv6 时可以经 IPv6 直连"
        } else {
            ""
        };
        if self.self_hosted {
            return format!("本机自己当服务器，看不出本机网络是否利于直连{v6}");
        }
        match self.nat {
            NatMapping::None => format!("本机有公网地址，容易直连{v6}"),
            NatMapping::EndpointIndependent => {
                format!("本机网络一般能直连（对方网络太差时会走中转）{v6}")
            }
            NatMapping::EndpointDependent => {
                format!("这个网络不容易直连（对称型 NAT），对方也在 NAT 后面时会走中转{v6}")
            }
            NatMapping::Unknown => format!("还不知道本机网络是否利于直连{v6}"),
        }
    }

    /// 日志用的详细说明。
    pub fn details(&self) -> String {
        if self.self_hosted {
            let v6 = if self.ipv6.is_empty() {
                "没有全球 IPv6 地址".to_string()
            } else {
                let list: Vec<String> = self.ipv6.iter().map(|a| a.to_string()).collect();
                format!("全球 IPv6：{}", list.join("、"))
            };
            return format!("NAT 类型无法判断（{SELF_HOSTED_NOTE}），{v6}");
        }
        let mut s = self.nat.label().to_string();
        match (self.public_addr, self.public_addr_alt) {
            (Some(a), Some(b)) => s += &format!("（服务器两个端口看到的外部地址：{a} / {b}）"),
            (Some(a), None) => s += &format!("（外部地址 {a}）"),
            _ => {}
        }
        s += &format!(
            "，本机出口网卡地址 {}",
            self.local_ip.map_or("未知".into(), |i| i.to_string())
        );
        if self.ipv6.is_empty() {
            s += "，没有全球 IPv6 地址";
        } else {
            let list: Vec<String> = self.ipv6.iter().map(|a| a.to_string()).collect();
            s += &format!("，全球 IPv6：{}", list.join("、"));
        }
        if let Some(n) = &self.note {
            s += &format!("（{n}）");
        }
        s
    }
}

/// 对方通过控制通道告诉本端的网络情况。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerNetwork {
    pub nat: NatMapping,
    /// 对方网卡上是否有全球 IPv6 地址。
    pub ipv6: bool,
}

/// 两端合起来，直连的前景和一句说明。
pub fn pair_outlook(local: &NetworkReport, peer: &PeerNetwork) -> (DirectOutlook, String) {
    use NatMapping as N;
    if local.has_ipv6() && peer.ipv6 {
        return (
            DirectOutlook::Good,
            "双方都有 IPv6，很可能经 IPv6 直连".into(),
        );
    }
    let v6_hint = match (local.has_ipv6(), peer.ipv6) {
        (true, false) => "（本机有 IPv6，但对方没有）",
        (false, true) => "（对方有 IPv6，但本机没有）",
        _ => "",
    };
    let (o, s) = match (local.nat, peer.nat) {
        (N::None, _) | (_, N::None) => (DirectOutlook::Good, "有一方是公网地址，容易直连"),
        (N::EndpointIndependent, N::EndpointIndependent) => {
            (DirectOutlook::Good, "双方都是锥形 NAT，通常能打通直连")
        }
        (N::EndpointDependent, N::EndpointDependent) => (
            DirectOutlook::Poor,
            "双方都是对称型 NAT，基本打不通，会走中转",
        ),
        (N::EndpointDependent, N::EndpointIndependent) => (
            DirectOutlook::Fair,
            "本机是对称型 NAT，对方是锥形 NAT，可能打不通，打不通会走中转",
        ),
        (N::EndpointIndependent, N::EndpointDependent) => (
            DirectOutlook::Fair,
            "对方是对称型 NAT，本机是锥形 NAT，可能打不通，打不通会走中转",
        ),
        _ => (DirectOutlook::Unknown, "有一方的 NAT 类型无法判断"),
    };
    (o, format!("{s}{v6_hint}"))
}

/// 由反射结果判断映射方式。`local_ip` 是访问服务器时本机用的网卡地址。
pub(crate) fn classify(
    main: Option<SocketAddr>,
    alt: Option<SocketAddr>,
    local_ip: Option<IpAddr>,
) -> NatMapping {
    let Some(main) = main else {
        return NatMapping::Unknown;
    };
    if local_ip.is_some_and(|l| l.to_canonical() == main.ip().to_canonical()) {
        return NatMapping::None;
    }
    match alt {
        None => NatMapping::Unknown,
        Some(alt) if alt == main => NatMapping::EndpointIndependent,
        Some(_) => NatMapping::EndpointDependent,
    }
}

/// 是否全球单播 IPv6（2000::/3），不含 IPv4 映射地址。
pub(crate) fn is_global_v6(ip: &Ipv6Addr) -> bool {
    ip.segments()[0] & 0xe000 == 0x2000
}

/// 从端点的候选地址里挑出全球 IPv6 地址（去重、排序）。
pub(crate) fn global_ipv6(addrs: impl IntoIterator<Item = SocketAddr>) -> Vec<Ipv6Addr> {
    let mut v: Vec<Ipv6Addr> = addrs
        .into_iter()
        .filter_map(|a| match a.ip() {
            IpAddr::V6(ip) if is_global_v6(&ip) => Some(ip),
            _ => None,
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

/// 访问 `server` 时系统会用哪个本机地址（UDP connect 只查路由，不发包）。
pub(crate) fn route_local_ip(server: SocketAddr) -> Option<IpAddr> {
    let bind: SocketAddr = if server.is_ipv4() {
        "0.0.0.0:0".parse().ok()?
    } else {
        "[::]:0".parse().ok()?
    };
    let s = std::net::UdpSocket::bind(bind).ok()?;
    s.connect(server).ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

/// 一个地址的类别（日志用）。
fn addr_kind(a: &SocketAddr, relays: &RelayAddrs) -> &'static str {
    if relays.contains(a) {
        return "中转";
    }
    match a.ip().to_canonical() {
        IpAddr::V4(v4) if v4.is_loopback() => "回环",
        IpAddr::V4(v4) if v4.is_private() || v4.is_link_local() => "局域网",
        // 100.64.0.0/10：运营商级 NAT 的内部地址。
        IpAddr::V4(v4) if v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64 => "运营商内网",
        IpAddr::V4(_) => "公网",
        IpAddr::V6(v6) if v6.is_loopback() => "回环",
        IpAddr::V6(v6) if is_global_v6(&v6) => "IPv6",
        IpAddr::V6(_) => "IPv6（非全球）",
    }
}

/// 把一组候选地址写成“类别 地址”的列表（日志用），例如“局域网 192.168.1.5:5000、公网 1.2.3.4:5000”。
pub(crate) fn describe_candidates(addr: &EndpointAddr, relays: &RelayAddrs) -> String {
    let parts: Vec<String> = addr
        .addrs
        .iter()
        .map(|a| match a {
            TransportAddr::Ip(ip) => format!("{} {ip}", addr_kind(ip, relays)),
            TransportAddr::Relay(u) => format!("iroh中继 {u}"),
            other => format!("{other:?}"),
        })
        .collect();
    if parts.is_empty() {
        "（没有）".into()
    } else {
        parts.join("、")
    }
}

/// 访问一次地址反射端点，返回它看到的本机外部地址（用完就关闭连接）。
pub(crate) async fn reflect_once(
    ep: &Endpoint,
    server: &EndpointAddr,
) -> Result<SocketAddr, Error> {
    let net = |e: &dyn std::fmt::Display| Error::Network(format!("第二反射端点：{e}"));
    let fut = async {
        let conn = ep
            .connect(server.clone(), vv_proto::ALPN_REFLECT)
            .await
            .map_err(|e| net(&e))?;
        let r = async {
            let (mut send, mut recv) = conn.open_bi().await.map_err(|e| net(&e))?;
            send.write_all(&[1]).await.map_err(|e| net(&e))?;
            send.finish().map_err(|e| net(&e))?;
            let text = recv.read_to_end(128).await.map_err(|e| net(&e))?;
            let text = String::from_utf8_lossy(&text).to_string();
            text.parse::<SocketAddr>()
                .map_err(|_| Error::Protocol(format!("服务器返回的地址格式不对：{text}")))
        }
        .await;
        conn.close(0u32.into(), b"done");
        r
    };
    tokio::time::timeout(Duration::from_secs(5), fut)
        .await
        .map_err(|_| Error::Network("第二反射端点超时".into()))?
}

/// 由各项结果拼出报告。
pub(crate) fn build_report(
    main: Result<SocketAddr, String>,
    alt: Option<Result<SocketAddr, String>>,
    local_ip: Option<IpAddr>,
    ipv6: Vec<Ipv6Addr>,
) -> NetworkReport {
    let public_addr = main.as_ref().ok().copied();
    let public_addr_alt = alt.as_ref().and_then(|r| r.as_ref().ok().copied());
    let nat = classify(public_addr, public_addr_alt, local_ip);
    let note = match (&main, &alt, nat) {
        (Err(e), _, _) => Some(format!("地址反射失败：{e}")),
        (_, _, NatMapping::None) => None,
        (Ok(_), None, _) => {
            Some("会合服务器版本较旧或没有开启第二反射端点，无法判断 NAT 类型".into())
        }
        (Ok(_), Some(Err(e)), _) => Some(format!("访问第二反射端点失败：{e}")),
        _ => None,
    };
    NetworkReport {
        nat,
        public_addr,
        public_addr_alt,
        local_ip,
        ipv6,
        note,
        self_hosted: false,
    }
}

/// 完整地查一次：`main` 是刚做完的主反射结果（没开反射时为 `Err`），`alt` 是第二反射端点（服务器支持时）。
pub(crate) async fn check(
    ep: &Endpoint,
    main: Result<SocketAddr, String>,
    alt: Option<&EndpointAddr>,
    server: Option<SocketAddr>,
) -> NetworkReport {
    if is_self_hosted(server) {
        return self_hosted_report(global_ipv6(ep.addr().ip_addrs().copied()));
    }
    let alt_r = match (&main, alt) {
        (Ok(_), Some(a)) => Some(reflect_once(ep, a).await.map_err(|e| e.to_string())),
        _ => None,
    };
    let local_ip = server.and_then(route_local_ip);
    let ipv6 = global_ipv6(ep.addr().ip_addrs().copied());
    build_report(main, alt_r, local_ip, ipv6)
}

/// 单独判断一次本机网络情况（“测试连接”、命令行 `vv netcheck` 用）。
///
/// 临时建一个 iroh 端点，经会合服务器的地址反射（服务器支持时再访问第二个反射端点）判断，用完关闭。
/// 只用到不需要访问密钥的 `/v1/info` 和地址反射，所以不需要密钥。服务器不可达时返回错误；
/// 服务器没开反射、版本较旧时返回的报告里 NAT 类型为“无法判断”，并在 `note` 里说明原因。
pub async fn check_network(server: &str) -> Result<NetworkReport, Error> {
    check_network_any(&[server.to_string()]).await
}

/// 同 [`check_network`]，从一组候选地址里选一个通的（见 [`crate::rendezvous::pick_server`]）。
pub async fn check_network_any(candidates: &[String]) -> Result<NetworkReport, Error> {
    let picked = crate::rendezvous::pick_server(candidates, None).await?;
    let (client, info) = (picked.client, picked.info);
    let ep = Endpoint::builder(iroh::endpoint::presets::Minimal)
        .relay_mode(iroh::RelayMode::Disabled)
        .bind()
        .await
        .map_err(|e| Error::Network(format!("创建 iroh 端点失败：{e}")))?;
    let r = async {
        let mut reflector = crate::rendezvous::Reflector::new(&client, &info);
        let main = match &mut reflector {
            Some(r) => r.refresh(&ep).await.map_err(|e| e.to_string()),
            None => Err("会合服务器没有开启地址反射".to_string()),
        };
        let _ = crate::rendezvous::wait_for_addrs(&ep, Duration::from_secs(3)).await;
        let alt = reflector.as_ref().and_then(|r| r.alt().cloned());
        let server = reflector.as_ref().map(|r| r.server_sock());
        check(&ep, main, alt.as_ref(), server).await
    }
    .await;
    ep.close().await;
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn classify_mapping() {
        let local: IpAddr = "192.168.1.5".parse().unwrap();
        // 反射看到的 IP 就是网卡地址：没有 NAT（不需要第二反射端点）。
        assert_eq!(
            classify(Some(sa("192.168.1.5:5000")), None, Some(local)),
            NatMapping::None
        );
        // 两个端口看到的一样：锥形。
        assert_eq!(
            classify(
                Some(sa("1.2.3.4:5000")),
                Some(sa("1.2.3.4:5000")),
                Some(local)
            ),
            NatMapping::EndpointIndependent
        );
        // 端口不同、或 IP 不同（地址池随机分配）：对称型。
        assert_eq!(
            classify(
                Some(sa("1.2.3.4:5000")),
                Some(sa("1.2.3.4:5001")),
                Some(local)
            ),
            NatMapping::EndpointDependent
        );
        assert_eq!(
            classify(
                Some(sa("1.2.3.4:5000")),
                Some(sa("1.2.3.5:5000")),
                Some(local)
            ),
            NatMapping::EndpointDependent
        );
        // 旧服务器（没有第二反射端点）、反射失败：无法判断。
        assert_eq!(
            classify(Some(sa("1.2.3.4:5000")), None, Some(local)),
            NatMapping::Unknown
        );
        assert_eq!(classify(None, None, Some(local)), NatMapping::Unknown);
    }

    #[test]
    fn ipv6_selection() {
        let v = global_ipv6([
            sa("[2408:8000::1]:1"),
            sa("[2408:8000::1]:2"),
            sa("[fe80::1]:1"),
            sa("[fd00::1]:1"),
            sa("[::1]:1"),
            sa("[::ffff:1.2.3.4]:1"),
            sa("1.2.3.4:1"),
            sa("[240e::5]:1"),
        ]);
        let want: Vec<Ipv6Addr> = vec!["2408:8000::1".parse().unwrap(), "240e::5".parse().unwrap()];
        assert_eq!(v, want);
    }

    #[test]
    fn report_notes_and_outlook() {
        let local: Option<IpAddr> = Some("172.20.10.10".parse().unwrap());
        // 旧服务器：无法判断，并说明原因。
        let r = build_report(Ok(sa("203.0.113.87:40000")), None, local, vec![]);
        assert_eq!(r.nat, NatMapping::Unknown);
        assert!(r.note.as_deref().unwrap().contains("版本较旧"), "{r:?}");
        assert_eq!(r.outlook(), DirectOutlook::Unknown);
        // 对称型、没有 IPv6：不容易直连。
        let r = build_report(
            Ok(sa("203.0.113.87:40000")),
            Some(Ok(sa("203.0.113.87:40002"))),
            local,
            vec![],
        );
        assert_eq!(r.nat, NatMapping::EndpointDependent);
        assert_eq!(r.outlook(), DirectOutlook::Poor);
        assert!(r.summary().contains("不容易直连"), "{}", r.summary());
        assert!(
            r.details().contains("203.0.113.87:40002"),
            "{}",
            r.details()
        );
        // 有 IPv6 时前景好一些。
        let r6 = NetworkReport {
            ipv6: vec!["2408::1".parse().unwrap()],
            ..r.clone()
        };
        assert_eq!(r6.outlook(), DirectOutlook::Fair);
        assert!(r6.summary().contains("IPv6"));
        // 第二反射端点失败：说明原因。
        let r = build_report(Ok(sa("1.2.3.4:1")), Some(Err("超时".into())), local, vec![]);
        assert!(r.note.as_deref().unwrap().contains("超时"));
        // 主反射失败。
        let r = build_report(Err("超时".into()), None, local, vec![]);
        assert_eq!(r.nat, NatMapping::Unknown);
        assert!(r.note.as_deref().unwrap().contains("地址反射失败"));
    }

    #[test]
    fn pair_outlooks() {
        let mk = |nat, v6: bool| NetworkReport {
            nat,
            public_addr: None,
            public_addr_alt: None,
            local_ip: None,
            ipv6: if v6 {
                vec!["2408::1".parse().unwrap()]
            } else {
                vec![]
            },
            note: None,
            self_hosted: false,
        };
        use NatMapping::{EndpointDependent, EndpointIndependent, Unknown};
        let p = |nat, ipv6| PeerNetwork { nat, ipv6 };
        assert_eq!(
            pair_outlook(&mk(EndpointDependent, true), &p(EndpointDependent, true)).0,
            DirectOutlook::Good
        );
        let (o, s) = pair_outlook(&mk(EndpointDependent, false), &p(EndpointDependent, true));
        assert_eq!(o, DirectOutlook::Poor);
        assert!(s.contains("本机没有"), "{s}");
        assert_eq!(
            pair_outlook(
                &mk(EndpointIndependent, false),
                &p(EndpointIndependent, false)
            )
            .0,
            DirectOutlook::Good
        );
        assert_eq!(
            pair_outlook(
                &mk(EndpointDependent, false),
                &p(EndpointIndependent, false)
            )
            .0,
            DirectOutlook::Fair
        );
        assert_eq!(
            pair_outlook(&mk(NatMapping::None, false), &p(EndpointDependent, false)).0,
            DirectOutlook::Good
        );
        assert_eq!(
            pair_outlook(&mk(Unknown, false), &p(EndpointDependent, false)).0,
            DirectOutlook::Unknown
        );
        for k in [
            NatMapping::None,
            EndpointIndependent,
            EndpointDependent,
            Unknown,
        ] {
            assert_eq!(NatMapping::from_wire(k.wire()), k);
        }
        assert_eq!(NatMapping::from_wire("将来的新值"), Unknown);
    }

    #[test]
    fn self_hosted_says_unknown() {
        // 服务器在回环地址上：不判断（测试里没有打开“照常判断”的开关）。
        assert!(is_self_hosted(Some(sa("127.0.0.1:7843"))));
        assert!(is_self_hosted(Some(sa("[::1]:7843"))));
        assert!(is_self_hosted(Some(sa("[::ffff:127.0.0.1]:7843"))));
        assert!(!is_self_hosted(Some(sa("192.168.1.5:7843"))));
        assert!(!is_self_hosted(None));
        let r = self_hosted_report(vec![]);
        assert_eq!(r.nat, NatMapping::Unknown);
        assert_eq!(r.outlook(), DirectOutlook::Unknown);
        assert!(r.public_addr.is_none());
        let (s, d) = (r.summary(), r.details());
        assert!(s.contains("本机自己当服务器"), "{s}");
        assert!(
            d.contains("无法判断") && d.contains(SELF_HOSTED_NOTE),
            "{d}"
        );
        for bad in ["公网", "没有 NAT", "对称", "锥形", "外部地址 "] {
            assert!(!s.contains(bad) && !d.contains(bad), "{s} / {d}");
        }
        let r6 = self_hosted_report(vec!["2001:db8::1".parse().unwrap()]);
        assert!(r6.details().contains("2001:db8::1"));
    }

    #[test]
    fn candidate_description() {
        let relays = RelayAddrs::default();
        relays.insert(sa("203.0.113.8:7908"));
        let id = iroh::SecretKey::from_bytes(&[1u8; 32]).public();
        let a = EndpointAddr::from_parts(
            id,
            [
                TransportAddr::Ip(sa("172.20.10.10:5000")),
                TransportAddr::Ip(sa("203.0.113.87:40000")),
                TransportAddr::Ip(sa("100.70.1.2:5000")),
                TransportAddr::Ip(sa("[2408:8000::1]:5001")),
                TransportAddr::Ip(sa("203.0.113.8:7908")),
            ],
        );
        let s = describe_candidates(&a, &relays);
        for want in [
            "局域网 172.20.10.10:5000",
            "公网 203.0.113.87:40000",
            "运营商内网 100.70.1.2:5000",
            "IPv6 [2408:8000::1]:5001",
            "中转 203.0.113.8:7908",
        ] {
            assert!(s.contains(want), "{s} 里没有 {want}");
        }
    }
}
