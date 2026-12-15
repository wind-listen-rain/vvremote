//! vv远程 的共享协议定义。
//!
//! 包含：
//! - [`api`]：会合服务器的 HTTP + JSON 接口消息；
//! - [`auth`]：会合服务器访问密钥的请求 MAC；
//! - [`ports`]：Sunshine 端口白名单（隧道只允许转发这些端口）；
//! - [`frame`]：隧道内 TCP 流头部与 UDP 数据报（含分片）的二进制格式；
//! - [`session`]：隧道连接上的配对握手与控制通道消息；
//! - [`transfer`]：传文件连接上的消息；
//! - [`joincode`]：连接码（服务器地址 + 访问密钥，可以粘贴或做成二维码）。

pub mod api;
pub mod auth;
pub mod frame;
pub mod joincode;
pub mod ports;
pub mod session;
pub mod transfer;

/// 主控端 -> 被控端 的隧道连接所用 ALPN。
///
/// 版本 1 起，连接上先要配对或已被信任，见 [`session`]。
pub const ALPN_TUNNEL: &[u8] = b"vv/tunnel/1";
/// 被控端 -> 主控端 的反向打洞连接所用 ALPN（连上后被控端仍扮演“隧道服务方”）。
pub const ALPN_TUNNEL_REV: &[u8] = b"vv/tunnel-rev/1";
/// 代理 -> 会合服务器 的地址反射（类似 STUN）连接所用 ALPN。
pub const ALPN_REFLECT: &[u8] = b"vv/reflect/0";
/// 主控端 -> 被控端 的“传文件”连接所用 ALPN（与隧道连接分开，用自己的拥塞控制，见 [`transfer`]）。
/// 只有对方在控制通道里声明了 [`session::features::FILE_TRANSFER`] 才会用。
pub const ALPN_XFER: &[u8] = b"vv/xfer/1";

/// 把 9 位设备码格式化为 “123 456 789” 的分组形式。
pub fn format_code(code: &str) -> String {
    let digits: Vec<char> = code.chars().filter(|c| c.is_ascii_digit()).collect();
    digits
        .chunks(3)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// 把用户输入的设备码（可带空格或短横线）规范化为 9 位纯数字；格式不对返回 `None`。
pub fn normalize_code(input: &str) -> Option<String> {
    let mut out = String::with_capacity(9);
    for c in input.chars() {
        if c.is_ascii_digit() {
            out.push(c);
        } else if c == ' ' || c == '-' || c == '_' {
            continue;
        } else {
            return None;
        }
    }
    (out.len() == 9).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_format_roundtrip() {
        assert_eq!(format_code("123456789"), "123 456 789");
        assert_eq!(normalize_code("123 456 789").as_deref(), Some("123456789"));
        assert_eq!(normalize_code("123-456-789").as_deref(), Some("123456789"));
        assert_eq!(normalize_code("12345678"), None);
        assert_eq!(normalize_code("12345678a"), None);
    }
}
