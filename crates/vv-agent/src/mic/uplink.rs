//! 主控端：本机麦克风的声音 → 分帧 → Opus 编码 → 麦克风数据报。
//!
//! 采集的一方（电脑上的声卡回调、安卓上读 `AudioRecord` 的线程、测试里的合成音源）经 [`MicInput`] 把声音交进来，
//! 在调用方的线程上直接编码并发出（每 20 毫秒一帧，编码一帧约几十微秒），不另开线程。
//! 麦克风关着、隧道没连上、对方不能用时，交进来的声音直接丢掉（不编码、不保存）。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use vv_proto::frame::MicPacket;

use super::codec::{Encoded, Encoder, MAX_PACKET};
use super::pcm::{Framer, Resampler, downmix, f32_to_i16, rms};
use super::{FRAME_SAMPLES, SAMPLE_RATE};

/// 把一个麦克风数据报送进隧道；送进去了返回 `true`。
pub type MicSink = Arc<dyn Fn(Bytes) -> bool + Send + Sync>;

/// 发送统计（累计，从这次连接开始）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UplinkStats {
    /// 编码过的帧（20 毫秒一帧）。
    pub frames: u64,
    /// 发出的包。
    pub sent: u64,
    /// 静音不用发的帧。
    pub silent: u64,
    /// 没送进隧道的包（隧道断了、缓冲满）。
    pub send_failed: u64,
    /// 发出的字节（不含头部）。
    pub bytes: u64,
}

impl UplinkStats {
    /// 日志里的一句话。
    pub fn text(&self) -> String {
        format!(
            "编码 {} 帧，发出 {} 个包（{:.1} kbps），静音不发 {} 帧，没送出 {} 个",
            self.frames,
            self.sent,
            if self.frames > 0 {
                self.bytes as f64 * 8.0 / (self.frames as f64 * 0.02) / 1000.0
            } else {
                0.0
            },
            self.silent,
            self.send_failed
        )
    }
}

struct State {
    enc: Option<Encoder>,
    framer: Framer,
    rs: Option<Resampler>,
    mono: Vec<f32>,
    resampled: Vec<f32>,
    pcm: Vec<i16>,
    seq: u16,
    ts: u32,
    stats: UplinkStats,
    /// 最近一帧的电平（界面上的音量条用）。
    level_acc: f64,
}

/// 主控端的麦克风发送（每个 [`crate::Controller`] 一个）。
pub(crate) struct MicUplink {
    st: Mutex<State>,
    /// 现在是否要发（用户开着麦克风、隧道连着、对方说可以用）。
    sending: AtomicBool,
    sink: Mutex<Option<MicSink>>,
    /// 最近的输入电平（0～1 的 f32 位模式），关着时为 0。
    level: AtomicU32,
}

impl std::fmt::Debug for MicUplink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MicUplink")
            .field("sending", &self.sending.load(Ordering::Relaxed))
            .finish()
    }
}

impl Default for MicUplink {
    fn default() -> Self {
        Self {
            st: Mutex::new(State {
                enc: None,
                framer: Framer::default(),
                rs: None,
                mono: Vec::new(),
                resampled: Vec::new(),
                pcm: Vec::new(),
                seq: 0,
                ts: 0,
                stats: UplinkStats::default(),
                level_acc: 0.0,
            }),
            sending: AtomicBool::new(false),
            sink: Mutex::new(None),
            level: AtomicU32::new(0),
        }
    }
}

impl MicUplink {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 换隧道连接（重连后）或断开（`None`）。
    pub fn set_sink(&self, s: Option<MicSink>) {
        *self.sink.lock().unwrap_or_else(|e| e.into_inner()) = s;
    }

    /// 开始或停止发送。开始时从头编码（新的编码器、序号和时间戳从 0 开始）。
    pub fn set_sending(&self, on: bool) {
        let was = self.sending.swap(on, Ordering::SeqCst);
        if was == on {
            return;
        }
        let mut st = self.lock();
        st.framer.clear();
        st.rs = None;
        if on {
            st.enc = match Encoder::new() {
                Ok(e) => Some(e),
                Err(e) => {
                    tracing::error!("[麦克风] {e}");
                    None
                }
            };
            st.seq = 0;
            st.ts = 0;
        } else {
            st.enc = None;
            self.level.store(0, Ordering::Relaxed);
        }
    }

    pub fn is_sending(&self) -> bool {
        self.sending.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> UplinkStats {
        self.lock().stats
    }

    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    /// 交进来 48 kHz 单声道 16 位的声音。
    pub fn push_i16(&self, pcm: &[i16]) {
        if !self.is_sending() {
            return;
        }
        let sink = self.sink.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut st = self.lock();
        self.encode(&mut st, sink.as_ref(), Some(pcm));
    }

    /// 交进来任意采样率、声道数的浮点声音（交错排列）：混成单声道、换算成 48 kHz 后编码。
    pub fn push_f32(&self, data: &[f32], channels: u16, rate: u32) {
        if !self.is_sending() || data.is_empty() {
            return;
        }
        let sink = self.sink.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut st = self.lock();
        {
            let st = &mut *st;
            st.mono.clear();
            downmix(data, channels as usize, &mut st.mono);
            if st.rs.as_ref().is_none_or(|r| r.from_rate() != rate) {
                st.rs = Some(Resampler::new(rate, SAMPLE_RATE));
            }
            st.resampled.clear();
            if let Some(rs) = st.rs.as_mut() {
                rs.process(&st.mono, &mut st.resampled);
            }
            st.pcm.clear();
            st.pcm.extend(st.resampled.iter().map(|&x| f32_to_i16(x)));
        }
        self.encode(&mut st, sink.as_ref(), None);
    }

    /// 分帧、编码、发出。`pcm` 为 `None` 时用 `st.pcm`（浮点输入换算好的）。
    fn encode(&self, st: &mut State, sink: Option<&MicSink>, pcm: Option<&[i16]>) {
        let State {
            enc,
            framer,
            pcm: converted,
            seq,
            ts,
            stats,
            level_acc,
            ..
        } = st;
        let Some(enc) = enc.as_mut() else { return };
        let input: &[i16] = match pcm {
            Some(p) => p,
            None => converted.as_slice(),
        };
        let mut out = [0u8; MAX_PACKET];
        framer.push(input, |frame| {
            stats.frames += 1;
            *level_acc = rms(frame);
            match enc.encode(frame, &mut out) {
                Ok(Encoded::Packet(n)) => {
                    let dg = MicPacket { seq: *seq, ts: *ts }.encode(&out[..n]);
                    if sink.is_some_and(|s| s(dg)) {
                        stats.sent += 1;
                        stats.bytes += n as u64;
                    } else {
                        stats.send_failed += 1;
                    }
                    *seq = seq.wrapping_add(1);
                }
                Ok(Encoded::Silent) => stats.silent += 1,
                Err(e) => tracing::debug!("[麦克风] {e}"),
            }
            *ts = ts.wrapping_add(FRAME_SAMPLES as u32);
        });
        // 电平按语音的常见范围放大一点，界面上好看出“有声音”。
        let lv = (*level_acc * 4.0).min(1.0) as f32;
        self.level.store(lv.to_bits(), Ordering::Relaxed);
    }
}

/// 交给采集方的句柄：把本机麦克风的声音交进来。可以克隆，可以在任何线程上用（包括声卡的回调）。
///
/// 麦克风没开、隧道没连上、对方不能用时，交进来的声音直接丢掉，所以采集方可以不管这些、只管交。
/// 不过为了不白白占着麦克风，采集方最好在 [`crate::Controller::mic_view`] 说关着时停止采集。
#[derive(Clone, Debug)]
pub struct MicInput(pub(crate) Arc<MicUplink>);

impl MicInput {
    /// 48 kHz 单声道 16 位的声音（安卓 `AudioRecord` 的格式），长度任意。
    pub fn push_i16(&self, pcm: &[i16]) {
        self.0.push_i16(pcm);
    }

    /// 任意采样率、声道数的浮点声音（交错排列，-1～1），长度任意。
    pub fn push_f32(&self, data: &[f32], channels: u16, rate: u32) {
        self.0.push_f32(data, channels, rate);
    }

    /// 现在交进来的声音会不会发出去。
    pub fn is_sending(&self) -> bool {
        self.0.is_sending()
    }

    /// 最近的输入音量（0～1，界面上的音量条用）；没在发时为 0。
    pub fn level(&self) -> f32 {
        self.0.level()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mic::pcm::voice_frame as tone_frame;
    use vv_proto::frame::Datagram;

    fn collector() -> (MicSink, Arc<Mutex<Vec<Bytes>>>) {
        let got: Arc<Mutex<Vec<Bytes>>> = Arc::default();
        let g = got.clone();
        (
            Arc::new(move |b| {
                g.lock().unwrap().push(b);
                true
            }),
            got,
        )
    }

    /// 关着时什么也不发；开着时按 20 毫秒分帧编码，序号连续、时间戳每帧加 960；静音不发但时间戳照走。
    #[test]
    fn frames_sequence_and_dtx() {
        let up = Arc::new(MicUplink::default());
        let (sink, got) = collector();
        up.set_sink(Some(sink));
        let input = MicInput(up.clone());
        let mut ph = 0;
        input.push_i16(&tone_frame(440.0, 0.3, &mut ph));
        assert!(got.lock().unwrap().is_empty(), "关着时不发");
        up.set_sending(true);
        // 一次交 10 毫秒：交 1 秒有声音的、1 秒静音；再一次交 20 毫秒：0.2 秒有声音的。
        for _ in 0..50 {
            let f = tone_frame(440.0, 0.3, &mut ph);
            input.push_i16(&f[..480]);
            input.push_i16(&f[480..]);
        }
        for _ in 0..100 {
            input.push_i16(&[0i16; 480]);
        }
        for _ in 0..10 {
            input.push_i16(&tone_frame(440.0, 0.3, &mut ph));
        }
        assert!(input.level() > 0.1);
        let pk: Vec<MicPacket> = got
            .lock()
            .unwrap()
            .iter()
            .map(|b| match Datagram::decode(b.clone()) {
                Some(Datagram::Mic { packet, opus }) => {
                    assert!(opus.len() > 2);
                    packet
                }
                other => panic!("{other:?}"),
            })
            .collect();
        for (i, p) in pk.iter().enumerate() {
            assert_eq!(p.seq as usize, i, "序号连续");
        }
        let s = up.stats();
        assert_eq!(s.frames, 110);
        assert!(s.silent >= 30, "{s:?}");
        assert_eq!(s.sent as usize, pk.len());
        // 最后一个包的时间戳：中间静音的帧也计时。
        assert_eq!(pk.last().unwrap().ts, 109 * FRAME_SAMPLES as u32);
        // 关掉：再交不发；重新打开从 0 开始。
        up.set_sending(false);
        assert_eq!(input.level(), 0.0);
        let n = got.lock().unwrap().len();
        input.push_i16(&tone_frame(440.0, 0.3, &mut ph));
        assert_eq!(got.lock().unwrap().len(), n);
        up.set_sending(true);
        input.push_i16(&tone_frame(440.0, 0.3, &mut ph));
        let last = got.lock().unwrap().last().cloned().unwrap();
        let Some(Datagram::Mic { packet, .. }) = Datagram::decode(last) else {
            panic!()
        };
        assert_eq!((packet.seq, packet.ts), (0, 0));
    }

    /// 44.1 kHz 双声道浮点的声音：换算后每秒约 50 帧；送不进隧道时记“没送出”。
    #[test]
    fn float_input_is_converted() {
        let up = Arc::new(MicUplink::default());
        up.set_sink(Some(Arc::new(|_| false)));
        up.set_sending(true);
        let input = MicInput(up.clone());
        let rate = 44_100u32;
        let data: Vec<f32> = (0..rate as usize * 2)
            .flat_map(|i| {
                let t = i as f32 / rate as f32;
                let env = 0.8 + 0.2 * (2.0 * std::f32::consts::PI * 3.0 * t).sin();
                let v = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.3 * env;
                [v, v]
            })
            .collect();
        for c in data.chunks(1024) {
            input.push_f32(c, 2, rate);
        }
        let s = up.stats();
        assert!((98..=101).contains(&s.frames), "{s:?}");
        assert_eq!(s.sent, 0);
        assert!(s.send_failed > 90);
    }
}
