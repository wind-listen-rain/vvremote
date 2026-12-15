//! 按线路测速结果选画质，以及串流期间按送达率判断线路好坏。全部是纯计算，不碰网络和子进程。
//!
//! ## 码率怎么选（“自动”模式，2026-12-03 起）
//!
//! - 测速上限 = 用户设定的最高码率 × [`PROBE_HEADROOM`]（1.5，与平滑发送的倍数相同），这样平滑发送用的速率本身被测过。
//! - 码率 B = min(最高码率, **干净速率** ÷ [`PACE_FACTOR`])，不低于 [`FLOOR_KBPS`]。干净速率是测速里从最低档起
//!   连续不明显丢包（每档丢包不超过约 2%）的最高一档（见 vv-agent 的 `probe/estimate.rs`）。
//!   被控端按 R = 1.5 × B 平滑发送画面数据（见 [`PACE_FACTOR`]），所以 R 正好落在测得的干净速率以内。
//!   由来：2026-12-03 在一条真实的跨境线路上，测速报“至少 26 Mbps”，旧规则（测得速度 × 0.6，跑满上限就用最高码率）
//!   选了 20 Mbps；而这条线路均匀发送 15 Mbps 已丢 2.3%、20 Mbps 丢 5.4%，Sunshine 成批突发时 5～9 Mbps 就丢帧 30%～84%。
//!   单次测速每档只有约 100 毫秒，样本少、结果会抖，所以这里不再额外放宽。
//! - 码率太低、撑不起所选的分辨率和帧率时（见 [`min_kbps`] 的表），先逐级降分辨率（最低 720P），
//!   再降帧率（最低 30 帧）。
//! - 测速的可信度是“不确定”时（例如测速期间路径变了、只收到很少的包）：这台电脑最近有“证明过的码率”就用它，
//!   没有就再打 [`UNSURE_FACTOR`]（0.7）折。
//! - 最后用这台电脑最近几次串流的结果封顶，见下面的“记住的结果”。
//!
//! ## 记住的结果（每台电脑最近 8 次、30 天以内，见 [`History`]）
//!
//! 测速只有约 1.2 秒，有些线路对短促的突发放行、对持续流量限速，测速看不出来；所以每次串流结束时记下真正有信息量的结果：
//! - **顺利**：以某个码率连续串流至少 [`CLEAN_MIN_SECS`]（60）秒，没有降画质、拥堵的时间不到 10%。
//!   记下码率和画面方向实际流量的 90 百分位。“证明过的码率” = min(码率, 实际流量 ÷ [`WIRE_OVERHEAD`])——
//!   画面静止时 Sunshine 远发不到所给码率，那次只证明了实际发出的那么多。
//! - **降过**：因持续拥堵降低了画质。记下当时的码率和被控端当时实际的发送速率（接收速率 ÷ 送达率）。
//!   “失败的码率” = min(码率, 发送速率 ÷ [`WIRE_OVERHEAD`])。
//!
//! 规则（只看同一种路径——直连或中转——的结果；不知道路径的也算）：
//! - 最近 [`LOWERED_RECENT_SECS`]（14 天）内有“降过”、而且之后没有哪次“顺利”证明过不低于那个失败的码率：
//!   自动码率不超过 失败的码率 × [`LOWER_FACTOR`]（0.7），不论测速怎么说（测速可能没看出限速）。
//! - 测速“不确定”时用最近证明过的最高码率（之后又在不高于它的码率上降过的不算）。
//! - 固定码率不受影响（用户明确指定的）。
//!
//! ## 线路好坏（串流期间）
//!
//! 用被控端每秒报告的发送计数算出“画面方向”近 3 秒的送达率（见 vv-agent 的 `LinkQuality`）：
//! 丢失少于 [`UNSTABLE_LOSS`] 为“线路良好”，少于 [`CONGESTED_LOSS`] 为“线路不稳”，否则“线路拥堵”。
//! 拥堵持续 [`SUSTAIN`]，或“不稳或拥堵”持续 [`UNSTABLE_SUSTAIN`]，就建议（或按设置自动）降低画质重连。
//! 平滑发送之后正常应接近 0 丢包，所以长时间的 2%～8% 也说明码率偏高。
//! 只算有流量的统计窗口（被控端这段时间发出至少 [`MIN_SAMPLE_PACKETS`] 个数据报），并且每次（重新）打开画面后的
//! [`START_GRACE`] 内不判断（见 [`CongestionWatch`]）。

use std::time::{Duration, Instant};

use vv_agent::ProbeResult;

use crate::stream::{
    BitrateMode, DisplayMode, FPS_CHOICES, LinkOutcome, OutcomeKind, Resolution, StreamSettings,
};
use vv_agent::Confidence;

/// 平滑发送的速率 R = 画面码率 B × 这个倍数（主控端在启动 Moonlight 之前下发给被控端）。
///
/// Moonlight 的码率 B 是 Sunshine 画面加纠错的总量（约等于 B）；1.5 倍让一个平均大小的帧在约 11 毫秒内发完
/// （60 帧时一帧间隔 16.7 毫秒），留出追赶大帧（关键帧、画面突变）的余量，又把瞬时速率压在 B 的 1.5 倍以内。
pub const PACE_FACTOR: f64 = 1.5;

/// 测速前等路径稳定的时间（`auto` 策略下 iroh 打通直连后才切过去）：一般最多等 1.5 秒。
pub const PATH_SETTLE_MAX: Duration = Duration::from_millis(1500);
/// 双方网络“容易直连”时最多等这么久：打洞多半会成，只是可能要几秒才打通，免得测到中转路径上去、
/// 按中转的速度选了码率。一旦打通直连就立即继续，所以只有确实可能切到直连、又还没切过去时才多等。
pub const PATH_SETTLE_MAX_LIKELY_DIRECT: Duration = Duration::from_secs(6);

/// 按双方网络的判断（`Controller::direct_outlook`）决定最多等多久路径稳定。
pub fn path_settle_max(outlook: Option<vv_agent::DirectOutlook>) -> Duration {
    match outlook {
        Some(vv_agent::DirectOutlook::Good) => PATH_SETTLE_MAX_LIKELY_DIRECT,
        _ => PATH_SETTLE_MAX,
    }
}
/// 测速上限相对用户设定的最高码率的倍数：与 [`PACE_FACTOR`] 相同，平滑发送的速率本身被测过。
pub const PROBE_HEADROOM: f64 = PACE_FACTOR;
/// 自动码率的下限（kbps）。再低的话画面基本不能看，Moonlight 也不建议更低。
pub const FLOOR_KBPS: u32 = 1000;
/// 降低画质重连时，新码率最多是原来的这个比例（保证真的降下来）。
pub const LOWER_FACTOR: f64 = 0.7;
/// 固定码率模式下，干净速率低于 设定码率 × 这个倍数（即平滑发送的速率）时，开始串流前提醒一次。
pub const FIXED_WARN_FACTOR: f64 = PACE_FACTOR;
/// 丢失比例达到这个值算“线路不稳”。
pub const UNSTABLE_LOSS: f64 = 0.02;
/// 丢失比例达到这个值算“线路拥堵”。
pub const CONGESTED_LOSS: f64 = 0.08;
/// 拥堵持续多久才建议（或自动）降低画质。
pub const SUSTAIN: Duration = Duration::from_secs(6);
/// “不稳或拥堵”持续多久也建议（或自动）降低画质。平滑发送之后正常应接近 0 丢包，
/// 长时间 2%～8% 的丢包说明码率偏高（真实线路上 15 Mbps 丢 2.3%、20 Mbps 丢 5.4% 时画面已经明显卡）。
pub const UNSTABLE_SUSTAIN: Duration = Duration::from_secs(15);
/// 一个统计窗口（约 3 秒）里被控端至少发出这么多个数据报，才算“有流量”、参与判断。
/// 约等于 1 Mbps 画面 1 秒的量；Moonlight 重启期间或画面完全静止时达不到。
pub const MIN_SAMPLE_PACKETS: u64 = 100;
/// 每次（重新）打开画面后多久内不判断线路：Moonlight 启动、握手的几秒没有画面，送达率窗口里也还留着重开之前的数据。
pub const START_GRACE: Duration = Duration::from_secs(5);
/// 每次连接最多自动降低几次画质。
pub const MAX_AUTO_LOWER: u32 = 2;
/// 线路上的平均流量约是名义码率的这么多倍（Sunshine 默认 20% 纠错，加声音、包头和隧道开销约 5%）。
pub const WIRE_OVERHEAD: f64 = 1.26;
/// 测速“不确定”、又没有证明过的码率时，码率再乘这个数。
pub const UNSURE_FACTOR: f64 = 0.7;
/// 连续串流多久才算“顺利”（秒）。
pub const CLEAN_MIN_SECS: u32 = 60;
/// “顺利”的串流里，拥堵的统计窗口最多占多少。
pub const CLEAN_MAX_CONGESTED: f64 = 0.10;
/// “降过”在多久之内有效（秒，14 天）。
pub const LOWERED_RECENT_SECS: u64 = 14 * 86_400;

/// 某个分辨率、帧率下“还能看”的最低码率（kbps）。H.264/HEVC 编码桌面内容的经验值，偏宽松：
///
/// | 分辨率 | 30 帧 | 60 帧 | 120 帧 |
/// |---|---|---|---|
/// | 720P | 1 | 2 | 3 |
/// | 1080P | 2.5 | 4 | 6 |
/// | 2K（1440P） | 4 | 7 | 10 |
/// | 4K | 8 | 14 | 20 |
///
/// （单位 Mbps；其它帧率按最接近的一列。）
pub fn min_kbps(res: Resolution, fps: u32) -> u32 {
    let col = match fps {
        0..=45 => 0,
        46..=90 => 1,
        _ => 2,
    };
    let row: [u32; 3] = match res {
        Resolution::P720 => [1000, 2000, 3000],
        Resolution::P1080 => [2500, 4000, 6000],
        Resolution::P1440 => [4000, 7000, 10_000],
        Resolution::P2160 => [8000, 14_000, 20_000],
    };
    row[col]
}

fn lower_res(r: Resolution) -> Option<Resolution> {
    match r {
        Resolution::P720 => None,
        Resolution::P1080 => Some(Resolution::P720),
        Resolution::P1440 => Some(Resolution::P1080),
        Resolution::P2160 => Some(Resolution::P1440),
    }
}

fn lower_fps(f: u32) -> Option<u32> {
    FPS_CHOICES.iter().rev().copied().find(|&c| c < f)
}

/// 码率撑不起时，先降分辨率（最低 720P）、再降帧率（最低 30 帧），直到够用或降无可降。
pub fn fit(res: Resolution, fps: u32, kbps: u32) -> (Resolution, u32) {
    let (mut r, mut f) = (res, fps);
    while min_kbps(r, f) > kbps {
        match lower_res(r) {
            Some(x) => r = x,
            None => break,
        }
    }
    while min_kbps(r, f) > kbps {
        match lower_fps(f) {
            Some(x) => f = x,
            None => break,
        }
    }
    (r, f)
}

/// 一次串流实际使用的画质。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamPlan {
    pub resolution: Resolution,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub display_mode: DisplayMode,
}

/// 码率的写法：整数 Mbps 不带小数，其余保留一位。
pub fn mbps_text(kbps: u32) -> String {
    let m = kbps as f64 / 1000.0;
    if kbps.is_multiple_of(1000) {
        format!("{m:.0} Mbps")
    } else {
        format!("{m:.1} Mbps")
    }
}

impl StreamPlan {
    /// 按设置原样（不测速，或对方不支持测速时）。
    pub fn from_settings(s: &StreamSettings) -> Self {
        Self {
            resolution: s.resolution,
            fps: s.fps,
            bitrate_kbps: s.limit_mbps() * 1000,
            display_mode: s.display_mode,
        }
    }

    /// 例如“720P · 60 帧 · 2.3 Mbps”。
    pub fn summary(&self) -> String {
        format!(
            "{} · {} 帧 · {}",
            self.resolution.label(),
            self.fps,
            mbps_text(self.bitrate_kbps)
        )
    }
}

/// 选画质的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub plan: StreamPlan,
    /// 要告诉用户的话（例如“测得网速约 3.9 Mbps，已自动改用 …”“可能带不动设定的码率”），没有就是 `None`。
    pub notice: Option<String>,
    /// 写进日志的理由。
    pub reason: String,
}

/// 画面码率对应的平滑发送速率（kbps）。
pub fn pace_kbps(bitrate_kbps: u32) -> u32 {
    (bitrate_kbps as f64 * PACE_FACTOR).round() as u32
}

/// 由干净速率算码率（kbps）：干净速率 ÷ [`PACE_FACTOR`]。
fn by_clean(clean_kbps: u32) -> u32 {
    (clean_kbps as f64 / PACE_FACTOR) as u32
}

/// 用普通人能懂的话说明网络为什么不够快（显示在界面上），例如“测得网速约 3.9 Mbps”
/// “网速超过 22.6 Mbps 就开始丢数据”。测速的原始数字（干净速率、每档丢包）只写进日志。
fn narrow_reason(r: &ProbeResult) -> String {
    if !r.at_least {
        format!("测得网速约 {}", mbps_text(nearest100(r.estimate_kbps)))
    } else if r.clean_kbps == 0 {
        "网络不稳，测速时一直在丢数据".to_string()
    } else if let Some(k) = r.lossy_from_kbps {
        format!("网速超过 {} 就开始丢数据", mbps_text(nearest100(k)))
    } else {
        "网络较慢".to_string()
    }
}

/// 测速的情况。
#[derive(Debug, Clone)]
pub enum ProbeOutcome {
    Measured(ProbeResult),
    /// 对方版本较旧，不支持测速。
    Unsupported,
    /// 测速没成功（附原因）。
    Failed(String),
}

/// 由记住的结果得出的两个数（名义码率，kbps）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    /// 最近证明过的最高码率。
    pub proven_kbps: Option<u32>,
    /// 最近在某个码率上降过、之后没被证明：自动码率不超过这个数。
    pub cap_kbps: Option<u32>,
    /// 给日志看的说明。
    pub text: Option<String>,
}

fn proven_of(o: &LinkOutcome) -> u32 {
    if o.wire_kbps == 0 {
        return 0;
    }
    o.bitrate_kbps
        .min((o.wire_kbps as f64 / WIRE_OVERHEAD) as u32)
}

fn failed_of(o: &LinkOutcome) -> u32 {
    if o.wire_kbps == 0 {
        return o.bitrate_kbps;
    }
    o.bitrate_kbps
        .min((o.wire_kbps as f64 / WIRE_OVERHEAD) as u32)
        .max(1)
}

impl History {
    /// 由一台电脑记住的结果算出来。`relay`：这次走的是不是中转（`None` 为不知道，所有结果都算）。
    pub fn from_outcomes(outcomes: &[LinkOutcome], relay: Option<bool>, now: u64) -> Self {
        let same_path = |o: &&LinkOutcome| match (o.relay, relay) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let v: Vec<&LinkOutcome> = outcomes
            .iter()
            .filter(same_path)
            .filter(|o| now.saturating_sub(o.at) <= crate::stream::OUTCOMES_MAX_AGE)
            .collect();
        let clean = |o: &&&LinkOutcome| o.kind == OutcomeKind::Clean;
        // 只认开着平滑发送时的“降过画质”：没有平滑（旧版本，或对方不支持）时的拥堵多半是成批突发造成的，
        // 不代表线路窄（2026-12-03 实测：v5 留下的一条记录把 v6 的码率压到了 1.3 Mbps）。
        let lowered = |o: &&&LinkOutcome| o.kind == OutcomeKind::Lowered && o.paced == Some(true);
        // 失败的码率：最近 14 天内降过，并且之后没有哪次顺利证明过不低于它。
        let cap = v
            .iter()
            .filter(lowered)
            .filter(|l| now.saturating_sub(l.at) <= LOWERED_RECENT_SECS)
            .filter(|l| {
                !v.iter()
                    .filter(clean)
                    .any(|c| c.at > l.at && proven_of(c) >= failed_of(l))
            })
            .map(|l| failed_of(l))
            .min();
        // 证明过的码率：之后没有在不高于它的码率上降过。
        let proven = v
            .iter()
            .filter(clean)
            .filter(|c| {
                !v.iter()
                    .filter(lowered)
                    .any(|l| l.at > c.at && failed_of(l) <= proven_of(c))
            })
            .map(|c| proven_of(c))
            .filter(|&p| p > 0)
            .max();
        let cap_kbps = cap.map(|f| round100((f as f64 * LOWER_FACTOR) as u32));
        let mut parts = Vec::new();
        if let Some(p) = proven {
            parts.push(format!("最近顺利跑过 {}", mbps_text(round100(p))));
        }
        if let (Some(f), Some(c)) = (cap, cap_kbps) {
            parts.push(format!(
                "最近在 {} 上因拥堵降过画质，自动码率不超过 {}",
                mbps_text(round100(f)),
                mbps_text(c)
            ));
        }
        Self {
            proven_kbps: proven,
            cap_kbps,
            text: (!parts.is_empty()).then(|| parts.join("；")),
        }
    }
}

/// 一段串流期间的统计，结束时据此决定要不要记下“顺利”或“降过”。
#[derive(Debug, Default, Clone)]
pub struct SegmentLog {
    /// 每个统计窗口：（画面方向接收速率 kbps，丢失比例）。
    samples: Vec<(u32, Option<f64>)>,
}

impl SegmentLog {
    pub fn feed(&mut self, down_mbps: f64, loss: Option<f64>) {
        self.samples.push(((down_mbps * 1000.0) as u32, loss));
    }

    /// 正常结束时：够久、有送达率数据、拥堵很少，就是一次“顺利”。
    pub fn clean(
        &self,
        bitrate_kbps: u32,
        secs: u32,
        at: u64,
        relay: Option<bool>,
    ) -> Option<LinkOutcome> {
        if secs < CLEAN_MIN_SECS {
            return None;
        }
        let with_loss: Vec<(u32, f64)> = self
            .samples
            .iter()
            .filter_map(|&(d, l)| Some((d, l?)))
            .collect();
        if with_loss.len() * 2 < self.samples.len().max(1) || with_loss.is_empty() {
            return None;
        }
        let congested = with_loss
            .iter()
            .filter(|x| LineLevel::of(x.1) == LineLevel::Congested)
            .count();
        if congested as f64 > CLEAN_MAX_CONGESTED * with_loss.len() as f64 {
            return None;
        }
        let mut good: Vec<u32> = with_loss
            .iter()
            .filter(|x| LineLevel::of(x.1) == LineLevel::Good)
            .map(|x| x.0)
            .collect();
        if good.is_empty() {
            return None;
        }
        good.sort_unstable();
        let p90 = good[((good.len() - 1) as f64 * 0.9).round() as usize];
        Some(LinkOutcome {
            kind: OutcomeKind::Clean,
            bitrate_kbps,
            wire_kbps: p90,
            secs,
            at,
            relay,
            paced: None,
        })
    }

    /// 因拥堵降画质时：被控端当时的发送速率 ≈ 最近几个窗口的 接收速率 ÷ 送达率。
    pub fn lowered(
        &self,
        bitrate_kbps: u32,
        secs: u32,
        at: u64,
        relay: Option<bool>,
    ) -> LinkOutcome {
        let recent: Vec<f64> = self
            .samples
            .iter()
            .rev()
            .filter_map(|&(d, l)| {
                let l = l?;
                (l < 0.95).then(|| d as f64 / (1.0 - l))
            })
            .take(3)
            .collect();
        let wire = if recent.is_empty() {
            0
        } else {
            (recent.iter().sum::<f64>() / recent.len() as f64) as u32
        };
        LinkOutcome {
            kind: OutcomeKind::Lowered,
            bitrate_kbps,
            wire_kbps: wire,
            secs,
            at,
            relay,
            paced: None,
        }
    }
}

/// 按设置、测速结果和记住的结果决定这次的画质。
pub fn choose(s: &StreamSettings, probe: &ProbeOutcome, hist: &History) -> Choice {
    let base = StreamPlan::from_settings(s);
    let limit = s.limit_mbps() * 1000;
    let r = match probe {
        ProbeOutcome::Measured(r) => r,
        ProbeOutcome::Unsupported | ProbeOutcome::Failed(_) => {
            let why = match probe {
                ProbeOutcome::Failed(e) => format!("线路测速没成功（{e}）"),
                _ => "对方的版本较旧，不支持线路测速".to_string(),
            };
            if let (BitrateMode::Auto { .. }, Some(cap)) = (s.bitrate, hist.cap_kbps)
                && cap < limit
            {
                let plan = auto_plan(s, cap.max(FLOOR_KBPS));
                return Choice {
                    reason: format!(
                        "{why}；{}，使用 {}",
                        hist.text.clone().unwrap_or_default(),
                        plan.summary()
                    ),
                    notice: Some(format!(
                        "这台电脑最近因线路拥堵降过画质，这次直接用 {}",
                        plan.summary()
                    )),
                    plan,
                };
            }
            return Choice {
                reason: format!("{why}，按设置使用 {}", base.summary()),
                plan: base,
                notice: None,
            };
        }
    };
    match s.bitrate {
        BitrateMode::Fixed { mbps } => {
            let need = (mbps as f64 * 1000.0 * FIXED_WARN_FACTOR) as u32;
            let notice = (!r.clean_reached_ceiling && r.clean_kbps < need).then(|| {
                format!(
                    "{}，可能带不动设定的 {} Mbps，画面会卡。可以在“设置”里把码率改为“自动”。",
                    narrow_reason(r),
                    mbps
                )
            });
            Choice {
                reason: format!(
                    "固定码率 {mbps} Mbps，测得线路{}，{}",
                    describe_est(r),
                    r.clean_text()
                ),
                plan: base,
                notice,
            }
        }
        BitrateMode::Auto { .. } => {
            let mut why = Vec::new();
            let full = r.clean_reached_ceiling || by_clean(r.clean_kbps) >= limit;
            let mut kbps = if full {
                why.push(format!(
                    "测得线路{}，{}（可信度{}），够用设定的最高码率",
                    describe_est(r),
                    r.clean_text(),
                    r.confidence.label()
                ));
                limit
            } else {
                why.push(format!(
                    "测得线路{}，{}（可信度{}），码率取干净速率 ÷ {PACE_FACTOR}",
                    describe_est(r),
                    r.clean_text(),
                    r.confidence.label(),
                ));
                by_clean(r.clean_kbps).min(limit)
            };
            if r.confidence == Confidence::Uncertain {
                kbps = match hist.proven_kbps {
                    Some(p) => {
                        why.push(format!(
                            "测速不确定，改用最近顺利跑过的 {}",
                            mbps_text(round100(p))
                        ));
                        p.min(limit)
                    }
                    None => {
                        why.push(format!(
                            "测速不确定、也没有顺利跑过的记录，再打 {:.0} 折",
                            UNSURE_FACTOR * 10.0
                        ));
                        (kbps as f64 * UNSURE_FACTOR) as u32
                    }
                };
            }
            let mut capped = false;
            if let Some(cap) = hist.cap_kbps
                && kbps > cap
            {
                why.push(hist.text.clone().unwrap_or_else(|| "最近降过画质".into()));
                kbps = cap;
                capped = true;
            }
            let kbps = round100(kbps.min(limit).max(FLOOR_KBPS));
            if kbps == limit && full {
                return Choice {
                    reason: why.join("；"),
                    plan: base,
                    notice: None,
                };
            }
            let (res, fps) = fit(s.resolution, s.fps, kbps);
            let plan = StreamPlan {
                resolution: res,
                fps,
                bitrate_kbps: kbps,
                display_mode: s.display_mode,
            };
            let lowered = res != s.resolution || fps != s.fps;
            let notice = if capped {
                Some(format!(
                    "这台电脑最近因线路拥堵降过画质，这次用 {}",
                    plan.summary()
                ))
            } else if lowered {
                Some(format!(
                    "{}，已自动改用 {}",
                    narrow_reason(r),
                    plan.summary()
                ))
            } else if kbps < limit {
                Some(format!(
                    "{}，已自动把码率降到 {}",
                    narrow_reason(r),
                    mbps_text(kbps)
                ))
            } else {
                None
            };
            Choice {
                reason: format!(
                    "{}，最终 {}{}",
                    why.join("；"),
                    mbps_text(kbps),
                    if lowered {
                        format!(
                            "；{} 撑不起 {} · {} 帧，按画质表降为 {} · {} 帧",
                            mbps_text(kbps),
                            s.resolution.label(),
                            s.fps,
                            res.label(),
                            fps
                        )
                    } else {
                        String::new()
                    }
                ),
                plan,
                notice,
            }
        }
    }
}

/// 线路拥堵时降低画质：新码率按新的测速结果（干净速率 ÷ [`PACE_FACTOR`]）选，但最多是当前的 [`LOWER_FACTOR`]，不低于 [`FLOOR_KBPS`]。
/// 已经是最低画质（码率到底、分辨率和帧率都降无可降）时返回 `None`。
pub fn lower(current: &StreamPlan, probe: &ProbeOutcome) -> Option<StreamPlan> {
    let by_probe = match probe {
        ProbeOutcome::Measured(r) => by_clean(r.clean_kbps).max(1),
        _ => u32::MAX,
    };
    let cap = (current.bitrate_kbps as f64 * LOWER_FACTOR) as u32;
    let kbps = round100(by_probe.min(cap).max(FLOOR_KBPS));
    let (res, fps) = fit(current.resolution, current.fps, kbps);
    let next = StreamPlan {
        resolution: res,
        fps,
        bitrate_kbps: kbps,
        display_mode: current.display_mode,
    };
    (next != *current && kbps <= current.bitrate_kbps).then_some(next)
}

/// 自动模式下给定码率的画质（按画质表降分辨率和帧率）。
fn auto_plan(s: &StreamSettings, kbps: u32) -> StreamPlan {
    let kbps = round100(kbps);
    let (resolution, fps) = fit(s.resolution, s.fps, kbps);
    StreamPlan {
        resolution,
        fps,
        bitrate_kbps: kbps,
        display_mode: s.display_mode,
    }
}

fn round100(kbps: u32) -> u32 {
    (kbps / 100).max(1) * 100
}

/// 四舍五入到 0.1 Mbps（只用于显示测得的速度；选码率时一律往下取）。
fn nearest100(kbps: u32) -> u32 {
    (kbps + 50) / 100 * 100
}

fn describe_est(r: &ProbeResult) -> String {
    if r.at_least {
        format!("至少 {}", mbps_text(nearest100(r.estimate_kbps)))
    } else {
        format!("约 {}", mbps_text(nearest100(r.estimate_kbps)))
    }
}

/// 线路好坏的三档。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineLevel {
    Good,
    Unstable,
    Congested,
}

impl LineLevel {
    pub fn of(loss: f64) -> Self {
        if loss >= CONGESTED_LOSS {
            Self::Congested
        } else if loss >= UNSTABLE_LOSS {
            Self::Unstable
        } else {
            Self::Good
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Good => "线路良好",
            Self::Unstable => "线路不稳",
            Self::Congested => "线路拥堵，画面会卡",
        }
    }
}

/// 串流期间的一个统计样本（画面方向）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkSample {
    /// 丢失比例（0～1）。
    pub loss: f64,
    /// 这个窗口里被控端发出的数据报数。
    pub packets: u64,
}

impl LinkSample {
    /// 由送达率算出；没有送达率时为 `None`。
    pub fn of(q: &vv_agent::LinkQuality) -> Option<Self> {
        Some(Self {
            loss: 1.0 - q.incoming_delivery?,
            packets: q.incoming_sent,
        })
    }
}

/// 为什么要降低画质。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// 拥堵持续了 [`SUSTAIN`]。
    Congested,
    /// 不稳或拥堵持续了 [`UNSTABLE_SUSTAIN`]。
    Unstable,
}

impl Trigger {
    /// 给用户看的原因。
    pub fn text(self) -> &'static str {
        match self {
            Self::Congested => "线路持续拥堵",
            Self::Unstable => "线路持续不稳（丢包超过 2% 已有 15 秒）",
        }
    }
}

/// 线路变差是否已经持续够久。
///
/// 2026-12-03 实测的误触发：第一次自动降画质、重开画面后 6.7 秒，画面码率 0.0 Mbps、送达率 100% 时又报“线路持续拥堵”
/// 并再降一次。原因：降画质期间（停 Moonlight、重测线路，共几秒）积压的统计事件在重开之后才被处理，
/// 其中重开之前的拥堵样本让计时重新开始；之后 Moonlight 还在启动、没有流量，送达率为“未知”，
/// 而旧规则在“未知”时保留计时，6 秒一到就触发。现在：
/// - 每次（重新）打开画面时调用 [`CongestionWatch::restart`]，之后 [`START_GRACE`] 内的样本一律不算
///   （积压的旧事件、送达率窗口里重开之前的数据都落在这段时间里）；
/// - 没有送达率、或这个窗口里被控端发出的数据报少于 [`MIN_SAMPLE_PACKETS`]（没有画面流量）时清零计时，不会触发。
#[derive(Debug, Default)]
pub struct CongestionWatch {
    started: Option<Instant>,
    congested_since: Option<Instant>,
    bad_since: Option<Instant>,
}

impl CongestionWatch {
    /// 喂一个样本；该降低画质时返回原因。
    pub fn feed(&mut self, sample: Option<LinkSample>, now: Instant) -> Option<Trigger> {
        let in_grace = self
            .started
            .is_some_and(|t| now.saturating_duration_since(t) < START_GRACE);
        let sample = sample.filter(|s| s.packets >= MIN_SAMPLE_PACKETS);
        let level = match sample {
            Some(s) if !in_grace => LineLevel::of(s.loss),
            _ => {
                self.congested_since = None;
                self.bad_since = None;
                return None;
            }
        };
        match level {
            LineLevel::Good => {
                self.congested_since = None;
                self.bad_since = None;
                None
            }
            LineLevel::Unstable => {
                self.congested_since = None;
                let b = *self.bad_since.get_or_insert(now);
                (now.duration_since(b) >= UNSTABLE_SUSTAIN).then_some(Trigger::Unstable)
            }
            LineLevel::Congested => {
                let c = *self.congested_since.get_or_insert(now);
                let b = *self.bad_since.get_or_insert(now);
                if now.duration_since(c) >= SUSTAIN {
                    Some(Trigger::Congested)
                } else if now.duration_since(b) >= UNSTABLE_SUSTAIN {
                    Some(Trigger::Unstable)
                } else {
                    None
                }
            }
        }
    }

    /// 打开（或降低画质后重新打开）画面时调用：清零计时，之后 [`START_GRACE`] 内不判断。
    pub fn restart(&mut self, now: Instant) {
        self.started = Some(now);
        self.congested_since = None;
        self.bad_since = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只有双方网络“容易直连”时才多等路径稳定；其它情况（含还不知道）照旧 1.5 秒。
    #[test]
    fn path_settle_depends_on_outlook() {
        use vv_agent::DirectOutlook as O;
        assert_eq!(path_settle_max(Some(O::Good)), Duration::from_secs(6));
        for o in [Some(O::Fair), Some(O::Poor), Some(O::Unknown), None] {
            assert_eq!(path_settle_max(o), Duration::from_millis(1500), "{o:?}");
        }
    }

    fn probe_c(est: u32, at_least: bool, reached: bool, confidence: Confidence) -> ProbeOutcome {
        ProbeOutcome::Measured(ProbeResult {
            estimate_kbps: est,
            ceiling_kbps: 26_000,
            at_least,
            reached_ceiling: reached,
            confidence,
            delivered_kbps: None,
            rtt_ms: Some(250.0),
            jitter_ms: None,
            steps: Vec::new(),
            notes: Vec::new(),
            stopped_early: !at_least,
            elapsed_ms: 1500,
            packets_received: 500,
            bytes_received: 500_000,
            local_dropped: None,
            path: None,
            path_changed: false,
            clean_kbps: est,
            clean_reached_ceiling: reached,
            lossy_from_kbps: (!reached).then_some(est * 3 / 2),
        })
    }

    fn probe(est: u32, at_least: bool, reached: bool) -> ProbeOutcome {
        probe_c(est, at_least, reached, Confidence::Reliable)
    }

    fn choose(s: &StreamSettings, p: &ProbeOutcome) -> Choice {
        super::choose(s, p, &History::default())
    }

    fn auto(limit: u32) -> StreamSettings {
        StreamSettings {
            bitrate: BitrateMode::Auto { max_mbps: limit },
            ..Default::default()
        }
    }

    #[test]
    fn ceiling_reached_uses_limit() {
        let c = choose(&auto(20), &probe(26_000, true, true));
        assert_eq!(c.plan.bitrate_kbps, 20_000);
        assert_eq!(c.plan.resolution, Resolution::P1080);
        assert!(c.notice.is_none());
    }

    /// 第一次跨网络实测的那条约 3 Mbps 的线路。
    #[test]
    fn narrow_link_lowers_quality() {
        let c = choose(&auto(20), &probe(3_900, false, false));
        assert_eq!(c.plan.bitrate_kbps, 2_600);
        assert_eq!((c.plan.resolution, c.plan.fps), (Resolution::P720, 60));
        assert_eq!(
            c.notice.as_deref(),
            Some("测得网速约 3.9 Mbps，已自动改用 720P · 60 帧 · 2.6 Mbps")
        );
        let c = choose(&auto(20), &probe(2_800, false, false));
        assert_eq!(c.plan.bitrate_kbps, 1_800);
        assert_eq!((c.plan.resolution, c.plan.fps), (Resolution::P720, 30));
        // 很窄：到下限。
        let c = choose(&auto(20), &probe(600, false, false));
        assert_eq!(c.plan.bitrate_kbps, FLOOR_KBPS);
        assert_eq!((c.plan.resolution, c.plan.fps), (Resolution::P720, 30));
        // 中等：只降码率。
        let c = choose(&auto(20), &probe(12_000, false, false));
        assert_eq!(c.plan.bitrate_kbps, 8_000);
        assert_eq!((c.plan.resolution, c.plan.fps), (Resolution::P1080, 60));
        assert_eq!(
            c.notice.as_deref(),
            Some("测得网速约 12 Mbps，已自动把码率降到 8 Mbps")
        );
        // 没跑满上限但已超过用户上限（例如截止时间到了）：用上限。
        let c = choose(&auto(10), &probe(15_000, true, false));
        assert_eq!(c.plan.bitrate_kbps, 10_000);
    }

    #[test]
    fn fixed_mode_warns_but_keeps_value() {
        let s = StreamSettings {
            bitrate: BitrateMode::Fixed { mbps: 20 },
            ..Default::default()
        };
        let c = choose(&s, &probe(3_900, false, false));
        assert_eq!(c.plan.bitrate_kbps, 20_000);
        assert!(c.notice.unwrap().contains("带不动"));
        let c = choose(&s, &probe(26_000, true, true));
        assert!(c.notice.is_none());
        let c = choose(&s, &ProbeOutcome::Unsupported);
        assert_eq!(c.plan.bitrate_kbps, 20_000);
        assert!(c.reason.contains("不支持"));
    }

    #[test]
    fn lowering_always_goes_down_and_stops_at_floor() {
        let cur = StreamPlan::from_settings(&auto(20));
        let n = lower(&cur, &probe(3_900, false, false)).unwrap();
        assert_eq!(n.bitrate_kbps, 2_600);
        assert_eq!(n.resolution, Resolution::P720);
        // 测速说还很宽：也至少降到 70%。
        let n2 = lower(&cur, &probe(26_000, true, true)).unwrap();
        assert_eq!(n2.bitrate_kbps, 14_000);
        // 已经最低。
        let floor = StreamPlan {
            resolution: Resolution::P720,
            fps: 30,
            bitrate_kbps: FLOOR_KBPS,
            display_mode: DisplayMode::Windowed,
        };
        assert_eq!(lower(&floor, &probe(500, false, false)), None);
        // 测速失败也能降。
        assert!(lower(&cur, &ProbeOutcome::Failed("x".into())).is_some());
    }

    fn smp(loss: f64) -> Option<LinkSample> {
        Some(LinkSample {
            loss,
            packets: 1000,
        })
    }

    #[test]
    fn line_levels_and_sustain() {
        assert_eq!(LineLevel::of(0.0), LineLevel::Good);
        assert_eq!(LineLevel::of(0.03), LineLevel::Unstable);
        assert_eq!(LineLevel::of(0.5), LineLevel::Congested);
        let mut w = CongestionWatch::default();
        let t = Instant::now();
        let s = |x: u64| t + Duration::from_secs(x);
        assert_eq!(w.feed(smp(0.3), t), None);
        assert_eq!(w.feed(smp(0.3), s(3)), None);
        assert_eq!(w.feed(smp(0.3), s(6)), Some(Trigger::Congested));
        assert_eq!(w.feed(smp(0.01), s(7)), None);
        assert_eq!(w.feed(smp(0.3), s(8)), None);
        // 没有数据：不触发，并且清零计时。
        assert_eq!(w.feed(None, s(15)), None);
        assert_eq!(w.feed(smp(0.3), s(16)), None);
        assert_eq!(w.feed(smp(0.3), s(21)), None);
        assert_eq!(w.feed(smp(0.3), s(22)), Some(Trigger::Congested));
        // 不稳（2%～8%）持续 15 秒也触发；中间夹着拥堵也算在内。
        let mut w = CongestionWatch::default();
        assert_eq!(w.feed(smp(0.04), t), None);
        assert_eq!(w.feed(smp(0.10), s(5)), None);
        assert_eq!(w.feed(smp(0.03), s(10)), None);
        assert_eq!(w.feed(smp(0.05), s(14)), None);
        assert_eq!(w.feed(smp(0.05), s(15)), Some(Trigger::Unstable));
        // 一个良好的窗口就重新计时。
        let mut w = CongestionWatch::default();
        assert_eq!(w.feed(smp(0.05), t), None);
        assert_eq!(w.feed(smp(0.01), s(8)), None);
        assert_eq!(w.feed(smp(0.05), s(9)), None);
        assert_eq!(w.feed(smp(0.05), s(20)), None);
        assert_eq!(w.feed(smp(0.05), s(24)), Some(Trigger::Unstable));
        // 包太少（没有画面流量）的窗口不算。
        let mut w = CongestionWatch::default();
        let few = Some(LinkSample {
            loss: 0.5,
            packets: MIN_SAMPLE_PACKETS - 1,
        });
        for i in 0..20 {
            assert_eq!(w.feed(few, s(i)), None);
        }
    }

    /// 2026-12-03 的误触发：自动降画质、重开画面之后，先处理了降画质期间积压的旧统计（拥堵），
    /// 之后 Moonlight 还在启动、画面码率 0、送达率未知或只有很少的包；6.7 秒时不应判为拥堵。
    #[test]
    fn restart_does_not_trigger_on_stale_or_idle_samples() {
        let t = Instant::now();
        let mut w = CongestionWatch::default();
        // 第一段串流：拥堵 6 秒，触发降低。
        w.restart(t);
        let ms = |x: u64| t + Duration::from_millis(x);
        assert_eq!(w.feed(smp(0.4), ms(6_000)), None);
        assert_eq!(w.feed(smp(0.4), ms(12_000)), Some(Trigger::Congested));
        // 停 Moonlight、重测线路约 3 秒，再重开画面。
        let r = ms(15_000);
        w.restart(r);
        // 积压的旧事件（拥堵）在重开后立即被处理。
        assert_eq!(w.feed(smp(0.4), r + Duration::from_millis(5)), None);
        assert_eq!(w.feed(smp(0.4), r + Duration::from_millis(10)), None);
        // Moonlight 启动中：没有送达率，或者只有几个包。
        for i in 1..=4 {
            assert_eq!(w.feed(None, r + Duration::from_secs(i * 2)), None);
        }
        assert_eq!(
            w.feed(
                Some(LinkSample {
                    loss: 0.0,
                    packets: 3
                }),
                r + Duration::from_millis(6_700)
            ),
            None
        );
        // 宽限期内即使有流量、丢得多也不算（送达率窗口里还有重开之前的数据）。
        let mut w2 = CongestionWatch::default();
        w2.restart(r);
        assert_eq!(w2.feed(smp(0.4), r + Duration::from_secs(1)), None);
        assert_eq!(w2.feed(smp(0.4), r + Duration::from_secs(4)), None);
        assert_eq!(w2.feed(smp(0.4), r + Duration::from_secs(5)), None);
        assert_eq!(w2.feed(smp(0.4), r + Duration::from_secs(10)), None);
        assert_eq!(
            w2.feed(smp(0.4), r + Duration::from_secs(11)),
            Some(Trigger::Congested)
        );
    }

    /// 平滑发送的速率是码率的 1.5 倍；测速上限与之相同。
    #[test]
    fn pace_rate_and_ceiling() {
        assert_eq!(pace_kbps(6_000), 9_000);
        assert_eq!(PROBE_HEADROOM, PACE_FACTOR);
        // 真实线路上七组测速的干净速率（见 vv-agent 的 real_clean_rate_from_a_cross_border_link）对应的码率：
        // 22.6 → 15 Mbps，16 → 10.6 Mbps，11.3 → 7.5 Mbps，都低于旧规则的 20 Mbps。
        for (clean, want) in [(22_627, 15_000), (16_000, 10_600), (11_314, 7_500)] {
            let mut p = probe(clean, true, false);
            if let ProbeOutcome::Measured(r) = &mut p {
                r.estimate_kbps = 26_000;
                r.reached_ceiling = true;
            }
            let c = choose(&auto(20), &p);
            assert_eq!(c.plan.bitrate_kbps, want, "{}", c.reason);
            assert!(
                c.notice
                    .as_deref()
                    .is_some_and(|n| n.contains("就开始丢数据")),
                "{:?}",
                c.notice
            );
        }
    }

    #[test]
    fn fit_table() {
        assert_eq!(
            fit(Resolution::P2160, 120, 50_000),
            (Resolution::P2160, 120)
        );
        assert_eq!(fit(Resolution::P2160, 60, 9_000), (Resolution::P1440, 60));
        assert_eq!(fit(Resolution::P1080, 120, 4_500), (Resolution::P720, 120));
        assert_eq!(fit(Resolution::P1080, 60, 1_500), (Resolution::P720, 30));
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;
    const DAY: u64 = 86_400;

    /// 没开平滑发送时（旧版本留下的记录，或对方不支持）的“降过画质”不作为码率上限。
    #[test]
    fn unpaced_lowering_does_not_cap() {
        for paced in [None, Some(false)] {
            let mut l = o(OutcomeKind::Lowered, 14_000, 2_516, 0);
            l.paced = paced;
            let h = History::from_outcomes(&[l], Some(false), NOW);
            assert_eq!(h.cap_kbps, None, "{paced:?} {h:?}");
        }
        let h = History::from_outcomes(
            &[o(OutcomeKind::Lowered, 14_000, 2_516, 0)],
            Some(false),
            NOW,
        );
        assert!(h.cap_kbps.is_some());
    }

    fn o(kind: OutcomeKind, bitrate: u32, wire: u32, days_ago: u64) -> LinkOutcome {
        LinkOutcome {
            kind,
            bitrate_kbps: bitrate,
            wire_kbps: wire,
            secs: 300,
            at: NOW - days_ago * DAY,
            relay: Some(false),
            paced: Some(true),
        }
    }

    fn auto20() -> StreamSettings {
        StreamSettings {
            bitrate: BitrateMode::Auto { max_mbps: 20 },
            ..Default::default()
        }
    }

    fn measured(est: u32, at_least: bool, reached: bool, c: Confidence) -> ProbeOutcome {
        ProbeOutcome::Measured(ProbeResult {
            estimate_kbps: est,
            ceiling_kbps: 26_000,
            at_least,
            reached_ceiling: reached,
            confidence: c,
            delivered_kbps: None,
            rtt_ms: None,
            jitter_ms: None,
            steps: Vec::new(),
            notes: Vec::new(),
            stopped_early: false,
            elapsed_ms: 1400,
            packets_received: 1000,
            bytes_received: 1_000_000,
            local_dropped: None,
            path: None,
            path_changed: false,
            clean_kbps: est,
            clean_reached_ceiling: reached,
            lossy_from_kbps: (!reached).then_some(est * 3 / 2),
        })
    }

    /// 2026-12-02 那条线路：20 Mbps 码率下 Sunshine 实际发 10 Mbps、丢 75%，降过画质；之后测速却说“至少 26”
    /// （突发放行、持续限速时测速看不出来）。这次不能再从 20 Mbps 开始。
    #[test]
    fn recent_lowering_caps_even_a_clean_probe() {
        let h = History::from_outcomes(
            &[o(OutcomeKind::Lowered, 20_000, 10_000, 1)],
            Some(false),
            NOW,
        );
        // 失败的码率 = min(20, 10 ÷ 1.26) ≈ 7.9 Mbps，上限 = 其 70% ≈ 5.5 Mbps。
        assert_eq!(h.cap_kbps, Some(5_500));
        assert_eq!(h.proven_kbps, None);
        let c = choose(
            &auto20(),
            &measured(26_000, true, true, Confidence::Reliable),
            &h,
        );
        assert_eq!(c.plan.bitrate_kbps, 5_500, "{}", c.reason);
        assert!(c.notice.unwrap().contains("降过画质"));
        assert!(c.reason.contains("降过画质"), "{}", c.reason);
        // 测速本身比上限还低：按测速。
        let c = choose(
            &auto20(),
            &measured(3_000, false, false, Confidence::Reliable),
            &h,
        );
        assert_eq!(c.plan.bitrate_kbps, 2_000);
        // 测速失败时也封顶。
        let c = choose(&auto20(), &ProbeOutcome::Failed("x".into()), &h);
        assert_eq!(c.plan.bitrate_kbps, 5_500);
    }

    /// 之后一次顺利的会话证明了更高的码率：不再封顶。太旧（超过 14 天）的“降过”也不再算。
    #[test]
    fn later_proof_or_age_lifts_the_cap() {
        let v = [
            o(OutcomeKind::Lowered, 20_000, 10_000, 5),
            o(OutcomeKind::Clean, 12_000, 11_000, 2),
        ];
        let h = History::from_outcomes(&v, Some(false), NOW);
        assert_eq!(h.cap_kbps, None, "{h:?}");
        assert_eq!(h.proven_kbps, Some(8_730));
        let old = [o(OutcomeKind::Lowered, 20_000, 10_000, 15)];
        assert_eq!(
            History::from_outcomes(&old, Some(false), NOW).cap_kbps,
            None
        );
        // 只看同一种路径：中转上降过，不限制直连。
        let mut relay = o(OutcomeKind::Lowered, 4_000, 5_000, 1);
        relay.relay = Some(true);
        assert_eq!(
            History::from_outcomes(&[relay], Some(false), NOW).cap_kbps,
            None
        );
        assert_eq!(
            History::from_outcomes(&[relay], Some(true), NOW).cap_kbps,
            Some(2_700)
        );
    }

    /// 测速“不确定”：有证明过的码率就用它，没有就再打 7 折；证明过的码率之后又降过的不算。
    #[test]
    fn unsure_probe_leans_on_proven_rate() {
        let h = History::from_outcomes(&[o(OutcomeKind::Clean, 6_000, 5_000, 3)], None, NOW);
        assert_eq!(h.proven_kbps, Some(3_968));
        let c = choose(
            &auto20(),
            &measured(26_000, true, false, Confidence::Uncertain),
            &h,
        );
        assert_eq!(c.plan.bitrate_kbps, 3_900, "{}", c.reason);
        let c = choose(
            &auto20(),
            &measured(10_000, false, false, Confidence::Uncertain),
            &History::default(),
        );
        assert_eq!(c.plan.bitrate_kbps, 4_600, "{}", c.reason);
        // 可靠的测速不受“证明过的码率”影响。
        let c = choose(
            &auto20(),
            &measured(10_000, false, false, Confidence::Reliable),
            &h,
        );
        assert_eq!(c.plan.bitrate_kbps, 6_600);
        let v = [
            o(OutcomeKind::Clean, 6_000, 5_000, 3),
            o(OutcomeKind::Lowered, 4_000, 4_000, 1),
        ];
        let h = History::from_outcomes(&v, None, NOW);
        assert_eq!(h.proven_kbps, None);
        assert_eq!(h.cap_kbps, Some(2_200));
    }

    #[test]
    fn segment_log_decides_clean_and_lowered() {
        let mut l = SegmentLog::default();
        for i in 0..40 {
            l.feed(if i % 5 == 0 { 6.0 } else { 2.0 }, Some(0.0));
        }
        let c = l.clean(20_000, 80, NOW, Some(false)).unwrap();
        assert_eq!((c.kind, c.wire_kbps), (OutcomeKind::Clean, 6_000));
        assert!(l.clean(20_000, 30, NOW, None).is_none(), "太短");
        let mut bad = l.clone();
        for _ in 0..10 {
            bad.feed(2.0, Some(0.5));
        }
        assert!(bad.clean(20_000, 100, NOW, None).is_none(), "拥堵太多");
        let mut nodata = SegmentLog::default();
        for _ in 0..40 {
            nodata.feed(5.0, None);
        }
        assert!(nodata.clean(20_000, 100, NOW, None).is_none(), "没有送达率");
        // 降画质时：接收 2.5 Mbps、丢 75% → 被控端发了约 10 Mbps。
        let mut low = SegmentLog::default();
        for _ in 0..5 {
            low.feed(2.5, Some(0.75));
        }
        let x = low.lowered(20_000, 12, NOW, None);
        assert_eq!((x.kind, x.wire_kbps), (OutcomeKind::Lowered, 10_000));
    }
}
