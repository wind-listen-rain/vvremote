//! 被控端：收到的麦克风包 → 抖动缓冲 → 解码 → 交给播放设备（或测试用的文件出口）。
//!
//! 隧道的接收任务调用 [`Playout::push`]；播放的一方按自己的节奏调用 [`Playout::pull_frame`]
//! （或经 [`PlayoutReader`] 按设备的采样率和声道数取）。两边共用一把锁，每次只做一帧的事，很快。

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use vv_proto::frame::MicPacket;

use super::codec::Decoder;
use super::jitter::{JitterBuffer, JitterStats, Slot};
use super::pcm::{Resampler, i16_to_f32};
use super::{FRAME_SAMPLES, SAMPLE_RATE};

/// 播放统计（累计）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayoutStats {
    pub jitter: JitterStats,
    /// 解码出错的帧（按静音处理）。
    pub decode_errors: u64,
    /// 播放的一方取走的帧数（含静音）。
    pub pulled: u64,
}

impl PlayoutStats {
    /// 日志里的一句话，例如“收到 512 个包，丢 3 个，补偿 3 帧，来晚 0，见底 1 次，积压跳过 0 帧……”。
    pub fn text(&self) -> String {
        let j = &self.jitter;
        format!(
            "收到 {} 个包，丢 {} 个，补偿 {} 帧，来晚 {}，见底 {} 次，积压跳过 {} 帧，播出 {} 帧（其中静音 {}），解码出错 {} 帧",
            j.packets,
            j.lost,
            j.plc,
            j.late,
            j.underruns,
            j.dropped,
            self.pulled,
            j.silence,
            self.decode_errors
        )
    }
}

#[derive(Debug)]
struct Inner {
    jb: JitterBuffer,
    dec: Option<Decoder>,
    decode_errors: u64,
    pulled: u64,
    /// 上一帧真正解出来的声音（自己做丢包补偿、淡出用）。
    last: [i16; FRAME_SAMPLES],
    /// 上一帧放的不是解码出来的声音（补偿、静音、出错），下一次解码前要清掉解码器的前文并淡入。
    gap: bool,
}

/// 淡入、淡出多长（采样数，5 毫秒）。
const FADE: usize = SAMPLE_RATE as usize / 200;
/// 一帧里有这么多采样是满幅（±32767），就认定解码出了问题（正常的声音即使削顶也不会半帧都是满幅），按静音处理。
const SATURATED_LIMIT: usize = FRAME_SAMPLES / 2;

/// 丢包补偿：把上一帧倒过来放，同时从原音量线性淡到 0。倒放保证和上一帧的末尾接得上（没有跳变），
/// 淡出保证收尾平滑；之后再缺的帧放静音。
///
/// 不用 libopus 的丢包补偿（解码时不给包）和带内纠错（解码时用下一个包的纠错副本，包里没有副本时也会走丢包补偿）：
/// `unsafe-libopus` 0.2 的丢包补偿会输出满幅的直流，还会把解码器的前文搞乱、连带下一帧（实测，见 codec 的测试），
/// 接在虚拟麦克风上就是一声“嘭”。2026-12-15 验收时在每次关麦的结尾和每个丢包处都发现了这个问题。
fn conceal(last: &[i16; FRAME_SAMPLES], out: &mut [i16; FRAME_SAMPLES]) {
    let n = FRAME_SAMPLES as f32;
    for (i, o) in out.iter_mut().enumerate() {
        let v = last[FRAME_SAMPLES - 1 - i] as f32;
        *o = (v * (1.0 - i as f32 / n)) as i16;
    }
}

fn saturated(f: &[i16; FRAME_SAMPLES]) -> bool {
    f.iter()
        .filter(|&&x| x == i16::MAX || x <= -i16::MAX)
        .count()
        >= SATURATED_LIMIT
}

/// 一路麦克风声音的接收和播放。可以克隆（共享同一份）。
#[derive(Debug, Clone)]
pub struct Playout(Arc<Mutex<Inner>>);

impl Playout {
    /// 新建（抖动缓冲目标 `target` 帧，默认 3 帧即 60 毫秒）。解码器建不出来时（不应发生）只放静音。
    pub fn new(target: u32) -> Self {
        let dec = match Decoder::new() {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::error!("[麦克风] {e}");
                None
            }
        };
        Self(Arc::new(Mutex::new(Inner {
            jb: JitterBuffer::new(target),
            dec,
            decode_errors: 0,
            pulled: 0,
            last: [0; FRAME_SAMPLES],
            gap: true,
        })))
    }

    /// 收进一个包。
    pub fn push(&self, p: MicPacket, opus: Bytes) {
        self.lock().jb.push(p.seq, p.ts, opus);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 取下一帧（48 kHz 单声道，20 毫秒）。
    pub fn pull_frame(&self, out: &mut [i16; FRAME_SAMPLES]) {
        let mut g = self.lock();
        g.pulled += 1;
        let slot = g.jb.next_slot();
        let jump = g.jb.take_discontinuity();
        let Inner {
            dec,
            decode_errors,
            last,
            gap,
            ..
        } = &mut *g;
        let Some(dec) = dec.as_mut() else {
            out.fill(0);
            return;
        };
        let Slot::Packet(p) = &slot else {
            // 补偿或静音：刚才还有声音就倒放淡出一帧，之后都是静音。
            if *gap {
                out.fill(0);
            } else {
                conceal(last, out);
                *gap = true;
            }
            return;
        };
        let resume = *gap || jump;
        if resume {
            // 中间断过：清掉解码器的前文，免得它接着旧的声音解出远超正常的波形。
            dec.reset();
        }
        let ok = dec.decode(Some(p), false, out).is_ok();
        if !ok || saturated(out) {
            *decode_errors += 1;
            if *gap {
                out.fill(0);
            } else {
                conceal(last, out);
            }
            *gap = true;
            return;
        }
        if resume {
            // 淡入，免得从静音直接跳到声音中间发出“咔”的一声。上一帧还是声音（中间跳过了帧）时，
            // 同时把上一帧倒放淡出叠上去（交叉淡化），接缝处不跳变。
            let tail = !*gap;
            for (i, s) in out.iter_mut().take(FADE).enumerate() {
                let k = i as f32 / FADE as f32;
                let prev = if tail {
                    last[FRAME_SAMPLES - 1 - i] as f32 * (1.0 - k)
                } else {
                    0.0
                };
                *s = (*s as f32 * k + prev) as i16;
            }
        }
        *last = *out;
        *gap = false;
    }

    pub fn stats(&self) -> PlayoutStats {
        let g = self.lock();
        PlayoutStats {
            jitter: g.jb.stats(),
            decode_errors: g.decode_errors,
            pulled: g.pulled,
        }
    }

    /// 按设备的采样率和声道数取声音的读取器（给播放设备的回调用）。
    pub fn reader(&self, rate: u32, channels: u16) -> PlayoutReader {
        PlayoutReader {
            playout: self.clone(),
            channels: channels.max(1) as usize,
            rs: Resampler::new(SAMPLE_RATE, rate),
            queue: std::collections::VecDeque::with_capacity(4096),
            src: Vec::with_capacity(FRAME_SAMPLES),
            tmp: Vec::with_capacity(FRAME_SAMPLES * 2),
        }
    }
}

/// 按设备的采样率、声道数把声音填进设备的缓冲区（单声道复制到每个声道）。
#[derive(Debug)]
pub struct PlayoutReader {
    playout: Playout,
    channels: usize,
    rs: Resampler,
    /// 换算好采样率、还没交给设备的单声道采样。
    queue: std::collections::VecDeque<f32>,
    src: Vec<f32>,
    tmp: Vec<f32>,
}

impl PlayoutReader {
    /// 设备要 `out.len()` 个采样（交错的多声道）：填满。
    pub fn fill_f32(&mut self, out: &mut [f32]) {
        let frames = out.len() / self.channels;
        while self.queue.len() < frames {
            let mut f = [0i16; FRAME_SAMPLES];
            self.playout.pull_frame(&mut f);
            self.tmp.clear();
            self.src.clear();
            self.src.extend(f.iter().map(|&x| i16_to_f32(x)));
            self.rs.process(&self.src, &mut self.tmp);
            self.queue.extend(self.tmp.iter().copied());
        }
        for frame in out.chunks_mut(self.channels) {
            let v = self.queue.pop_front().unwrap_or(0.0);
            frame.fill(v);
        }
    }
}

#[cfg(test)]
mod chain_tests {
    //! 整条链路（编码 → 数据报 → 抖动缓冲 → 解码 → 输出）的回归测试：不管正常结束、中途丢包、静音空白、
    //! 见底还是积压，输出里都不许出现远超输入的帧（2026-12-15 验收时发现结尾有约 60 毫秒的满幅直流），
    //! 也不许有“咔”的跳变；结尾平滑收到 0。

    use super::*;
    use crate::mic::codec::{Encoded, Encoder, MAX_PACKET};
    use crate::mic::pcm::voice_frame;

    /// 一个时间片里做什么。
    #[derive(Clone, Copy, PartialEq)]
    enum Tick {
        /// 送一帧测试音（`true` 时这一帧的包丢了）。
        Tone(bool),
        /// 送一帧静音（编码器会进入“静音不发”）。
        Quiet,
        /// 这一帧的包晚到 `n` 个时间片。
        Late(usize),
        /// 不送（对方已经关麦）。
        Nothing,
    }

    /// 按时间片推进：每片先编码（按需要送包），再让播放的一方取一帧。返回（输出，输入峰值）。
    fn run(plan: &[Tick], extra_pulls: usize, burst_at: Option<usize>) -> (Vec<i16>, i32) {
        let pl = Playout::new(3);
        let mut enc = Encoder::new().unwrap();
        let mut buf = [0u8; MAX_PACKET];
        let mut ph = 0u64;
        let (mut seq, mut ts) = (0u16, 0u32);
        let mut peak_in = 0i32;
        let mut out = Vec::new();
        let mut late: Vec<(usize, MicPacket, Bytes)> = Vec::new();
        let mut held: Vec<(MicPacket, Bytes)> = Vec::new();
        for (t, step) in plan.iter().enumerate() {
            let frame = match step {
                Tick::Nothing => None,
                Tick::Quiet => Some([0i16; FRAME_SAMPLES]),
                _ => Some(voice_frame(440.0, 0.3, &mut ph)),
            };
            if let Some(f) = frame {
                peak_in = peak_in.max(f.iter().map(|&x| (x as i32).abs()).max().unwrap());
                if let Encoded::Packet(n) = enc.encode(&f, &mut buf).unwrap() {
                    let p = MicPacket { seq, ts };
                    let b = Bytes::copy_from_slice(&buf[..n]);
                    seq = seq.wrapping_add(1);
                    match step {
                        Tick::Tone(true) => {}
                        Tick::Late(k) => late.push((t + k, p, b)),
                        _ if burst_at.is_some_and(|x| t < x) => held.push((p, b)),
                        _ => pl.push(p, b),
                    }
                }
                ts = ts.wrapping_add(FRAME_SAMPLES as u32);
            }
            if burst_at == Some(t) {
                for (p, b) in held.drain(..) {
                    pl.push(p, b);
                }
            }
            late.retain(|(at, p, b)| {
                if *at <= t {
                    pl.push(*p, b.clone());
                    false
                } else {
                    true
                }
            });
            let mut f = [0i16; FRAME_SAMPLES];
            pl.pull_frame(&mut f);
            out.extend_from_slice(&f);
        }
        for _ in 0..extra_pulls {
            let mut f = [0i16; FRAME_SAMPLES];
            pl.pull_frame(&mut f);
            out.extend_from_slice(&f);
        }
        (out, peak_in)
    }

    /// 检查：每帧峰值不超过输入峰值的 1.5 倍；相邻采样的跳变不超过 3000（440 Hz、峰值约 9800 的正弦波相邻采样
    /// 最多差约 570，“咔”的一声是几千到上万的跳变）；最后 `tail_zero` 帧全是 0。
    fn check(name: &str, out: &[i16], peak_in: i32, tail_zero: usize) {
        for (k, f) in out.chunks(FRAME_SAMPLES).enumerate() {
            let p = f.iter().map(|&x| (x as i32).abs()).max().unwrap();
            assert!(
                p as f64 <= peak_in as f64 * 1.5,
                "{name}：第 {k} 帧峰值 {p}，输入峰值 {peak_in}"
            );
        }
        let jump = out
            .windows(2)
            .enumerate()
            .map(|(i, w)| ((w[1] as i32 - w[0] as i32).abs(), i))
            .max()
            .unwrap();
        assert!(
            jump.0 <= 3000,
            "{name}：第 {} 个采样处跳变 {}（第 {} 帧）",
            jump.1,
            jump.0,
            jump.1 / FRAME_SAMPLES
        );
        let n = out.len();
        assert!(
            out[n - tail_zero * FRAME_SAMPLES..].iter().all(|&x| x == 0),
            "{name}：结尾没有收到 0"
        );
    }

    #[test]
    fn normal_end() {
        let plan = vec![Tick::Tone(false); 100];
        let (out, pk) = run(&plan, 30, None);
        check("正常结束", &out, pk, 20);
        // 最后一个非零采样很小（淡出到 0，不是截断）。
        let last = out.iter().rposition(|&x| x != 0).unwrap();
        assert!((out[last] as i32).abs() < 200, "{}", out[last]);
    }

    #[test]
    fn mid_stream_loss() {
        let mut plan = vec![Tick::Tone(false); 120];
        for i in [30, 50, 51, 52, 70, 90, 91, 92, 93, 94, 95] {
            plan[i] = Tick::Tone(true);
        }
        let (out, pk) = run(&plan, 30, None);
        check("中途丢包", &out, pk, 20);
    }

    #[test]
    fn silence_gap_and_reopen() {
        let mut plan = vec![Tick::Tone(false); 50];
        plan.extend(vec![Tick::Quiet; 60]);
        plan.extend(vec![Tick::Tone(false); 50]);
        plan.extend(vec![Tick::Nothing; 40]);
        plan.extend(vec![Tick::Tone(false); 30]);
        let (out, pk) = run(&plan, 30, None);
        check("静音空白、关麦后再开", &out, pk, 20);
    }

    #[test]
    fn underrun_late_packets() {
        let mut plan = vec![Tick::Tone(false); 120];
        for i in [20, 40, 41, 60, 80] {
            plan[i] = Tick::Late(4);
        }
        let (out, pk) = run(&plan, 30, None);
        check("见底（包晚到）", &out, pk, 20);
    }

    #[test]
    fn backlog_burst() {
        // 前 40 帧卡在网络里，第 40 帧时一下子全到：积压，丢到只剩目标。
        let plan = vec![Tick::Tone(false); 120];
        let (out, pk) = run(&plan, 30, Some(40));
        check("积压", &out, pk, 20);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mic::codec::{Encoded, Encoder, MAX_PACKET};
    use crate::mic::pcm::{voice_frame, zero_cross_hz};

    /// 编码 → 缓冲 → 解码，换算到 44.1 kHz 双声道后主频仍是 440 Hz，两个声道一样。
    #[test]
    fn reader_resamples_and_duplicates_channels() {
        let pl = Playout::new(3);
        let mut enc = Encoder::new().unwrap();
        let mut buf = [0u8; MAX_PACKET];
        let mut phase = 0;
        let mut r = pl.reader(44_100, 2);
        let mut got = Vec::new();
        for i in 0..100u32 {
            let f = voice_frame(440.0, 0.3, &mut phase);
            if let Encoded::Packet(n) = enc.encode(&f, &mut buf).unwrap() {
                pl.push(
                    MicPacket {
                        seq: i as u16,
                        ts: i * FRAME_SAMPLES as u32,
                    },
                    Bytes::copy_from_slice(&buf[..n]),
                );
            }
            let mut out = vec![0f32; 882 * 2];
            r.fill_f32(&mut out);
            got.extend(out.chunks(2).map(|c| {
                assert_eq!(c[0], c[1]);
                c[0]
            }));
        }
        let pcm: Vec<i16> = got[44_100 / 2..]
            .iter()
            .map(|&x| crate::mic::pcm::f32_to_i16(x))
            .collect();
        let hz = zero_cross_hz(&pcm) * 44_100.0 / SAMPLE_RATE as f64;
        assert!((430.0..450.0).contains(&hz), "{hz:.1} Hz");
        let s = pl.stats();
        assert_eq!(s.jitter.lost, 0);
        assert!(s.pulled >= 100);
        assert!(s.text().contains("收到 100 个包"));
    }
}
