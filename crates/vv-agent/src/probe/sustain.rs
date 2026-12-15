//! 持续发送测试：被控端以固定速率发一段时间的测速包，主控端每秒算出实际送达速率、丢包和排队时延。
//!
//! 用途：线路测速只有约 1.2 秒、总共一两 MB，先放行一大段突发、之后才对持续流量限速的线路它看不出来
//! （2026-12-02 遇到过：1.5～3 Mbps 的画面流畅，8～10 Mbps 持续发送时丢 75% 的帧）。
//! 这个测试不需要画面，在 `vv` 命令行里连上之后输入 `sustain <Mbps> <秒>`。
//!
//! 协议：主控端发 `SustainStart`（对方在 `Hello` 里声明了 `sustain` 才发；旧版本的被控端不支持，
//! 主控端直接说明），被控端发的测速包“档位”是从 0 开始的秒数，序号只在成功送进隧道时才加一，
//! 所以主控端看序号的缺口就知道网络上丢了多少；被控端结束时在 `ProbeDone` 里报告每秒发出和没发出（缓冲区满）的包数。
//! 中途可以用 `ProbeStop` 叫停（主控端这边取消时也会自动发）。

use std::time::{Duration, Instant};

use vv_proto::session::{probe_limits, sustain_limits};

use super::{ProbeSent, ProbeSlot, Rec, mbps};
use crate::control::ControlHandle;
use crate::error::Error;

/// 持续发送测试的计划。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SustainPlan {
    /// 速率（kbps）。
    pub kbps: u32,
    /// 时长（毫秒）。
    pub duration_ms: u32,
    /// 包长（字节，整个数据报）。
    pub packet_size: u16,
    /// 按帧突发：每 1/`frame_fps` 秒把这一帧的包一次性交给隧道（模拟 Sunshine），并经过和画面数据
    /// 同一条平滑发送路径；0 为均匀发送。需要被控端支持平滑发送（`Hello` 里声明 `pace`）。
    pub frame_fps: u32,
}

/// 按帧突发时帧率的上限。
pub const MAX_FRAME_FPS: u32 = 240;

impl SustainPlan {
    /// `mbps` 的速率均匀地发 `secs` 秒，包长与测速相同。
    pub fn new(mbps: f64, secs: u32) -> Self {
        Self {
            kbps: (mbps.max(0.0) * 1000.0).round() as u32,
            duration_ms: secs.saturating_mul(1000),
            packet_size: super::PACKET_SIZE,
            frame_fps: 0,
        }
    }

    /// 改成按帧突发（每秒 `fps` 帧）。
    pub fn frames(self, fps: u32) -> Self {
        Self {
            frame_fps: fps,
            ..self
        }
    }

    /// 发送方式的说明，例如“均匀发送”“按帧突发（60 帧/秒，每帧约 12 个包）”。
    pub fn mode_text(&self) -> String {
        if self.frame_fps == 0 {
            "均匀发送".into()
        } else {
            format!(
                "按帧突发（{} 帧/秒，每帧约 {} 个包）",
                self.frame_fps,
                self.packets_per_second() / self.frame_fps.max(1)
            )
        }
    }

    /// 整个测试按计划发送的字节数。
    pub fn planned_bytes(&self) -> u64 {
        self.kbps as u64 * self.duration_ms as u64 / 8
    }

    /// 每秒按计划要发的包数。
    pub fn packets_per_second(&self) -> u32 {
        (self.kbps as u64 * 1000 / (8 * self.packet_size.max(1) as u64)) as u32
    }

    /// 两端都检查：在允许的范围内。
    pub fn validate(&self) -> Result<(), String> {
        use sustain_limits::*;
        if self.kbps == 0 || self.kbps > MAX_KBPS {
            return Err(format!("速率应为 0～{} Mbps", MAX_KBPS / 1000));
        }
        if !(MIN_MS..=MAX_MS).contains(&self.duration_ms) {
            return Err(format!("时长应为 {}～{} 秒", MIN_MS / 1000, MAX_MS / 1000));
        }
        if !(probe_limits::MIN_PACKET..=probe_limits::MAX_PACKET).contains(&self.packet_size) {
            return Err("包长超出范围".into());
        }
        if self.frame_fps > MAX_FRAME_FPS {
            return Err(format!("帧率应为 1～{MAX_FRAME_FPS}"));
        }
        if self.planned_bytes() > MAX_BYTES {
            return Err(format!(
                "总数据量过大（最多 {} MB，例如 30 Mbps 最多约 {} 秒）",
                MAX_BYTES / 1024 / 1024,
                MAX_BYTES * 8 / 30_000_000
            ));
        }
        Ok(())
    }

    /// 发送用的分段：每秒一段（最后一段可以不满一秒）。
    pub(crate) fn segments(&self) -> Vec<(u32, u32)> {
        let mut v = Vec::new();
        let mut left = self.duration_ms;
        while left > 0 {
            let ms = left.min(1000);
            v.push((self.kbps, ms));
            left -= ms;
        }
        v
    }
}

/// 一秒的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct SustainSecond {
    /// 第几秒（从 0 开始）。
    pub second: u32,
    /// 收到的包数。
    pub received: u32,
    /// 按序号推算对方这一秒送进隧道的包数（报告到了以后换成准确值）。
    pub expected: u32,
    /// 网络上丢失的比例（0～1）。
    pub loss: f64,
    /// 实际送达速率（kbps，按这一秒的包实际到达所用的时间算）。
    pub delivered_kbps: u32,
    /// 排队时延的中位数和 90 百分位（毫秒，相对第一秒的最小单程时延）。
    pub delay_p50_ms: f64,
    pub delay_p90_ms: f64,
}

impl SustainSecond {
    /// 例如“第 3 秒：送达 7.9 Mbps，丢包 0.4%（收 954/958），排队 2/6 毫秒”。
    pub fn line(&self) -> String {
        format!(
            "第 {:>2} 秒：送达 {:>5} Mbps，丢包 {:>5.1}%（收 {}/{}），排队 中位 {:.0} / 90% {:.0} 毫秒",
            self.second + 1,
            mbps(self.delivered_kbps),
            self.loss * 100.0,
            self.received,
            self.expected,
            self.delay_p50_ms,
            self.delay_p90_ms
        )
    }
}

/// 整个测试的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct SustainReport {
    pub plan: SustainPlan,
    pub seconds: Vec<SustainSecond>,
    /// 被控端报告的送进隧道的包数（没等到报告时为 `None`）。
    pub sent: Option<u32>,
    /// 被控端因发送缓冲区满没发出的包数。
    pub local_dropped: Option<u32>,
    /// 收到的包数。
    pub received: u32,
    /// 是否被叫停（用户取消）。
    pub stopped: bool,
    /// 用时（毫秒）。
    pub elapsed_ms: u32,
}

impl SustainReport {
    /// 平均送达速率（kbps）。
    pub fn avg_delivered_kbps(&self) -> u32 {
        if self.seconds.is_empty() {
            return 0;
        }
        (self
            .seconds
            .iter()
            .map(|s| s.delivered_kbps as u64)
            .sum::<u64>()
            / self.seconds.len() as u64) as u32
    }

    /// 总丢包（网络上）。
    pub fn loss(&self) -> f64 {
        let exp: u32 = match self.sent {
            Some(s) => s,
            None => self.seconds.iter().map(|s| s.expected).sum(),
        };
        if exp == 0 {
            0.0
        } else {
            (1.0 - self.received as f64 / exp as f64).max(0.0)
        }
    }

    /// 结论（中文，一句话）：全程畅通 / 一开始就跟不上 / 先畅通后持续丢包（像是对持续流量限速）/ 时好时坏。
    pub fn verdict(&self) -> String {
        const BAD: f64 = 0.05;
        let bad: Vec<bool> = self
            .seconds
            .iter()
            .map(|s| s.loss > BAD || s.delivered_kbps < self.plan.kbps * 8 / 10)
            .collect();
        if bad.is_empty() {
            return "没有收到数据".into();
        }
        let first_bad = bad.iter().position(|&b| b);
        match first_bad {
            None => format!(
                "全程畅通：{} Mbps 持续 {} 秒没有问题",
                mbps(self.plan.kbps),
                self.seconds.len()
            ),
            Some(0) if bad.iter().all(|&b| b) => format!(
                "从第 1 秒起就跟不上：这条线路持续跑不了 {} Mbps（实际约 {} Mbps）",
                mbps(self.plan.kbps),
                mbps(self.avg_delivered_kbps())
            ),
            Some(i) if bad[i..].iter().all(|&b| b) => {
                let later: Vec<&SustainSecond> = self.seconds[i..].iter().collect();
                let avg =
                    later.iter().map(|s| s.delivered_kbps as u64).sum::<u64>() / later.len() as u64;
                format!(
                    "前 {i} 秒畅通、第 {} 秒起持续跟不上（之后约 {} Mbps）：像是先放行一段突发、再对持续流量限速",
                    i + 1,
                    mbps(avg as u32)
                )
            }
            Some(_) => {
                let n = bad.iter().filter(|&&b| b).count();
                format!("时好时坏：{} 秒里有 {n} 秒丢包或送达不足", bad.len())
            }
        }
    }

    /// 摘要（多行）。
    pub fn summary(&self) -> String {
        format!(
            "持续发送 {} Mbps × {} 秒，{}{}：平均送达 {} Mbps，网络丢包 {:.1}%（收 {}{}），{}\n结论：{}",
            mbps(self.plan.kbps),
            self.plan.duration_ms / 1000,
            self.plan.mode_text(),
            if self.stopped {
                "（已中途停止）"
            } else {
                ""
            },
            mbps(self.avg_delivered_kbps()),
            self.loss() * 100.0,
            self.received,
            self.sent.map_or(String::new(), |s| format!(" / 发 {s}")),
            match self.local_dropped {
                Some(0) => "被控端全部发出".to_string(),
                Some(d) => format!("被控端发送缓冲区满、没发出 {d} 个（本端也跟不上这个速率）"),
                None => "被控端没有报告发送情况".to_string(),
            },
            self.verdict()
        )
    }
}

fn percentile(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

/// 由某一秒收到的包算出这一秒的结果。`prev_end_q`：上一秒结束时的排队时延（微秒）；`base`：最小单程时延。
fn second_stats(
    second: u32,
    recs: &[Rec],
    next_min_seq: Option<u32>,
    base: i64,
    prev_end_q: Option<f64>,
    seg_ms: u32,
) -> (SustainSecond, Option<f64>) {
    let mut seqs: Vec<u32> = recs.iter().map(|r| r.seq).collect();
    seqs.sort_unstable();
    seqs.dedup();
    let received = seqs.len() as u32;
    let expected = match (seqs.first(), seqs.last()) {
        (Some(&a), Some(&b)) => next_min_seq.filter(|&n| n > a).unwrap_or(b + 1) - a,
        _ => 0,
    }
    .max(received);
    let mut q: Vec<(f64, f64)> = recs
        .iter()
        .map(|r| {
            (
                r.send_us as f64,
                (r.recv_us as i64 - r.send_us as i64 - base) as f64,
            )
        })
        .collect();
    q.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut all: Vec<f64> = q.iter().map(|x| x.1).collect();
    let p50 = percentile(&mut all.clone(), 0.5);
    let p90 = percentile(&mut all, 0.9);
    // 这一秒结束时的排队时延：最后 20% 的包的中位数。
    let tail_n = (q.len() / 5).max(3).min(q.len());
    let mut tail: Vec<f64> = q[q.len() - tail_n..].iter().map(|x| x.1).collect();
    let end_q = (!tail.is_empty()).then(|| percentile(&mut tail, 0.5));
    let dur = seg_ms as f64 * 1000.0;
    let span = match (end_q, prev_end_q) {
        (Some(e), Some(p)) => (dur + e - p).max(dur * 0.25),
        _ => dur,
    };
    let bytes: u64 = recs.iter().map(|r| r.len as u64).sum();
    (
        SustainSecond {
            second,
            received,
            expected,
            loss: if expected == 0 {
                0.0
            } else {
                1.0 - received as f64 / expected as f64
            },
            delivered_kbps: (bytes as f64 * 8.0 * 1000.0 / span) as u32,
            delay_p50_ms: p50 / 1000.0,
            delay_p90_ms: p90 / 1000.0,
        },
        end_q.or(prev_end_q),
    )
}

/// 测试进行中取消（future 被丢弃）时请被控端停下。
struct StopOnDrop<'a> {
    control: &'a ControlHandle,
    id: u32,
    armed: bool,
}

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.control.probe_stop(self.id);
            self.control.probe_forget(self.id);
        }
    }
}

/// 一次持续发送测试最多收这么多包（60 秒 × 约 34 Mbps）。
const MAX_SUSTAIN_RECS: usize = 300_000;
/// 发完之后最多再等多久（毫秒）。
const SUSTAIN_TAIL_MS: u64 = 3000;
/// 某一秒的包迟迟不来时，最多等多久就先报告这一秒（毫秒，从这一秒按计划结束算起）。
const SECOND_GRACE_MS: u64 = 1500;

/// 主控端：请求持续发送测试，每算完一秒调用一次 `on_second`，结束后返回汇总。
pub(crate) async fn measure(
    control: &ControlHandle,
    slot: &ProbeSlot,
    plan: SustainPlan,
    mut on_second: impl FnMut(&SustainSecond),
) -> Result<SustainReport, Error> {
    plan.validate().map_err(Error::InvalidConfig)?;
    let id: u32 = rand::random();
    let Some((collector, _clear)) = slot.claim(id, MAX_SUSTAIN_RECS) else {
        return Err(Error::ProbeFailed("上一次测速还没有结束".into()));
    };
    let t0 = Instant::now();
    let mut done = control.sustain_start(id, &plan)?;
    let mut guard = StopOnDrop {
        control,
        id,
        armed: true,
    };
    let segs = plan.segments();
    let n = segs.len() as u32;
    let seg_end_us = |s: u32| -> u64 {
        segs[..=(s as usize)]
            .iter()
            .map(|x| x.1 as u64 * 1000)
            .sum()
    };
    let deadline = t0 + Duration::from_millis(plan.duration_ms as u64 + SUSTAIN_TAIL_MS);
    let mut recs: Vec<Rec> = Vec::new();
    let mut report: Option<ProbeSent> = None;
    let mut seconds: Vec<SustainSecond> = Vec::new();
    let mut base: Option<i64> = None;
    let mut prev_q: Option<f64> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let mut finished = false;
        tokio::select! {
            r = &mut done, if report.is_none() => {
                match r {
                    Ok(Ok(s)) => report = Some(s),
                    Ok(Err(e)) => {
                        guard.armed = false;
                        return Err(Error::ProbeFailed(format!("对方拒绝了持续发送测试（{e}）")));
                    }
                    Err(_) => return Err(Error::NotConnected),
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            _ = tick.tick() => {}
        }
        let now = Instant::now();
        if now >= deadline {
            finished = true;
        }
        recs.extend(collector.since(recs.len()));
        let max_send = recs.iter().map(|r| r.send_us as u64).max().unwrap_or(0);
        let elapsed_us = now.duration_since(t0).as_micros() as u64;
        // 依次报告已经看完的秒。
        while (seconds.len() as u32) < n {
            let s = seconds.len() as u32;
            let end = seg_end_us(s);
            let ready = report.is_some()
                || finished
                || max_send >= end + 100_000
                || elapsed_us >= end + SECOND_GRACE_MS * 1000;
            if !ready {
                break;
            }
            if report
                .as_ref()
                .is_some_and(|r| (s as usize) >= r.sent.len())
            {
                // 被控端提前停了，后面的秒没有发。
                break;
            }
            if base.is_none() {
                base = recs
                    .iter()
                    .filter(|r| r.step == 0)
                    .map(|r| r.recv_us as i64 - r.send_us as i64)
                    .min();
            }
            let in_s: Vec<Rec> = recs
                .iter()
                .filter(|r| r.step as u32 == s)
                .copied()
                .collect();
            let next_min = recs
                .iter()
                .filter(|r| r.step as u32 == s + 1)
                .map(|r| r.seq)
                .min();
            let (mut sec, q) = second_stats(
                s,
                &in_s,
                next_min,
                base.unwrap_or(0),
                prev_q,
                segs[s as usize].1,
            );
            if let Some(r) = &report
                && let Some(&sent) = r.sent.get(s as usize)
            {
                sec.expected = sent.max(sec.received);
                sec.loss = if sent == 0 {
                    0.0
                } else {
                    (1.0 - sec.received as f64 / sent as f64).max(0.0)
                };
            }
            prev_q = q;
            on_second(&sec);
            seconds.push(sec);
        }
        let all_reported = report
            .as_ref()
            .is_some_and(|r| seconds.len() >= r.sent.len().min(n as usize));
        if finished || all_reported {
            break;
        }
    }
    control.probe_forget(id);
    if report.is_none() {
        control.probe_stop(id);
    }
    guard.armed = false;
    let received = {
        let mut s: Vec<u32> = recs.iter().map(|r| r.seq).collect();
        s.sort_unstable();
        s.dedup();
        s.len() as u32
    };
    if received == 0 {
        return Err(Error::ProbeFailed(if report.is_some() {
            "一个包都没有收到".into()
        } else {
            "对方没有响应".into()
        }));
    }
    Ok(SustainReport {
        plan,
        stopped: report.as_ref().is_some_and(|r| (r.sent.len() as u32) < n),
        sent: report.as_ref().map(|r| r.sent.iter().sum()),
        local_dropped: report
            .as_ref()
            .filter(|r| !r.dropped.is_empty())
            .map(|r| r.dropped.iter().sum()),
        seconds,
        received,
        elapsed_ms: t0.elapsed().as_millis() as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_limits() {
        let p = SustainPlan::new(8.0, 10);
        p.validate().unwrap();
        assert_eq!(p.segments().len(), 10);
        assert_eq!(p.packets_per_second(), 958);
        assert!(SustainPlan::new(8.0, 61).validate().is_err());
        assert!(SustainPlan::new(0.0, 10).validate().is_err());
        assert!(SustainPlan::new(300.0, 5).validate().is_err());
        // 60 秒最多约 35 Mbps（256 MB）。
        assert!(SustainPlan::new(30.0, 60).validate().is_ok());
        assert!(SustainPlan::new(40.0, 60).validate().is_err());
        assert!(SustainPlan::new(6.0, 10).frames(60).validate().is_ok());
        assert!(SustainPlan::new(6.0, 10).frames(500).validate().is_err());
        assert_eq!(
            SustainPlan::new(6.0, 10).frames(60).mode_text(),
            "按帧突发（60 帧/秒，每帧约 11 个包）"
        );
        let odd = SustainPlan {
            duration_ms: 2500,
            ..p
        };
        assert_eq!(
            odd.segments(),
            vec![(8000, 1000), (8000, 1000), (8000, 500)]
        );
    }

    fn sec(loss: f64, kbps: u32) -> SustainSecond {
        SustainSecond {
            second: 0,
            received: 0,
            expected: 0,
            loss,
            delivered_kbps: kbps,
            delay_p50_ms: 0.0,
            delay_p90_ms: 0.0,
        }
    }

    #[test]
    fn verdicts() {
        let plan = SustainPlan::new(8.0, 6);
        let mk = |v: Vec<SustainSecond>| SustainReport {
            plan,
            seconds: v,
            sent: None,
            local_dropped: Some(0),
            received: 1,
            stopped: false,
            elapsed_ms: 0,
        };
        let clean = mk(vec![sec(0.0, 8000); 6]);
        assert!(
            clean.verdict().starts_with("全程畅通"),
            "{}",
            clean.verdict()
        );
        let mut v = vec![sec(0.0, 8000); 2];
        v.extend(vec![sec(0.6, 3000); 4]);
        let policed = mk(v);
        assert!(
            policed.verdict().contains("前 2 秒畅通"),
            "{}",
            policed.verdict()
        );
        assert!(
            policed.verdict().contains("3.0 Mbps"),
            "{}",
            policed.verdict()
        );
        let narrow = mk(vec![sec(0.6, 3000); 6]);
        assert!(
            narrow.verdict().contains("从第 1 秒起"),
            "{}",
            narrow.verdict()
        );
        let mut v = vec![sec(0.0, 8000); 6];
        v[3] = sec(0.2, 6000);
        assert!(mk(v).verdict().starts_with("时好时坏"));
    }

    /// 序号只在成功发出时加一：缺口就是网络丢包；下一秒的最小序号给出这一秒的边界。
    #[test]
    fn second_stats_from_seq_gaps() {
        let recs: Vec<Rec> = (0..100u32)
            .filter(|i| i % 10 != 3)
            .map(|i| Rec {
                step: 0,
                seq: i,
                send_us: i * 10_000,
                recv_us: 50_000 + i as u64 * 10_000,
                len: 1000,
            })
            .collect();
        let (s, q) = second_stats(0, &recs, Some(100), 50_000, None, 1000);
        assert_eq!((s.received, s.expected), (90, 100));
        assert!((s.loss - 0.1).abs() < 1e-9);
        assert_eq!(s.delivered_kbps, 720);
        assert!(s.delay_p90_ms.abs() < 1e-9);
        assert_eq!(q, Some(0.0));
    }
}
