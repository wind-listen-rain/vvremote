//! 被控端的抖动缓冲：把乱序、成批到达、偶尔丢失的麦克风包，排成每 20 毫秒一帧的连续声音。
//!
//! 由播放的一方定节奏：每要一帧声音调用一次 [`JitterBuffer::next_slot`]（播放设备的时钟），这里只决定这一帧放什么
//! （哪个包、丢包补偿、还是静音），真正的解码和补偿由调用方（[`super::playout`]）做。
//!
//! - **起步**：第一个包到了先放 `target - 1` 帧静音再开始播，攒出约 `target` 帧（默认 3 帧，60 毫秒）的余量；
//! - **乱序**：按时间戳放进对应的格子，晚到但还没轮到的包照样用；轮过了才到的包丢弃（记“来晚了”）；
//! - **丢包**：序号有缺口说明丢了，缺的那帧做丢包补偿。（本来打算用下一个包里 Opus 的带内纠错副本还原，但
//!   `unsafe-libopus` 0.2 解纠错副本时，包里没有副本就走它那有问题的丢包补偿，会输出满幅的直流，所以不用。）
//! - **静音不发**（发送方的 DTX）：序号连续而时间戳跳了一段，说明对方那段时间没说话。跳过这段空白，
//!   再放 `target - 1` 帧静音攒余量（说话的开头晚 40 毫秒，听不出来）；
//! - **见底**：该放的包还没到、缓冲里也没有更晚的包：先不往前走，补一帧（前几帧做丢包补偿，之后放静音），
//!   相当于把延迟加长一帧；长时间（0.5 秒）什么都没收到就回到起步状态；
//! - **积压**：缓冲里攒得比目标多 2 帧以上、持续 1 秒，就跳过一帧；多到 15 帧（300 毫秒）以上，一次丢到只剩目标。
//!   两端声卡的时钟不完全一样快，靠这一条和上一条慢慢抵消（语音够用，不做重采样）。

use std::collections::BTreeMap;

use bytes::Bytes;

use super::FRAME_SAMPLES;

/// 默认目标：攒 3 帧（60 毫秒）。
pub const DEFAULT_TARGET: u32 = 3;
/// 积压到多少帧以上一次性丢到目标（300 毫秒）。
const HARD_MAX_EXTRA: i64 = 12;
/// 比目标多几帧算“积压”。
const HIGH_EXTRA: i64 = 2;
/// 积压持续多少帧（1 秒）就跳过一帧。
const HIGH_RUN: u32 = 50;
/// 连续多少帧没东西可放就回到起步状态（0.5 秒）。
const IDLE_AFTER: u32 = 25;
/// 见底时前几帧做丢包补偿（之后放静音）。
const PLC_FRAMES: u32 = 3;
/// 比当前位置提前这么多帧（1 秒）以上的包当作对方重新开始了，重新起步。
const MAX_AHEAD: i64 = 50;
/// 缓冲里最多放多少个包。
const MAX_PACKETS: usize = 128;

/// 这一帧放什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Slot {
    /// 正常解码这个包。
    Packet(Bytes),
    /// 丢包补偿（解码器按前面的声音推测）。
    Plc,
    /// 静音（不碰解码器）。
    Silence,
}

/// 统计（累计）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitterStats {
    /// 收进来的包（去掉重复的）。
    pub packets: u64,
    /// 重复的包。
    pub duplicates: u64,
    /// 来晚了（轮过了才到）而丢弃的包。
    pub late: u64,
    /// 按序号算出的、一直没到的包。
    pub lost: u64,
    /// 丢包补偿的帧。
    pub plc: u64,
    /// 因积压跳过（丢弃）的帧。
    pub dropped: u64,
    /// 见底的次数（每次连续见底算一次）。
    pub underruns: u64,
    /// 正常解码播出的帧。
    pub played: u64,
    /// 放静音的帧（起步、对方静音不发、见底后期）。
    pub silence: u64,
    /// 重新起步的次数（含第一次）。
    pub starts: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// 还没收到包（或很久没收到了）。
    Idle,
    /// 放静音攒余量，还剩这么多帧。
    Prebuffer(u32),
    Playing,
}

/// 抖动缓冲。见模块说明。
#[derive(Debug)]
pub struct JitterBuffer {
    target: u32,
    state: State,
    /// 帧号（展开后的时间戳 ÷ 960）→（序号，包）。
    frames: BTreeMap<i64, (u16, Bytes)>,
    /// 下一个要放的帧号。
    next: i64,
    /// 最近放出的包的序号（重新起步后不知道）。
    last_seq: Option<u16>,
    /// 时间戳展开用：最近一个包的时间戳和展开后的值。
    ts_ref: Option<(u32, i64)>,
    /// 序号展开用，算丢包。
    seq_ref: Option<(u16, i64)>,
    seq_first: i64,
    seq_max: i64,
    seq_unique: u64,
    empty_run: u32,
    high_run: u32,
    /// 下一个放出的包和上一个放出的包之间不连续（中间跳过了帧、空了一段、重新起步）：解码前要清掉解码器的前文。
    discontinuity: bool,
    stats: JitterStats,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_TARGET)
    }
}

impl JitterBuffer {
    pub fn new(target: u32) -> Self {
        Self {
            target: target.max(1),
            state: State::Idle,
            frames: BTreeMap::new(),
            next: 0,
            last_seq: None,
            ts_ref: None,
            seq_ref: None,
            seq_first: 0,
            seq_max: 0,
            seq_unique: 0,
            empty_run: 0,
            high_run: 0,
            discontinuity: true,
            stats: JitterStats::default(),
        }
    }

    /// 缓冲里现在攒了多少帧（从下一个要放的到收到的最晚的一帧）。
    pub fn depth(&self) -> i64 {
        match self.frames.last_key_value() {
            Some((&last, _)) if self.state != State::Idle => (last - self.next + 1).max(0),
            _ => 0,
        }
    }

    /// 上一次 [`Self::next_slot`] 放出的包之前是否不连续（取走后清零）。
    pub fn take_discontinuity(&mut self) -> bool {
        std::mem::take(&mut self.discontinuity)
    }

    pub fn stats(&self) -> JitterStats {
        let mut s = self.stats;
        if self.seq_ref.is_some() {
            let expected = (self.seq_max - self.seq_first + 1).max(0) as u64;
            s.lost = expected.saturating_sub(self.seq_unique);
        }
        s
    }

    fn unwrap_ts(&mut self, ts: u32) -> i64 {
        let abs = match self.ts_ref {
            None => ts as i64,
            Some((r, a)) => a + ts.wrapping_sub(r) as i32 as i64,
        };
        self.ts_ref = Some((ts, abs));
        abs
    }

    fn note_seq(&mut self, seq: u16) {
        let abs = match self.seq_ref {
            None => {
                self.seq_first = seq as i64;
                self.seq_max = seq as i64;
                seq as i64
            }
            Some((r, a)) => a + seq.wrapping_sub(r) as i16 as i64,
        };
        // 参照点只往前挪，乱序的旧包不会把它拉回去。
        if abs >= self.seq_max || self.seq_ref.is_none() {
            self.seq_ref = Some((seq, abs));
        }
        self.seq_max = self.seq_max.max(abs);
        self.seq_first = self.seq_first.min(abs);
    }

    fn restart_at(&mut self, idx: i64) {
        self.dropped_all();
        self.next = idx;
        self.last_seq = None;
        self.discontinuity = true;
        self.state = State::Prebuffer(self.target.saturating_sub(1));
        self.empty_run = 0;
        self.high_run = 0;
        self.stats.starts += 1;
    }

    fn dropped_all(&mut self) {
        self.stats.dropped += self.frames.len() as u64;
        self.frames.clear();
    }

    /// 收进一个包（`ts` 是这一帧第一个采样的时间戳，48 kHz 采样数）。空包忽略。
    pub fn push(&mut self, seq: u16, ts: u32, opus: Bytes) {
        if opus.is_empty() {
            return;
        }
        let abs = self.unwrap_ts(ts);
        let idx = (abs + FRAME_SAMPLES as i64 / 2).div_euclid(FRAME_SAMPLES as i64);
        if self.state == State::Idle {
            self.restart_at(idx);
        } else if idx < self.next
            && matches!(self.state, State::Prebuffer(_))
            && self.next - idx < self.target as i64
        {
            // 还没开始播：开头的包乱序晚到一点，往前挪一挪起点就行。
            self.next = idx;
        } else if idx < self.next {
            self.stats.late += 1;
            self.note_seq(seq);
            self.seq_unique += 1; // 收到了，只是没用上；不算丢
            return;
        } else if idx > self.next + MAX_AHEAD {
            // 对方重新开始了（时间戳跳了很远）：重新起步。
            self.restart_at(idx);
        }
        if self.frames.contains_key(&idx) {
            self.stats.duplicates += 1;
            return;
        }
        if self.frames.len() >= MAX_PACKETS {
            self.stats.dropped += 1;
            return;
        }
        self.note_seq(seq);
        self.seq_unique += 1;
        self.stats.packets += 1;
        self.frames.insert(idx, (seq, opus));
    }

    /// 播放的一方要下一帧（20 毫秒）：这一帧放什么。
    pub fn next_slot(&mut self) -> Slot {
        match self.state {
            State::Idle => {
                self.stats.silence += 1;
                return Slot::Silence;
            }
            State::Prebuffer(n) => {
                self.state = if n <= 1 {
                    State::Playing
                } else {
                    State::Prebuffer(n - 1)
                };
                if n > 0 {
                    self.stats.silence += 1;
                    return Slot::Silence;
                }
            }
            State::Playing => {}
        }
        self.trim_backlog();
        if let Some((seq, p)) = self.frames.remove(&self.next) {
            self.last_seq = Some(seq);
            self.next += 1;
            self.empty_run = 0;
            self.stats.played += 1;
            return Slot::Packet(p);
        }
        let Some((&first, &(seq, _))) = self.frames.first_key_value() else {
            // 见底：先不往前走。
            self.empty_run += 1;
            if self.empty_run == 1 {
                self.stats.underruns += 1;
            }
            if self.empty_run > IDLE_AFTER {
                self.state = State::Idle;
                self.last_seq = None;
                self.stats.silence += 1;
                return Slot::Silence;
            }
            return if self.empty_run <= PLC_FRAMES {
                self.stats.plc += 1;
                Slot::Plc
            } else {
                self.stats.silence += 1;
                Slot::Silence
            };
        };
        self.empty_run = 0;
        let contiguous = self.last_seq.is_none_or(|l| seq == l.wrapping_add(1));
        if contiguous {
            // 对方这段时间静音没发（或者刚才见底时没往前走）：跳到下一个包，再攒一点余量。
            self.next = first;
            self.state = State::Prebuffer(self.target.saturating_sub(2));
            if self.state == State::Prebuffer(0) {
                self.state = State::Playing;
            }
            self.stats.silence += 1;
            return Slot::Silence;
        }
        // 丢了包：缺的这帧做丢包补偿。
        self.next += 1;
        self.stats.plc += 1;
        Slot::Plc
    }

    /// 积压处理（见模块说明）。
    fn trim_backlog(&mut self) {
        let depth = self.depth();
        let target = self.target as i64;
        if depth > target + HARD_MAX_EXTRA {
            let last = *self
                .frames
                .last_key_value()
                .map(|(k, _)| k)
                .expect("有积压就有包");
            let keep_from = last - target + 1;
            let before = self.frames.len();
            self.frames.retain(|k, _| *k >= keep_from);
            self.stats.dropped += (before - self.frames.len()) as u64;
            self.next = keep_from;
            self.discontinuity = true;
            self.last_seq = None;
            self.high_run = 0;
            return;
        }
        if depth > target + HIGH_EXTRA {
            self.high_run += 1;
            if self.high_run >= HIGH_RUN {
                self.high_run = 0;
                if let Some((seq, _)) = self.frames.remove(&self.next) {
                    self.last_seq = Some(seq);
                }
                self.next += 1;
                self.discontinuity = true;
                self.stats.dropped += 1;
            }
        } else {
            self.high_run = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const F: u32 = FRAME_SAMPLES as u32;

    fn pkt(i: u32) -> Bytes {
        Bytes::from(vec![(i % 250) as u8 + 1; 3])
    }

    fn id(s: &Slot) -> Option<u8> {
        match s {
            Slot::Packet(b) => Some(b[0] - 1),
            _ => None,
        }
    }

    /// 按时到达：先放 2 帧静音，之后逐帧放出，延迟稳定在 3 帧左右。
    #[test]
    fn steady_flow() {
        let mut j = JitterBuffer::default();
        let mut got = Vec::new();
        for i in 0..100u32 {
            j.push(i as u16, i * F, pkt(i));
            got.push(j.next_slot());
        }
        assert_eq!(got[0], Slot::Silence);
        assert_eq!(got[1], Slot::Silence);
        for (k, s) in got[2..].iter().enumerate() {
            assert_eq!(id(s), Some(k as u8), "第 {k} 帧");
        }
        assert_eq!(j.depth(), 2);
        let s = j.stats();
        assert_eq!((s.played, s.lost, s.late, s.plc), (98, 0, 0, 0));
    }

    /// 乱序：两两颠倒到达，照样按顺序放出，不丢不补。
    #[test]
    fn reordered_packets() {
        let mut j = JitterBuffer::default();
        let mut out = Vec::new();
        let order: Vec<u32> = (0..40)
            .map(|i| if i % 2 == 0 { i + 1 } else { i - 1 })
            .collect();
        for &i in &order {
            j.push(i as u16, i * F, pkt(i));
            out.push(j.next_slot());
        }
        let ids: Vec<u8> = out.iter().filter_map(id).collect();
        assert_eq!(ids, (0..ids.len() as u8).collect::<Vec<_>>());
        let s = j.stats();
        assert_eq!((s.lost, s.late, s.plc), (0, 0, 0));
    }

    /// 丢包：缺几帧补几帧（丢包补偿），之后接着放，不跳过、不多补。
    #[test]
    fn lost_packets_are_concealed() {
        let mut j = JitterBuffer::default();
        let mut out = Vec::new();
        for i in 0..30u32 {
            if i != 10 && i != 20 && i != 21 {
                j.push(i as u16, i * F, pkt(i));
            }
            out.push(j.next_slot());
        }
        for _ in 0..2 {
            out.push(j.next_slot());
        }
        let p10 = out
            .iter()
            .position(|s| *s == Slot::Plc)
            .expect("第 10 帧补偿");
        assert_eq!(id(&out[p10 - 1]), Some(9));
        assert_eq!(id(&out[p10 + 1]), Some(11));
        let p20 = out[p10 + 1..].iter().position(|s| *s == Slot::Plc).unwrap() + p10 + 1;
        assert_eq!(id(&out[p20 - 1]), Some(19));
        assert_eq!(out[p20 + 1], Slot::Plc);
        assert_eq!(id(&out[p20 + 2]), Some(22));
        let s = j.stats();
        assert_eq!((s.lost, s.plc), (3, 3));
    }

    /// 来晚了的包丢弃，不打乱后面的。
    #[test]
    fn late_packets_are_dropped() {
        let mut j = JitterBuffer::new(1);
        j.push(0, 0, pkt(0));
        assert_eq!(id(&j.next_slot()), Some(0));
        j.push(2, 2 * F, pkt(2));
        // 第 1 帧没到：补偿。
        assert_eq!(j.next_slot(), Slot::Plc);
        j.push(1, F, pkt(1)); // 这时才到
        assert_eq!(id(&j.next_slot()), Some(2));
        let s = j.stats();
        assert_eq!((s.late, s.lost), (1, 0));
    }

    /// 见底：不往前走，补一帧；包到了接着放，不跳过。很久没包就回到起步。
    #[test]
    fn underrun_stalls_then_goes_idle() {
        let mut j = JitterBuffer::default();
        for i in 0..5u32 {
            j.push(i as u16, i * F, pkt(i));
        }
        let ids: Vec<Option<u8>> = (0..7).map(|_| id(&j.next_slot())).collect();
        assert_eq!(
            ids,
            vec![None, None, Some(0), Some(1), Some(2), Some(3), Some(4)]
        );
        // 第 5 帧晚了 2 帧才到。
        assert_eq!(j.next_slot(), Slot::Plc);
        assert_eq!(j.next_slot(), Slot::Plc);
        j.push(5, 5 * F, pkt(5));
        assert_eq!(id(&j.next_slot()), Some(5));
        assert_eq!(j.stats().underruns, 1);
        for _ in 0..40 {
            j.next_slot();
        }
        assert_eq!(j.next_slot(), Slot::Silence);
        // 回到起步：新包来了再攒余量。
        j.push(6, 6 * F, pkt(6));
        assert_eq!(j.next_slot(), Slot::Silence);
        assert_eq!(j.next_slot(), Slot::Silence);
        assert_eq!(id(&j.next_slot()), Some(6));
        assert_eq!(j.stats().starts, 2);
    }

    /// 对方静音不发（序号连续、时间戳跳了 30 帧）：跳过空白，攒一点余量再放，不做丢包补偿。
    #[test]
    fn dtx_gap_is_skipped() {
        let mut j = JitterBuffer::default();
        for i in 0..4u32 {
            j.push(i as u16, i * F, pkt(i));
            j.next_slot();
        }
        j.next_slot();
        j.next_slot(); // 0..3 都放完了，见底两帧
        let s0 = j.stats();
        // 静音之后，序号接着 4、5，时间戳从第 34 帧开始。
        j.push(4, 34 * F, pkt(34));
        assert_eq!(j.next_slot(), Slot::Silence);
        j.push(5, 35 * F, pkt(35));
        assert_eq!(j.next_slot(), Slot::Silence);
        j.push(6, 36 * F, pkt(36));
        assert_eq!(id(&j.next_slot()), Some(34));
        assert_eq!(id(&j.next_slot()), Some(35));
        let s = j.stats();
        assert_eq!(s.lost, 0);
        assert_eq!(s.plc, s0.plc);
    }

    /// 积压：一下子来了很多（例如网络卡住后成批到达），一次丢到只剩目标；
    /// 稍多一点（发送方时钟快）时每秒跳过一帧，慢慢回到目标。
    #[test]
    fn backlog_is_trimmed() {
        let mut j = JitterBuffer::default();
        for i in 0..30u32 {
            j.push(i as u16, i * F, pkt(i));
        }
        j.next_slot();
        j.next_slot();
        let first = j.next_slot();
        assert_eq!(id(&first), Some(27), "跳到只剩 3 帧");
        assert!(j.stats().dropped >= 25);
        // 发送方的时钟快 0.5%（每 200 帧多一帧）：深度不会一直涨。
        let mut j = JitterBuffer::default();
        let mut sent = 0u32;
        for tick in 0..4000u32 {
            j.push(sent as u16, sent * F, pkt(sent));
            sent += 1;
            if tick % 200 == 199 {
                j.push(sent as u16, sent * F, pkt(sent));
                sent += 1;
            }
            j.next_slot();
        }
        assert!(j.depth() <= DEFAULT_TARGET as i64 + 3, "深度 {}", j.depth());
        assert!(j.stats().dropped >= 10, "{:?}", j.stats());
    }

    /// 时间戳、序号回绕：照常播放，不算丢包。
    #[test]
    fn wraparound() {
        let mut j = JitterBuffer::new(1);
        let mut seq = u16::MAX - 5;
        let mut ts = u32::MAX - 5 * F;
        for _ in 0..12 {
            j.push(seq, ts, Bytes::from_static(&[1, 2, 3]));
            assert!(matches!(j.next_slot(), Slot::Packet(_) | Slot::Silence));
            seq = seq.wrapping_add(1);
            ts = ts.wrapping_add(F);
        }
        let s = j.stats();
        assert_eq!((s.lost, s.late, s.plc), (0, 0, 0));
        assert!(s.played >= 11);
    }

    /// 重复的包、空包：不影响。时间戳跳到很远：重新起步。
    #[test]
    fn duplicates_and_jumps() {
        let mut j = JitterBuffer::new(1);
        j.push(0, 0, pkt(0));
        j.push(0, 0, pkt(0));
        j.push(1, F, Bytes::new());
        assert_eq!(j.stats().duplicates, 1);
        assert_eq!(j.stats().packets, 1);
        j.push(1, 1000 * F, pkt(9));
        assert_eq!(j.stats().starts, 2);
        assert_eq!(id(&j.next_slot()), Some(9));
    }
}
