//! 会合服务器（vv-server）的 HTTP + JSON 接口。
//!
//! | 方法 | 路径 | 请求 | 响应 |
//! |---|---|---|---|
//! | GET  | `/v1/info` | – | [`InfoResponse`] |
//! | POST | `/v1/host/register` | [`RegisterRequest`] | [`RegisterResponse`] |
//! | POST | `/v1/host/poll` | [`PollRequest`] | [`PollResponse`]（长轮询） |
//! | POST | `/v1/lookup` | [`LookupRequest`] | [`LookupResponse`] |
//!
//! 出错时返回非 2xx 状态码和 [`ErrorResponse`]。
//!
//! 服务器设置了访问密钥时，除 `/v1/info` 外的接口都要求请求带 MAC，见 [`crate::auth`]。

use iroh_base::{EndpointAddr, EndpointId};
use serde::{Deserialize, Serialize};

/// 服务器基本信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InfoResponse {
    /// 服务器版本。
    pub version: String,
    /// 地址反射用的 iroh 端点 ID；服务器未开启反射时为 `None`。
    pub reflect_id: Option<EndpointId>,
    /// 地址反射端点监听的 UDP 端口（与 HTTP 使用同一个主机名/IP）。
    pub reflect_port: Option<u16>,
    /// 服务器是否开启了 UDP 端口对中转。
    #[serde(default)]
    pub relay: bool,
    /// 第二个地址反射端点的 iroh 端点 ID（与 `reflect_id` 不同）。代理从**同一个本地 UDP 端口**
    /// 分别访问两个反射端点，比较服务器看到的外部地址，就能判断本机 NAT 的映射方式：
    /// 相同是“端点无关映射”（锥形，容易打洞），不同是“端点相关映射”（对称型，基本打不通）。
    /// 旧版服务器没有这个字段（反序列化为 `None`），新代理据此把判断降级为“无法判断”。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reflect_alt_id: Option<EndpointId>,
    /// 第二个地址反射端点的 UDP 端口（与 HTTP 使用同一个主机名/IP）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reflect_alt_port: Option<u16>,
    /// 服务器自己知道的候选地址（`http://主机:端口`，按优先顺序），只有桌面程序里的“内置服务器”才填。
    /// 客户端连上后用它刷新本地保存的候选地址（家里宽带的地址过几天会变，设备回家连上一次就更新了）。
    /// 旧版服务器没有这个字段（读出来是空的）；旧版客户端不认识它，读的时候会忽略。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
}

/// 被控端注册。首次注册不带 `code`/`token`；带上原来的 `code` + `token` 重新注册可保留设备码。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub addr: EndpointAddr,
    /// 被控端 Sunshine 的基准端口（默认 47989）。
    pub base_port: u16,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterResponse {
    /// 9 位设备码（纯数字）。
    pub code: String,
    /// 私有令牌，只有被控端自己知道，用于刷新和保留设备码。
    pub token: String,
    /// 多少秒不刷新就过期。
    pub ttl_secs: u64,
}

/// 被控端长轮询：同时起到刷新（保活）、更新地址、领取打洞请求三个作用。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollRequest {
    pub code: String,
    pub token: String,
    pub addr: EndpointAddr,
    pub base_port: u16,
    /// 最长等待秒数（服务器会再限制上限）。
    pub wait_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollResponse {
    /// 需要被控端主动“反向拨号”的主控端（用于打洞）。
    pub punches: Vec<Punch>,
}

/// 一个打洞请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Punch {
    /// 主控端的地址。
    pub addr: EndpointAddr,
    /// 服务器为这次会话分配的中转端口（被控端一侧，记作 Y）。被控端把它与自己解析到的
    /// 服务器 IP 组合，作为主控端的一个候选地址。服务器没开中转或主控端没要时为 `None`。
    #[serde(default)]
    pub relay_port: Option<u16>,
}

/// 主控端按设备码查询。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LookupRequest {
    pub code: String,
    /// 主控端自己的地址；服务器会转交给被控端，让被控端反向拨号以打洞。
    #[serde(default)]
    pub controller_addr: Option<EndpointAddr>,
    /// 是否请求分配 UDP 中转（只在同时带了 `controller_addr`、且打洞请求被转交时才会分配）。
    #[serde(default)]
    pub relay: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LookupResponse {
    pub addr: EndpointAddr,
    pub base_port: u16,
    /// 分配到的中转端口（主控端一侧，记作 X）。主控端把它与自己解析到的服务器 IP 组合，
    /// 作为被控端的一个候选地址。
    #[serde(default)]
    pub relay_port: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
}

/// 查询失败（设备码不存在 / 设备离线）时统一返回的提示，两种情况故意不作区分。
pub const LOOKUP_NOT_FOUND_MSG: &str = "设备码无效或设备不在线";
/// 失败次数过多被限流时的提示。
pub const LOOKUP_RATE_LIMITED_MSG: &str = "查询失败次数过多，请稍后再试";

#[cfg(test)]
mod tests {
    use super::*;

    /// 新旧版本互通：旧服务器的 `/v1/info` 没有第二个反射端点的字段，新代理读出来是 `None`；
    /// 新服务器多出的字段，旧代理的定义（没有这两个字段）读的时候会忽略。
    #[test]
    fn info_alt_reflect_is_optional() {
        let old = r#"{"version":"0.0.1","reflect_id":null,"reflect_port":7843,"relay":true}"#;
        let r: InfoResponse = serde_json::from_str(old).unwrap();
        assert!(r.reflect_alt_id.is_none() && r.reflect_alt_port.is_none());
        let id = iroh_base::SecretKey::from_bytes(&[3u8; 32]).public();
        let new = InfoResponse {
            version: "0.1.0".into(),
            reflect_id: Some(id),
            reflect_port: Some(7843),
            relay: true,
            reflect_alt_id: Some(id),
            reflect_alt_port: Some(7999),
            addresses: Vec::new(),
        };
        let text = serde_json::to_string(&new).unwrap();
        #[derive(Deserialize)]
        struct OldInfo {
            version: String,
            reflect_port: Option<u16>,
            #[serde(default)]
            relay: bool,
        }
        let o: OldInfo = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (o.version.as_str(), o.reflect_port, o.relay),
            ("0.1.0", Some(7843), true)
        );
        let back: InfoResponse = serde_json::from_str(&text).unwrap();
        assert_eq!(back.reflect_alt_port, Some(7999));
        assert_eq!(back.reflect_alt_id, Some(id));
        // 没有候选地址时不写这个字段（与旧版服务器的回答一模一样）。
        assert!(!text.contains("addresses"), "{text}");
        assert!(back.addresses.is_empty());
    }

    /// 新字段 `addresses`：旧服务器没有时为空；新服务器有时，旧客户端（不认识这个字段）照常读。
    #[test]
    fn info_addresses_are_optional() {
        let old = r#"{"version":"0.2.0","reflect_id":null,"reflect_port":7843,"relay":true,"reflect_alt_port":7919}"#;
        let r: InfoResponse = serde_json::from_str(old).unwrap();
        assert!(r.addresses.is_empty());
        let new = InfoResponse {
            version: "0.3.0".into(),
            reflect_id: None,
            reflect_port: Some(7843),
            relay: true,
            reflect_alt_id: None,
            reflect_alt_port: None,
            addresses: vec![
                "http://192.168.1.23:7843".into(),
                "http://[2001:db8::23]:7843".into(),
            ],
        };
        let text = serde_json::to_string(&new).unwrap();
        assert!(
            text.contains(r#""addresses":["http://192.168.1.23:7843","#),
            "{text}"
        );
        // 0.2.0 及以前的客户端对 InfoResponse 的定义（没有 addresses）。
        #[derive(Deserialize)]
        struct V020Info {
            version: String,
            reflect_port: Option<u16>,
            #[serde(default)]
            relay: bool,
            #[serde(default)]
            reflect_alt_port: Option<u16>,
        }
        let o: V020Info = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (
                o.version.as_str(),
                o.reflect_port,
                o.relay,
                o.reflect_alt_port
            ),
            ("0.3.0", Some(7843), true, None)
        );
        let back: InfoResponse = serde_json::from_str(&text).unwrap();
        assert_eq!(back.addresses, new.addresses);
    }
}
