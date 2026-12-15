//! 声音数据的小工具：多声道混成单声道、采样率换算（线性插值）、按 20 毫秒分帧，以及测试和诊断用的正弦波、
//! 过零计数测频率。
//!
//! 采样率换算只用来对付“设备不是 48 kHz”的情况（例如 44.1 kHz 的声卡），语音用线性插值够了；
//! 两端时钟的细微差别不在这里处理，由接收端的抖动缓冲按水位丢帧或补帧消化。

use super::{FRAME_SAMPLES, SAMPLE_RATE};

/// 浮点采样（-1～1）转 16 位整数（超出范围的截断）。
pub fn f32_to_i16(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// 16 位整数采样转浮点。
pub fn i16_to_f32(x: i16) -> f32 {
    x as f32 / 32768.0
}

/// 多声道交错的数据取平均混成单声道（`channels` 为 0 时当作 1）。
pub fn downmix(data: &[f32], channels: usize, out: &mut Vec<f32>) {
    let ch = channels.max(1);
    if ch == 1 {
        out.extend_from_slice(data);
        return;
    }
    out.extend(
        data.chunks_exact(ch)
            .map(|c| c.iter().sum::<f32>() / ch as f32),
    );
}

/// 流式的采样率换算（单声道，线性插值）。每次给一段输入，产出对应的一段输出；跨段连续。
#[derive(Debug, Clone)]
pub struct Resampler {
    from: u32,
    to: u32,
    /// 下一个输出采样的位置（以输入采样为单位，0 是上一段的最后一个采样）。
    t: f64,
    prev: f32,
    primed: bool,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self {
            from: from.max(1),
            to: to.max(1),
            t: 0.0,
            prev: 0.0,
            primed: false,
        }
    }

    pub fn from_rate(&self) -> u32 {
        self.from
    }

    pub fn to_rate(&self) -> u32 {
        self.to
    }

    /// 换算 `input`，结果追加到 `out`。
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.from == self.to {
            out.extend_from_slice(input);
            return;
        }
        if input.is_empty() {
            return;
        }
        if !self.primed {
            self.primed = true;
            self.prev = input[0];
            self.t = 1.0; // 从第一个真实采样开始
        }
        let step = self.from as f64 / self.to as f64;
        let n = input.len() as f64;
        // 位置 0 是 prev，位置 i（1..=n）是 input[i-1]。
        let at = |i: usize| -> f32 { if i == 0 { self.prev } else { input[i - 1] } };
        while self.t < n {
            let i = self.t.floor() as usize;
            let frac = (self.t - i as f64) as f32;
            let a = at(i);
            let b = at(i + 1);
            out.push(a + (b - a) * frac);
            self.t += step;
        }
        self.t -= n;
        self.prev = input[input.len() - 1];
    }
}

/// 把任意长度的 48 kHz 单声道 16 位采样攒成一帧一帧（每帧 [`FRAME_SAMPLES`] 个）。
#[derive(Debug, Default)]
pub struct Framer {
    buf: Vec<i16>,
}

impl Framer {
    /// 放进一段采样，每凑满一帧调用一次 `f`。
    pub fn push(&mut self, pcm: &[i16], mut f: impl FnMut(&[i16])) {
        let mut rest = pcm;
        while !rest.is_empty() {
            let take = (FRAME_SAMPLES - self.buf.len()).min(rest.len());
            self.buf.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.buf.len() == FRAME_SAMPLES {
                f(&self.buf);
                self.buf.clear();
            }
        }
    }

    /// 丢掉没凑满的部分（关麦时）。
    pub fn clear(&mut self) {
        self.buf.clear();
    }
}

/// 生成一帧正弦波（48 kHz，`amp` 为 0～1 的幅度），`phase` 是累计的采样数（跨帧连续）。测试和诊断用。
pub fn tone_frame(hz: f64, amp: f64, phase: &mut u64) -> [i16; FRAME_SAMPLES] {
    let mut f = [0i16; FRAME_SAMPLES];
    for s in f.iter_mut() {
        let t = *phase as f64 / SAMPLE_RATE as f64;
        *s = (amp * 32767.0 * (2.0 * std::f64::consts::PI * hz * t).sin()).round() as i16;
        *phase += 1;
    }
    f
}

/// 生成一帧“像说话”的测试音：`hz` 赫兹的正弦波，音量按每秒 3 次起伏（60%～100%）。
///
/// 不用纯正弦波是因为 Opus 的语音检测会把一直不变的单音当成背景噪声，约 1 秒后就按“静音不发”处理，
/// 收到的一端只剩静音。音量起伏的音不会这样，主频仍是 `hz`。测试和诊断用。
pub fn voice_frame(hz: f64, amp: f64, phase: &mut u64) -> [i16; FRAME_SAMPLES] {
    let mut f = [0i16; FRAME_SAMPLES];
    for s in f.iter_mut() {
        let t = *phase as f64 / SAMPLE_RATE as f64;
        let env = 0.8 + 0.2 * (2.0 * std::f64::consts::PI * 3.0 * t).sin();
        *s = (amp * env * 32767.0 * (2.0 * std::f64::consts::PI * hz * t).sin()).round() as i16;
        *phase += 1;
    }
    f
}

/// 用过零次数粗估一段 48 kHz 单声道声音的主频（Hz）。没有声音时为 0。测试和诊断用。
pub fn zero_cross_hz(pcm: &[i16]) -> f64 {
    if pcm.len() < 2 {
        return 0.0;
    }
    let ups = pcm.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
    ups as f64 * SAMPLE_RATE as f64 / pcm.len() as f64
}

/// 在 `lo`～`hi` 赫兹之间（每 1 Hz 一档）找能量最大的频率（Goertzel 算法）。比过零计数稳：
/// 声音里有断续、补出来的帧、开头结尾的淡入淡出时，过零计数会偏，这个不会。最多看 48000 个采样。测试和诊断用。
pub fn dominant_hz(pcm: &[i16], lo: u32, hi: u32) -> f64 {
    let n = pcm.len().min(SAMPLE_RATE as usize);
    let start = (pcm.len() - n) / 2;
    let x = &pcm[start..start + n];
    let mut best = (0.0f64, 0u32);
    for f in lo..=hi {
        let w = 2.0 * std::f64::consts::PI * f as f64 / SAMPLE_RATE as f64;
        let c = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        for &v in x {
            let s0 = v as f64 + c * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let p = s1 * s1 + s2 * s2 - c * s1 * s2;
        if p > best.0 {
            best = (p, f);
        }
    }
    best.1 as f64
}

/// 一段声音的均方根电平（0～1）。
pub fn rms(pcm: &[i16]) -> f64 {
    if pcm.is_empty() {
        return 0.0;
    }
    let s: f64 = pcm.iter().map(|&x| (x as f64 / 32768.0).powi(2)).sum();
    (s / pcm.len() as f64).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framer_makes_whole_frames() {
        let mut fr = Framer::default();
        let mut frames = 0;
        let data: Vec<i16> = (0..2500).map(|i| i as i16).collect();
        for chunk in data.chunks(333) {
            fr.push(chunk, |f| {
                assert_eq!(f.len(), FRAME_SAMPLES);
                assert_eq!(f[0], (frames * FRAME_SAMPLES) as i16);
                frames += 1;
            });
        }
        assert_eq!(frames, 2);
    }

    #[test]
    fn resampler_keeps_length_and_pitch() {
        for (from, to) in [
            (44_100u32, 48_000u32),
            (48_000, 44_100),
            (16_000, 48_000),
            (48_000, 48_000),
        ] {
            let mut r = Resampler::new(from, to);
            let mut out = Vec::new();
            let secs = 2.0;
            let n = (from as f64 * secs) as usize;
            let input: Vec<f32> = (0..n)
                .map(|i| {
                    (2.0 * std::f64::consts::PI * 440.0 * i as f64 / from as f64).sin() as f32 * 0.5
                })
                .collect();
            for c in input.chunks(441) {
                r.process(c, &mut out);
            }
            let want = (to as f64 * secs) as isize;
            assert!(
                (out.len() as isize - want).abs() <= 2,
                "{from}->{to}: {} vs {want}",
                out.len()
            );
            let pcm: Vec<i16> = out.iter().map(|&x| f32_to_i16(x)).collect();
            // 过零计数按 48 kHz 算：输出不是 48 kHz 时按比例换回来。
            let f = zero_cross_hz(&pcm) * to as f64 / SAMPLE_RATE as f64;
            assert!((435.0..445.0).contains(&f), "{from}->{to}: {f:.1} Hz");
        }
    }

    #[test]
    fn downmix_and_conversions() {
        let mut out = Vec::new();
        downmix(&[1.0, 0.0, 0.5, 0.5, -1.0, -1.0], 2, &mut out);
        assert_eq!(out, vec![0.5, 0.5, -1.0]);
        out.clear();
        downmix(&[0.25, 0.75], 1, &mut out);
        assert_eq!(out, vec![0.25, 0.75]);
        assert_eq!(f32_to_i16(2.0), 32767);
        assert_eq!(f32_to_i16(-2.0), -32767);
        assert!((i16_to_f32(16384) - 0.5).abs() < 1e-6);
        let mut ph = 0;
        let t = tone_frame(1000.0, 0.5, &mut ph);
        assert!((rms(&t) - 0.5 / 2f64.sqrt()).abs() < 0.01);
        assert_eq!(zero_cross_hz(&[0i16; FRAME_SAMPLES]), 0.0);
        let mut ph = 0;
        let v: Vec<i16> = (0..20)
            .flat_map(|_| voice_frame(440.0, 0.3, &mut ph))
            .collect();
        assert_eq!(dominant_hz(&v, 300, 600), 440.0);
    }
}
