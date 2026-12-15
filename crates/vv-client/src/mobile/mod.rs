//! 移动端的主控端会话：把 [`vv_agent::Controller`] 编排成“命令进、事件出”的样子。
//!
//! 对照桌面版的 `vv-desktop/src/core/controller_role.rs`（从“输入设备码”到“出画面”的完整编排），
//! 但画面配对和串流由调用方（安卓上是 moonlight-android 的 Java 代码）自己做，这里只负责：
//! 找到对方、设备配对（6 位配对码）、打洞或中转、隧道（本机 127.0.0.1 上开与对方相同的端口）、
//! 请对方按默认键位处理按键、测速并选画质、请求平滑发送、把画面配对的 PIN 交给对方、
//! 对方退出 / 断线 / 重连、网络变化、线路统计。
//!
//! 麦克风：会话向对方声明麦克风功能；调用方用 `mic` 命令开关，把采集到的声音（48 kHz 单声道 16 位）
//! 经 [`MobileSession::push_mic_pcm`] 交进来（安卓上是读 `AudioRecord` 的线程），状态见 `mic` 事件。
//!
//! 不做（第一版）：剪贴板同步、文件互传、Mac 键位方案、串流中自动降画质并重开。会话不向对方声明
//! 剪贴板和文件互传这两个功能（[`vv_agent::ControllerConfig`] 的 `clipboard`、`transfer` 为 `None`），
//! 对方因此不会发这些消息。
//!
//! ## 线程模型
//!
//! - 内部跑在一个进程内共用的 tokio 运行时上（第一次用时创建，之后一直存在）；
//! - 对外的命令接口（[`MobileSession::command`] 等）是同步的，可以从任意线程调用，不阻塞（只是投递到内部任务）；
//! - 事件经调用方注册的回调送出：每个会话有一个专门的事件线程（名为 `vv-events`），按顺序逐个调用回调；
//!   调用回调时不持有任何内部锁，所以回调里可以再发命令；回调慢只会让事件排队，不会卡住会话本身；
//! - 会话对象可以在一个线程创建、在另一个线程关闭；关闭后再发命令是无害的空操作；
//!   drop 会话对象等同于关闭（不阻塞，后台照常告别、收尾，最后发出 `ended`）。
//!
//! ## 不让 panic 传到调用方
//!
//! 对外的每个入口都用 `catch_unwind` 兜住；内部任务 panic 时发出 `ended`（代码 `internal`）；
//! 回调 panic 时记日志并继续。

mod command;
mod config;
pub mod errors;
mod event;
mod session;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

pub use command::Command;
pub use config::{MobileConfig, QualityPrefs};
pub use event::{
    Event, LineLevelName, LinkStats, PaceStatus, PathLabel, ProbeSummary, QualityInfo, Stage,
    TunnelInfo,
};

/// 事件回调。
pub type EventCallback = Arc<dyn Fn(Event) + Send + Sync>;

/// 进程内共用的运行时（创建后一直存在，从不 drop：在异步上下文里 drop 运行时会 panic）。
fn runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static RT: Mutex<Option<&'static tokio::runtime::Runtime>> = Mutex::new(None);
    let mut g = RT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rt) = *g {
        return Ok(rt);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .thread_name("vv-client")
        .enable_all()
        .build()
        .map_err(|e| format!("无法创建运行时：{e}"))?;
    let rt: &'static tokio::runtime::Runtime = Box::leak(Box::new(rt));
    *g = Some(rt);
    Ok(rt)
}

/// 发事件：按顺序送进事件线程；`ended` 之后的事件一律丢弃（保证 `ended` 是最后一个）。
pub(crate) struct Emitter {
    tx: Mutex<Option<std::sync::mpsc::Sender<Event>>>,
    ended: AtomicBool,
}

impl Emitter {
    pub fn emit(&self, e: Event) {
        if e.is_end() {
            if self.ended.swap(true, Ordering::SeqCst) {
                return;
            }
            // 取走发送端：事件线程发完 `ended` 就退出。
            let tx = self.tx.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(tx) = tx {
                let _ = tx.send(e);
            }
            return;
        }
        if self.ended.load(Ordering::SeqCst) {
            return;
        }
        let g = self.tx.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(tx) = g.as_ref() {
            let _ = tx.send(e);
        }
    }

    pub fn is_ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }
}

/// 一个移动端主控会话。见模块说明。
pub struct MobileSession {
    tx: mpsc::UnboundedSender<Command>,
    closing: AtomicBool,
    emitter: Arc<Emitter>,
    /// 交麦克风声音的入口（连上之后才有）。
    mic: MicSlot,
}

/// 会话把连上之后的麦克风入口放在这里，调用方的采集线程从这里取。
pub(crate) type MicSlot = Arc<Mutex<Option<vv_agent::MicInput>>>;

impl std::fmt::Debug for MobileSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MobileSession")
            .field("closing", &self.closing.load(Ordering::Relaxed))
            .field("ended", &self.emitter.is_ended())
            .finish()
    }
}

impl MobileSession {
    /// 开始一个会话：立即返回，进展通过 `on_event` 报告，最后一个事件一定是 `ended`。
    ///
    /// 只有内部资源创建失败（运行时、事件线程）时返回错误；配置有误（设备码格式不对等）
    /// 不在这里报错，而是很快收到 `ended`。可以在任何线程调用（包括 tokio 运行时里）。
    pub fn start(
        cfg: MobileConfig,
        on_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> Result<MobileSession, String> {
        let cb: EventCallback = Arc::new(on_event);
        catch_unwind(AssertUnwindSafe(|| Self::start_inner(cfg, cb)))
            .unwrap_or_else(|_| Err("内部错误（创建会话时 panic）".into()))
    }

    /// 同 [`Self::start`]，配置是 JSON。JSON 格式不对时返回错误（说明里不含原文）。
    pub fn start_json(
        config_json: &str,
        on_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> Result<MobileSession, String> {
        let cfg: MobileConfig = serde_json::from_str(config_json).map_err(|e| {
            format!(
                "配置格式不对（第 {} 行第 {} 列：{:?}）",
                e.line(),
                e.column(),
                e.classify()
            )
        })?;
        Self::start(cfg, on_event)
    }

    fn start_inner(cfg: MobileConfig, cb: EventCallback) -> Result<MobileSession, String> {
        let rt = runtime()?;
        let (etx, erx) = std::sync::mpsc::channel::<Event>();
        std::thread::Builder::new()
            .name("vv-events".into())
            .spawn(move || {
                for e in erx {
                    let last = e.is_end();
                    if catch_unwind(AssertUnwindSafe(|| cb(e))).is_err() {
                        tracing::error!("事件回调 panic（已忽略）");
                    }
                    if last {
                        break;
                    }
                }
            })
            .map_err(|e| format!("无法创建事件线程：{e}"))?;
        let emitter = Arc::new(Emitter {
            tx: Mutex::new(Some(etx)),
            ended: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::unbounded_channel();
        let em = emitter.clone();
        let mic: MicSlot = Arc::default();
        let main = rt.spawn(session::run(cfg, rx, em.clone(), mic.clone()));
        rt.spawn(async move {
            if let Err(e) = main.await {
                let what = if e.is_panic() {
                    "内部错误（会话任务 panic）"
                } else {
                    "内部错误（会话任务被取消）"
                };
                tracing::error!("{what}");
                em.emit(Event::Ended {
                    ok: false,
                    code: "internal".into(),
                    message: format!("{what}，请重新连接；如果反复出现，请导出日志反馈。"),
                    by_peer: false,
                });
            }
        });
        Ok(MobileSession {
            tx,
            closing: AtomicBool::new(false),
            emitter,
            mic,
        })
    }

    /// 发命令（不阻塞）。会话已关闭或已结束时什么也不做。
    pub fn command(&self, cmd: Command) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if self.closing.load(Ordering::SeqCst) {
                return;
            }
            if matches!(cmd, Command::Close) {
                self.closing.store(true, Ordering::SeqCst);
            }
            let _ = self.tx.send(cmd);
        }));
    }

    /// 发 JSON 格式的命令。JSON 格式不对时返回错误（说明里不含原文）；会话已关闭时返回 `Ok`（空操作）。
    pub fn command_json(&self, json: &str) -> Result<(), String> {
        catch_unwind(AssertUnwindSafe(|| {
            let cmd = Command::from_json(json)?;
            self.command(cmd);
            Ok(())
        }))
        .unwrap_or_else(|_| Err("内部错误（处理命令时 panic）".into()))
    }

    /// 关闭会话（不阻塞）：告诉对方“主控端已退出”，干净收尾，最后发出 `ended`（代码 `closed`）。
    pub fn close(&self) {
        self.command(Command::Close);
    }

    /// 是否已经发出了 `ended`。
    pub fn is_ended(&self) -> bool {
        self.emitter.is_ended()
    }

    /// 提供配对码。
    pub fn provide_pairing_code(&self, code: &str) {
        self.command(Command::PairingCode { code: code.into() });
    }

    /// 提交画面配对的 PIN。
    pub fn submit_pin(&self, pin: &str, client_name: Option<&str>) {
        self.command(Command::SubmitPin {
            pin: pin.into(),
            client_name: client_name.map(str::to_string),
        });
    }

    /// 测速并选画质。
    pub fn probe(&self) {
        self.command(Command::Probe);
    }

    /// 按画面码率请求平滑发送（1.5 倍）。
    pub fn set_pace_for_bitrate(&self, bitrate_kbps: u32) {
        self.command(Command::SetPace {
            bitrate_kbps: Some(bitrate_kbps),
            pace_kbps: None,
        });
    }

    /// 串流已开始。
    pub fn stream_started(&self, bitrate_kbps: Option<u32>) {
        self.command(Command::StreamStarted { bitrate_kbps });
    }

    /// 串流已停止。
    pub fn stream_stopped(&self) {
        self.command(Command::StreamStopped);
    }

    /// 系统报告网络变了。
    pub fn network_changed(&self) {
        self.command(Command::NetworkChanged);
    }

    /// 打开或关闭麦克风（结果见 `mic` 事件）。
    pub fn set_mic(&self, on: bool) {
        self.command(Command::Mic { on });
    }

    /// 交进来一段麦克风声音（48 kHz 单声道 16 位，长度任意）。可以从任何线程调用，不阻塞（在调用方的线程上
    /// 编码，每 20 毫秒的声音约几十微秒）。没连上、麦克风关着、对方不能用时直接丢掉。
    pub fn push_mic_pcm(&self, pcm: &[i16]) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let input = self.mic.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(i) = input {
                i.push_i16(pcm);
            }
        }));
    }
}

impl Drop for MobileSession {
    fn drop(&mut self) {
        self.close();
    }
}
