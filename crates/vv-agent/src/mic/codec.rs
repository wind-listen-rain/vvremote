//! Opus 编解码的安全封装（`unsafe-libopus`：libopus 1.3.1 机械翻译成的纯 Rust，不用编 C、不要 cmake）。
//!
//! 只用到固定的一种格式：48 kHz 单声道、每帧 20 毫秒（960 个采样）、语音模式。

use unsafe_libopus as unsafe_opus;

use super::{BITRATE_BPS, FRAME_SAMPLES, SAMPLE_RATE};

/// 一个 Opus 包最多多少字节（32 kbps、20 毫秒约 80 字节；留足余量）。
pub const MAX_PACKET: usize = 1275;

/// 编码结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoded {
    /// 有内容，长度为这么多字节（在调用方给的缓冲区里）。
    Packet(usize),
    /// 静音：编码器说这一帧不用发（DTX，结果只有 1～2 字节）。
    Silent,
}

/// Opus 编码器（48 kHz 单声道语音模式，约 32 kbps，开着静音不发）。
pub struct Encoder {
    st: *mut unsafe_opus::OpusEncoder,
}

// SAFETY：编码器状态只经 `&mut self` 访问，没有线程局部的东西，可以在线程之间移动。
unsafe impl Send for Encoder {}

impl std::fmt::Debug for Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Encoder")
    }
}

impl Encoder {
    pub fn new() -> Result<Self, String> {
        let mut err = 0i32;
        // SAFETY：参数都是合法值；返回的指针在 drop 时释放。
        let st = unsafe {
            unsafe_opus::opus_encoder_create(
                SAMPLE_RATE as i32,
                1,
                unsafe_opus::OPUS_APPLICATION_VOIP,
                &mut err,
            )
        };
        if st.is_null() || err != unsafe_opus::OPUS_OK {
            return Err(format!("无法创建 Opus 编码器（错误 {err}）"));
        }
        let enc = Self { st };
        // SAFETY：st 有效；这几个请求都只带一个 i32 参数。
        unsafe {
            unsafe_opus::opus_encoder_ctl!(st, unsafe_opus::OPUS_SET_BITRATE_REQUEST, BITRATE_BPS);
            unsafe_opus::opus_encoder_ctl!(
                st,
                unsafe_opus::OPUS_SET_SIGNAL_REQUEST,
                unsafe_opus::OPUS_SIGNAL_VOICE
            );
            // 不开带内纠错：接收端用不了纠错副本（`unsafe-libopus` 0.2 解副本时会走它有问题的丢包补偿，
            // 见 `playout` 的说明），带着只是白占码率。
            unsafe_opus::opus_encoder_ctl!(st, unsafe_opus::OPUS_SET_INBAND_FEC_REQUEST, 0);
            unsafe_opus::opus_encoder_ctl!(st, unsafe_opus::OPUS_SET_DTX_REQUEST, 1);
            unsafe_opus::opus_encoder_ctl!(st, unsafe_opus::OPUS_SET_COMPLEXITY_REQUEST, 5);
        }
        Ok(enc)
    }

    /// 编码一帧（必须正好 [`FRAME_SAMPLES`] 个采样）到 `out`。
    pub fn encode(&mut self, pcm: &[i16], out: &mut [u8]) -> Result<Encoded, String> {
        if pcm.len() != FRAME_SAMPLES {
            return Err(format!(
                "一帧应为 {FRAME_SAMPLES} 个采样，给的是 {}",
                pcm.len()
            ));
        }
        // SAFETY：st 有效；pcm、out 的长度与传入的一致。
        let n = unsafe {
            unsafe_opus::opus_encode(
                self.st,
                pcm.as_ptr(),
                FRAME_SAMPLES as i32,
                out.as_mut_ptr(),
                out.len().min(MAX_PACKET) as i32,
            )
        };
        match n {
            n if n < 0 => Err(format!("Opus 编码失败（错误 {n}）")),
            // libopus 的约定：两字节及以下的结果不用发（静音不发）。
            0..=2 => Ok(Encoded::Silent),
            n => Ok(Encoded::Packet(n as usize)),
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY：st 由 opus_encoder_create 创建，只释放一次。
        unsafe { unsafe_opus::opus_encoder_destroy(self.st) }
    }
}

/// Opus 解码器（48 kHz 单声道）。
pub struct Decoder {
    st: *mut unsafe_opus::OpusDecoder,
}

// SAFETY：同 Encoder。
unsafe impl Send for Decoder {}

impl std::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Decoder")
    }
}

impl Decoder {
    pub fn new() -> Result<Self, String> {
        let mut err = 0i32;
        // SAFETY：参数合法；返回的指针在 drop 时释放。
        let st = unsafe { unsafe_opus::opus_decoder_create(SAMPLE_RATE as i32, 1, &mut err) };
        if st.is_null() || err != unsafe_opus::OPUS_OK {
            return Err(format!("无法创建 Opus 解码器（错误 {err}）"));
        }
        Ok(Self { st })
    }

    /// 解码一个包到 `out`（一帧 [`FRAME_SAMPLES`] 个采样）。`packet` 为 `None` 时做 libopus 的丢包补偿——
    /// **`unsafe-libopus` 0.2 的这一步有问题**（实测会输出满幅的直流，见 `plc_is_broken_in_unsafe_libopus` 测试），
    /// 所以播放时不用它，丢包补偿由 [`super::playout`] 自己做。`fec` 为真时用 `packet` 里带的**上一帧**的纠错副本
    /// 还原上一帧（上一帧丢了、这一帧到了时用）。失败时 `out` 填静音并返回错误。
    pub fn decode(
        &mut self,
        packet: Option<&[u8]>,
        fec: bool,
        out: &mut [i16; FRAME_SAMPLES],
    ) -> Result<(), String> {
        let (ptr, len) = match packet {
            Some(p) if !p.is_empty() => (p.as_ptr(), p.len() as i32),
            _ => (std::ptr::null(), 0),
        };
        // SAFETY：st 有效；out 有 FRAME_SAMPLES 个位置；ptr 为空时 len 为 0（libopus 的丢包补偿约定）。
        let n = unsafe {
            unsafe_opus::opus_decode(
                self.st,
                ptr,
                len,
                out.as_mut_ptr(),
                FRAME_SAMPLES as i32,
                i32::from(fec && !ptr.is_null()),
            )
        };
        if n == FRAME_SAMPLES as i32 {
            Ok(())
        } else {
            out.fill(0);
            Err(format!("Opus 解码失败（结果 {n}）"))
        }
    }
}

impl Decoder {
    /// 清掉解码器记住的前文（中间跳过了帧、或者隔了一段空白之后再解码时用，免得它按旧的前文去接，
    /// 解出远超正常的声音）。
    pub fn reset(&mut self) {
        // SAFETY：st 有效；OPUS_RESET_STATE 不带参数。
        unsafe {
            unsafe_opus::opus_decoder_ctl_impl(
                self.st,
                unsafe_opus::OPUS_RESET_STATE,
                unsafe_opus::varargs::VarArgs::new(Vec::new()),
            );
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY：st 由 opus_decoder_create 创建，只释放一次。
        unsafe { unsafe_opus::opus_decoder_destroy(self.st) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mic::pcm::{tone_frame, voice_frame};

    /// 440 Hz 正弦编码再解码：码率在 32 kbps 左右，解出来的主频还是 440 Hz，静音帧走“不用发”。
    #[test]
    fn roundtrip_keeps_the_tone() {
        let mut enc = Encoder::new().unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut buf = [0u8; MAX_PACKET];
        let mut bytes = 0usize;
        let mut decoded = Vec::new();
        let mut phase = 0u64;
        for _ in 0..100 {
            let f = voice_frame(440.0, 0.3, &mut phase);
            let Encoded::Packet(n) = enc.encode(&f, &mut buf).unwrap() else {
                panic!("有声音的帧不该是静音");
            };
            bytes += n;
            let mut out = [0i16; FRAME_SAMPLES];
            dec.decode(Some(&buf[..n]), false, &mut out).unwrap();
            decoded.extend_from_slice(&out);
        }
        let kbps = bytes as f64 * 8.0 / 2.0 / 1000.0;
        assert!((20.0..45.0).contains(&kbps), "码率 {kbps:.1} kbps");
        // 跳过开头的编码器延迟，过零计数估主频。
        let f = crate::mic::pcm::zero_cross_hz(&decoded[4800..]);
        assert!((430.0..450.0).contains(&f), "主频 {f:.1} Hz");
        // 一直不变的纯正弦波：Opus 的语音检测把它当背景噪声，约 1 秒后开始“静音不发”（所以测试音要有起伏）。
        let mut enc2 = Encoder::new().unwrap();
        let mut ph2 = 0;
        let dtx = (0..150)
            .filter(|_| {
                enc2.encode(&tone_frame(440.0, 0.3, &mut ph2), &mut buf)
                    .unwrap()
                    == Encoded::Silent
            })
            .count();
        assert!(dtx > 50, "纯正弦波 150 帧里只有 {dtx} 帧不用发");
        // 连续的静音：很快就进入“不用发”。
        let silent = (0..60)
            .filter(|_| enc.encode(&[0i16; FRAME_SAMPLES], &mut buf).unwrap() == Encoded::Silent)
            .count();
        assert!(silent > 40, "60 帧静音里只有 {silent} 帧不用发");
        // 丢包补偿、纠错还原都能出一帧。
        let mut out = [1i16; FRAME_SAMPLES];
        dec.decode(None, false, &mut out).unwrap();
        let f = voice_frame(440.0, 0.3, &mut phase);
        if let Encoded::Packet(n) = enc.encode(&f, &mut buf).unwrap() {
            dec.decode(Some(&buf[..n]), true, &mut out).unwrap();
        }
        // 帧长不对、包是垃圾：报错，不 panic。
        assert!(enc.encode(&[0i16; 10], &mut buf).is_err());
        let _ = dec.decode(Some(&[0xff; 7]), false, &mut out);
    }

    /// 记下 `unsafe-libopus` 0.2 的问题：丢包补偿（解码时不给包）会输出满幅的直流。播放时因此不用它
    /// （见 `playout` 的 `conceal`）。哪天这个测试失败了，说明库修好了，可以重新考虑用库的丢包补偿。
    #[test]
    fn plc_is_broken_in_unsafe_libopus() {
        let mut enc = Encoder::new().unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut buf = [0u8; MAX_PACKET];
        let mut out = [0i16; FRAME_SAMPLES];
        let mut ph = 0;
        for _ in 0..20 {
            if let Encoded::Packet(n) = enc
                .encode(&voice_frame(440.0, 0.3, &mut ph), &mut buf)
                .unwrap()
            {
                dec.decode(Some(&buf[..n]), false, &mut out).unwrap();
            }
        }
        let mut peak = 0;
        for _ in 0..2 {
            let _ = dec.decode(None, false, &mut out);
            peak = peak.max(out.iter().map(|&x| (x as i32).abs()).max().unwrap());
        }
        assert!(peak >= 30_000, "库的丢包补偿峰值 {peak}：可能已经修好了");
    }
}
