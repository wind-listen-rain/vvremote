//! 配对握手（SPAKE2 + 双向显式密钥确认）与会话消息的读写。
//!
//! 这里只依赖通用的异步读写接口，不依赖 iroh；身份是不透明的字符串。
//!
//! - SPAKE2（Ed25519 群）：口令 = `"vv-pair-v1|" + 设备码 + "|" + 配对码`，
//!   A 身份 = `"vv-ctl|" + 主控端身份`，B 身份 = `"vv-host|" + 被控端身份`。
//! - 记录 T = BLAKE3(协议标签, 设备码, 主控端身份, 被控端身份, A 消息, B 消息)（各项带长度前缀）。
//! - 确认值：被控端 = BLAKE3-keyed(derive(K, "host-confirm"), T)，主控端同理用 "ctl-confirm"。
//!
//! 身份来自 QUIC/TLS 已经验证过的对端公钥，所以中间人即便把两条连接拼在一起，
//! 两边算出的 T 也不同，确认必然失败。每次握手只能验证一个配对码猜测。

use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use vv_proto::session::{
    MAX_MSG_LEN, PAIR_VERSION, PairFailReason, PairMsg, encode_msg, from_hex, sanitize_name, to_hex,
};

use crate::error::Error;

/// 等待对方一条配对消息的时间上限。
pub(crate) const PAIR_STEP_TIMEOUT: Duration = Duration::from_secs(15);

/// 写一条会话消息。
pub(crate) async fn write_msg<W: AsyncWrite + Unpin, T: Serialize>(
    w: &mut W,
    msg: &T,
) -> std::io::Result<()> {
    w.write_all(&encode_msg(msg)).await?;
    w.flush().await
}

/// 读一条会话消息；对方在消息边界上正常结束时返回 `Ok(None)`。
pub(crate) async fn read_msg<R: AsyncRead + Unpin, T: DeserializeOwned>(
    r: &mut R,
) -> std::io::Result<Option<T>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_MSG_LEN {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "消息过长",
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

async fn read_step<R: AsyncRead + Unpin>(r: &mut R) -> Result<PairMsg, Error> {
    match tokio::time::timeout(PAIR_STEP_TIMEOUT, read_msg::<_, PairMsg>(r)).await {
        Err(_) => Err(Error::Timeout),
        Ok(Err(e)) => Err(Error::Network(e.to_string())),
        Ok(Ok(None)) => Err(Error::Network("对方中途关闭了配对通道".into())),
        Ok(Ok(Some(m))) => Ok(m),
    }
}

/// 写一条配对消息，最多等 [`PAIR_STEP_TIMEOUT`]：对方不读（例如把流的接收窗口设成 0）时不能一直卡着，
/// 否则配对锁不会放开。
async fn write_step<W: AsyncWrite + Unpin>(w: &mut W, m: &PairMsg) -> Result<(), Error> {
    match tokio::time::timeout(PAIR_STEP_TIMEOUT, write_msg(w, m)).await {
        Err(_) => Err(Error::Timeout),
        Ok(r) => r.map_err(|e| Error::Network(e.to_string())),
    }
}

fn password(device_code: &str, pairing_code: &str) -> Password {
    Password::new(format!("vv-pair-v1|{device_code}|{pairing_code}").as_bytes())
}

fn ids(ctl_id: &str, host_id: &str) -> (Identity, Identity) {
    (
        Identity::new(format!("vv-ctl|{ctl_id}").as_bytes()),
        Identity::new(format!("vv-host|{host_id}").as_bytes()),
    )
}

fn put(h: &mut blake3::Hasher, part: &[u8]) {
    h.update(&(part.len() as u64).to_be_bytes());
    h.update(part);
}

/// 双方的确认值 `(主控端, 被控端)`。
fn confirms(
    key: &[u8],
    device_code: &str,
    ctl_id: &str,
    host_id: &str,
    msg_a: &[u8],
    msg_b: &[u8],
) -> (blake3::Hash, blake3::Hash) {
    let mut t = blake3::Hasher::new();
    put(&mut t, b"vv-pair-v1");
    put(&mut t, device_code.as_bytes());
    put(&mut t, ctl_id.as_bytes());
    put(&mut t, host_id.as_bytes());
    put(&mut t, msg_a);
    put(&mut t, msg_b);
    let transcript = t.finalize();
    let kc = blake3::derive_key("vv远程 pair v1 ctl-confirm", key);
    let kh = blake3::derive_key("vv远程 pair v1 host-confirm", key);
    (
        blake3::keyed_hash(&kc, transcript.as_bytes()),
        blake3::keyed_hash(&kh, transcript.as_bytes()),
    )
}

fn parse_hash(s: &str) -> Option<blake3::Hash> {
    blake3::Hash::from_hex(s).ok()
}

/// 主控端一侧的配对。成功返回被控端的名称。
pub(crate) async fn run_controller<R, W>(
    r: &mut R,
    w: &mut W,
    device_code: &str,
    pairing_code: &str,
    ctl_id: &str,
    host_id: &str,
    my_name: &str,
) -> Result<String, Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (id_a, id_b) = ids(ctl_id, host_id);
    let (state, msg_a) =
        Spake2::<Ed25519Group>::start_a(&password(device_code, pairing_code), &id_a, &id_b);
    let io = |e: std::io::Error| Error::Network(e.to_string());
    write_msg(
        w,
        &PairMsg::Start {
            version: PAIR_VERSION,
            device_code: device_code.to_string(),
            spake: to_hex(&msg_a),
        },
    )
    .await
    .map_err(io)?;
    let (msg_b, host_confirm, attempts_left) = match read_step(r).await? {
        PairMsg::Reply {
            spake,
            confirm,
            attempts_left,
        } => (
            from_hex(&spake).ok_or_else(|| Error::Protocol("配对消息格式错误".into()))?,
            parse_hash(&confirm).ok_or_else(|| Error::Protocol("配对消息格式错误".into()))?,
            attempts_left,
        ),
        PairMsg::Failed {
            reason: PairFailReason::DeviceCodeMismatch,
            ..
        } => return Err(Error::DeviceCodeMismatch),
        PairMsg::Failed {
            reason: PairFailReason::Version,
            ..
        } => return Err(Error::Protocol("配对协议版本不兼容".into())),
        PairMsg::Failed {
            reason: PairFailReason::Paused,
            retry_after_secs,
        } => return Err(Error::PairingPaused { retry_after_secs }),
        PairMsg::Failed { .. } => return Err(Error::HostBusy),
        _ => return Err(Error::Protocol("意外的配对消息".into())),
    };
    let wrong = Error::PairingFailed {
        attempts_left: attempts_left.saturating_sub(1),
    };
    // SPAKE2 消息格式不对（含对方用了不同的群）也按配对失败处理。
    let Ok(key) = state.finish(&msg_b) else {
        return Err(wrong);
    };
    let (ctl_c, host_c) = confirms(&key, device_code, ctl_id, host_id, &msg_a, &msg_b);
    if host_c != host_confirm {
        // 配对码不对。不发送自己的确认值，直接放弃；被控端会计一次失败。
        return Err(wrong);
    }
    write_msg(
        w,
        &PairMsg::Confirm {
            confirm: ctl_c.to_hex().to_string(),
            device_name: my_name.to_string(),
        },
    )
    .await
    .map_err(io)?;
    match read_step(r).await? {
        PairMsg::Done { device_name } => Ok(sanitize_name(&device_name)),
        // 配对码是对的，但对方没能把本机存进信任列表。
        PairMsg::Failed { .. } => Err(Error::HostStorage),
        _ => Err(Error::Protocol("意外的配对消息".into())),
    }
}

/// 被控端收到的配对开始消息。
#[derive(Debug)]
pub(crate) struct PairStart {
    pub device_code: String,
    msg_a: Vec<u8>,
}

/// 被控端：告诉主控端“暂停配对中”，大约 `retry_after` 后恢复。
pub(crate) async fn host_refuse_paused<W: AsyncWrite + Unpin>(w: &mut W, retry_after: Duration) {
    let _ = write_step(
        w,
        &PairMsg::Failed {
            reason: PairFailReason::Paused,
            retry_after_secs: Some(retry_after.as_secs().max(1)),
        },
    )
    .await;
}

/// 被控端：告诉主控端这次不处理了（排队的配对请求太多，或本机存不下配对结果）。
pub(crate) async fn host_refuse_other<W: AsyncWrite + Unpin>(w: &mut W) {
    let _ = write_step(
        w,
        &PairMsg::Failed {
            reason: PairFailReason::Other,
            retry_after_secs: None,
        },
    )
    .await;
}

/// 被控端：配对结果已经存好，告诉主控端配对完成。
pub(crate) async fn host_done<W: AsyncWrite + Unpin>(w: &mut W, my_name: &str) {
    let _ = write_step(
        w,
        &PairMsg::Done {
            device_name: my_name.to_string(),
        },
    )
    .await;
}

/// 被控端：读第一条消息并做格式检查。返回 `Err` 时已经给对方回了失败原因（如能回）。
pub(crate) async fn host_read_start<R, W>(
    r: &mut R,
    w: &mut W,
    my_device_code: &str,
) -> Result<PairStart, Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let fail = |reason| PairMsg::Failed {
        reason,
        retry_after_secs: None,
    };
    match read_step(r).await? {
        PairMsg::Start {
            version,
            device_code,
            spake,
        } => {
            if version != PAIR_VERSION {
                let _ = write_msg(w, &fail(PairFailReason::Version)).await;
                return Err(Error::Protocol(format!("配对协议版本 {version}")));
            }
            if device_code != my_device_code {
                let _ = write_msg(w, &fail(PairFailReason::DeviceCodeMismatch)).await;
                return Err(Error::DeviceCodeMismatch);
            }
            let msg_a =
                from_hex(&spake).ok_or_else(|| Error::Protocol("配对消息格式错误".into()))?;
            Ok(PairStart { device_code, msg_a })
        }
        _ => {
            let _ = write_msg(w, &fail(PairFailReason::Other)).await;
            Err(Error::Protocol("意外的配对消息".into()))
        }
    }
}

/// 被控端一次配对的结果。
#[derive(Debug)]
pub(crate) enum HostPairOutcome {
    /// 双方都确认了，附主控端名称。调用方存好信任之后再用 [`host_done`] 告诉主控端。
    Success { peer_name: String },
    /// 已发出被控端的确认值，但没有收到正确的主控端确认值：计一次失败。
    Failed(Error),
}

/// 被控端：在已经读到 `Start`、拿到配对锁之后核对配对码。自己有时间上限（写、读各 [`PAIR_STEP_TIMEOUT`]）；
/// 发出 `Reply` 之后对方就能自己判断猜得对不对，所以调用方不能中途丢弃它而不计失败。
pub(crate) async fn host_finish<R, W>(
    r: &mut R,
    w: &mut W,
    start: PairStart,
    pairing_code: &str,
    attempts_left: u32,
    ctl_id: &str,
    host_id: &str,
) -> HostPairOutcome
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (id_a, id_b) = ids(ctl_id, host_id);
    let (state, msg_b) =
        Spake2::<Ed25519Group>::start_b(&password(&start.device_code, pairing_code), &id_a, &id_b);
    let key = match state.finish(&start.msg_a) {
        Ok(k) => k,
        Err(_) => {
            // A 消息本身就不合法：没有泄露任何关于配对码的信息，但为了简单也计一次失败。
            return HostPairOutcome::Failed(Error::Protocol("SPAKE2 消息不合法".into()));
        }
    };
    let (ctl_c, host_c) = confirms(
        &key,
        &start.device_code,
        ctl_id,
        host_id,
        &start.msg_a,
        &msg_b,
    );
    if let Err(e) = write_step(
        w,
        &PairMsg::Reply {
            spake: to_hex(&msg_b),
            confirm: host_c.to_hex().to_string(),
            attempts_left,
        },
    )
    .await
    {
        return HostPairOutcome::Failed(e);
    }
    let (confirm, name) = match read_step(r).await {
        Ok(PairMsg::Confirm {
            confirm,
            device_name,
        }) => (confirm, device_name),
        Ok(_) => return HostPairOutcome::Failed(Error::Protocol("意外的配对消息".into())),
        Err(e) => return HostPairOutcome::Failed(e),
    };
    if parse_hash(&confirm) != Some(ctl_c) {
        return HostPairOutcome::Failed(Error::PairingFailed { attempts_left: 0 });
    }
    HostPairOutcome::Success {
        peer_name: sanitize_name(&name),
    }
}

/// 生成 6 位数字配对码。
pub(crate) fn generate_pairing_code() -> String {
    format!("{:06}", rand::random_range(0..1_000_000u32))
}

/// 配对码格式检查（6 位数字，可带空格或短横线）；返回规范化后的 6 位数字。
pub fn normalize_pairing_code(s: &str) -> Option<String> {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            out.push(c);
        } else if c == ' ' || c == '-' {
            continue;
        } else {
            return None;
        }
    }
    (out.len() == 6).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(
        ctl_code: &str,
        host_code: &str,
        ctl_dev: &str,
        host_seen_ctl: &str,
    ) -> (Result<String, Error>, Option<HostPairOutcome>) {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (mut br, mut bw) = tokio::io::split(b);
        let ctl_code = ctl_code.to_string();
        let ctl_dev = ctl_dev.to_string();
        let ctl = tokio::spawn(async move {
            run_controller(&mut ar, &mut aw, &ctl_dev, &ctl_code, "CTL", "HOST", "主控").await
        });
        let host_code = host_code.to_string();
        let host_seen_ctl = host_seen_ctl.to_string();
        let host = tokio::spawn(async move {
            let start = match host_read_start(&mut br, &mut bw, "123456789").await {
                Ok(s) => s,
                Err(_) => return None,
            };
            let r = host_finish(
                &mut br,
                &mut bw,
                start,
                &host_code,
                5,
                &host_seen_ctl,
                "HOST",
            )
            .await;
            if matches!(r, HostPairOutcome::Success { .. }) {
                host_done(&mut bw, "被控").await;
            }
            Some(r)
        });
        (ctl.await.unwrap(), host.await.unwrap())
    }

    #[tokio::test]
    async fn right_code_succeeds() {
        let (c, h) = run("111111", "111111", "123456789", "CTL").await;
        assert_eq!(c.unwrap(), "被控");
        assert!(matches!(h, Some(HostPairOutcome::Success { peer_name }) if peer_name == "主控"));
    }

    #[tokio::test]
    async fn wrong_code_fails_on_both_sides() {
        let (c, h) = run("111111", "222222", "123456789", "CTL").await;
        assert_eq!(c.unwrap_err(), Error::PairingFailed { attempts_left: 4 });
        assert!(matches!(h, Some(HostPairOutcome::Failed(_))));
    }

    #[tokio::test]
    async fn identity_mismatch_fails() {
        // 被控端看到的主控端身份与主控端自己用的不同（例如中间人），即便配对码正确也失败。
        let (c, h) = run("111111", "111111", "123456789", "MITM").await;
        assert!(matches!(c, Err(Error::PairingFailed { .. })));
        assert!(matches!(h, Some(HostPairOutcome::Failed(_))));
    }

    #[tokio::test]
    async fn device_code_mismatch_is_reported() {
        let (c, h) = run("111111", "111111", "987654321", "CTL").await;
        assert_eq!(c.unwrap_err(), Error::DeviceCodeMismatch);
        assert!(h.is_none());
    }

    #[test]
    fn pairing_code_format() {
        for _ in 0..100 {
            let c = generate_pairing_code();
            assert_eq!(normalize_pairing_code(&c).as_deref(), Some(c.as_str()));
        }
        assert_eq!(normalize_pairing_code("123 456").as_deref(), Some("123456"));
        assert!(normalize_pairing_code("12345").is_none());
        assert!(normalize_pairing_code("12345a").is_none());
    }
}
