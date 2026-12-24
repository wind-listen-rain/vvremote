//! 线路测速：在隧道连上之后、开始串流之前，测一下“被控端 → 主控端”（画面方向）实际能跑多少。
//! 另有“持续发送测试”（见 [`sustain`]），排查线路是否对持续流量限速。
//!
//! ## 做法
//!
//! 主控端在控制通道里发 `ProbeStart`（各档速率、每档时长、包长——整个计划都由主控端决定，
//! 以后调参只需更新主控端），被控端按档位逐级提高发送速率，
//! 经隧道的**不可靠数据报**发出测速包（[`vv_proto::frame::ProbePacket`]：测速号、档位、序号、发送时刻），
//! 走的就是之后画面要走的那条路径。测速包有自己的数据报类型，不属于任何 Sunshine 端口，
//! 只交给正在进行的测速，从不转发给本地套接字；主控端没有请求测速时收到的测速包一律丢弃并计数。
//!
//! 计划：从 1 Mbps 起每档乘约 √2，到上限为止，**最后再重复一档上限**（让上限那一档也有一档可以确认，
//! 见 [`estimate`]）；每档时长让整次发送约 1.2 秒。重复的档位对旧版本的被控端也是合法的计划，
//! 所以不需要协商。
//!
//! 主控端按档统计送达率并判断拥堵，规则见 [`estimate`]：只有持续、越往上越跟不上的才算拥堵，
//! 单独一档的时延尖峰（远距离线路上的普通抖动）不影响结果。确认拥堵持续了
//! [`estimate::RELIABLE_STEPS`] 档后，主控端发 `ProbeStop` 提前结束。
//!
//! 本模块的计划、分析和调度只依赖控制通道句柄；收发测速包的函数用到 iroh 的连接。

mod estimate;
#[cfg(test)]
mod sim;
pub mod sustain;

use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use iroh::endpoint::Connection;
use tokio::sync::watch;
use vv_proto::frame::ProbePacket;
use vv_proto::session::probe_limits;

use crate::control::ControlHandle;
use crate::error::Error;
use crate::net::PathInfo;
use crate::pacer::{HighResTimer, Pacer, ProbeItem, ProbeSink};
use crate::stats::{Stats, inc};

use estimate::RELIABLE_STEPS;
pub use sustain::{SustainPlan, SustainReport, SustainSecond};

/// 第一档的速率（kbps）。再往下的线路连最低画质都撑不住，没必要测得更细。
pub const FIRST_STEP_KBPS: u32 = 1000;
/// 相邻两档的比例（约 √2）。
const STEP_RATIO: f64 = std::f64::consts::SQRT_2;
/// 整次测速的目标发送时长（毫秒），据此决定每档多长。
const TARGET_TOTAL_MS: u32 = 1200;
/// 每档时长的范围（毫秒）。
const STEP_MS_RANGE: (u32, u32) = (80, 150);
/// 上限那一档之后再重复几档上限。
const HOLD_STEPS: usize = 1;
/// 测速包长度：与 Moonlight 用 `--packet-size 1024` 时 Sunshine 发出的画面包经隧道后的大小相同。
pub const PACKET_SIZE: u16 = 1043;
/// 发完之后最多再等多久（毫秒），给在途的包和 `ProbeDone` 留时间。总时长 = 计划时长（约 1.2 秒）+ 这个。
const TAIL_WAIT_MS: u32 = 800;

/// 一次测速的计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbePlan {
    /// 各档速率（kbps），从低到高（最后几档可以相同）。
    pub steps_kbps: Vec<u32>,
    /// 每档时长（毫秒）。
    pub step_ms: u32,
    /// 测速包长度（字节，整个数据报）。
    pub packet_size: u16,
}

impl ProbePlan {
    /// 从 [`FIRST_STEP_KBPS`] 起每档乘约 √2，到 `ceiling_kbps` 为止，再重复一档上限；
    /// 每档时长让整次发送约 1.2 秒（每档 80～150 毫秒）。
    pub fn for_ceiling(ceiling_kbps: u32) -> Self {
        let ceiling = ceiling_kbps.clamp(100, probe_limits::MAX_KBPS);
        let mut steps = Vec::new();
        let mut r = FIRST_STEP_KBPS as f64;
        while (r as u32) < ceiling && (r * 1.1) < ceiling as f64 {
            steps.push(r.round() as u32);
            r *= STEP_RATIO;
        }
        steps.truncate(probe_limits::MAX_STEPS - 1 - HOLD_STEPS);
        steps.extend(std::iter::repeat_n(ceiling, 1 + HOLD_STEPS));
        let n = steps.len() as u32;
        let step_ms = (TARGET_TOTAL_MS / n).clamp(STEP_MS_RANGE.0, STEP_MS_RANGE.1);
        Self {
            steps_kbps: steps,
            step_ms,
            packet_size: PACKET_SIZE,
        }
    }

    /// 最高一档（上限）。
    pub fn ceiling_kbps(&self) -> u32 {
        self.steps_kbps.iter().copied().max().unwrap_or(0)
    }

    /// 计划的发送时长（毫秒）。
    pub fn total_ms(&self) -> u32 {
        self.step_ms * self.steps_kbps.len() as u32
    }

    /// 第 `k` 档按计划要发的包数。
    pub fn planned_packets(&self, k: usize) -> u32 {
        let bits = self.steps_kbps[k] as u64 * self.step_ms as u64;
        (bits / (8 * self.packet_size.max(1) as u64)) as u32
    }

    /// 整次测速按计划要发的字节数。
    pub fn planned_bytes(&self) -> u64 {
        (0..self.steps_kbps.len())
            .map(|k| self.planned_packets(k) as u64 * self.packet_size as u64)
            .sum()
    }

    /// 被控端检查主控端发来的计划是否在允许的范围内。
    pub fn validate(&self) -> Result<(), String> {
        use probe_limits::*;
        if self.steps_kbps.is_empty() || self.steps_kbps.len() > MAX_STEPS {
            return Err(format!("档位数应为 1～{MAX_STEPS}"));
        }
        if !(MIN_STEP_MS..=MAX_STEP_MS).contains(&self.step_ms) {
            return Err(format!("每档时长应为 {MIN_STEP_MS}～{MAX_STEP_MS} 毫秒"));
        }
        if self.total_ms() > MAX_TOTAL_MS {
            return Err(format!("总时长不能超过 {MAX_TOTAL_MS} 毫秒"));
        }
        if self.steps_kbps.iter().any(|&r| r == 0 || r > MAX_KBPS) {
            return Err("速率超出范围".into());
        }
        if !(MIN_PACKET..=MAX_PACKET).contains(&self.packet_size) {
            return Err(format!("包长应为 {MIN_PACKET}～{MAX_PACKET} 字节"));
        }
        if self.planned_bytes() > MAX_BYTES {
            return Err("总数据量过大".into());
        }
        Ok(())
    }

    /// 发送用的分段（速率 kbps，时长毫秒）。
    fn segments(&self) -> Vec<(u32, u32)> {
        self.steps_kbps.iter().map(|&r| (r, self.step_ms)).collect()
    }
}

/// 估计值的可信度（规则见 [`estimate`] 模块说明）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Confidence {
    /// 不确定：自动码率要更保守。
    Uncertain,
    /// 大致。
    Approximate,
    /// 可靠。
    Reliable,
}

impl Confidence {
    /// 可靠 / 大致 / 不确定。
    pub fn label(self) -> &'static str {
        match self {
            Self::Reliable => "可靠",
            Self::Approximate => "大致",
            Self::Uncertain => "不确定",
        }
    }

    /// 降一级。
    pub fn lower(self) -> Self {
        match self {
            Self::Reliable => Self::Approximate,
            _ => Self::Uncertain,
        }
    }
}

/// 一档的判断。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepMark {
    /// 跟得上。
    Clean,
    /// 这一档自己跟不上，但之后恢复了：判为抖动，忽略。
    Noise,
    /// 持续跟不上（确认的拥堵）。
    Congested,
    /// 最后一档跟不上，但后面没有档位可以确认。
    Unconfirmed,
    /// 还没看完，不参与判断。
    Unjudged,
}

impl StepMark {
    fn symbol(self) -> &'static str {
        match self {
            Self::Clean | Self::Unjudged => "",
            Self::Noise => "~",
            Self::Congested => "*",
            Self::Unconfirmed => "?",
        }
    }
}

/// 一档的测量结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeStep {
    /// 发送速率（kbps）。
    pub rate_kbps: u32,
    /// 发出的包数。
    pub sent: u32,
    /// 收到的包数。
    pub received: u32,
    /// 丢包率（0～1）。
    pub loss: f64,
    /// 这一档结束时的排队时延（毫秒，比最低两档多出的部分）；没收到包时为 `None`。
    pub queue_delay_ms: Option<f64>,
    /// 送达率：实际送达速率 ÷ 计划发送速率（含丢包和排队变长两方面）。
    pub delivery: f64,
    /// 这一档实际送达的速率（kbps）。
    pub delivered_kbps: u32,
    /// 判断。
    pub mark: StepMark,
    /// 丢包超过找干净速率用的阈值（见 [`estimate`] 模块说明），日志里标 `!`。
    pub over_loss: bool,
}

impl ProbeStep {
    /// 是否属于确认的拥堵。
    pub fn congested(&self) -> bool {
        self.mark == StepMark::Congested
    }
}

/// 测速结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeResult {
    /// 估计的可用速率（kbps，测速包整包计）。
    pub estimate_kbps: u32,
    /// 这次测速的上限（kbps，最高一档）。
    pub ceiling_kbps: u32,
    /// 没有确认的拥堵：估计值只是“至少这么多”。
    pub at_least: bool,
    /// 一直到上限都没有拥堵（线路至少能跑上限这么多）。
    pub reached_ceiling: bool,
    /// 可信度。
    pub confidence: Confidence,
    /// 拥堵后实际送达的速率（kbps）；没有确认的拥堵时为 `None`。
    pub delivered_kbps: Option<u32>,
    /// 往返时延（毫秒，隧道的估计值）。
    pub rtt_ms: Option<f64>,
    /// 抖动（毫秒）：没拥堵的各档之间排队时延变化的 90 百分位。
    pub jitter_ms: Option<f64>,
    /// 各档（只含实际发过的）。
    pub steps: Vec<ProbeStep>,
    /// 判断的依据和需要注意的地方（中文，写进日志）。
    pub notes: Vec<String>,
    /// 是否因拥堵提前停止。
    pub stopped_early: bool,
    /// 从发出请求到出结果用了多久（毫秒）。
    pub elapsed_ms: u32,
    /// 收到的测速包数和字节数。
    pub packets_received: u32,
    pub bytes_received: u64,
    /// 被控端因发送缓冲区满没发出的包数（新版本的被控端才报告；旧版本为 `None`）。
    pub local_dropped: Option<u32>,
    /// 测速开始时的路径（测的是哪一条）。
    pub path: Option<PathInfo>,
    /// 测速期间路径变了（类型或对端地址），结果不可信。
    pub path_changed: bool,
    /// 干净速率（kbps）：从最低档起连续不明显丢包的最高一档，自动码率由它决定（见 [`estimate`] 模块说明）。
    /// 第一档就丢包时为 0。
    pub clean_kbps: u32,
    /// 一直到上限都干净（干净速率只是“至少这么多”）。
    pub clean_reached_ceiling: bool,
    /// 从哪一档开始丢包超标或拥堵（kbps）；一直干净时为 `None`。
    pub lossy_from_kbps: Option<u32>,
}

pub(crate) fn mbps(kbps: u32) -> String {
    format!("{:.1}", kbps as f64 / 1000.0)
}

/// 各档明细的图例。
pub const STEPS_LEGEND: &str = "Mbps:丢包/排队时延/送达率，* 拥堵，~ 判为抖动（已忽略），? 最后一档异常未能确认，! 丢包超过 2%（干净速率到此为止，或判为偶发）";

impl ProbeResult {
    /// 干净速率的说明，例如“干净速率 16.0 Mbps（22.6 Mbps 起丢包）”。
    pub fn clean_text(&self) -> String {
        if self.clean_reached_ceiling {
            format!("干净速率至少 {} Mbps（已测到上限）", mbps(self.clean_kbps))
        } else if self.clean_kbps == 0 {
            "最低一档就丢包".to_string()
        } else {
            format!(
                "干净速率 {} Mbps{}",
                mbps(self.clean_kbps),
                self.lossy_from_kbps
                    .map_or(String::new(), |k| format!("（{} Mbps 起丢包）", mbps(k)))
            )
        }
    }

    /// 一行中文摘要。
    pub fn summary(&self) -> String {
        let est = if self.reached_ceiling {
            format!("至少 {} Mbps（已测到上限）", mbps(self.estimate_kbps))
        } else if self.at_least {
            format!("至少 {} Mbps", mbps(self.estimate_kbps))
        } else {
            format!("约 {} Mbps", mbps(self.estimate_kbps))
        };
        format!(
            "线路测速：{}；总速率 {est}，可信度{}，{}往返 {}，用时 {:.1} 秒，收到 {} 个测速包{}",
            self.clean_text(),
            self.confidence.label(),
            self.path
                .as_ref()
                .map_or(String::new(), |p| format!("测的是{}路径，", p.kind.label())),
            self.rtt_ms
                .map_or("未知".to_string(), |r| format!("{r:.0} 毫秒")),
            self.elapsed_ms as f64 / 1000.0,
            self.packets_received,
            if self.stopped_early {
                "（确认拥堵，提前停止）"
            } else {
                ""
            }
        )
    }

    /// 每档明细（排查用），例如“1.0:0%/0ms/100% … 8.0:31%/45ms/52%*”，图例见 [`STEPS_LEGEND`]。
    pub fn steps_text(&self) -> String {
        self.steps
            .iter()
            .map(|s| {
                format!(
                    "{}:{:.0}%/{}/{:.0}%{}{}",
                    mbps(s.rate_kbps),
                    s.loss * 100.0,
                    s.queue_delay_ms
                        .map_or("-".to_string(), |d| format!("{d:.0}ms")),
                    s.delivery.min(9.99) * 100.0,
                    s.mark.symbol(),
                    if s.over_loss { "!" } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// 依据和注意事项，一行。
    pub fn notes_text(&self) -> String {
        let mut v = self.notes.clone();
        if let Some(j) = self.jitter_ms {
            v.push(format!("抖动约 {j:.0} 毫秒"));
        }
        if let Some(d) = self.local_dropped.filter(|&d| d > 0) {
            v.push(format!("被控端发送缓冲区满、没发出 {d} 个"));
        }
        v.join("；")
    }
}

impl std::fmt::Display for ProbeResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.summary())
    }
}

// ---------------------------------------------------------------- 收集（主控端）

/// 收到的一个测速包。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rec {
    pub step: u8,
    pub seq: u32,
    pub send_us: u32,
    /// 收到时刻：收集器创建后的微秒数。
    pub recv_us: u64,
    pub len: u32,
}

/// 一次测速（或持续发送测试）的收集器。
#[derive(Debug)]
pub(crate) struct Collector {
    id: u32,
    t0: Instant,
    cap: usize,
    recs: Mutex<Vec<Rec>>,
}

impl Collector {
    fn new(id: u32, cap: usize) -> Self {
        Self {
            id,
            t0: Instant::now(),
            cap,
            recs: Mutex::new(Vec::with_capacity(4096)),
        }
    }

    fn snapshot(&self) -> Vec<Rec> {
        self.recs.lock().expect("锁中毒").clone()
    }

    /// 从第 `from` 个起新收到的。
    fn since(&self, from: usize) -> Vec<Rec> {
        let v = self.recs.lock().expect("锁中毒");
        v.get(from..).map(<[Rec]>::to_vec).unwrap_or_default()
    }
}

/// 主控端的“当前测速”槽位：数据报接收循环把测速包交到这里。
#[derive(Debug, Default)]
pub(crate) struct ProbeSlot(Mutex<Option<Arc<Collector>>>);

/// 一次测速最多收这么多包（防止对方乱发把内存撑大）。
const MAX_RECS: usize = 200_000;

impl ProbeSlot {
    /// 收进一个测速包；没有正在进行的测速、或测速号不对时返回 `false`（调用方计为拒收）。
    pub fn accept(&self, p: ProbePacket, len: usize) -> bool {
        let c = self.0.lock().expect("锁中毒").clone();
        let Some(c) = c.filter(|c| c.id == p.id) else {
            return false;
        };
        let recv_us = c.t0.elapsed().as_micros() as u64;
        let mut v = c.recs.lock().expect("锁中毒");
        if v.len() >= c.cap {
            return false;
        }
        v.push(Rec {
            step: p.step,
            seq: p.seq,
            send_us: p.send_us,
            recv_us,
            len: len as u32,
        });
        true
    }

    fn set(&self, c: Option<Arc<Collector>>) {
        *self.0.lock().expect("锁中毒") = c;
    }

    /// 是否有正在进行的测速。
    #[cfg(test)]
    pub fn busy(&self) -> bool {
        self.0.lock().expect("锁中毒").is_some()
    }

    /// 占用槽位；已被占用时返回 `None`。返回的守卫 drop 时释放。
    fn claim(&self, id: u32, cap: usize) -> Option<(Arc<Collector>, ClearOnDrop<'_>)> {
        let mut g = self.0.lock().expect("锁中毒");
        if g.is_some() {
            return None;
        }
        let c = Arc::new(Collector::new(id, cap));
        *g = Some(c.clone());
        Some((c, ClearOnDrop(self)))
    }
}

struct ClearOnDrop<'a>(&'a ProbeSlot);

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) {
        self.0.set(None);
    }
}

/// 被控端报告的发送情况。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProbeSent {
    /// 每档（每秒）送进隧道的包数。
    pub sent: Vec<u32>,
    /// 每档（每秒）因发送缓冲区满没送进去的包数。旧版本的被控端不报告（空）。
    pub dropped: Vec<u32>,
}

/// 被控端要执行的发送任务。
#[derive(Debug, Clone)]
pub(crate) enum ProbeJob {
    Ramp(ProbePlan),
    Sustain(SustainPlan),
}

// ---------------------------------------------------------------- 分析

/// 没有被控端报告时，按计划和收到的包估算每档发出的包数（最后一档可能只发了一部分）。
fn guess_sent(plan: &ProbePlan, recs: &[Rec]) -> Vec<u32> {
    let Some(top) = recs.iter().map(|r| r.step as usize).max() else {
        return Vec::new();
    };
    let top = top.min(plan.steps_kbps.len() - 1);
    let step_us = plan.step_ms as u64 * 1000;
    (0..=top)
        .map(|k| {
            let full = plan.planned_packets(k);
            if k < top {
                return full;
            }
            let start = k as u64 * step_us;
            let last = recs
                .iter()
                .filter(|r| r.step as usize == k)
                .map(|r| r.send_us as u64)
                .max()
                .unwrap_or(start);
            let frac = ((last.saturating_sub(start)) as f64 / step_us as f64 + 0.05).min(1.0);
            (full as f64 * frac).ceil() as u32
        })
        .collect()
}

/// 前多少档已经可以判断：之后的档位里已经收到过包（发送时刻晚于这一档结束 30 毫秒以上）。
fn complete_steps(plan: &ProbePlan, recs: &[Rec]) -> usize {
    let step_us = plan.step_ms as u64 * 1000;
    let max_send = recs.iter().map(|r| r.send_us as u64).max().unwrap_or(0);
    let mut k = 0;
    while k < plan.steps_kbps.len() && (k as u64 + 1) * step_us + 30_000 <= max_send {
        k += 1;
    }
    k
}

/// 是否已经测够、可以叫停：拥堵已经确认并持续了 [`RELIABLE_STEPS`] 档。
fn should_stop(plan: &ProbePlan, recs: &[Rec]) -> bool {
    let judged = complete_steps(plan, recs);
    if judged < RELIABLE_STEPS {
        return false;
    }
    let sent: Vec<u32> = (0..judged).map(|k| plan.planned_packets(k)).collect();
    let e = estimate::analyze(&estimate::Input {
        plan,
        sent: &sent,
        recs,
        judged,
        truncated: false,
        reported: true,
    });
    e.congested_steps >= RELIABLE_STEPS
}

/// 汇总成结果。`report` 为被控端的报告（没等到时为 `None`）。
fn finish(
    plan: &ProbePlan,
    report: Option<ProbeSent>,
    recs: &[Rec],
    stopped_early: bool,
    elapsed: Duration,
    rtt_ms: Option<f64>,
) -> ProbeResult {
    let reported = report.is_some();
    let local_dropped = report
        .as_ref()
        .filter(|r| !r.dropped.is_empty())
        .map(|r| r.dropped.iter().sum());
    let sent = report.map_or_else(|| guess_sent(plan, recs), |r| r.sent);
    // 被控端已报告结束时所有发过的档位都能判断；否则只判断已看完的（最后一档总算看完）。
    let judged = if reported {
        sent.len()
    } else {
        complete_steps(plan, recs).max(sent.len().saturating_sub(1))
    };
    let e = estimate::analyze(&estimate::Input {
        plan,
        sent: &sent,
        recs,
        judged,
        truncated: stopped_early || !reported,
        reported,
    });
    let mut uniq: Vec<u32> = recs.iter().map(|r| r.seq).collect();
    uniq.sort_unstable();
    uniq.dedup();
    ProbeResult {
        estimate_kbps: e.estimate_kbps,
        ceiling_kbps: plan.ceiling_kbps(),
        at_least: e.at_least,
        reached_ceiling: e.reached_ceiling,
        confidence: e.confidence,
        delivered_kbps: e.delivered_kbps,
        rtt_ms,
        jitter_ms: e.jitter_ms,
        steps: e.steps,
        notes: e.notes,
        stopped_early,
        elapsed_ms: elapsed.as_millis() as u32,
        packets_received: uniq.len() as u32,
        bytes_received: recs.iter().map(|r| r.len as u64).sum(),
        local_dropped,
        path: None,
        path_changed: false,
        clean_kbps: e.clean_kbps,
        clean_reached_ceiling: e.clean_reached_ceiling,
        lossy_from_kbps: e.lossy_from_kbps,
    }
}

// ---------------------------------------------------------------- 调度（主控端）

/// 主控端：经控制通道请求测速，收集、判断、必要时提前叫停，返回结果。
///
/// `path` 返回当前路径；开始和结束时各取一次，记下测的是哪条路径，路径变了就把结果标成“不确定”。
/// 总用时不超过 计划时长 + 0.8 秒（计划时长约 1.2 秒，最长约 2 秒）。对方声明支持却一直不回应时返回错误。
pub(crate) async fn measure(
    control: &ControlHandle,
    slot: &ProbeSlot,
    plan: &ProbePlan,
    path: impl Fn() -> Option<PathInfo>,
) -> Result<ProbeResult, Error> {
    let id: u32 = rand::random();
    let Some((collector, _clear)) = slot.claim(id, MAX_RECS) else {
        return Err(Error::ProbeFailed("上一次测速还没有结束".into()));
    };
    let path_start = path();
    let t0 = Instant::now();
    let mut done = control.probe_start(id, plan)?;
    let deadline = t0 + Duration::from_millis((plan.total_ms() + TAIL_WAIT_MS) as u64);
    let mut stop_sent = false;
    let mut report: Option<ProbeSent> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_judged = 0;
    loop {
        tokio::select! {
            r = &mut done => {
                match r {
                    Ok(Ok(sent)) => report = Some(sent),
                    Ok(Err(e)) => return Err(Error::ProbeFailed(format!("对方拒绝了测速（{e}）"))),
                    Err(_) => return Err(Error::NotConnected),
                }
                // 在途的测速包（与这条消息走同一条路径）再等一小会儿。
                tokio::time::sleep(Duration::from_millis(30)).await;
                break;
            }
            _ = tick.tick() => {
                if Instant::now() >= deadline {
                    break;
                }
                if stop_sent {
                    continue;
                }
                // 只在又看完一档时才重新判断。
                let recs = collector.snapshot();
                let judged = complete_steps(plan, &recs);
                if judged > last_judged {
                    last_judged = judged;
                    if should_stop(plan, &recs) {
                        stop_sent = true;
                        control.probe_stop(id);
                    }
                }
            }
        }
    }
    control.probe_forget(id);
    if report.is_none() {
        // 没等到报告：请对方停下（它可能还在发）。
        control.probe_stop(id);
    }
    let recs = collector.snapshot();
    if recs.is_empty() {
        return Err(Error::ProbeFailed(if report.is_some() {
            "一个测速包都没有收到".into()
        } else {
            "对方没有响应测速".into()
        }));
    }
    let path_end = path();
    let mut r = finish(
        plan,
        report,
        &recs,
        stop_sent,
        t0.elapsed(),
        path_end.as_ref().map(|p| p.rtt_ms),
    );
    if let (Some(a), Some(b)) = (&path_start, &path_end)
        && (a.kind != b.kind || a.remote != b.remote)
    {
        r.path_changed = true;
        r.confidence = Confidence::Uncertain;
        r.notes.push(format!(
            "测速期间路径变了（{} {} → {} {}），结果不可信",
            a.kind.label(),
            a.remote,
            b.kind.label(),
            b.remote
        ));
    }
    r.path = path_start.or(path_end);
    Ok(r)
}

// ---------------------------------------------------------------- 发送（被控端）

/// 被控端：执行一个发送任务，直到发完或 `stop` 变为 `true`。
///
/// 测速（`Ramp`）自己控制节奏，不经过平滑发送；持续发送测试的“按帧突发”模式交给 `pacer`，
/// 和画面数据走同一条路径（主控端下发了平滑速率时也被平滑）。
pub(crate) async fn run_job(
    conn: &Connection,
    id: u32,
    job: &ProbeJob,
    stop: watch::Receiver<bool>,
    stats: &Stats,
    pacer: Option<&Pacer>,
) -> ProbeSent {
    // 发送期间提高计时精度（Windows 默认约 15.6 毫秒，测速包会变成一大批一大批地发，怕突发的线路上会多丢包）。
    let _hires = HighResTimer::begin();
    match (job, pacer) {
        (ProbeJob::Ramp(p), _) => {
            send_segments(conn, id, &p.segments(), p.packet_size, false, stop, stats).await
        }
        (ProbeJob::Sustain(p), Some(pacer)) if p.frame_fps > 0 => {
            send_frames(conn, pacer, id, p, stop).await
        }
        (ProbeJob::Sustain(p), _) => {
            send_segments(conn, id, &p.segments(), p.packet_size, true, stop, stats).await
        }
    }
}

/// 只尝试一次把一个数据报送进隧道（不排队等待），缓冲区满就算没送进去。与画面数据的处理方式相同。
pub(crate) fn try_send_datagram(conn: &Connection, b: bytes::Bytes) -> bool {
    let mut cx = Context::from_waker(Waker::noop());
    let mut fut = std::pin::pin!(conn.send_datagram_wait(b));
    matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(())))
}

/// 持续发送测试的“按帧突发”模式：每 1/帧率 秒把这一帧该发的包一次性交给 `pacer`（模拟 Sunshine 发一帧），
/// 平均速率与均匀模式相同。序号在真正送进隧道时才定（缺口就是网络丢包）；平滑队列积压过多丢掉的和
/// 发送缓冲区满没发出的都算“没发出”。
async fn send_frames(
    conn: &Connection,
    pacer: &Pacer,
    id: u32,
    plan: &SustainPlan,
    mut stop: watch::Receiver<bool>,
) -> ProbeSent {
    let sink = Arc::new(ProbeSink::default());
    let t0 = Instant::now();
    let total = Duration::from_millis(plan.duration_ms as u64);
    let frame = Duration::from_secs_f64(1.0 / plan.frame_fps.max(1) as f64);
    let pps = plan.kbps as f64 * 1000.0 / (8.0 * plan.packet_size.max(1) as f64);
    let mut planned = 0u64;
    let mut i = 0u32;
    loop {
        let at = frame * i;
        if at >= total || *stop.borrow() || conn.close_reason().is_some() {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep_until((t0 + at).into()) => {}
            r = stop.changed() => {
                if r.is_err() {
                    break;
                }
                continue;
            }
        }
        // 这一帧覆盖 [at, 下一帧)，把这段时间按速率该发的包一次交出去。
        let next = (frame * (i + 1)).min(total);
        let due = (pps * next.as_secs_f64()) as u64;
        let n = due.saturating_sub(planned) as usize;
        planned = due;
        let step = (at.as_millis() / 1000).min(255) as usize;
        sink.start_step(step);
        let send_us = t0.elapsed().as_micros() as u32;
        let items = (0..n)
            .map(|_| ProbeItem {
                id,
                step: step as u8,
                send_us,
                size: plan.packet_size as usize,
                sink: sink.clone(),
            })
            .collect();
        pacer.send_probes(items);
        i += 1;
    }
    // 队列里属于这次测试的包发完再报告（队列最多积压约 250 毫秒，再留些余量）。
    sink.wait_idle(Duration::from_millis(1500)).await;
    sink.take()
}

/// 按分段（速率 kbps，时长毫秒）发测速包，第 k 段的包档位为 k。返回每段发出和没发出的包数（只含开始过的段）。
///
/// 每 2 毫秒醒来一次，把“到现在为止按速率应该发出”的包补齐，所以计时器精度差（例如 Windows 上约 15 毫秒）
/// 时只是变成一小批一小批地发，平均速率不变——画面数据本来也是按帧成批发出的。
/// 发送缓冲区满时这个包算没发出（计入 `dropped`），与画面数据的处理方式相同。
/// `seq_on_success`：序号只在成功送进隧道时才加一（持续发送测试用，主控端据序号缺口算网络丢包）；
/// 否则每尝试一次加一（测速，与旧版本相同）。
async fn send_segments(
    conn: &Connection,
    id: u32,
    segs: &[(u32, u32)],
    packet_size: u16,
    seq_on_success: bool,
    mut stop: watch::Receiver<bool>,
    stats: &Stats,
) -> ProbeSent {
    let t0 = Instant::now();
    let mut out = ProbeSent::default();
    let mut seq = 0u32;
    let mut offset = Duration::ZERO;
    'segs: for (k, &(kbps, ms)) in segs.iter().enumerate() {
        let len = Duration::from_millis(ms as u64);
        let start = t0 + offset;
        let end = start + len;
        offset += len;
        let total = (kbps as u64 * ms as u64 / (8 * packet_size.max(1) as u64)) as u32;
        let mut n = 0u32;
        out.sent.push(0);
        out.dropped.push(0);
        loop {
            if *stop.borrow() || conn.close_reason().is_some() {
                break 'segs;
            }
            let now = Instant::now();
            let due = if now >= end {
                total
            } else {
                let el = now.saturating_duration_since(start).as_secs_f64();
                ((kbps as f64 * 1000.0 * el / (8.0 * packet_size as f64)) as u32).min(total)
            };
            let size = conn
                .max_datagram_size()
                .map_or(packet_size as usize, |m| m.min(packet_size as usize));
            while n < due {
                let p = ProbePacket {
                    id,
                    step: k.min(255) as u8,
                    seq,
                    send_us: t0.elapsed().as_micros() as u32,
                };
                n += 1;
                // 与画面数据相同：只尝试一次，缓冲区满就算没发出（不排队等待）。
                if try_send_datagram(conn, p.encode(size)) {
                    *out.sent.last_mut().expect("刚放进去") += 1;
                    inc(&stats.probe_tx);
                    seq += 1;
                } else {
                    *out.dropped.last_mut().expect("刚放进去") += 1;
                    if !seq_on_success {
                        seq += 1;
                    }
                }
            }
            if now >= end {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(2)) => {}
                _ = stop.changed() => {}
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_shapes() {
        let p = ProbePlan::for_ceiling(26_000);
        assert_eq!(p.steps_kbps.first(), Some(&1000));
        assert_eq!(p.ceiling_kbps(), 26_000);
        // 最后重复一档上限。
        let n = p.steps_kbps.len();
        assert_eq!(&p.steps_kbps[n - 2..], &[26_000, 26_000]);
        assert!(p.steps_kbps[..n - 1].windows(2).all(|w| w[1] > w[0]));
        assert!((1000..=1300).contains(&p.total_ms()), "{}", p.total_ms());
        p.validate().unwrap();
        let big = ProbePlan::for_ceiling(195_000);
        assert!(big.total_ms() <= 1500, "{}", big.total_ms());
        big.validate().unwrap();
        let tiny = ProbePlan::for_ceiling(800);
        assert_eq!(tiny.steps_kbps, vec![800, 800]);
        tiny.validate().unwrap();
        let mut bad = p.clone();
        bad.step_ms = 600;
        assert!(bad.validate().is_err());
        bad = p.clone();
        bad.steps_kbps = vec![2_000_000];
        assert!(bad.validate().is_err());
        bad = p.clone();
        bad.steps_kbps = vec![1000; 40];
        assert!(bad.validate().is_err());
    }

    /// 新计划在旧版本被控端的限制之内（旧版本只做这些检查，重复的档位它也接受）。
    #[test]
    fn new_plan_is_valid_for_old_hosts() {
        for c in [500, 1000, 4000, 26_000, 100_000, 400_000, 1_000_000] {
            let p = ProbePlan::for_ceiling(c);
            p.validate().unwrap_or_else(|e| panic!("{c}: {e}"));
            assert!(p.steps_kbps.len() <= probe_limits::MAX_STEPS);
        }
    }
}
