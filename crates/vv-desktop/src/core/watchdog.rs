//! 后台被控进程（`host-service`）的看护：“允许控制本机”或内置服务器出错停止后，隔一会儿自动再试。
//!
//! 完整安装的电脑往往没有人在旁边：开机时显卡驱动还没准备好、驱动更新、端口暂时被占这类一时的问题，
//! 会让被控流程停在“出错”，没人去点“重试”就一直连不上。图形界面的标准安装不看护（照旧由用户点“重试”）。
//!
//! 重试也没用的（没选服务器、找不到画面服务、没有录屏权限、文件夹不可写）不重试，见 `host_role::fail_for_good`。

use std::time::{Duration, Instant};

use super::app::Core;
use super::state::{HostPhase, ServerPhase};

/// 看护的节奏（测试里改短）。
#[derive(Debug, Clone)]
pub struct WatchdogOptions {
    /// 第 1、2、3……次重试前等多久；用完后一直用最后一个。
    pub backoff: Vec<Duration>,
    /// 连续正常运行这么久之后，下次出错从头算。
    pub stable_after: Duration,
    /// 多久看一次。
    pub poll: Duration,
}

impl Default for WatchdogOptions {
    fn default() -> Self {
        Self {
            backoff: [30, 60, 120, 300].map(Duration::from_secs).to_vec(),
            stable_after: Duration::from_secs(180),
            poll: Duration::from_secs(1),
        }
    }
}

/// 被看护的一样东西现在怎么样。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Health {
    /// 正常运行。
    Good,
    /// 出错停止，值得重试。
    Down,
    /// 正在启动或关闭：不插手，也不改变重试的次数。
    Busy,
    /// 用户关掉了，或者重试也没用：不插手，下次出错从头算。
    Leave,
}

/// 看护要做的事。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Nothing,
    /// 刚发现出错，打算这么久之后重试。
    Planned(Duration),
    /// 现在重试。
    Retry,
}

#[derive(Debug, Default)]
struct Tracker {
    /// 已经重试了几次。
    attempts: usize,
    next: Option<Instant>,
    good_since: Option<Instant>,
}

impl Tracker {
    fn step(&mut self, now: Instant, h: Health, o: &WatchdogOptions) -> Step {
        if h != Health::Good {
            self.good_since = None;
        }
        if h != Health::Down {
            self.next = None;
        }
        match h {
            Health::Good => {
                let t = *self.good_since.get_or_insert(now);
                if now.duration_since(t) >= o.stable_after {
                    self.attempts = 0;
                }
                Step::Nothing
            }
            Health::Busy => Step::Nothing,
            Health::Leave => {
                self.attempts = 0;
                Step::Nothing
            }
            Health::Down => match self.next {
                None => {
                    let i = self.attempts.min(o.backoff.len().saturating_sub(1));
                    let wait = o.backoff.get(i).copied().unwrap_or(Duration::from_secs(60));
                    self.next = Some(now + wait);
                    Step::Planned(wait)
                }
                Some(t) if now >= t => {
                    self.next = None;
                    self.attempts += 1;
                    Step::Retry
                }
                Some(_) => Step::Nothing,
            },
        }
    }
}

/// “后台服务会在约 30 秒后自动重试”。
fn plan_text(wait: Duration) -> String {
    let s = wait.as_secs().max(1);
    let t = if s >= 60 && s.is_multiple_of(60) {
        format!("{} 分钟", s / 60)
    } else {
        format!("{s} 秒")
    };
    format!("后台服务会在约 {t}后自动重试。")
}

/// 把打算接在出错说明的后面（说明不是以句号结尾时补一个）。
fn append_plan(msg: &mut String, plan: &str) {
    if !msg.trim_end().ends_with(['。', '！', '？', '…']) {
        msg.push('。');
    }
    msg.push_str(plan);
}

/// 一直看护到任务被中止（后台进程退出时）。
pub(crate) async fn run(core: Core, opts: WatchdogOptions) {
    use std::sync::atomic::Ordering;
    let (mut host, mut server) = (Tracker::default(), Tracker::default());
    let mut tick = tokio::time::interval(opts.poll.max(Duration::from_millis(10)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let inner = core.inner();
        let worth = inner.host_retry_worthwhile.load(Ordering::SeqCst);
        let (h, s) = inner.read(|st| {
            let h = match &st.host.phase {
                _ if !st.settings.host_enabled => Health::Leave,
                HostPhase::Running => Health::Good,
                HostPhase::Failed(_) if worth => Health::Down,
                HostPhase::Failed(_) | HostPhase::Off => Health::Leave,
                HostPhase::Starting(_) | HostPhase::Stopping => Health::Busy,
            };
            let s = match &st.builtin.phase {
                _ if !st.settings.builtin_server.enabled => Health::Leave,
                ServerPhase::Running => Health::Good,
                ServerPhase::Failed(_) => Health::Down,
                ServerPhase::Starting => Health::Busy,
                ServerPhase::Off => Health::Leave,
            };
            (h, s)
        });
        let now = Instant::now();
        // 内置服务器先来：“允许控制本机”可能正等着连它。
        match server.step(now, s, &opts) {
            Step::Nothing => {}
            Step::Planned(w) => {
                let t = plan_text(w);
                inner.progress(format!("[服务器] {t}"));
                inner.update(|st| {
                    if let ServerPhase::Failed(m) = &mut st.builtin.phase {
                        append_plan(m, &t);
                    }
                });
            }
            Step::Retry => {
                inner.progress("[服务器] 自动重试：再启动一次内置服务器");
                core.start_builtin();
            }
        }
        match host.step(now, h, &opts) {
            Step::Nothing => {}
            Step::Planned(w) => {
                let t = plan_text(w);
                inner.progress(format!("[本机] {t}"));
                inner.update(|st| {
                    if let HostPhase::Failed(m) = &mut st.host.phase {
                        append_plan(m, &t);
                    }
                });
            }
            Step::Retry => {
                inner.progress("[本机] 自动重试：再打开一次“允许控制本机”");
                core.start_host_without_remembering();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backs_off_and_resets_when_stable() {
        let o = WatchdogOptions::default();
        let s = Duration::from_secs;
        let t0 = Instant::now();
        let mut t = Tracker::default();
        let mut now = t0;
        // 30 秒、1、2、5 分钟，之后一直 5 分钟。
        for want in [30, 60, 120, 300, 300, 300] {
            assert_eq!(t.step(now, Health::Down, &o), Step::Planned(s(want)));
            assert_eq!(
                t.step(now + s(want - 1), Health::Down, &o),
                Step::Nothing,
                "没到时间不重试"
            );
            now += s(want);
            assert_eq!(t.step(now, Health::Down, &o), Step::Retry);
            assert_eq!(t.step(now, Health::Busy, &o), Step::Nothing);
        }
        // 只正常了一会儿又出错：接着原来的节奏。
        assert_eq!(t.step(now, Health::Good, &o), Step::Nothing);
        now += s(60);
        assert_eq!(t.step(now, Health::Good, &o), Step::Nothing);
        assert_eq!(t.step(now, Health::Down, &o), Step::Planned(s(300)));
        // 等待期间用户自己点了重试并且好了：不再插手；稳定之后从头算。
        assert_eq!(t.step(now, Health::Good, &o), Step::Nothing);
        now += s(180);
        assert_eq!(t.step(now, Health::Good, &o), Step::Nothing);
        assert_eq!(t.step(now, Health::Down, &o), Step::Planned(s(30)));
        // 用户关掉了：不重试，从头算。
        assert_eq!(t.step(now + s(31), Health::Leave, &o), Step::Nothing);
        assert_eq!(t.step(now + s(40), Health::Down, &o), Step::Planned(s(30)));
        let mut m = "没能启动".to_string();
        append_plan(&mut m, "再试。");
        append_plan(&mut m, "又试。");
        assert_eq!(m, "没能启动。再试。又试。");
        assert_eq!(plan_text(s(30)), "后台服务会在约 30 秒后自动重试。");
        assert_eq!(plan_text(s(300)), "后台服务会在约 5 分钟后自动重试。");
    }
}
