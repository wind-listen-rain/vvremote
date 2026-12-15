//! 测试用的线路模拟器，以及估计器在各种模拟线路和真实测得的数据上的表现。
//!
//! 模拟的是“被控端按计划发包 → 线路 → 主控端收包、判断、必要时叫停 → 被控端停发 → 报告结束”的全过程，
//! 包括叫停信号在路上要走单程时延、被控端在此期间继续发包。线路由几部分串起来：
//! 令牌桶限速器（超出就丢）→ 随机丢包 → 有缓冲的瓶颈（先排队，缓冲满了再丢）→ 固定的单程时延 +
//! 抖动尖峰（30～50 毫秒，持续约一档，按 2026-12-02 实测的那条国际线路建模）+ 小的随机抖动。
//!
//! `cargo test -p vv-agent probe::sim -- --nocapture` 打印每个场景在多个随机种子下的估计值分布。

use super::*;

/// 可复现的伪随机数（SplitMix64）。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03)
    }
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// [0, 1)
    fn f(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.f()
    }
    /// 标准正态。
    fn normal(&mut self) -> f64 {
        let u = self.f().max(1e-12);
        let v = self.f();
        (-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()
    }
}

/// 一次时延尖峰（微秒）。
#[derive(Debug, Clone, Copy)]
enum Spike {
    /// 这段时间里进入线路的包都多 `amp` 的时延（可能乱序）。
    Rect { start: f64, end: f64, amp: f64 },
    /// 线路卡住 `len`：这段时间里的包都要等到卡住结束（锯齿形）。
    Stall { start: f64, len: f64 },
}

impl Spike {
    fn delay(&self, t: f64) -> f64 {
        match *self {
            Spike::Rect { start, end, amp } if (start..end).contains(&t) => amp,
            Spike::Stall { start, len } if (start..start + len).contains(&t) => start + len - t,
            _ => 0.0,
        }
    }
}

/// 一条模拟线路。时间单位都是微秒（被控端的时钟）。
#[derive(Debug, Clone, Default)]
struct Link {
    /// 单程时延（毫秒）。
    base_ms: f64,
    /// 令牌桶限速器：（kbps，突发字节数）。
    policer: Option<(f64, f64)>,
    tokens: f64,
    last: f64,
    /// 随机丢包率。
    loss: f64,
    /// 有缓冲的瓶颈：（kbps，缓冲毫秒）。
    queue: Option<(f64, f64)>,
    busy: f64,
    /// 抖动尖峰：每秒平均几次（0 为没有）。
    spikes_per_s: f64,
    spikes: Vec<Spike>,
    /// 小的随机抖动（毫秒，半正态分布的标准差）。
    noise_ms: f64,
}

impl Link {
    fn new() -> Self {
        Self {
            base_ms: 110.0,
            noise_ms: 1.5,
            ..Default::default()
        }
    }
    fn policer(mut self, kbps: f64, burst: f64) -> Self {
        self.policer = Some((kbps, burst));
        self.tokens = burst;
        self
    }
    fn loss(mut self, p: f64) -> Self {
        self.loss = p;
        self
    }
    fn queue(mut self, kbps: f64, buffer_ms: f64) -> Self {
        self.queue = Some((kbps, buffer_ms));
        self
    }
    fn spikes(mut self, per_s: f64) -> Self {
        self.spikes_per_s = per_s;
        self
    }

    /// 按种子生成尖峰（4 秒内）。`step_ms` 决定“约一档”有多长。
    fn prepare(&mut self, rng: &mut Rng, step_ms: f64) {
        self.spikes.clear();
        if self.spikes_per_s <= 0.0 {
            return;
        }
        let mut t = 0.0;
        loop {
            t += -(1.0 - rng.f()).ln() / self.spikes_per_s * 1e6;
            if t > 4e6 {
                break;
            }
            let amp = rng.range(30.0, 50.0) * 1000.0;
            self.spikes.push(if rng.f() < 0.5 {
                Spike::Rect {
                    start: t,
                    end: t + rng.range(0.6, 1.4) * step_ms * 1000.0,
                    amp,
                }
            } else {
                Spike::Stall { start: t, len: amp }
            });
        }
    }

    /// 一个包在 `t` 进入线路，返回到达时刻（`None` 为丢了）。
    fn pass(&mut self, t: f64, len: u32, rng: &mut Rng) -> Option<f64> {
        if let Some((kbps, burst)) = self.policer {
            let per_us = kbps * 1000.0 / 8.0 / 1e6;
            self.tokens = (self.tokens + (t - self.last).max(0.0) * per_us).min(burst);
            self.last = t;
            if self.tokens < len as f64 {
                return None;
            }
            self.tokens -= len as f64;
        }
        if self.loss > 0.0 && rng.f() < self.loss {
            return None;
        }
        let mut out = t;
        if let Some((kbps, buf_ms)) = self.queue {
            let start = self.busy.max(t);
            if start - t > buf_ms * 1000.0 {
                return None;
            }
            self.busy = start + len as f64 * 8.0 * 1000.0 / kbps;
            out = self.busy;
        }
        let spike: f64 = self.spikes.iter().map(|s| s.delay(out)).fold(0.0, f64::max);
        Some(out + self.base_ms * 1000.0 + spike + rng.normal().abs() * self.noise_ms * 1000.0)
    }
}

/// 跑一次完整的测速。`tick_us`：被控端计时器的粒度（Windows 上约 15.6 毫秒），`None` 为均匀发包。
fn run(plan: &ProbePlan, mut link: Link, seed: u64, tick_us: Option<f64>) -> ProbeResult {
    let mut rng = Rng::new(seed);
    link.prepare(&mut rng, plan.step_ms as f64);
    let step_us = plan.step_ms as f64 * 1000.0;
    let ow = link.base_ms * 1000.0;
    // 先按完整计划算出每个包的命运（线路是因果的：后面的包发不发不影响前面的包）。
    struct P {
        step: usize,
        send: f64,
        arrive: Option<f64>,
    }
    let mut pkts = Vec::new();
    for k in 0..plan.steps_kbps.len() {
        let n = plan.planned_packets(k);
        for i in 0..n {
            let ideal = k as f64 * step_us + i as f64 * step_us / n as f64;
            let send = match tick_us {
                Some(tk) => (ideal / tk).ceil() * tk + i as f64 % 64.0 * 5.0,
                None => ideal,
            };
            let arrive = link.pass(send, plan.packet_size as u32, &mut rng);
            pkts.push(P {
                step: k,
                send,
                arrive,
            });
        }
    }
    // 主控端的时钟 = 被控端的时钟 + 单程时延（测速请求在路上的时间）。
    let rec = |seq: usize, p: &P| Rec {
        step: p.step as u8,
        seq: seq as u32,
        send_us: p.send as u32,
        recv_us: (p.arrive.expect("只取到达的") + ow) as u64,
        len: plan.packet_size as u32,
    };
    let mut arrived: Vec<Rec> = pkts
        .iter()
        .enumerate()
        .filter(|(_, p)| p.arrive.is_some())
        .map(|(i, p)| rec(i, p))
        .collect();
    arrived.sort_by_key(|r| r.recv_us);
    let deadline = (plan.total_ms() + TAIL_WAIT_MS) as f64 * 1000.0;
    // 每 20 毫秒看一次，又看完一档时判断要不要叫停；叫停信号到达被控端时（它的时钟）= 主控端发出的时刻。
    let mut stop_at: Option<f64> = None;
    let mut last_judged = 0;
    let mut c = 0.0;
    while c < deadline && stop_at.is_none() {
        c += 20_000.0;
        let k = arrived.partition_point(|r| (r.recv_us as f64) <= c);
        let seen = &arrived[..k];
        let judged = complete_steps(plan, seen);
        if judged > last_judged {
            last_judged = judged;
            if should_stop(plan, seen) {
                stop_at = Some(c);
            }
        }
    }
    let host_end = stop_at
        .unwrap_or(f64::MAX)
        .min(plan.total_ms() as f64 * 1000.0);
    let mut sent = Vec::new();
    for p in pkts.iter().filter(|p| p.send <= host_end) {
        if sent.len() <= p.step {
            sent.resize(p.step + 1, 0);
        }
        sent[p.step] += 1;
    }
    let sent_arrivals = pkts
        .iter()
        .filter(|p| p.send <= host_end)
        .filter_map(|p| p.arrive)
        .fold(0.0, f64::max);
    // 结束报告走控制流：至少晚一个单程，并且排在之前的数据后面。
    let done_at = (host_end + 2.0 * ow).max(sent_arrivals + ow + 1000.0);
    let reported = done_at <= deadline;
    let until = if reported {
        done_at + 30_000.0
    } else {
        deadline
    };
    let recs: Vec<Rec> = pkts
        .iter()
        .enumerate()
        .filter(|(_, p)| p.send <= host_end && p.arrive.is_some_and(|a| a + ow <= until))
        .map(|(i, p)| rec(i, p))
        .collect();
    finish(
        plan,
        reported.then_some(ProbeSent {
            sent,
            dropped: Vec::new(),
        }),
        &recs,
        stop_at.is_some(),
        Duration::from_micros(until as u64),
        None,
    )
}

const SEEDS: u64 = 100;

struct Scenario {
    name: &'static str,
    link: Link,
    tick_us: Option<f64>,
    /// 估计值应落在这个范围（kbps）。
    range: (u32, u32),
    /// 应该是“至少”（没有拥堵）还是“约”（确认了拥堵）。
    at_least: bool,
}

fn pct(v: &[u32], p: f64) -> u32 {
    v[((v.len() - 1) as f64 * p).round() as usize]
}

/// 在多个随机种子下跑同一个场景，打印分布，检查范围。
fn check(sc: &Scenario) {
    let plan = ProbePlan::for_ceiling(26_000);
    let mut est = Vec::new();
    let mut el = Vec::new();
    let mut conf = [0usize; 3];
    let mut wrong_kind = Vec::new();
    let mut out_of_range = Vec::new();
    for seed in 0..SEEDS {
        let r = run(&plan, sc.link.clone(), seed, sc.tick_us);
        est.push(r.estimate_kbps);
        el.push(r.elapsed_ms);
        conf[r.confidence as usize] += 1;
        if r.at_least != sc.at_least {
            wrong_kind.push((seed, r.summary(), r.steps_text(), r.notes_text()));
        }
        if !(sc.range.0..=sc.range.1).contains(&r.estimate_kbps) {
            out_of_range.push((seed, r.summary(), r.steps_text(), r.notes_text()));
        }
    }
    est.sort_unstable();
    el.sort_unstable();
    eprintln!(
        "{:<34} 估计(Mbps) 最小 {:>5.2} 10% {:>5.2} 中位 {:>5.2} 90% {:>5.2} 最大 {:>5.2}｜可靠/大致/不确定 {}/{}/{}｜用时中位 {:.2}s 最长 {:.2}s",
        sc.name,
        est[0] as f64 / 1000.0,
        pct(&est, 0.1) as f64 / 1000.0,
        pct(&est, 0.5) as f64 / 1000.0,
        pct(&est, 0.9) as f64 / 1000.0,
        est[est.len() - 1] as f64 / 1000.0,
        conf[Confidence::Reliable as usize],
        conf[Confidence::Approximate as usize],
        conf[Confidence::Uncertain as usize],
        pct(&el, 0.5) as f64 / 1000.0,
        el[el.len() - 1] as f64 / 1000.0,
    );
    for (seed, s, t, n) in wrong_kind.iter().chain(&out_of_range).take(3) {
        eprintln!("    种子 {seed}：{s}\n      {t}\n      {n}");
    }
    assert!(
        wrong_kind.is_empty() && out_of_range.is_empty(),
        "{}：{} 次类型不对、{} 次超出范围 {:?}",
        sc.name,
        wrong_kind.len(),
        out_of_range.len(),
        sc.range
    );
    assert!(
        el[el.len() - 1] <= 2500,
        "{}：最长用时 {} 毫秒",
        sc.name,
        el[el.len() - 1]
    );
}

/// 26 Mbps 上限的计划里，倒数第三档（上限前一档）是 22.6 Mbps。
const BELOW_CEIL: u32 = 22_627;
const WIN_TICK: Option<f64> = Some(15_600.0);

#[test]
fn clean_and_noisy_links_are_not_called_congested() {
    for sc in [
        Scenario {
            name: "干净线路",
            link: Link::new(),
            tick_us: None,
            range: (26_000, 26_000),
            at_least: true,
        },
        Scenario {
            name: "随机丢包 1%",
            link: Link::new().loss(0.01),
            tick_us: None,
            range: (26_000, 26_000),
            at_least: true,
        },
        Scenario {
            name: "随机丢包 3%",
            link: Link::new().loss(0.03),
            tick_us: None,
            range: (26_000, 26_000),
            at_least: true,
        },
        Scenario {
            name: "抖动尖峰（每秒 1.5 次）",
            link: Link::new().spikes(1.5),
            tick_us: None,
            range: (BELOW_CEIL, 26_000),
            at_least: true,
        },
        Scenario {
            name: "抖动尖峰（每秒 3 次）",
            link: Link::new().spikes(3.0),
            tick_us: None,
            range: (BELOW_CEIL, 26_000),
            at_least: true,
        },
        Scenario {
            name: "抖动尖峰 + 随机丢包 2%",
            link: Link::new().spikes(1.5).loss(0.02),
            tick_us: None,
            range: (BELOW_CEIL, 26_000),
            at_least: true,
        },
        Scenario {
            name: "Windows 计时 + 抖动尖峰",
            link: Link::new().spikes(1.5),
            tick_us: WIN_TICK,
            range: (BELOW_CEIL, 26_000),
            at_least: true,
        },
        // 突发额度比整次测速的数据量（约 1.6 MB）还大的限速器：测速看不出来，这是已知的局限，
        // 由持续发送测试（sustain）和“记住的结果”兜底。这里确认它至少不会给出离谱的数。
        Scenario {
            name: "限速 8 Mbps、突发 2 MB（测不出）",
            link: Link::new().policer(8000.0, 2.0 * 1024.0 * 1024.0),
            tick_us: None,
            range: (26_000, 26_000),
            at_least: true,
        },
    ] {
        check(&sc);
    }
}

#[test]
fn bottlenecks_and_policers_are_found() {
    for sc in [
        Scenario {
            name: "瓶颈 3 Mbps（缓冲 80 毫秒）",
            link: Link::new().queue(3000.0, 80.0),
            tick_us: None,
            range: (2_600, 3_200),
            at_least: false,
        },
        Scenario {
            name: "瓶颈 10 Mbps（缓冲 300 毫秒）",
            link: Link::new().queue(10_000.0, 300.0),
            tick_us: None,
            range: (8_800, 10_500),
            at_least: false,
        },
        Scenario {
            name: "限速 4 Mbps、突发 256 KB",
            link: Link::new().policer(4000.0, 256.0 * 1024.0),
            tick_us: None,
            range: (3_500, 4_500),
            at_least: false,
        },
        Scenario {
            name: "限速 3 Mbps、突发 512 KB",
            link: Link::new().policer(3000.0, 512.0 * 1024.0),
            tick_us: None,
            range: (2_500, 3_500),
            at_least: false,
        },
        Scenario {
            name: "抖动尖峰 + 瓶颈 6 Mbps（缓冲 100 毫秒）",
            link: Link::new().spikes(1.5).queue(6000.0, 100.0),
            tick_us: None,
            range: (5_000, 6_600),
            at_least: false,
        },
        Scenario {
            name: "抖动 + 丢包 2% + 限速 4 Mbps/256 KB",
            link: Link::new()
                .spikes(1.5)
                .loss(0.02)
                .policer(4000.0, 256.0 * 1024.0),
            tick_us: None,
            range: (3_300, 4_500),
            at_least: false,
        },
        Scenario {
            name: "抖动尖峰（每秒 3 次）+ 瓶颈 3 Mbps",
            link: Link::new().spikes(3.0).queue(3000.0, 80.0),
            tick_us: None,
            range: (2_500, 3_300),
            at_least: false,
        },
        // 瓶颈就在上限下面：只有上限那一档和重复的那一档跟不上。
        Scenario {
            name: "瓶颈 19 Mbps（缓冲 60 毫秒）",
            link: Link::new().queue(19_000.0, 60.0),
            tick_us: None,
            range: (17_500, 19_500),
            at_least: false,
        },
        Scenario {
            name: "Windows 计时 + 瓶颈 3 Mbps",
            link: Link::new().queue(3000.0, 80.0),
            tick_us: WIN_TICK,
            range: (2_500, 3_300),
            at_least: false,
        },
    ] {
        check(&sc);
    }
}

// ---------------------------------------------------------------- 真实数据

/// 旧版本的计划（11 档、每档 109 毫秒、没有重复的上限档）——下面三组真实数据是用它测的。
fn old_plan() -> ProbePlan {
    ProbePlan {
        steps_kbps: vec![
            1000, 1414, 2000, 2828, 4000, 5657, 8000, 11314, 16000, 22627, 26000,
        ],
        step_ms: 109,
        packet_size: PACKET_SIZE,
    }
}

/// 由每档的（丢包率，排队时延毫秒）还原出包。`ramp`：时延在每档前 30% 里从上一档的值线性变到这一档的值；
/// 否则整档都是这个值。`last_sent`：最后一档只发了多少个（被叫停时）。
fn trace(
    plan: &ProbePlan,
    steps: &[(f64, f64)],
    last_sent: Option<u32>,
    ramp: bool,
) -> (Vec<u32>, Vec<Rec>) {
    let mut rng = Rng::new(7);
    let step_us = plan.step_ms as f64 * 1000.0;
    let mut sent = Vec::new();
    let mut recs = Vec::new();
    let mut seq = 0u32;
    for (k, &(loss, d)) in steps.iter().enumerate() {
        let full = plan.planned_packets(k);
        let n = match last_sent {
            Some(m) if k + 1 == steps.len() => m,
            _ => full,
        };
        sent.push(n);
        let prev = if k == 0 { 0.0 } else { steps[k - 1].1 };
        let lost = (loss * n as f64).round() as u32;
        for i in 0..n {
            let t = k as f64 * step_us + i as f64 * step_us / full as f64;
            let frac = i as f64 / full as f64;
            let q = if ramp && frac < 0.3 {
                prev + (d - prev) * frac / 0.3
            } else {
                d
            };
            // 丢的包均匀分布在这一档里。
            let drop = lost > 0 && (i * lost / n) != ((i + 1) * lost / n);
            if !drop {
                recs.push(Rec {
                    step: k as u8,
                    seq,
                    send_us: t as u32,
                    recv_us: (t + 5_000_000.0 + 110_000.0 + q * 1000.0 + rng.f() * 800.0) as u64,
                    len: plan.packet_size as u32,
                });
            }
            seq += 1;
        }
    }
    (sent, recs)
}

fn replay(steps: &[(f64, f64)], last_sent: Option<u32>, stopped: bool, ramp: bool) -> ProbeResult {
    let plan = old_plan();
    let (sent, recs) = trace(&plan, steps, last_sent, ramp);
    finish(
        &plan,
        Some(ProbeSent {
            sent,
            dropped: Vec::new(),
        }),
        &recs,
        stopped,
        Duration::from_millis(1500),
        Some(220.0),
    )
}

fn flat(d: &[f64]) -> Vec<(f64, f64)> {
    d.iter().map(|&x| (0.0, x)).collect()
}

/// 2026-12-02 跨境线路，Windows 被控端 → 主控端，直连、往返 205～240 毫秒，同一条连接 20 秒内的三次测速。
/// 旧规则给出 16、2、26 Mbps；新规则下前两次不能再判为拥堵。
#[test]
fn real_traces_from_the_international_link() {
    for ramp in [false, true] {
        // 1) 旧结果“约 16.0 Mbps”：16.0 一档 42 毫秒、26.0 一档 37 毫秒，都没丢包；被叫停时已全部发完。
        let r1 = replay(
            &flat(&[0.0, 11.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 42.0, 11.0, 37.0]),
            None,
            true,
            ramp,
        );
        eprintln!(
            "实测 1：{}\n  {}\n  {}",
            r1.summary(),
            r1.steps_text(),
            r1.notes_text()
        );
        assert!(r1.at_least, "{r1:?}");
        assert!(r1.estimate_kbps >= BELOW_CEIL, "{}", r1.estimate_kbps);
        assert!(!r1.steps[8].congested(), "16 Mbps 那档不该算拥堵");
        assert!(r1.steps.iter().all(|s| !s.congested()));

        // 2) 旧结果“约 2.0 Mbps”：2.0 一档 36 毫秒；5.7 一档丢 4%；8.0 一档 24 毫秒，只发了一半就被叫停。
        let mut s2 = flat(&[0.0, 0.0, 36.0, 0.0, 12.0, 8.0, 24.0]);
        s2[5].0 = 0.04;
        let r2 = replay(&s2, Some(51), true, ramp);
        eprintln!(
            "实测 2：{}\n  {}\n  {}",
            r2.summary(),
            r2.steps_text(),
            r2.notes_text()
        );
        assert!(r2.at_least, "{r2:?}");
        assert!(r2.estimate_kbps >= 5_657, "{}", r2.estimate_kbps);
        assert!(r2.steps.iter().all(|s| !s.congested()));
        assert_eq!(r2.steps[2].mark, StepMark::Noise, "2 Mbps 那档是抖动");
        assert!(!r2.reached_ceiling);

        // 3) 旧结果“至少 26.0 Mbps”：各档 0～4 毫秒。
        let r3 = replay(
            &flat(&[0.0, 1.0, 0.0, 2.0, 4.0, 1.0, 0.0, 3.0, 2.0, 1.0, 4.0]),
            None,
            false,
            ramp,
        );
        eprintln!(
            "实测 3：{}\n  {}\n  {}",
            r3.summary(),
            r3.steps_text(),
            r3.notes_text()
        );
        assert!(r3.reached_ceiling && r3.estimate_kbps == 26_000, "{r3:?}");
        assert_eq!(r3.confidence, Confidence::Reliable);
    }
}

/// 只在最后一档出现、没法确认的异常：不算拥堵，估计值取前一档，可信度“大致”。
#[test]
fn lone_last_step_does_not_decide() {
    let mut s = flat(&[0.0; 11]);
    s[10] = (0.0, 60.0);
    let r = replay(&s, None, false, false);
    assert!(r.at_least && !r.reached_ceiling, "{r:?}");
    assert_eq!(r.estimate_kbps, BELOW_CEIL);
    assert_eq!(r.steps[10].mark, StepMark::Unconfirmed);
    assert_eq!(r.confidence, Confidence::Approximate);
    // 最后两档都持续跟不上（丢 40%）：确认拥堵。
    let mut s = flat(&[0.0; 11]);
    s[9] = (0.4, 0.0);
    s[10] = (0.5, 0.0);
    let r = replay(&s, None, false, false);
    assert!(!r.at_least, "{r:?}");
    assert_eq!(r.steps[9].mark, StepMark::Congested);
    assert!(
        (11_000..=14_000).contains(&r.estimate_kbps),
        "{}",
        r.steps_text()
    );
}

/// 没有被控端报告时也能估计，并降一级可信度。
#[test]
fn works_without_report() {
    let plan = ProbePlan::for_ceiling(26_000);
    let link = Link::new().policer(2000.0, 16_000.0);
    let mut rng = Rng::new(1);
    let mut l = link.clone();
    l.prepare(&mut rng, plan.step_ms as f64);
    let step_us = plan.step_ms as f64 * 1000.0;
    let mut recs = Vec::new();
    let mut seq = 0;
    for k in 0..plan.steps_kbps.len() {
        let n = plan.planned_packets(k);
        for i in 0..n {
            let t = k as f64 * step_us + i as f64 * step_us / n as f64;
            if let Some(a) = l.pass(t, plan.packet_size as u32, &mut rng) {
                recs.push(Rec {
                    step: k as u8,
                    seq,
                    send_us: t as u32,
                    recv_us: a as u64 + 110_000,
                    len: plan.packet_size as u32,
                });
            }
            seq += 1;
        }
    }
    // 只看前 3 档：还没拥堵，不该停。
    let early: Vec<Rec> = recs
        .iter()
        .copied()
        .filter(|r| r.send_us < 3 * plan.step_ms * 1000)
        .collect();
    assert!(!should_stop(&plan, &early));
    assert!(should_stop(&plan, &recs));
    let r = finish(&plan, None, &recs, true, Duration::ZERO, None);
    assert!(
        (1_500..=2_600).contains(&r.estimate_kbps),
        "{} {}",
        r.estimate_kbps,
        r.steps_text()
    );
    assert_ne!(r.confidence, Confidence::Reliable);
}

/// 2026-12-03 国内的云主机 → 国内校园网里的 Windows 被控端（往返约 28 毫秒）。这条线路均匀 20 Mbps 丢 0/23960，
/// 突发也不丢；四次测速里有一次 8 Mbps 一档丢了 9%，之后五档全是 0%。不能因为这一下把干净速率报成 5.7 Mbps。
#[test]
fn real_isolated_spike_on_a_clean_domestic_link() {
    let plan = ProbePlan::for_ceiling(30_000);
    assert_eq!(plan.steps_kbps.len(), 12);
    assert_eq!(plan.steps_kbps[6], 8_000);
    let mut steps = vec![(0.0, 0.0); 12];
    steps[6] = (0.09, 0.0);
    let (sent, recs) = trace(&plan, &steps, None, false);
    let r = finish(
        &plan,
        Some(ProbeSent {
            sent,
            dropped: Vec::new(),
        }),
        &recs,
        false,
        Duration::from_millis(1300),
        Some(28.0),
    );
    assert_eq!(
        r.clean_kbps,
        30_000,
        "{} {}",
        r.steps_text(),
        r.notes_text()
    );
    assert!(r.clean_reached_ceiling);
    // 后面只有两档干净时不算（没法确认）：仍然到此为止。
    let mut steps = vec![(0.0, 0.0); 12];
    steps[9] = (0.09, 0.0);
    let (sent, recs) = trace(&plan, &steps, None, false);
    let r = finish(
        &plan,
        Some(ProbeSent {
            sent,
            dropped: Vec::new(),
        }),
        &recs,
        false,
        Duration::from_millis(1300),
        Some(28.0),
    );
    assert_eq!(r.clean_kbps, plan.steps_kbps[8], "{}", r.steps_text());
}

/// 2026-12-03 跨境线路，Windows 被控端 → 主控端（直连，往返约 290 毫秒），v5 一次连接里连测的七次，
/// 各档丢包（11.3 Mbps 以下各档全是 0%）。旧规则七次都是“至少 26 Mbps，可靠”；这条线路均匀发送的真值是
/// 8 Mbps 干净、15 Mbps 丢 2.3%、20 Mbps 丢 5.4%，理想的干净速率在 11～16 Mbps 之间。
/// 单次测速每档样本少，允许有出入，但不能再到上限（26）。
#[test]
fn real_clean_rate_from_a_cross_border_link() {
    let sets: [[f64; 5]; 7] = [
        [0.0, 1.0, 1.0, 38.0, 10.0],
        [0.0, 6.0, 4.0, 13.0, 5.0],
        [0.0, 0.0, 6.0, 1.0, 1.0],
        [0.0, 0.0, 5.0, 1.0, 2.0],
        [0.0, 0.0, 1.0, 22.0, 1.0],
        [0.0, 0.0, 0.0, 5.0, 1.0],
        [0.0, 0.0, 10.0, 10.0, 6.0],
    ];
    let plan = ProbePlan::for_ceiling(26_000);
    assert_eq!(
        &plan.steps_kbps[7..],
        &[11_314, 16_000, 22_627, 26_000, 26_000]
    );
    let mut got = Vec::new();
    for (i, set) in sets.iter().enumerate() {
        let mut steps = vec![(0.0, 0.0); 7];
        steps.extend(set.iter().map(|&l| (l / 100.0, 0.0)));
        let (sent, recs) = trace(&plan, &steps, None, false);
        let r = finish(
            &plan,
            Some(ProbeSent {
                sent,
                dropped: Vec::new(),
            }),
            &recs,
            false,
            Duration::from_millis(1500),
            Some(290.0),
        );
        eprintln!(
            "第 {} 组：{}\n  {}\n  {}",
            i + 1,
            r.summary(),
            r.steps_text(),
            r.notes_text()
        );
        assert!(
            (11_000..=22_700).contains(&r.clean_kbps),
            "第 {} 组干净速率 {}",
            i + 1,
            r.clean_kbps
        );
        assert!(!r.clean_reached_ceiling && r.lossy_from_kbps.is_some());
        assert!(!r.clean_text().contains("至少"));
        got.push(r.clean_kbps);
    }
    eprintln!("七组的干净速率（kbps）：{got:?}");
    assert_eq!(
        got,
        vec![22_627, 11_314, 16_000, 16_000, 22_627, 22_627, 16_000]
    );
}

/// 干净速率的细节：包少的档丢 1 个不算超标；单独一档小幅超标、下一档恢复算偶发；
/// 限速器先放行突发时，干净速率不超过拥堵后实际送达的速率。
#[test]
fn clean_rate_rules() {
    assert!(!estimate::over_loss(30, 29), "只有几十个包时丢 1 个不算");
    assert!(estimate::over_loss(30, 28));
    assert!(!estimate::over_loss(300, 294));
    assert!(estimate::over_loss(300, 293));
    let plan = ProbePlan::for_ceiling(26_000);
    let run = |loss: &[(usize, f64)]| {
        let mut steps = vec![(0.0, 0.0); plan.steps_kbps.len()];
        for &(k, l) in loss {
            steps[k].0 = l;
        }
        let (sent, recs) = trace(&plan, &steps, None, false);
        finish(
            &plan,
            Some(ProbeSent {
                sent,
                dropped: Vec::new(),
            }),
            &recs,
            false,
            Duration::from_millis(1500),
            None,
        )
    };
    // 全程干净：到上限。
    let r = run(&[]);
    assert!(r.clean_reached_ceiling && r.clean_kbps == 26_000, "{r:?}");
    // 16 Mbps 一档丢 3%、之后恢复：偶发。
    let r = run(&[(8, 0.03)]);
    assert!(r.clean_reached_ceiling, "{}", r.notes_text());
    assert!(r.steps[8].over_loss && r.steps_text().contains('!'));
    // 连续两档超标：到此为止。
    let r = run(&[(8, 0.03), (9, 0.03)]);
    assert_eq!(r.clean_kbps, 11_314);
    assert_eq!(r.lossy_from_kbps, Some(16_000));
    // 最后一档超标：没法确认恢复，到此为止（不算“至少”）。
    let r = run(&[(11, 0.03)]);
    assert!(!r.clean_reached_ceiling && r.clean_kbps == 26_000, "{r:?}");
    // 第一档就丢得多。
    let r = run(&[(0, 0.5), (1, 0.5)]);
    assert_eq!(r.clean_kbps, 0);
    assert_eq!(r.clean_text(), "最低一档就丢包");
    // 带大突发额度的限速器（2 Mbps，突发 200 KB）：前几档干净，但干净速率不超过拥堵后的送达速率。
    let mut est = Vec::new();
    for seed in 0..20 {
        let r = super::sim::run(&plan, Link::new().policer(2000.0, 200_000.0), seed, None);
        assert!(!r.at_least, "{}", r.steps_text());
        assert!(r.clean_kbps <= r.estimate_kbps, "{}", r.notes_text());
        assert!(r.clean_kbps <= 2_600, "{} {}", r.clean_kbps, r.steps_text());
        est.push(r.clean_kbps);
    }
    eprintln!("2 Mbps 限速器（突发 200 KB）的干净速率：{est:?}");
}
