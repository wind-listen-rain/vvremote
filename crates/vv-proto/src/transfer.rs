//! 传文件连接（ALPN [`crate::ALPN_XFER`]）上的消息。
//!
//! 传文件用一条**单独的** QUIC 连接（由主控端发起，两个方向都能发文件），和远程画面的隧道连接分开：
//! 隧道连接为了画面用的是不退让的固定窗口，而这条连接用“让路”的拥塞控制，只用画面剩下的带宽。
//!
//! 每个文件一条双向流，由**发送方**打开。流上的第一个字节是 [`STREAM_FILE`]，之后：
//!
//! 1. 发送方 → [`XferMsg::Offer`]（文件名、大小、修改时间）。
//! 2. 接收方 → [`XferMsg::Ready`]（从哪里开始；续传时附上已有那一段的 BLAKE3），或 [`XferMsg::Refuse`]。
//! 3. 发送方核对已有那一段（算自己文件同一段的 BLAKE3）→ [`XferMsg::Start`]：一致时从 `Ready` 的位置开始，
//!    不一致时从 0 开始（接收方随即清空临时文件）。
//! 4. 发送方 → 从 `Start` 的位置到文件末尾的原始字节（恰好 `size - offset` 个），然后 [`XferMsg::Done`]
//!    （整个文件的 BLAKE3），并结束发送方向。
//!    其间接收方不定期 → [`XferMsg::Progress`]（已确认收到并写入的字节数），两端据此显示同样的进度。
//! 5. 接收方核对整个文件的 BLAKE3：一致 → 改成正式文件名 → [`XferMsg::Saved`]；不一致 → 删掉临时文件 →
//!    [`XferMsg::Corrupt`]。
//!
//! 除第 4 步的原始字节外，消息都是“4 字节大端长度 + JSON”（与 [`crate::session`] 相同，单条不超过
//! [`crate::session::MAX_MSG_LEN`]）。任一端取消时用 [`stream_code::CANCELLED`] 重置/停止这条流；
//! 接收方保留已收到的部分，同一个文件（同一发送方、文件名、大小、修改时间）再发时从已确认的位置继续。

use serde::{Deserialize, Serialize};

/// 传文件连接上每条流的第一个字节。
pub const STREAM_FILE: u8 = b'F';

/// 传文件协议版本。接收方不认识的版本回 [`XferMsg::Refuse`]（原因 [`refuse::VERSION`]）。
pub const XFER_VERSION: u32 = 1;

/// 文件名在 `Offer` 里最多多少字节（UTF-8）。超过的接收方会截短。
pub const MAX_NAME_BYTES: usize = 1024;

/// 单个文件的大小上限（字节）。只为挡住明显不合理的数字（1 PiB）。
pub const MAX_FILE_SIZE: u64 = 1 << 50;

/// [`XferMsg::Refuse`] 的原因代码。不认识的值按“其它原因”处理，说明在 `message` 里。
pub mod refuse {
    /// 接收方关闭了“允许接收文件”。
    pub const DISABLED: &str = "disabled";
    /// 接收方磁盘空间不够。
    pub const NO_SPACE: &str = "no_space";
    /// 接收方写不了接收文件夹。
    pub const IO: &str = "io";
    /// 协议版本不认识。
    pub const VERSION: &str = "version";
    /// 请求不合理（例如大小超出上限）。
    pub const BAD: &str = "bad_request";
    /// 同时在收的文件太多。
    pub const BUSY: &str = "busy";
}

/// 重置/停止流时用的错误码（QUIC 应用层错误码）。
pub mod stream_code {
    /// 用户取消了。
    pub const CANCELLED: u32 = 0x10;
    /// 本端出错，放弃这条流（原因见日志）。
    pub const FAILED: u32 = 0x11;
}

/// 传文件连接上的消息。不认识的消息类型解析为 [`XferMsg::Unknown`]。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum XferMsg {
    /// 发送方：要发一个文件。`name` 只是文件名（接收方仍会当作不可信的输入清理一遍）；
    /// `mtime_ms` 是修改时间（Unix 毫秒），和名字、大小一起用来认出“同一个文件”以便续传。
    Offer {
        version: u32,
        name: String,
        size: u64,
        mtime_ms: u64,
    },
    /// 接收方：可以开始。`offset` 是接收方已经确认无误的字节数（新文件为 0）；`offset > 0` 时
    /// `prefix` 是这一段的 BLAKE3（十六进制）。
    Ready {
        offset: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix: Option<String>,
    },
    /// 接收方：不收。`reason` 见 [`refuse`]，`message` 是给人看的说明。
    Refuse {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// 发送方：从 `offset` 开始发（等于 `Ready` 的 `offset`，或核对不一致时为 0）。
    Start { offset: u64 },
    /// 接收方：已收到并写入 `received` 字节（从文件开头算）。
    Progress { received: u64 },
    /// 发送方：数据发完了，整个文件的 BLAKE3（十六进制）。
    Done { hash: String },
    /// 接收方：校验通过，已保存为 `name`（可能因同名而加了序号）。
    Saved { name: String },
    /// 接收方：整个文件的校验没通过，已删除收到的内容。
    Corrupt,
    /// 不认识的消息类型。
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{MAX_MSG_LEN, encode_msg};

    #[test]
    fn messages_round_trip_and_fit() {
        let long = "长".repeat(MAX_NAME_BYTES / 3);
        let msgs = [
            XferMsg::Offer {
                version: XFER_VERSION,
                name: long.clone(),
                size: MAX_FILE_SIZE,
                mtime_ms: u64::MAX,
            },
            XferMsg::Ready {
                offset: 5,
                prefix: Some("ab".repeat(32)),
            },
            XferMsg::Ready {
                offset: 0,
                prefix: None,
            },
            XferMsg::Refuse {
                reason: refuse::NO_SPACE.into(),
                message: Some("磁盘空间不够".into()),
            },
            XferMsg::Start { offset: 0 },
            XferMsg::Progress { received: 1 << 40 },
            XferMsg::Done {
                hash: "00".repeat(32),
            },
            XferMsg::Saved { name: long },
            XferMsg::Corrupt,
        ];
        for m in &msgs {
            let enc = encode_msg(m);
            assert!(enc.len() - 4 <= MAX_MSG_LEN, "{m:?}");
            assert_eq!(&serde_json::from_slice::<XferMsg>(&enc[4..]).unwrap(), m);
        }
        // 新版本加的消息在本版本里是 Unknown，不会出错。
        let m: XferMsg = serde_json::from_str(r#"{"type":"future","x":1}"#).unwrap();
        assert_eq!(m, XferMsg::Unknown);
        // 不带 prefix 的 Ready 不发这个字段。
        let r = encode_msg(&XferMsg::Ready {
            offset: 0,
            prefix: None,
        });
        assert!(!String::from_utf8_lossy(&r).contains("prefix"));
    }
}
