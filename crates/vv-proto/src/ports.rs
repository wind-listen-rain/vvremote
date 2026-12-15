//! Sunshine 端口白名单。
//!
//! Sunshine 以基准端口（默认 47989）为准推算其它端口。隧道**只**允许以下端口：
//!
//! | 协议 | 偏移 | 默认端口 | 用途 |
//! |---|---|---|---|
//! | TCP | −5  | 47984 | HTTPS（配对后的 serverinfo 等） |
//! | TCP | 0   | 47989 | HTTP |
//! | TCP | +21 | 48010 | RTSP |
//! | UDP | +9  | 47998 | 视频 |
//! | UDP | +10 | 47999 | 控制（ENet） |
//! | UDP | +11 | 48000 | 音频 |
//! | UDP | +12 | 48001 | 麦克风（基地版 Sunshine） |
//!
//! 47990（+1，网页管理界面）**绝不**允许经隧道访问：Sunshine 把回环地址来的连接当作可信，
//! 被控端代理必须自己校验端口。

/// TCP 端口相对基准端口的偏移。
pub const TCP_OFFSETS: [i32; 3] = [-5, 0, 21];
/// 视频（画面）UDP 端口的偏移。
pub const VIDEO_OFFSET: i32 = 9;
/// 控制（ENet）UDP 端口的偏移。
pub const CONTROL_OFFSET: i32 = 10;
/// 音频 UDP 端口的偏移。
pub const AUDIO_OFFSET: i32 = 11;
/// 麦克风 UDP 端口的偏移（基地版 Sunshine）。
pub const MIC_OFFSET: i32 = 12;
/// UDP 端口相对基准端口的偏移。
pub const UDP_OFFSETS: [i32; 4] = [VIDEO_OFFSET, CONTROL_OFFSET, AUDIO_OFFSET, MIC_OFFSET];
/// Sunshine 默认基准端口。
pub const DEFAULT_BASE_PORT: u16 = 47989;

/// 传输协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

/// 由基准端口 + 偏移算出实际端口；越界返回 `None`。
pub fn port_at(base: u16, offset: i32) -> Option<u16> {
    let p = base as i32 + offset;
    (1..=65535).contains(&p).then_some(p as u16)
}

/// 检查基准端口是否能让所有白名单端口都落在合法范围内。
pub fn base_port_valid(base: u16) -> bool {
    TCP_OFFSETS
        .iter()
        .chain(UDP_OFFSETS.iter())
        .all(|o| port_at(base, *o).is_some())
}

/// 给定基准端口下的全部 TCP 白名单端口。
pub fn tcp_ports(base: u16) -> Vec<u16> {
    TCP_OFFSETS
        .iter()
        .filter_map(|o| port_at(base, *o))
        .collect()
}

/// 给定基准端口下的全部 UDP 白名单端口。
pub fn udp_ports(base: u16) -> Vec<u16> {
    UDP_OFFSETS
        .iter()
        .filter_map(|o| port_at(base, *o))
        .collect()
}

/// 给定基准端口下的视频（画面）UDP 端口；越界返回 `None`。
pub fn video_port(base: u16) -> Option<u16> {
    port_at(base, VIDEO_OFFSET)
}

/// 端口是否在白名单内。
pub fn is_allowed(base: u16, proto: Proto, port: u16) -> bool {
    match proto {
        Proto::Tcp => tcp_ports(base).contains(&port),
        Proto::Udp => udp_ports(base).contains(&port),
    }
}

/// 把被控端的端口换算成主控端本地监听的端口（两边基准端口不同时用，例如测试）。
pub fn remap(port: u16, from_base: u16, to_base: u16) -> Option<u16> {
    port_at(to_base, port as i32 - from_base as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ports() {
        assert_eq!(tcp_ports(DEFAULT_BASE_PORT), vec![47984, 47989, 48010]);
        assert_eq!(
            udp_ports(DEFAULT_BASE_PORT),
            vec![47998, 47999, 48000, 48001]
        );
        assert!(!is_allowed(DEFAULT_BASE_PORT, Proto::Tcp, 47990));
        assert!(!is_allowed(DEFAULT_BASE_PORT, Proto::Udp, 47990));
        assert!(!is_allowed(DEFAULT_BASE_PORT, Proto::Udp, 47989));
        assert!(!is_allowed(DEFAULT_BASE_PORT, Proto::Tcp, 47998));
        assert!(is_allowed(DEFAULT_BASE_PORT, Proto::Udp, 48001));
        assert!(!base_port_valid(65530));
        assert!(!base_port_valid(3));
        assert_eq!(remap(47998, 47989, 30000), Some(30009));
        assert_eq!(video_port(DEFAULT_BASE_PORT), Some(47998));
    }
}
