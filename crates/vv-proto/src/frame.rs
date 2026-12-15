//! 隧道内的二进制格式。
//!
//! ## TCP：每条 TCP 连接对应一条 QUIC 双向流
//!
//! 主控端开流后先写 [`TcpRequest`]（4 字节：魔数 `'V'`、版本、目标端口 u16 大端），
//! 被控端校验端口白名单并连上 Sunshine 后回 1 字节状态码（[`TcpStatus`]），
//! 之后两端就是普通的双向字节拷贝，支持半关闭。
//!
//! ## UDP：QUIC 不可靠数据报
//!
//! - 完整包：`[0x00][端口 u16][载荷]`，头部 3 字节；
//! - 分片：  `[0x01][端口 u16][消息号 u16][分片序号 u8][分片总数 u8][载荷]`，头部 7 字节。
//!
//! - 测速：  `[0x02][测速号 u32][档位 u8][序号 u32][发送时刻 u32 微秒][填充]`，头部 14 字节（见 [`ProbePacket`]）。
//! - 麦克风：`[0x03][序号 u16][采样时间戳 u32][Opus 帧]`，头部 7 字节（见 [`MicPacket`]）。
//!
//! “端口”始终是**被控端**一侧的 Sunshine 端口，被控端据此校验白名单。
//! 分片重组不会阻塞或重排完整包；不完整的分片组超时后直接丢弃。
//!
//! 测速包不属于任何 Sunshine 端口，收到后只交给正在进行的测速，从不转发给本地套接字；
//! 只有主控端在控制通道里请求了测速（见 [`crate::session::ControlMsg::ProbeStart`]）时，
//! 被控端才会发它。不认识这种类型的旧版本会把它当作格式错误丢弃。
//!
//! 麦克风包是主控端发给被控端的一帧压缩后的声音（20 毫秒），同样不属于任何 Sunshine 端口，只交给被控端的
//! 麦克风接收（见 `vv-agent` 的 `mic` 模块），从不转发给本地套接字。只有双方都在 `Hello` 里声明了
//! `mic`（见 [`crate::session::features::MIC`]）时主控端才会发；旧版本收到也只会当作格式错误丢弃。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};

/// TCP 流请求头的魔数。
pub const TCP_MAGIC: u8 = b'V';
/// 隧道协议版本。
pub const TCP_VERSION: u8 = 0;
/// TCP 请求头长度。
pub const TCP_REQUEST_LEN: usize = 4;

/// TCP 流请求头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpRequest {
    pub port: u16,
}

impl TcpRequest {
    pub fn encode(&self) -> [u8; TCP_REQUEST_LEN] {
        let p = self.port.to_be_bytes();
        [TCP_MAGIC, TCP_VERSION, p[0], p[1]]
    }

    pub fn decode(buf: &[u8; TCP_REQUEST_LEN]) -> Option<Self> {
        if buf[0] != TCP_MAGIC || buf[1] != TCP_VERSION {
            return None;
        }
        Some(Self {
            port: u16::from_be_bytes([buf[2], buf[3]]),
        })
    }
}

/// 被控端对 TCP 请求的回复。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TcpStatus {
    Ok = 0,
    /// 端口不在白名单内，拒绝。
    NotAllowed = 1,
    /// 被控端连不上本机 Sunshine。
    ConnectFailed = 2,
    /// 请求头格式错误。
    BadRequest = 3,
}

impl TcpStatus {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Ok,
            1 => Self::NotAllowed,
            2 => Self::ConnectFailed,
            3 => Self::BadRequest,
            _ => return None,
        })
    }

    pub fn describe(&self) -> &'static str {
        match self {
            Self::Ok => "成功",
            Self::NotAllowed => "端口不在白名单内，被控端拒绝",
            Self::ConnectFailed => "被控端连不上本机 Sunshine",
            Self::BadRequest => "请求格式错误",
        }
    }
}

const KIND_WHOLE: u8 = 0;
const KIND_FRAG: u8 = 1;
const KIND_PROBE: u8 = 2;
const KIND_MIC: u8 = 3;
/// 完整包头部长度。
pub const WHOLE_HEADER: usize = 3;
/// 分片头部长度。
pub const FRAG_HEADER: usize = 7;
/// 测速包头部长度。
pub const PROBE_HEADER: usize = 14;
/// 麦克风包头部长度。
pub const MIC_HEADER: usize = 7;

/// 一个麦克风包的头部（后面跟一帧 Opus 数据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicPacket {
    /// 序号：每**发出**一个包加一（静音不发的帧不占序号），接收方据此判断有没有丢包。
    pub seq: u16,
    /// 这一帧第一个采样的时间戳（48 kHz 采样数，从这次打开麦克风开始计，静音不发的帧也照样计时）。
    pub ts: u32,
}

impl MicPacket {
    /// 编码成一个数据报：头部加 `opus`。
    pub fn encode(&self, opus: &[u8]) -> Bytes {
        let mut b = BytesMut::with_capacity(MIC_HEADER + opus.len());
        b.put_u8(KIND_MIC);
        b.put_u16(self.seq);
        b.put_u32(self.ts);
        b.put_slice(opus);
        b.freeze()
    }
}

/// 一个测速包的头部（填充内容无意义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbePacket {
    /// 测速号（每次测速不同）。
    pub id: u32,
    /// 档位（从 0 开始）；持续发送测试里是从 0 开始的秒数。
    pub step: u8,
    /// 整次测速内的序号（从 0 开始连续编号）。测速时每尝试发一个包加一（没送进隧道的也算）；
    /// 持续发送测试时只在成功送进隧道后才加一。
    pub seq: u32,
    /// 发送时刻：发送方本次测速开始后的微秒数。
    pub send_us: u32,
}

impl ProbePacket {
    /// 编码成一个总长 `total_len` 字节的数据报（不足头部长度时按头部长度）。
    pub fn encode(&self, total_len: usize) -> Bytes {
        let mut b = BytesMut::with_capacity(total_len.max(PROBE_HEADER));
        b.put_u8(KIND_PROBE);
        b.put_u32(self.id);
        b.put_u8(self.step);
        b.put_u32(self.seq);
        b.put_u32(self.send_us);
        b.resize(total_len.max(PROBE_HEADER), 0);
        b.freeze()
    }
}

/// 解析后的数据报。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Datagram {
    Whole {
        port: u16,
        payload: Bytes,
    },
    Fragment {
        port: u16,
        msg_id: u16,
        index: u8,
        count: u8,
        payload: Bytes,
    },
    /// 测速包；`len` 是整个数据报的长度。
    Probe {
        packet: ProbePacket,
        len: usize,
    },
    /// 麦克风包（一帧 Opus 数据，可能为空：空帧没有意义，接收方丢弃）。
    Mic {
        packet: MicPacket,
        opus: Bytes,
    },
}

impl Datagram {
    /// 解析一个收到的 QUIC 数据报；格式错误返回 `None`。
    pub fn decode(mut buf: Bytes) -> Option<Self> {
        if buf.len() < WHOLE_HEADER {
            return None;
        }
        let kind = buf[0];
        let port = u16::from_be_bytes([buf[1], buf[2]]);
        match kind {
            KIND_WHOLE => {
                let payload = buf.split_off(WHOLE_HEADER);
                Some(Self::Whole { port, payload })
            }
            KIND_FRAG => {
                if buf.len() < FRAG_HEADER {
                    return None;
                }
                let msg_id = u16::from_be_bytes([buf[3], buf[4]]);
                let index = buf[5];
                let count = buf[6];
                if count < 2 || index >= count {
                    return None;
                }
                let payload = buf.split_off(FRAG_HEADER);
                Some(Self::Fragment {
                    port,
                    msg_id,
                    index,
                    count,
                    payload,
                })
            }
            KIND_PROBE => {
                if buf.len() < PROBE_HEADER {
                    return None;
                }
                let u32_at =
                    |i: usize| u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
                Some(Self::Probe {
                    packet: ProbePacket {
                        id: u32_at(1),
                        step: buf[5],
                        seq: u32_at(6),
                        send_us: u32_at(10),
                    },
                    len: buf.len(),
                })
            }
            KIND_MIC => {
                if buf.len() < MIC_HEADER {
                    return None;
                }
                let packet = MicPacket {
                    seq: u16::from_be_bytes([buf[1], buf[2]]),
                    ts: u32::from_be_bytes([buf[3], buf[4], buf[5], buf[6]]),
                };
                let opus = buf.split_off(MIC_HEADER);
                Some(Self::Mic { packet, opus })
            }
            _ => None,
        }
    }

    /// 被控端一侧的端口；测速包、麦克风包没有端口。
    pub fn port(&self) -> Option<u16> {
        match self {
            Self::Whole { port, .. } | Self::Fragment { port, .. } => Some(*port),
            Self::Probe { .. } | Self::Mic { .. } => None,
        }
    }
}

/// 编码结果。
#[derive(Debug)]
pub enum Encoded {
    /// 放得下，一个数据报。
    Single(Bytes),
    /// 需要分片。
    Fragments(Vec<Bytes>),
    /// 即使分成 255 片也放不下（或 `max_size` 太小），只能丢弃。
    TooLarge,
}

/// 把一个 UDP 载荷编码成一个或多个 QUIC 数据报。
///
/// `max_size` 是当前 `Connection::max_datagram_size()`，调用方每次都应重新读取。
/// `msg_id` 只在需要分片时使用。
pub fn encode(port: u16, payload: &[u8], max_size: usize, msg_id: u16) -> Encoded {
    if WHOLE_HEADER + payload.len() <= max_size {
        let mut b = BytesMut::with_capacity(WHOLE_HEADER + payload.len());
        b.put_u8(KIND_WHOLE);
        b.put_u16(port);
        b.put_slice(payload);
        return Encoded::Single(b.freeze());
    }
    if max_size <= FRAG_HEADER {
        return Encoded::TooLarge;
    }
    let room = max_size - FRAG_HEADER;
    let count = payload.len().div_ceil(room);
    if count > u8::MAX as usize {
        return Encoded::TooLarge;
    }
    // 尽量让每片大小均匀，避免最后一片特别小。
    let chunk = payload.len().div_ceil(count);
    let frags = payload
        .chunks(chunk)
        .enumerate()
        .map(|(i, part)| {
            let mut b = BytesMut::with_capacity(FRAG_HEADER + part.len());
            b.put_u8(KIND_FRAG);
            b.put_u16(port);
            b.put_u16(msg_id);
            b.put_u8(i as u8);
            b.put_u8(count as u8);
            b.put_slice(part);
            b.freeze()
        })
        .collect::<Vec<_>>();
    debug_assert_eq!(frags.len(), count);
    Encoded::Fragments(frags)
}

#[derive(Debug)]
struct Partial {
    count: u8,
    received: u8,
    parts: Vec<Option<Bytes>>,
    first_seen: Instant,
}

/// 分片重组器。完整包不经过这里；它只负责把分片拼回去。
///
/// 不完整的分片组在 `timeout` 后被丢弃，同时最多保留 `max_pending` 个未完成的组。
#[derive(Debug)]
pub struct Reassembler {
    pending: HashMap<(u16, u16), Partial>,
    timeout: Duration,
    max_pending: usize,
    last_sweep: Option<Instant>,
    /// 因超时或挤占而丢弃的不完整分片组数量（累计）。
    pub expired: u64,
}

impl Reassembler {
    pub fn new(timeout: Duration, max_pending: usize) -> Self {
        Self {
            pending: HashMap::new(),
            timeout,
            max_pending,
            last_sweep: None,
            expired: 0,
        }
    }

    /// 当前未完成的分片组数量。
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// 收进一个分片；如果凑齐了，返回 `(端口, 完整载荷)`。
    pub fn push(
        &mut self,
        port: u16,
        msg_id: u16,
        index: u8,
        count: u8,
        payload: Bytes,
        now: Instant,
    ) -> Option<(u16, Bytes)> {
        self.sweep(now);
        let key = (port, msg_id);
        let fresh = match self.pending.get(&key) {
            // 同一消息号但分片总数不同，或者是早已超时的旧组（消息号回绕），重新开始。
            Some(p) => p.count != count || now.duration_since(p.first_seen) > self.timeout,
            None => true,
        };
        if fresh {
            if self.pending.remove(&key).is_some() {
                self.expired += 1;
            }
            if self.pending.len() >= self.max_pending {
                self.evict_oldest();
            }
            self.pending.insert(
                key,
                Partial {
                    count,
                    received: 0,
                    parts: vec![None; count as usize],
                    first_seen: now,
                },
            );
        }
        let p = self.pending.get_mut(&key)?;
        let slot = p.parts.get_mut(index as usize)?;
        if slot.is_some() {
            return None; // 重复分片
        }
        *slot = Some(payload);
        p.received += 1;
        if p.received < p.count {
            return None;
        }
        let p = self.pending.remove(&key)?;
        let total: usize = p
            .parts
            .iter()
            .map(|x| x.as_ref().map_or(0, |b| b.len()))
            .sum();
        let mut out = BytesMut::with_capacity(total);
        for part in p.parts.into_iter().flatten() {
            out.put_slice(&part);
        }
        Some((port, out.freeze()))
    }

    /// 丢弃超时的分片组（最多每 10 ms 扫一次）。
    pub fn sweep(&mut self, now: Instant) {
        if let Some(last) = self.last_sweep
            && now.duration_since(last) < Duration::from_millis(10)
        {
            return;
        }
        self.last_sweep = Some(now);
        let timeout = self.timeout;
        let before = self.pending.len();
        self.pending
            .retain(|_, p| now.duration_since(p.first_seen) <= timeout);
        self.expired += (before - self.pending.len()) as u64;
    }

    fn evict_oldest(&mut self) {
        if let Some(key) = self
            .pending
            .iter()
            .min_by_key(|(_, p)| p.first_seen)
            .map(|(k, _)| *k)
        {
            self.pending.remove(&key);
            self.expired += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn whole_roundtrip() {
        let p = payload(1040);
        let Encoded::Single(b) = encode(47998, &p, 1150, 0) else {
            panic!("应该是完整包")
        };
        assert_eq!(b.len(), 1043);
        match Datagram::decode(b).unwrap() {
            Datagram::Whole { port, payload } => {
                assert_eq!(port, 47998);
                assert_eq!(&payload[..], &p[..]);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn fragment_roundtrip_out_of_order() {
        let p = payload(1408);
        let Encoded::Fragments(frags) = encode(47998, &p, 1150, 7) else {
            panic!("应该分片")
        };
        assert_eq!(frags.len(), 2);
        assert!(frags.iter().all(|f| f.len() <= 1150));
        let mut r = Reassembler::new(Duration::from_millis(100), 16);
        let now = Instant::now();
        let mut out = None;
        for f in frags.into_iter().rev() {
            if let Datagram::Fragment {
                port,
                msg_id,
                index,
                count,
                payload,
            } = Datagram::decode(f).unwrap()
            {
                assert_eq!(msg_id, 7);
                out = r.push(port, msg_id, index, count, payload, now);
            }
        }
        let (port, data) = out.expect("应该重组成功");
        assert_eq!(port, 47998);
        assert_eq!(&data[..], &p[..]);
        assert_eq!(r.pending(), 0);
    }

    #[test]
    fn incomplete_set_expires() {
        let p = payload(3000);
        let Encoded::Fragments(frags) = encode(48000, &p, 1150, 1) else {
            panic!()
        };
        let mut r = Reassembler::new(Duration::from_millis(100), 16);
        let t0 = Instant::now();
        let Datagram::Fragment {
            port,
            msg_id,
            index,
            count,
            payload,
        } = Datagram::decode(frags[0].clone()).unwrap()
        else {
            panic!()
        };
        assert!(r.push(port, msg_id, index, count, payload, t0).is_none());
        assert_eq!(r.pending(), 1);
        r.sweep(t0 + Duration::from_millis(200));
        assert_eq!(r.pending(), 0);
        assert_eq!(r.expired, 1);
    }

    #[test]
    fn too_large_and_bad_input() {
        assert!(matches!(encode(1, &payload(10), 5, 0), Encoded::TooLarge));
        assert!(matches!(
            encode(1, &payload(300 * 100), 100, 0),
            Encoded::TooLarge
        ));
        assert!(Datagram::decode(Bytes::from_static(&[9, 0, 1])).is_none());
        assert!(Datagram::decode(Bytes::from_static(&[1, 0, 1, 0, 0, 3, 2])).is_none());
        assert_eq!(
            TcpRequest::decode(&TcpRequest { port: 48010 }.encode()),
            Some(TcpRequest { port: 48010 })
        );
        assert_eq!(TcpRequest::decode(&[b'X', 0, 0, 1]), None);
    }

    #[test]
    fn probe_roundtrip() {
        let p = ProbePacket {
            id: 0xdead_beef,
            step: 7,
            seq: 123_456,
            send_us: 987_654,
        };
        let b = p.encode(1043);
        assert_eq!(b.len(), 1043);
        match Datagram::decode(b).unwrap() {
            Datagram::Probe { packet, len } => {
                assert_eq!(packet, p);
                assert_eq!(len, 1043);
            }
            other => panic!("{other:?}"),
        }
        // 太短的测速包是格式错误。
        assert!(Datagram::decode(Bytes::from_static(&[2, 0, 0, 0, 1, 0])).is_none());
        assert_eq!(p.encode(3).len(), PROBE_HEADER);
    }

    #[test]
    fn mic_roundtrip_and_unknown_kinds() {
        let p = MicPacket {
            seq: 0xfffe,
            ts: 0x8000_0001,
        };
        let opus = [0x78u8, 1, 2, 3, 4];
        let b = p.encode(&opus);
        assert_eq!(b.len(), MIC_HEADER + opus.len());
        match Datagram::decode(b).unwrap() {
            Datagram::Mic { packet, opus: o } => {
                assert_eq!(packet, p);
                assert_eq!(&o[..], &opus[..]);
            }
            other => panic!("{other:?}"),
        }
        // 只有头部、没有数据也能解析（接收方自己丢弃空帧）；比头部短的是格式错误。
        assert!(matches!(
            Datagram::decode(p.encode(&[])),
            Some(Datagram::Mic { .. })
        ));
        assert!(Datagram::decode(Bytes::from_static(&[3, 0, 1, 0, 0, 0])).is_none());
        assert_eq!(Datagram::decode(p.encode(&opus)).unwrap().port(), None);
        // 以后再加的新类型：本版本也当作格式错误丢弃（和旧版本对待麦克风包的方式一样）。
        for kind in [4u8, 0x7f, 0xff] {
            assert!(Datagram::decode(Bytes::from(vec![kind, 0, 1, 2, 3, 4, 5, 6, 7])).is_none());
        }
    }
}
