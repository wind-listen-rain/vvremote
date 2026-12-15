//! 由收到的测速包估计线路能跑多少。
//!
//! ## 为什么不再“看到一档异常就算拥堵”
//!
//! 2026-12-02 在一条真实的国际线路（往返 205～240 毫秒）上，同一条连接、同一条路径、20 秒内测了三次：
//! 16 Mbps、2 Mbps、26 Mbps（上限）。原因是旧规则只要某一档的排队时延比最低两档多 25 毫秒就判拥堵，
//! 而这条线路上偶尔会有某一档的时延突然高 30～40 毫秒、下一档（速率更高）又恢复正常——这是远距离线路的普通抖动，
//! 不是拥堵。真正的瓶颈不会这样：速率超过瓶颈之后，**每一档**都跟不上，而且越往上越跟不上。
//!
//! ## 现在的规则
//!
//! 1. **主要信号：实际送达速率跟不上发送速率。** 每档算“送达率”= 实际送达速率 ÷ 计划发送速率：
//!    `收到的包数 / 计划的包数 × 这一档的发送时长 / 这一档的到达时长`。
//!    到达时长 = 发送时长 + （这一档结束时的排队时延 − 上一档结束时的排队时延），
//!    “结束时的排队时延”取这一档最后 40% 的包（至少 3 个）单程时延的中位数，不受个别包的影响。
//!    丢包让分子变小，排队变长让分母变大，所以有缓冲的瓶颈（先排队）和限速器（直接丢）都表现为送达率下降；
//!    丢包率 1～3% 的随机丢包只让送达率降到 0.97～0.99。
//! 2. **必须持续。** 从第 k 档起算拥堵，要求：从 k 档到之后**每一个**已看完的档 j，k～j 合起来的送达率都低于
//!    [`DELIVERY_THRESHOLD`]（0.8）；去掉 k 这一档，k+1 到最后合起来也仍然低于 0.8；这样的档至少有
//!    [`CONFIRM_STEPS`]（2）个。合起来算时中间的排队时延互相抵消，只剩首尾之差，所以某一档时延突然升高、
//!    下一档又降回去，合起来的送达率就回到 1 附近，这一档记为“抖动”（日志里标 `~`），不影响结果；
//!    时延跳高之后停在那里（路径时延变了）也不算，因为去掉跳高的那一档，后面的档都跟得上。
//!    0.8 的来由：相邻两档差约 1.41 倍，发送速率比瓶颈高出一档时送达率约 0.71，低于 0.8；
//!    而实测线路上正常的相邻两档之间排队时延差不超过约 11 毫秒，约 100 毫秒一档时送达率不低于约 0.9。
//! 3. **估计值取送达速率的平台**：拥堵的最后（至多）[`PLATEAU_STEPS`]（3）档各自实际送达速率的中位数
//!    （偶数个时取偏小的），不超过拥堵开始那一档的发送速率。越往后越接近稳定状态（限速器的突发额度早已用完、
//!    瓶颈的队列早已排满），中位数不受某一档被抖动拉高或压低的影响。每档的送达速率有两种算法：
//!    按到达时长（受这一档首尾的时延抖动影响）；明显丢包（≥5%）的档还可以按收到的包数
//!    （发送速率 × 收到/计划，不受抖动影响，但缓冲还在变长时偏高）。这几档都明显丢包、合起来排队时延
//!    增长不到发送时长的 20%（缓冲已满或是限速器）时用后者；否则丢包的档取两者中较小的。
//! 4. **只出现在最后一档的异常不下结论。** 后面没有档位可以确认，这一档不算拥堵（日志里标 `?`），
//!    估计值取前一档（“至少”），可信度为“大致”。计划里最后一档重复一次上限（见
//!    [`super::ProbePlan::for_ceiling`]），就是为了让上限那一档也有一档可以确认。
//! 5. **排队时延只作佐证**：它已经体现在到达时长里；另外只用来写依据（“排队增加 45 毫秒”）和抖动大小。
//!
//! ## 可信度
//!
//! - 可靠：跑满上限且最多一档抖动；或拥堵持续了至少 [`RELIABLE_STEPS`]（3）档，且之后各档送达速率平稳
//!   （都在估计值的 0.7～1.4 倍之间）。
//! - 大致：拥堵只持续了 2 档，或各档不平稳；最后一档异常没法确认；没测到上限就结束了；两档以上抖动。
//! - 不确定：总共收到的包太少；第一档就跟不上；两档以上抖动、最后一档又异常没法确认；
//!   （由调用方判断）测速期间路径变了。
//! - 被控端没有报告结束（测速包数靠猜）、最低两档就丢包超过 10%：再降一级。
//!
//! ## 干净速率（2026-12-03 起，自动码率由它决定）
//!
//! 上面的“拥堵”判据只认送达率持续低于 0.8，看不见 2%～6% 的丢包。2026-12-03 在一条真实的跨境线路上，
//! 测速报“至少 26 Mbps，可靠”，而均匀发送 15 Mbps 已经丢 2.3%、20 Mbps 丢 5.4%（8 Mbps 才完全干净）。
//! 所以另算一个**干净速率**：从最低档起，连续满足“丢包不超标”的最高一档的速率。
//!
//! - 超标：这一档丢的包数 > max(1, [`CLEAN_LOSS`] × 发出的包数)。每档只有几十个包时丢 1 个不算超标。
//!   日志里标 `!`。
//! - 单独一档超标、下一档又不超标，并且这一档丢包不超过 [`NOISE_MAX_LOSS`]（4%）：当作偶发（随机丢了几个包），
//!   继续往上看；丢得更多，或者连续两档超标，或者超标的是最后一档（没法确认恢复），就到此为止。
//! - 例外：超标的一档丢得再多，只要后面紧跟着的 [`SPIKE_CLEAR_STEPS`]（3）档更高的速率全都不超标，也当作偶发。
//!   2026-12-03 从国内的云主机测国内校园网（均匀 20 Mbps 丢 0/23960，突发也不丢）：四次测速里有一次 8 Mbps 一档
//!   丢了 9%，之后 11.3 到 30 Mbps 五档全是 0%，按旧规则被报成“干净速率 5.7 Mbps”。更高的速率连着三档都干净，
//!   说明那一下不是速率造成的。
//! - 确认了拥堵时，只看拥堵开始之前的档，并且干净速率不超过拥堵后实际送达的速率（估计值）：
//!   限速器先放行一段突发，突发额度用完之前那几档看起来完全干净。
//! - 第一档就超标时干净速率为 0（自动码率取下限）。
//!
//! 单次测速每档只有 100 毫秒左右，样本少、结果会抖，所以自动码率在它的基础上再留余量（见 vv-desktop 的
//! `quality.rs`）。七组真实数据的回归测试在 `sim.rs`（`real_clean_rate_from_a_cross_border_link`）。

use super::{Confidence, ProbePlan, ProbeStep, Rec, StepMark, mbps};

/// 送达率低于这个值，这一档才算“跟不上”。
pub const DELIVERY_THRESHOLD: f64 = 0.80;
/// 每档末尾取多大比例的包来估计这一档结束时的排队时延。
const END_FRACTION: f64 = 0.4;
/// 估计排队时延至少用几个包。
const END_MIN_PACKETS: usize = 3;
/// 拥堵至少持续几档才算确认。
pub const CONFIRM_STEPS: usize = 2;
/// 持续几档以上（并且平稳）算可靠；也是提前叫停的条件。
pub const RELIABLE_STEPS: usize = 3;
/// 拥堵之后各档送达速率与估计值之比在这个范围内算平稳。
const PLATEAU_BAND: (f64, f64) = (0.7, 1.4);
/// 丢包达到这个比例（并比最低两档多 3 个百分点）的档，平台速率按收到的包数算。
const LOSSY_STEP: f64 = 0.05;
/// 拥堵的最后几档合起来，排队时延的增长不到发送时长的这个比例，就认为缓冲已满（或是限速器）。
const QUEUE_FULL_GROWTH: f64 = 0.2;
/// 估计值取拥堵的最后几档。
const PLATEAU_STEPS: usize = 3;
/// 最低两档丢包超过这个比例，结论降一级。
const BASE_LOSS_BAD: f64 = 0.10;
/// 总共收到的包少于这个数：不确定。
const MIN_PACKETS: usize = 30;
/// 干净速率：一档丢的包数超过 max(1, 这个比例 × 发出的包数) 就算超标。
pub const CLEAN_LOSS: f64 = 0.02;
/// 干净速率：单独一档超标、下一档恢复时，丢包不超过这个比例才当作偶发。
pub const NOISE_MAX_LOSS: f64 = 0.04;
/// 干净速率：超标的一档之后紧跟着这么多档（速率更高）全都不超标，不论它丢了多少都当作偶发。
pub const SPIKE_CLEAR_STEPS: usize = 3;

/// 这一档的丢包是否超过干净速率的阈值。
pub fn over_loss(sent: u32, received: u32) -> bool {
    let lost = sent.saturating_sub(received) as f64;
    lost > (CLEAN_LOSS * sent as f64).max(1.0)
}

/// 分析的输入。
pub(crate) struct Input<'a> {
    pub plan: &'a ProbePlan,
    /// 每档发出的包数（被控端报告的，或估算的）。只分析它覆盖的档。
    pub sent: &'a [u32],
    pub recs: &'a [Rec],
    /// 前多少档已经看完、可以参与判断。
    pub judged: usize,
    /// 最后一档可能只发了一部分（提前叫停，或没等到被控端的报告）。
    pub truncated: bool,
    /// 被控端报告了结束。
    pub reported: bool,
}

/// 分析的结果。
#[derive(Debug, Clone)]
pub(crate) struct Estimate {
    pub steps: Vec<ProbeStep>,
    /// 拥堵持续了几档（含开始那档；没有确认的拥堵时为 0）。
    pub congested_steps: usize,
    pub estimate_kbps: u32,
    pub at_least: bool,
    pub reached_ceiling: bool,
    pub delivered_kbps: Option<u32>,
    pub confidence: Confidence,
    pub notes: Vec<String>,
    pub jitter_ms: Option<f64>,
    /// 干净速率（kbps），见模块说明。
    pub clean_kbps: u32,
    /// 一直到上限都干净。
    pub clean_reached_ceiling: bool,
    /// 从哪一档开始丢包超标（或开始拥堵）；一直干净时为 `None`。
    pub lossy_from_kbps: Option<u32>,
}

/// 一档的中间量。
#[derive(Debug, Clone, Default)]
struct S {
    rate: u32,
    /// 实际发送时长（微秒）。
    dur: f64,
    /// 这段时长按计划应发的包数。
    planned: f64,
    sent: u32,
    recv: u32,
    bytes: u64,
    /// 这一档开始前、结束时的排队时延（微秒，相对全程最小单程时延）。
    q_before: Option<f64>,
    q_after: Option<f64>,
    /// 这一档自己测到的结束时排队时延（没收到包时为 `None`）。
    q_end: Option<f64>,
}

fn median(v: &mut [f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    Some(v[v.len() / 2])
}

/// a～b 档合起来：(送达率, 实际送达速率 kbps)。
fn cum(s: &[S], a: usize, b: usize) -> (f64, f64) {
    let r = &s[a..=b];
    let recv: f64 = r.iter().map(|x| x.recv as f64).sum();
    let planned: f64 = r.iter().map(|x| x.planned).sum();
    let dur: f64 = r.iter().map(|x| x.dur).sum();
    let bytes: u64 = r.iter().map(|x| x.bytes).sum();
    let dq = match (s[b].q_after, s[a].q_before) {
        (Some(e), Some(p)) => e - p,
        _ => 0.0,
    };
    let span = (dur + dq).max(dur * 0.25).max(1.0);
    let ratio = if planned > 0.0 {
        recv / planned * dur / span
    } else {
        1.0
    };
    (ratio, bytes as f64 * 8.0 * 1000.0 / span)
}

pub(crate) fn analyze(inp: &Input) -> Estimate {
    let plan = inp.plan;
    let step_us = plan.step_ms as f64 * 1000.0;
    let mut n = inp.sent.len().min(plan.steps_kbps.len());
    // 去重（同一序号只算一次），按档分组，按发送时刻排序。单程时延含未知的时钟差，以全程最小值为 0。
    let mut recs: Vec<Rec> = inp
        .recs
        .iter()
        .copied()
        .filter(|r| (r.step as usize) < n)
        .collect();
    recs.sort_by_key(|r| r.seq);
    recs.dedup_by_key(|r| r.seq);
    let owd = |r: &Rec| r.recv_us as i64 - r.send_us as i64;
    let base = recs.iter().map(owd).min().unwrap_or(0);
    let mut by_step: Vec<Vec<(f64, f64, u32)>> = vec![Vec::new(); n];
    for r in &recs {
        by_step[r.step as usize].push((r.send_us as f64, (owd(r) - base) as f64, r.len));
    }
    for v in &mut by_step {
        v.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    // 只发了一部分的最后一档：一个包都没收到就不分析它。
    if inp.truncated && n > 0 && by_step[n - 1].is_empty() {
        n -= 1;
        by_step.truncate(n);
    }
    let judged = inp.judged.min(n);

    let mut s: Vec<S> = Vec::with_capacity(n);
    for (k, pk) in by_step.iter().enumerate() {
        let full = plan.planned_packets(k).max(1) as f64;
        let start = k as f64 * step_us;
        let mut dur = step_us;
        if inp.truncated && k + 1 == n {
            let interval = step_us / full;
            let by_recv = pk.last().map_or(0.0, |p| p.0 - start + interval);
            let by_sent = step_us * inp.sent[k] as f64 / full;
            dur = by_recv.max(by_sent).clamp(interval, step_us);
        }
        let end_from = start + dur * (1.0 - END_FRACTION);
        let mut tail: Vec<f64> = pk.iter().filter(|p| p.0 >= end_from).map(|p| p.1).collect();
        if tail.len() < END_MIN_PACKETS {
            tail = pk.iter().rev().take(END_MIN_PACKETS).map(|p| p.1).collect();
        }
        s.push(S {
            rate: plan.steps_kbps[k],
            dur,
            planned: full * dur / step_us,
            sent: inp.sent[k].max(pk.len() as u32),
            recv: pk.len() as u32,
            bytes: pk.iter().map(|p| p.2 as u64).sum(),
            q_before: None,
            q_after: None,
            q_end: median(&mut tail),
        });
    }
    // 第 0 档开始时的排队时延：第 0 档最前面 40% 的包。
    let mut prev = by_step.first().and_then(|pk| {
        let until = step_us * END_FRACTION;
        let mut head: Vec<f64> = pk.iter().filter(|p| p.0 < until).map(|p| p.1).collect();
        if head.len() < END_MIN_PACKETS {
            head = pk.iter().take(END_MIN_PACKETS).map(|p| p.1).collect();
        }
        median(&mut head)
    });
    for x in &mut s {
        x.q_before = prev;
        if x.q_end.is_some() {
            prev = x.q_end;
        }
        x.q_after = prev;
    }

    // 每档自己的送达率，以及持续的拥堵。
    let own: Vec<(f64, f64)> = (0..n).map(|k| cum(&s, k, k)).collect();
    // 从 k 起到之后每一档合起来都跟不上；并且去掉 k 这一档，后面的也仍然跟不上
    // （否则只是 k 这一档时延跳高了一下、之后停在那里——那是路径时延变了，不是瓶颈）。
    let persistent = |k: usize| {
        (k..judged).all(|j| cum(&s, k, j).0 < DELIVERY_THRESHOLD)
            && (k + 1 >= judged || cum(&s, k + 1, judged - 1).0 < DELIVERY_THRESHOLD)
    };
    let first = (0..judged).find(|&k| persistent(k));
    let (onset, tail) = match first {
        Some(k) if judged - k >= CONFIRM_STEPS => (Some(k), None),
        Some(k) => (None, Some(k)),
        None => (None, None),
    };

    // 显示用的排队时延：相对最低两档结束时的中位数。
    let q_ref = {
        let mut v: Vec<f64> = s.iter().take(2).filter_map(|x| x.q_end).collect();
        median(&mut v).unwrap_or(0.0)
    };
    let mut steps: Vec<ProbeStep> = s
        .iter()
        .enumerate()
        .map(|(k, x)| {
            let mark = if k >= judged {
                StepMark::Unjudged
            } else if onset.is_some_and(|o| k >= o) {
                StepMark::Congested
            } else if tail.is_some_and(|t| k >= t) {
                StepMark::Unconfirmed
            } else if own[k].0 < DELIVERY_THRESHOLD {
                StepMark::Noise
            } else {
                StepMark::Clean
            };
            ProbeStep {
                rate_kbps: x.rate,
                sent: x.sent,
                received: x.recv,
                loss: if x.sent == 0 {
                    0.0
                } else {
                    1.0 - x.recv as f64 / x.sent as f64
                },
                queue_delay_ms: x.q_end.map(|q| (q - q_ref).max(0.0) / 1000.0),
                delivery: own[k].0,
                delivered_kbps: own[k].1.round() as u32,
                mark,
                over_loss: k < judged && over_loss(x.sent, x.recv),
            }
        })
        .collect();

    let mut notes = Vec::new();
    let noise: Vec<usize> = (0..n)
        .filter(|&k| steps[k].mark == StepMark::Noise)
        .collect();
    for &k in &noise {
        notes.push(format!(
            "{} Mbps 一档送达率 {:.0}%（排队 {}），之后恢复，判为抖动",
            mbps(s[k].rate),
            own[k].0 * 100.0,
            steps[k]
                .queue_delay_ms
                .map_or("-".to_string(), |d| format!("{d:.0} 毫秒"))
        ));
    }
    // 抖动：没拥堵的档里，相邻两档结束时排队时延之差的 90 百分位。
    let jitter_ms = {
        let mut v: Vec<f64> = (0..judged)
            .filter(|&k| matches!(steps[k].mark, StepMark::Clean | StepMark::Noise))
            .filter_map(|k| Some((s[k].q_after? - s[k].q_before?).abs() / 1000.0))
            .collect();
        v.sort_by(f64::total_cmp);
        (!v.is_empty()).then(|| v[((v.len() - 1) as f64 * 0.9).round() as usize])
    };

    let last = judged.saturating_sub(1);
    // 估计平台用的每档送达速率。按到达时长算的值会被这一档首尾的时延抖动拉高或压低；
    // 明显丢包的档另有一个不受抖动影响的算法：发送速率 × 收到/计划。它在缓冲已满的瓶颈和限速器上是准的，
    // 但缓冲还在变长时偏高（多出来的包排在队里，还没被丢）。
    let low_sent: u32 = s.iter().take(2).map(|x| x.sent).sum();
    let low_recv: u32 = s.iter().take(2).map(|x| x.recv).sum();
    let base_loss = if low_sent > 0 {
        (1.0 - low_recv as f64 / low_sent as f64).max(0.0)
    } else {
        0.0
    };
    let lossy = |j: usize| steps[j].loss >= (base_loss + 0.03).max(LOSSY_STEP);
    let by_count = |j: usize| s[j].rate as f64 * s[j].recv as f64 / s[j].planned.max(1.0);
    let plateau_rate = |j: usize| {
        if lossy(j) {
            by_count(j).min(own[j].1)
        } else {
            own[j].1
        }
    };
    let (estimate_kbps, at_least, reached_ceiling, delivered_kbps, mut confidence, congested_steps);
    if let Some(k) = onset {
        // 拥堵的最后（至多）三档实际送达速率的中位数：越往后越接近稳定状态（限速器的突发额度早已用完、
        // 瓶颈的队列早已排起来），某一档被抖动拉高或压低都不影响；只有两档时取较小的那个
        // （限速器在突发额度用完的那一档里送达得多一些）。
        // 这几档都明显丢包、而且合起来排队时延没怎么变长（缓冲已满或是限速器）：按收到的包数算；
        // 否则（缓冲还在变长）每档取两种算法中较小的。
        let from = judged - (judged - k).min(PLATEAU_STEPS);
        let win_dur: f64 = s[from..judged].iter().map(|x| x.dur).sum();
        let growth = match (s[last].q_after, s[from].q_before) {
            (Some(e), Some(p)) => e - p,
            _ => 0.0,
        };
        let full = (from..judged).all(lossy) && growth < QUEUE_FULL_GROWTH * win_dur;
        let mut run: Vec<f64> = (from..judged)
            .map(|j| if full { by_count(j) } else { plateau_rate(j) })
            .collect();
        run.sort_by(f64::total_cmp);
        let est = run[(run.len() - 1) / 2].min(s[k].rate as f64).max(0.0);
        let m = judged - k;
        let plateau_ok = (k + 1..judged).all(|j| {
            let r = plateau_rate(j) / est.max(1.0);
            (PLATEAU_BAND.0..=PLATEAU_BAND.1).contains(&r)
        });
        let sent_after: u32 = s[k..judged].iter().map(|x| x.sent).sum();
        let recv_after: u32 = s[k..judged].iter().map(|x| x.recv).sum();
        let loss_after = if sent_after > 0 {
            1.0 - recv_after as f64 / sent_after as f64
        } else {
            0.0
        };
        let queue_growth = match (s[last].q_after, s[k].q_before) {
            (Some(e), Some(p)) => (e - p) / 1000.0,
            _ => 0.0,
        };
        let mut basis = Vec::new();
        if loss_after >= 0.03 {
            basis.push(format!("丢包 {:.0}%", loss_after * 100.0));
        }
        if queue_growth >= 15.0 {
            basis.push(format!("排队增加 {queue_growth:.0} 毫秒"));
        }
        notes.push(format!(
            "从 {} Mbps 一档起持续 {m} 档跟不上（{}），按实际送达速率估计{}",
            mbps(s[k].rate),
            if basis.is_empty() {
                "送达率低".to_string()
            } else {
                basis.join("，")
            },
            if plateau_ok {
                ""
            } else {
                "；之后各档送达速率不平稳"
            }
        ));
        estimate_kbps = est.round() as u32;
        at_least = false;
        reached_ceiling = false;
        delivered_kbps = Some(estimate_kbps);
        congested_steps = m;
        confidence = if k == 0 {
            Confidence::Uncertain
        } else if m >= RELIABLE_STEPS && plateau_ok {
            Confidence::Reliable
        } else {
            Confidence::Approximate
        };
    } else if let Some(t) = tail {
        notes.push(format!(
            "最后 {} Mbps 一档送达率 {:.0}%，后面没有档位可以确认，不当作拥堵{}",
            mbps(s[t].rate),
            own[t].0 * 100.0,
            if t > 0 {
                "，估计值取前一档"
            } else {
                ""
            }
        ));
        congested_steps = 0;
        delivered_kbps = None;
        reached_ceiling = false;
        if t > 0 {
            estimate_kbps = s[t - 1].rate;
            at_least = true;
            confidence = Confidence::Approximate;
        } else {
            estimate_kbps = own[t].1.round() as u32;
            at_least = false;
            confidence = Confidence::Uncertain;
        }
    } else {
        // 没有拥堵：最高一档（已看完、真的收到过包的）就是“至少这么多”。
        let top = (0..judged).rev().find(|&k| s[k].recv > 0);
        estimate_kbps = top.map_or(0, |k| s[k].rate);
        at_least = true;
        congested_steps = 0;
        delivered_kbps = None;
        reached_ceiling = judged == plan.steps_kbps.len()
            && top.is_some_and(|k| s[k].rate == plan.ceiling_kbps());
        confidence = if !reached_ceiling {
            notes.push("没测到上限就结束了".into());
            Confidence::Approximate
        } else if noise.len() >= 2 {
            Confidence::Approximate
        } else {
            Confidence::Reliable
        };
    }
    if onset.is_none()
        && noise.len() >= 2
        && confidence == Confidence::Approximate
        && tail.is_some()
    {
        confidence = Confidence::Uncertain;
    }
    // 整体降级。
    let total_recv: usize = s.iter().map(|x| x.recv as usize).sum();
    if total_recv < MIN_PACKETS {
        notes.push(format!("只收到 {total_recv} 个测速包，太少"));
        confidence = Confidence::Uncertain;
    }
    if !inp.reported {
        notes.push("被控端没有报告结束，各档发出的包数是估算的".into());
        confidence = confidence.lower();
    }
    if base_loss > BASE_LOSS_BAD {
        notes.push(format!("最低两档就丢了 {:.0}% 的包", base_loss * 100.0));
        confidence = confidence.lower();
    }
    // 干净速率：从最低档起连续不超标的最高一档（拥堵开始之后的档不看）。
    let lim = onset.unwrap_or(judged);
    let mut clean_top: Option<usize> = None;
    let mut stop_at: Option<usize> = None;
    let mut k = 0;
    while k < lim {
        if !steps[k].over_loss {
            clean_top = Some(k);
            k += 1;
            continue;
        }
        let small = steps[k].loss <= NOISE_MAX_LOSS && k + 1 < lim && !steps[k + 1].over_loss;
        let spike = k + SPIKE_CLEAR_STEPS < lim
            && steps[k + 1..=k + SPIKE_CLEAR_STEPS]
                .iter()
                .all(|x| !x.over_loss);
        if small || spike {
            notes.push(format!(
                "{} Mbps 一档丢包 {:.1}%，下一档恢复，当作偶发",
                mbps(s[k].rate),
                steps[k].loss * 100.0
            ));
            k += 1;
            continue;
        }
        stop_at = Some(k);
        break;
    }
    if stop_at.is_none() && lim < judged {
        stop_at = Some(lim);
    }
    let mut clean_kbps = clean_top.map_or(0, |k| s[k].rate);
    if onset.is_some() {
        clean_kbps = clean_kbps.min(estimate_kbps);
    }
    let clean_reached_ceiling = stop_at.is_none()
        && judged == plan.steps_kbps.len()
        && clean_top.is_some_and(|k| s[k].rate == plan.ceiling_kbps());
    let lossy_from_kbps = stop_at.map(|k| s[k].rate);
    match stop_at {
        Some(k) if onset == Some(k) => notes.push(format!(
            "干净速率 {} Mbps：从 {} Mbps 一档起拥堵",
            mbps(clean_kbps),
            mbps(s[k].rate)
        )),
        Some(k) => notes.push(format!(
            "干净速率 {} Mbps：{} Mbps 一档丢包 {:.1}%（超过 {:.0}%）",
            mbps(clean_kbps),
            mbps(s[k].rate),
            steps[k].loss * 100.0,
            CLEAN_LOSS * 100.0
        )),
        None => {}
    }

    // 没看完的档不参与判断，但如果拥堵确认了，后面没看完的也标成拥堵更直观（它们只会更糟）。
    if let Some(k) = onset {
        for st in steps.iter_mut().skip(k) {
            if st.mark == StepMark::Unjudged {
                st.mark = StepMark::Congested;
            }
        }
    }
    Estimate {
        steps,
        congested_steps,
        estimate_kbps,
        at_least,
        reached_ceiling,
        delivered_kbps,
        confidence,
        notes,
        jitter_ms,
        clean_kbps,
        clean_reached_ceiling,
        lossy_from_kbps,
    }
}
