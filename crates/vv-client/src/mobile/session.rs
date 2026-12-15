//! 会话的内部任务：对照 vv-desktop 的 `controller_role.rs` 编排 [`Controller`]。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::task::{Id, JoinSet};
use vv_agent::{
    Confidence, ConnectedInfo, Controller, ControllerConfig, ControllerEvent, ControllerEvents,
    Error, ExtendMode, ExtendReply, InputBlock, KeymapReply, PathInfo, PathKind, PathMode,
    STEPS_LEGEND, StatsReport, TransportOptions,
};
use vv_proto::ports;
use vv_proto::session::extend_state;

use super::errors::{error_code, user_message};
use super::{
    Command, Emitter, Event, LineLevelName, LinkStats, MobileConfig, PaceStatus, ProbeSummary,
    QualityInfo, Stage, TunnelInfo,
};
use crate::history::{HistoryStore, now_unix};
use crate::quality::{
    self, CongestionWatch, History, LineLevel, LinkSample, ProbeOutcome, SegmentLog,
};
use crate::stream::{StreamSettings, normalize_server};

/// 画面配对时报给对方 Sunshine 的默认客户端名称（与桌面版相同）。
const CLIENT_NAME: &str = "vv远程";
/// 没给本机名称时用的名字。
const DEFAULT_DEVICE_NAME: &str = "安卓设备";
/// 统计事件的间隔（连接库按这个间隔产生统计）。
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// 两次 `link_stats` 事件之间至少隔多久。
const STATS_MIN_GAP: Duration = Duration::from_millis(950);
/// 请对方换键位方案时最多等多久回复（与桌面版 `core::keymap::CONTROLLER_WAIT` 相同：
/// 对方换方案要重启画面服务，最坏两次各 90 秒，再加余量）。
const KEYMAP_WAIT: Duration = Duration::from_secs(210);
/// 请对方换键位方案后多久还没回复，就告诉用户“对方正在准备”。
const KEYMAP_SLOW: Duration = Duration::from_secs(1);
/// 请对方准备副屏时最多等多久（与键位方案相同：要重启画面服务，失败时还要恢复再重启一次）。
const EXTEND_WAIT: Duration = KEYMAP_WAIT;

/// 会话怎么结束的。
enum End {
    /// 调用方关闭。
    Closed,
    /// 对方主动停止了被控。
    PeerQuit(Error),
    /// 出错。
    Failed(Error),
}

pub(super) async fn run(
    cfg: MobileConfig,
    mut rx: mpsc::UnboundedReceiver<Command>,
    em: Arc<Emitter>,
    mic: super::MicSlot,
) {
    let end = session(cfg, &mut rx, &em, &mic).await;
    *mic.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let e = match end {
        End::Closed => {
            tracing::info!("[控制] 会话已关闭");
            Event::Ended {
                ok: true,
                code: "closed".into(),
                message: "已断开。".into(),
                by_peer: false,
            }
        }
        End::PeerQuit(e) => {
            let message = user_message(&e);
            tracing::info!("[控制] 对方已停止被控：{e}");
            em.emit(Event::HostQuit {
                message: message.clone(),
            });
            Event::Ended {
                ok: false,
                code: error_code(&e).into(),
                message,
                by_peer: true,
            }
        }
        End::Failed(e) => {
            tracing::info!("[控制] 会话结束：{e}");
            Event::Ended {
                ok: false,
                code: error_code(&e).into(),
                message: user_message(&e),
                by_peer: false,
            }
        }
    };
    em.emit(e);
}

fn stage(em: &Emitter, stage: Stage, text: &str) {
    tracing::info!("[控制] {text}");
    em.emit(Event::Stage {
        stage,
        text: text.into(),
    });
}

/// 连接中、等配对码时也要处理的命令；返回 `true` 表示要关闭。
async fn idle_command(c: Option<Command>, ctl: Option<&Controller>, em: &Emitter) -> bool {
    match c {
        None | Some(Command::Close) => true,
        Some(Command::NetworkChanged) => {
            if let Some(ctl) = ctl {
                ctl.network_changed().await;
            }
            false
        }
        Some(Command::SubmitPin { .. }) => {
            em.emit(Event::PinResult {
                ok: false,
                message: Some("还没有连上对方。".into()),
            });
            false
        }
        Some(c) => {
            tracing::debug!("[控制] 还没连上，忽略命令 {}", c.name());
            false
        }
    }
}

async fn session(
    cfg: MobileConfig,
    rx: &mut mpsc::UnboundedReceiver<Command>,
    em: &Arc<Emitter>,
    mic: &super::MicSlot,
) -> End {
    let Some(code) = vv_proto::normalize_code(&cfg.device_code) else {
        return End::Failed(Error::InvalidDeviceCode);
    };
    let server = normalize_server(&cfg.server);
    let candidates: Vec<String> = cfg.servers.iter().map(|s| normalize_server(s)).collect();
    if vv_agent::server_list(&server, &candidates).is_empty() {
        return End::Failed(Error::InvalidConfig("没有填写服务器地址".into()));
    }
    if cfg.data_dir.as_os_str().is_empty() {
        return End::Failed(Error::InvalidConfig("没有给出数据目录".into()));
    }
    if let Err(e) = std::fs::create_dir_all(&cfg.data_dir) {
        return End::Failed(Error::Storage(format!(
            "无法创建数据目录 {}：{e}",
            cfg.data_dir.display()
        )));
    }
    let name = vv_proto::session::sanitize_name(&cfg.device_name);
    let ccfg = ControllerConfig {
        server,
        server_candidates: candidates,
        access_key: cfg
            .access_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string),
        device_name: if name.is_empty() {
            DEFAULT_DEVICE_NAME.into()
        } else {
            name
        },
        data_dir: cfg.data_dir.clone(),
        listen_ip: cfg.listen_ip,
        local_base: cfg.local_base_port,
        path_mode: PathMode::Auto,
        transport: TransportOptions::default(),
        iroh_relay_url: None,
        stats_interval: Some(STATS_INTERVAL),
        // 第一版不做剪贴板同步和文件互传：不声明这两个功能，对方就不会发相应的消息。
        clipboard: None,
        transfer: None,
        // 麦克风：声明这个功能（每次连接默认关着，调用方用 `mic` 命令打开）。
        mic: true,
    };
    let settings = cfg.quality.stream_settings();
    tracing::info!(
        "[控制] 开始连接设备码 {}；画质起点 {}（屏幕 {}×{}、{:.0} Hz）",
        vv_proto::format_code(&code),
        settings.summary(),
        cfg.quality.screen_width,
        cfg.quality.screen_height,
        cfg.quality.screen_refresh_hz
    );
    let history = HistoryStore::new(&cfg.data_dir);
    let mut pairing = cfg.pairing_code.clone().filter(|s| !s.trim().is_empty());

    // 1. 建隧道（第一次连接时要配对码）。
    let (ctl, ev, info) = loop {
        if pairing.is_some() {
            stage(em, Stage::Pairing, "正在配对并连接对方电脑…");
        } else {
            stage(em, Stage::Connecting, "正在查找并连接对方电脑…");
        }
        let (ctl, mut ev) = Controller::start(ccfg.clone(), &code, pairing.as_deref());
        let outcome = loop {
            tokio::select! {
                e = ev.recv() => match e {
                    Some(ControllerEvent::Connected(info)) => break Ok(info),
                    Some(ControllerEvent::Disconnected { error }) => break Err(error),
                    Some(ControllerEvent::Paired { host_name }) => {
                        tracing::info!("[控制] 与「{host_name}」配对成功，以后连接不再需要配对码");
                        em.emit(Event::Paired { host_name });
                    }
                    Some(ControllerEvent::Warning(w)) => {
                        tracing::warn!("[控制] {w}");
                        em.emit(Event::Warning { message: w });
                    }
                    Some(ControllerEvent::Server { url, addresses }) => {
                        em.emit(server_event(&ccfg.servers(), url, &addresses));
                    }
                    Some(_) => {}
                    None => break Err(Error::Shutdown),
                },
                c = rx.recv() => {
                    if idle_command(c, Some(&ctl), em).await {
                        ctl.shutdown().await;
                        return End::Closed;
                    }
                }
            }
        };
        let message = match outcome {
            Ok(info) => break (ctl, ev, info),
            Err(e @ Error::PairingCodeRequired) => Event::PairingCodeRequired {
                wrong_code: false,
                attempts_left: None,
                message: user_message(&e),
            },
            Err(e @ Error::PairingFailed { attempts_left }) => Event::PairingCodeRequired {
                wrong_code: true,
                attempts_left: Some(attempts_left),
                message: user_message(&e),
            },
            Err(e @ Error::InvalidPairingCode) => Event::PairingCodeRequired {
                wrong_code: true,
                attempts_left: None,
                message: user_message(&e),
            },
            // 本机记得对方、对方却不认本机了（被对方移除过、对方重装过等）：以前直接报错结束，再连还是同样的
            // 结果，用户没有地方输入配对码，就卡死了。现在和第一次连接一样，请用户输入配对码重新配对。
            Err(Error::NotTrusted) => Event::PairingCodeRequired {
                wrong_code: false,
                attempts_left: None,
                message: super::errors::NOT_TRUSTED_REPAIR.into(),
            },
            Err(e @ Error::HostQuit { .. }) => return End::PeerQuit(e),
            Err(e) => return End::Failed(e),
        };
        drop(ctl);
        tracing::info!("[控制] 需要配对码");
        em.emit(message);
        pairing = loop {
            match rx.recv().await {
                Some(Command::PairingCode { code }) => break Some(code),
                c => {
                    if idle_command(c, None, em).await {
                        return End::Closed;
                    }
                }
            }
        };
    };

    // 2. 已连上：请对方按默认键位处理按键（同时测速），然后告诉调用方隧道已就绪。
    let mut c = Connected::new(Arc::new(ctl), em.clone(), code, settings, history, info);
    c.servers = ccfg.servers();
    c.extend_requested = cfg.extend_display;
    *mic.lock().unwrap_or_else(|e| e.into_inner()) = Some(c.ctl.mic_input());
    let end = c.run(ev, rx, cfg.auto_probe).await;
    c.finish(end).await
}

/// 连上之后的状态。
struct Connected {
    ctl: Arc<Controller>,
    em: Arc<Emitter>,
    code: String,
    settings: StreamSettings,
    history: HistoryStore,
    info: ConnectedInfo,
    tasks: JoinSet<Done>,
    keymap_task: Option<Id>,
    probe_task: Option<Id>,
    tunnel_ready_sent: bool,
    /// 隧道就绪之前就选好的画质，等 `tunnel_ready` 发出后再发。
    pending_quality: Option<QualityInfo>,
    /// 最近选定的画质码率。
    chosen_kbps: Option<u32>,
    /// 调用方自己设过平滑发送：不再自动设。
    pace_override: bool,
    stream: Option<Segment>,
    congestion: CongestionWatch,
    advice: Option<String>,
    last_stats_emit: Option<Instant>,
    last_stats_log: Option<Instant>,
    last_level: Option<LineLevel>,
    /// 已告诉调用方的“对方键鼠受阻”状态。
    host_input: Option<InputBlock>,
    /// 配置里的服务器候选地址（收到“选定服务器”时据此算出要保存的新列表）。
    servers: Vec<String>,
    /// 这次连接要当对方的副屏。
    extend_requested: bool,
    extend_task: Option<Id>,
    /// 对方的副屏准备好了：虚拟屏的模式。
    extend_mode: Option<ExtendMode>,
}

/// “选定了服务器地址”事件：算出应当保存的候选地址列表。
fn server_event(current: &[String], url: String, advertised: &[String]) -> Event {
    let servers = crate::servers::merge_candidates(current, &url, advertised);
    let canon: Vec<String> = current.iter().map(|s| crate::servers::canon(s)).collect();
    let changed = servers != canon;
    tracing::info!(
        "[服务器] 用的是 {url}{}",
        if changed {
            "；候选地址已按服务器的最新情况更新"
        } else {
            ""
        }
    );
    Event::Server {
        url,
        servers,
        changed,
    }
}

/// 一段串流。
struct Segment {
    start: Instant,
    bitrate_kbps: Option<u32>,
    log: SegmentLog,
    relay: Option<bool>,
}

/// 后台任务的结果。
enum Done {
    Keymap(Result<KeymapReply, Error>, Duration),
    Extend(Result<ExtendReply, Error>, Duration),
    Probe(ProbeOutcome),
    Other,
}

impl Connected {
    fn new(
        ctl: Arc<Controller>,
        em: Arc<Emitter>,
        code: String,
        settings: StreamSettings,
        history: HistoryStore,
        info: ConnectedInfo,
    ) -> Self {
        Self {
            ctl,
            em,
            code,
            settings,
            history,
            info,
            tasks: JoinSet::new(),
            keymap_task: None,
            probe_task: None,
            tunnel_ready_sent: false,
            pending_quality: None,
            chosen_kbps: None,
            pace_override: false,
            stream: None,
            congestion: CongestionWatch::default(),
            advice: None,
            last_stats_emit: None,
            last_stats_log: None,
            last_level: None,
            host_input: None,
            servers: Vec::new(),
            extend_requested: false,
            extend_task: None,
            extend_mode: None,
        }
    }

    /// 键位方案定好之后：要当副屏就请对方准备（结果出来后再发 `tunnel_ready`），否则直接发 `tunnel_ready`。
    fn after_keymap(&mut self) {
        if !self.extend_requested || self.extend_task.is_some() || self.tunnel_ready_sent {
            self.send_tunnel_ready();
            return;
        }
        let (w, h) = self.settings.resolution.size();
        let want = ExtendMode {
            width: w,
            height: h,
            fps: self.settings.fps.clamp(10, 240),
        };
        if !self.info.extend_supported {
            tracing::info!("[控制] 对方的版本不支持副屏");
            self.em.emit(Event::Extend {
                state: extend_state::UNSUPPORTED.into(),
                width: want.width,
                height: want.height,
                fps: want.fps,
                message: Some(
                    "对方的 vv远程 版本较旧（或不是电脑版），不能当副屏。请对方更新到新版本。"
                        .into(),
                ),
            });
            self.send_tunnel_ready();
            return;
        }
        tracing::info!("[控制] 请对方准备副屏（{}）", want.label());
        stage(
            &self.em,
            Stage::PreparingRemote,
            "对方正在建虚拟屏并重启画面服务，请稍候（约几秒到半分钟）…",
        );
        let ctl = self.ctl.clone();
        let h = self.tasks.spawn(async move {
            let t0 = Instant::now();
            let r = ctl.extend_start(want, EXTEND_WAIT).await;
            Done::Extend(r, t0.elapsed())
        });
        self.extend_task = Some(h.id());
    }

    fn on_extend(&mut self, r: Result<ExtendReply, Error>, took: Duration) {
        self.extend_task = None;
        let (w, h) = self.settings.resolution.size();
        let fallback = ExtendMode {
            width: w,
            height: h,
            fps: self.settings.fps,
        };
        let secs = took.as_secs_f64();
        let ev = match r {
            Ok(rep) if rep.is_ready() => {
                tracing::info!(
                    "[控制] 对方的副屏已就绪：{}（从请求到就绪 {secs:.1} 秒）",
                    rep.mode.label()
                );
                self.extend_mode = Some(rep.mode);
                Event::Extend {
                    state: rep.state,
                    width: rep.mode.width,
                    height: rep.mode.height,
                    fps: rep.mode.fps,
                    message: None,
                }
            }
            Ok(rep) => {
                let why = rep.message.clone().unwrap_or_else(|| "原因不明".into());
                tracing::info!(
                    "[控制] 对方没能准备副屏（{}，{secs:.1} 秒）：{why}",
                    rep.state
                );
                let head = match rep.state.as_str() {
                    extend_state::DRIVER_MISSING => {
                        "对方电脑还没有装虚拟显示器驱动，不能当它的副屏。"
                    }
                    extend_state::BUSY => "对方电脑正忙，这次不能当它的副屏。",
                    extend_state::UNSUPPORTED => "对方电脑不支持副屏。",
                    _ => "对方没能准备好副屏。",
                };
                Event::Extend {
                    state: rep.state.clone(),
                    width: rep.mode.width,
                    height: rep.mode.height,
                    fps: rep.mode.fps,
                    message: Some(format!("{head}（对方说：{why}）")),
                }
            }
            Err(e) => {
                tracing::info!("[控制] 没能请对方准备副屏：{e}");
                Event::Extend {
                    state: extend_state::FAILED.into(),
                    width: fallback.width,
                    height: fallback.height,
                    fps: fallback.fps,
                    message: Some(match e {
                        Error::Timeout => format!("等了 {secs:.0} 秒对方都没有准备好副屏"),
                        e => format!("没能请对方准备副屏：{}", user_message(&e)),
                    }),
                }
            }
        };
        self.em.emit(ev);
        self.send_tunnel_ready();
    }

    async fn run(
        &mut self,
        mut ev: ControllerEvents,
        rx: &mut mpsc::UnboundedReceiver<Command>,
        auto_probe: bool,
    ) -> End {
        tracing::info!(
            "[控制] 已连上「{}」（{}），本地地址 {}",
            self.info.host_name,
            describe_path(self.info.path.as_ref()),
            self.info.moonlight_address()
        );
        // 键位方案要在 Moonlight 碰到对方的画面服务之前定好（对方换方案时会重启画面服务）。
        // 第一版不做 Mac 键位方案：一律请对方按默认键位处理（上一台 Mac 主控端可能让它换成了 Mac 习惯，
        // 与桌面版 Windows 主控端的做法相同）。
        let mut slow = None;
        if self.info.keymap_supported {
            let ctl = self.ctl.clone();
            let h = self.tasks.spawn(async move {
                let t0 = Instant::now();
                let r = ctl
                    .set_keymap(vv_proto::session::keymap::DEFAULT, KEYMAP_WAIT)
                    .await;
                Done::Keymap(r, t0.elapsed())
            });
            self.keymap_task = Some(h.id());
            slow = Some(Box::pin(tokio::time::sleep(KEYMAP_SLOW)));
        } else {
            tracing::info!("[控制] 对方的版本不支持键位方案，按键原样交给对方");
            self.after_keymap();
        }
        if auto_probe {
            self.start_probe();
        }
        // 对方的键鼠受阻状态可能在“已连上”之前就到了（那时的事件没处理），按当前状态补上。
        let b = self.ctl.host_input_block();
        self.set_host_input(b);
        loop {
            tokio::select! {
                e = ev.recv() => match e {
                    Some(ControllerEvent::Disconnected { error }) => {
                        return match error {
                            e @ Error::HostQuit { .. } => End::PeerQuit(e),
                            e => End::Failed(e),
                        };
                    }
                    None => return End::Failed(Error::Shutdown),
                    Some(e) => self.on_controller_event(e),
                },
                c = rx.recv() => match c {
                    None | Some(Command::Close) => return End::Closed,
                    Some(c) => self.on_command(c),
                },
                Some(r) = self.tasks.join_next_with_id(), if !self.tasks.is_empty() => {
                    match r {
                        Ok((id, done)) => self.on_done(id, done),
                        Err(e) => self.on_task_failed(e.id(), e.is_panic()),
                    }
                }
                _ = async { slow.as_mut().expect("有计时器时才等").await }, if slow.is_some() => {
                    slow = None;
                    if self.keymap_task.is_some() {
                        stage(
                            &self.em,
                            Stage::PreparingRemote,
                            "对方正在改用默认键位，需要重启画面服务，请稍候（约几秒到半分钟）…",
                        );
                    }
                }
            }
        }
    }

    /// 收尾：记下串流结果，停掉后台任务；调用方关闭时告诉对方“主控端已退出”。
    async fn finish(mut self, end: End) -> End {
        self.finish_stream();
        // 等后台任务都停下（它们持有连接的引用），之后才能拿回连接去告别。
        self.tasks.shutdown().await;
        match Arc::try_unwrap(self.ctl) {
            Ok(ctl) => {
                if matches!(end, End::Closed) {
                    if self.extend_mode.is_some() {
                        // 告诉对方不再当副屏（对方在连接断开时也会自动收拾）。
                        ctl.extend_stop();
                    }
                    ctl.shutdown().await;
                }
            }
            Err(_) => tracing::warn!("[控制] 收尾时连接仍被占用，直接关闭（不发告别）"),
        }
        end
    }

    fn send_tunnel_ready(&mut self) {
        if self.tunnel_ready_sent {
            return;
        }
        self.tunnel_ready_sent = true;
        let info = &self.info;
        let ip = info.listen_ip;
        let local = |hp: u16| info.local_addr(hp).map(|a| a.port());
        let t = TunnelInfo {
            host_name: info.host_name.clone(),
            host_id: info.host_peer_id.clone(),
            listen_ip: ip.to_string(),
            http_port: info.local_base,
            https_port: ports::port_at(info.local_base, ports::TCP_OFFSETS[0]).unwrap_or(0),
            tcp_ports: ports::tcp_ports(info.host_base)
                .into_iter()
                .filter_map(local)
                .collect(),
            udp_ports: ports::udp_ports(info.host_base)
                .into_iter()
                .filter_map(local)
                .collect(),
            moonlight_address: SocketAddr::new(ip, info.local_base).to_string(),
            path: info.path.as_ref().map(|p| p.kind.into()),
            rtt_ms: info.path.as_ref().map(|p| p.rtt_ms),
            probe_supported: info.probe_supported,
            pace_supported: info.pace_supported,
        };
        tracing::info!("[控制] 隧道已就绪，可以开始画面配对");
        self.em.emit(Event::TunnelReady(t));
        self.emit_mic(self.ctl.mic_view(), None);
        if let Some(q) = self.pending_quality.take() {
            self.emit_quality(q);
        }
    }

    fn start_probe(&mut self) {
        if self.probe_task.is_some() {
            tracing::info!("[测速] 正在测速，忽略重复的请求");
            return;
        }
        let ctl = self.ctl.clone();
        let em = self.em.clone();
        let supported = self.info.probe_supported;
        let ceiling = (self.settings.limit_mbps() as f64 * 1000.0 * quality::PROBE_HEADROOM) as u32;
        let h = self.tasks.spawn(async move {
            let first = run_probe(&ctl, &em, supported, ceiling, true).await;
            Done::Probe(recheck_path(&ctl, &em, supported, ceiling, first).await)
        });
        self.probe_task = Some(h.id());
    }

    fn on_done(&mut self, id: Id, done: Done) {
        match done {
            Done::Keymap(r, took) => {
                self.keymap_task = None;
                let secs = took.as_secs_f64();
                match r {
                    Ok(rep) if rep.applied => {
                        tracing::info!("[控制] 对方已按默认键位处理按键（用时 {secs:.1} 秒）")
                    }
                    Ok(rep) => tracing::info!(
                        "[控制] 对方没有改用默认键位（{}）",
                        rep.message.as_deref().unwrap_or("原因不明")
                    ),
                    Err(e) => tracing::info!("[控制] 没能请对方改用默认键位：{e}"),
                }
                self.after_keymap();
            }
            Done::Extend(r, took) => self.on_extend(r, took),
            Done::Probe(p) => {
                self.probe_task = None;
                self.on_probe(p);
            }
            Done::Other => {}
        }
        let _ = id;
    }

    fn on_task_failed(&mut self, id: Id, panic: bool) {
        tracing::error!("[控制] 后台任务{}", if panic { " panic" } else { "被取消" });
        if self.keymap_task == Some(id) {
            self.keymap_task = None;
            self.after_keymap();
        }
        if self.extend_task == Some(id) {
            self.on_extend(Err(Error::Protocol("内部错误".into())), Duration::ZERO);
        }
        if self.probe_task == Some(id) {
            self.probe_task = None;
            self.on_probe(ProbeOutcome::Failed("内部错误".into()));
        }
    }

    fn on_probe(&mut self, probe: ProbeOutcome) {
        let path = self.ctl.current_path();
        let hist = History::from_outcomes(
            &self.history.outcomes(&self.code),
            path.as_ref().map(|p| p.kind != PathKind::Direct),
            now_unix(),
        );
        if let Some(t) = &hist.text {
            tracing::info!("[控制] 记住的结果：{t}");
        }
        let choice = quality::choose(&self.settings, &probe, &hist);
        tracing::info!(
            "[控制] 画质：{}（{}）",
            choice.plan.summary(),
            choice.reason
        );
        let summary = match &probe {
            ProbeOutcome::Measured(r) => ProbeSummary {
                outcome: "measured".into(),
                estimate_kbps: Some(r.estimate_kbps),
                at_least: r.at_least,
                clean_kbps: Some(r.clean_kbps),
                rtt_ms: r.rtt_ms,
                text: r.summary(),
            },
            ProbeOutcome::Unsupported => ProbeSummary {
                outcome: "unsupported".into(),
                estimate_kbps: None,
                at_least: false,
                clean_kbps: None,
                rtt_ms: None,
                text: "对方的 vv远程 版本较旧，不支持测速".into(),
            },
            ProbeOutcome::Failed(e) => ProbeSummary {
                outcome: "failed".into(),
                estimate_kbps: None,
                at_least: false,
                clean_kbps: None,
                rtt_ms: None,
                text: format!("测速没成功（{e}）"),
            },
        };
        let reason = match (&choice.notice, &probe) {
            (Some(n), _) => n.clone(),
            (None, ProbeOutcome::Measured(_)) if self.settings.is_auto() => {
                format!("网速够用，按设定的最高画质：{}", choice.plan.summary())
            }
            (None, ProbeOutcome::Measured(_)) => {
                format!("网速够用，按设定的画质：{}", choice.plan.summary())
            }
            (None, _) => format!("{}，按设定的画质：{}", summary.text, choice.plan.summary()),
        };
        let (width, height) = choice.plan.resolution.size();
        let q = QualityInfo {
            width,
            height,
            fps: choice.plan.fps,
            bitrate_kbps: choice.plan.bitrate_kbps,
            summary: choice.plan.summary(),
            reason,
            notice: choice.notice.clone(),
            detail: choice.reason.clone(),
            probe: summary,
        };
        self.chosen_kbps = Some(q.bitrate_kbps);
        if self.tunnel_ready_sent {
            self.emit_quality(q);
        } else {
            self.pending_quality = Some(q);
        }
    }

    /// 发 `quality_chosen`，并（调用方没自己设过时）按画面码率请求平滑发送。
    fn emit_quality(&mut self, mut q: QualityInfo) {
        // 副屏：分辨率和帧率按对方虚拟屏的实际模式（不缩放），码率仍按测速。
        if let Some(m) = self.extend_mode {
            q.width = m.width;
            q.height = m.height;
            q.fps = m.fps;
            q.summary = format!(
                "副屏 {}×{} · {} 帧 · {}",
                m.width,
                m.height,
                m.fps,
                quality::mbps_text(q.bitrate_kbps)
            );
        }
        let kbps = q.bitrate_kbps;
        self.em.emit(Event::QualityChosen(q));
        if !self.pace_override {
            self.apply_pace(quality::pace_kbps(kbps));
        }
    }

    fn apply_pace(&self, kbps: u32) {
        let (status, message) = match self.ctl.set_pace(kbps) {
            Ok(()) => {
                tracing::info!(
                    "[控制] 已请对方按 {:.1} Mbps 平滑发送画面数据",
                    kbps as f64 / 1000.0
                );
                (PaceStatus::Applied, None)
            }
            Err(Error::PaceUnsupported) => {
                tracing::info!("[控制] 对方版本较旧，不支持平滑发送");
                (
                    PaceStatus::Unsupported,
                    Some("对方的 vv远程 版本较旧，不支持平滑发送：画面数据会成批突发，线路较差时更容易丢帧。请对方更新到新版本。".to_string()),
                )
            }
            Err(Error::NotConnected) => (
                PaceStatus::Pending,
                Some("现在没有连着，重新连上后自动下发。".to_string()),
            ),
            Err(e) => {
                tracing::warn!("请对方平滑发送失败：{e}");
                (PaceStatus::Failed, Some(user_message(&e)))
            }
        };
        self.em.emit(Event::Pace {
            status,
            pace_kbps: kbps.min(vv_proto::session::PACE_MAX_KBPS),
            message,
        });
    }

    fn on_command(&mut self, c: Command) {
        tracing::debug!("[控制] 命令 {}", c.name());
        match c {
            Command::Close => {}
            Command::PairingCode { .. } => {
                tracing::debug!("[控制] 已连上，忽略配对码");
            }
            Command::SubmitPin { pin, client_name } => {
                let ctl = self.ctl.clone();
                let em = self.em.clone();
                self.tasks.spawn(async move {
                    let name = client_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(CLIENT_NAME)
                        .to_string();
                    tracing::info!("[控制] 把画面配对码交给对方（客户端名称「{name}」）");
                    let r = ctl.submit_sunshine_pin(&pin, &name).await;
                    match &r {
                        Ok(()) => tracing::info!("[控制] 对方已收下画面配对码"),
                        Err(e) => tracing::info!("[控制] 对方没能收下画面配对码：{e}"),
                    }
                    em.emit(Event::PinResult {
                        ok: r.is_ok(),
                        message: r.err().map(|e| match e {
                            Error::SunshinePinRejected(_) | Error::InvalidSunshinePin => {
                                user_message(&e)
                            }
                            e => format!("对方电脑没能完成画面配对：{}", user_message(&e)),
                        }),
                    });
                    Done::Other
                });
            }
            Command::Probe => self.start_probe(),
            Command::SetPace {
                bitrate_kbps,
                pace_kbps,
            } => {
                let kbps = match (pace_kbps, bitrate_kbps) {
                    (Some(p), _) => p,
                    (None, Some(b)) => quality::pace_kbps(b),
                    (None, None) => {
                        tracing::warn!("[控制] set_pace 命令没有给速率，忽略");
                        return;
                    }
                };
                self.pace_override = true;
                self.apply_pace(kbps);
            }
            Command::StreamStarted { bitrate_kbps } => {
                self.finish_stream();
                let now = Instant::now();
                self.congestion.restart(now);
                self.advice = None;
                let bitrate = bitrate_kbps.or(self.chosen_kbps);
                tracing::info!(
                    "[控制] 串流已开始（码率 {}）",
                    bitrate.map_or("未知".into(), quality::mbps_text)
                );
                self.stream = Some(Segment {
                    start: now,
                    bitrate_kbps: bitrate,
                    log: SegmentLog::default(),
                    relay: self.ctl.current_path().map(|p| p.kind != PathKind::Direct),
                });
            }
            Command::StreamStopped => {
                tracing::info!("[控制] 串流已停止");
                self.finish_stream();
            }
            Command::Mic { on } => {
                let err = self.ctl.set_mic(on).err();
                if let Some(e) = &err {
                    tracing::info!(
                        "[麦克风] 没能{}麦克风：{e}",
                        if on { "打开" } else { "关掉" }
                    );
                }
                self.emit_mic(self.ctl.mic_view(), err.map(|e| user_message(&e)));
            }
            Command::NetworkChanged => {
                let ctl = self.ctl.clone();
                self.tasks.spawn(async move {
                    ctl.network_changed().await;
                    Done::Other
                });
            }
        }
    }

    /// 结束一段串流：够久、顺利的话记下来（下次选码率时参考）。
    fn finish_stream(&mut self) {
        let Some(seg) = self.stream.take() else {
            return;
        };
        self.advice = None;
        let secs = seg.start.elapsed().as_secs() as u32;
        let Some(bitrate) = seg.bitrate_kbps else {
            return;
        };
        if let Some(mut o) = seg.log.clean(bitrate, secs, now_unix(), seg.relay) {
            o.paced = Some(self.ctl.pace_kbps() > 0);
            tracing::info!(
                "[控制] 记下这次串流的结果：{:?}，码率 {}，线路实际约 {:.1} Mbps，{} 秒",
                o.kind,
                quality::mbps_text(o.bitrate_kbps),
                o.wire_kbps as f64 / 1000.0,
                o.secs
            );
            self.history.record(&self.code, o);
        }
    }

    fn on_controller_event(&mut self, e: ControllerEvent) {
        match e {
            ControllerEvent::Stats(r) => self.on_stats(&r),
            ControllerEvent::PathChanged(p) => {
                tracing::info!("[控制] 路径变了：{p}");
                self.em.emit(Event::PathChanged {
                    path: Some(p.kind.into()),
                    rtt_ms: Some(p.rtt_ms),
                });
            }
            ControllerEvent::HostInput(b) => self.set_host_input(b),
            ControllerEvent::Mic(v) => {
                if self.tunnel_ready_sent {
                    self.emit_mic(v, None);
                }
            }
            ControllerEvent::Reconnecting { reason } => {
                tracing::info!("[控制] 网络不稳定，正在重新连接（{reason}）");
                self.em.emit(Event::Reconnecting {
                    message: "网络不稳定，正在重新连接…".into(),
                    reason,
                });
            }
            ControllerEvent::Connected(i) => {
                tracing::info!("[控制] 已重新连上（{}）", describe_path(i.path.as_ref()));
                if let Some(m) = self.extend_mode.take() {
                    // 对方在连接断开时已经结束了副屏（画面服务改回了原来的屏）。
                    tracing::info!("[控制] 网络中断过，对方已经结束了副屏");
                    self.em.emit(Event::Extend {
                        state: "ended".into(),
                        width: m.width,
                        height: m.height,
                        fps: m.fps,
                        message: Some("网络中断过，对方已经结束了副屏。请重新连接。".into()),
                    });
                }
                self.em.emit(Event::Reconnected {
                    path: i.path.as_ref().map(|p| p.kind.into()),
                    rtt_ms: i.path.as_ref().map(|p| p.rtt_ms),
                });
                self.info = i;
            }
            ControllerEvent::Warning(w) => {
                tracing::warn!("[控制] {w}");
                self.em.emit(Event::Warning { message: w });
            }
            ControllerEvent::Server { url, addresses } => {
                self.em.emit(server_event(&self.servers, url, &addresses));
            }
            ControllerEvent::NetworkReport(r) => {
                tracing::debug!("[网络] 本机：{}", r.summary());
            }
            _ => {}
        }
    }

    /// 发 `mic` 事件。`err` 是这次命令没成功的原因（优先于对方状态的说明）。
    fn emit_mic(&self, v: vv_agent::MicView, err: Option<String>) {
        let (state, device) = match &v.host {
            Some(h) => (
                Some(h.code().to_string()),
                match h {
                    vv_agent::MicState::Ready { device } => Some(device.clone()),
                    _ => None,
                },
            ),
            None => (None, None),
        };
        let message = err.or_else(|| {
            v.host
                .as_ref()
                .filter(|h| !h.is_ready())
                .map(|h| h.controller_text())
        });
        self.em.emit(Event::Mic {
            supported: v.supported,
            on: v.on,
            sending: v.sending,
            state,
            device,
            message,
        });
    }

    /// 对方的键鼠受阻状态：变了才发事件。
    fn set_host_input(&mut self, b: Option<InputBlock>) {
        if self.host_input == b {
            return;
        }
        self.host_input = b;
        match b {
            Some(b) => tracing::info!(
                "[控制] 对方电脑的键盘鼠标被系统拦住（{}），远程操作暂时不起作用",
                input_log(b)
            ),
            None => tracing::info!("[控制] 对方电脑的键盘鼠标不再受阻"),
        }
        self.em.emit(Event::HostInput {
            blocked: b.is_some(),
            reason: b.map(|b| match b {
                InputBlock::ElevatedWindow => "elevated".to_string(),
                InputBlock::SecureDesktop => "secure_desktop".to_string(),
                _ => "unknown".to_string(),
            }),
            message: b.map(input_text),
        });
    }

    fn on_stats(&mut self, r: &StatsReport) {
        let loss = r.link.and_then(|q| q.incoming_delivery).map(|d| 1.0 - d);
        let level = loss.map(LineLevel::of);
        // 日志：每 10 秒（线路好坏变化时立即）写一行完整的隧道统计。
        let log_due = self
            .last_stats_log
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
        if self.stream.is_some() && (log_due || level != self.last_level) {
            self.last_stats_log = Some(Instant::now());
            tracing::info!("[隧道] {}", r.line);
        }
        self.last_level = level;
        if let Some(seg) = &mut self.stream {
            seg.log.feed(r.down_mbps, loss);
            if let Some(p) = r.paths.first() {
                seg.relay = Some(p.kind != PathKind::Direct);
            }
            let sample = r.link.as_ref().and_then(LinkSample::of);
            match self.congestion.feed(sample, Instant::now()) {
                Some(why) => {
                    if self.advice.is_none() {
                        tracing::info!("[控制] {}", why.text());
                    }
                    self.advice = Some(format!(
                        "{}，画面可能会卡。可以降低画质后重新连接，或换个网络。",
                        why.text()
                    ));
                }
                None if level == Some(LineLevel::Good) => self.advice = None,
                None => {}
            }
        }
        if self
            .last_stats_emit
            .is_some_and(|t| t.elapsed() < STATS_MIN_GAP)
        {
            return;
        }
        self.last_stats_emit = Some(Instant::now());
        let p = r.paths.first();
        self.em.emit(Event::LinkStats(LinkStats {
            path: p.map(|p| p.kind.into()),
            rtt_ms: p.map(|p| p.rtt_ms),
            down_mbps: r.down_mbps,
            up_mbps: r.up_mbps,
            loss_pct: loss.map(|l| l * 100.0),
            level: level.map(LineLevelName::from),
            level_text: level.map(|l| l.label().to_string()),
            streaming: self.stream.is_some(),
            advice: self.advice.clone(),
        }));
    }
}

fn input_text(b: InputBlock) -> String {
    match b {
        InputBlock::ElevatedWindow => "对方电脑最前面的窗口需要管理员权限，暂时控制不了它。可以请对方电脑前的人处理，或让对方用管理员身份运行 vv远程。".into(),
        InputBlock::SecureDesktop => "对方电脑上正在显示权限确认框或锁屏，暂时控制不了，需要对方电脑前的人处理。".into(),
        _ => "对方电脑暂时不接受远程的键盘鼠标操作。".into(),
    }
}

fn input_log(b: InputBlock) -> &'static str {
    match b {
        InputBlock::ElevatedWindow => "最前面的窗口需要管理员权限",
        InputBlock::SecureDesktop => "正在显示权限确认框或锁屏",
        _ => "原因不明（对方版本更新）",
    }
}

fn describe_path(p: Option<&PathInfo>) -> String {
    match p {
        Some(p) => format!("{}，延迟 {:.0} 毫秒", p.kind.label(), p.rtt_ms),
        None => "线路未知".into(),
    }
}

fn describe_probe_path(p: Option<&PathInfo>) -> String {
    p.map_or("未知路径".to_string(), |p| {
        format!("{} {}", p.kind.label(), p.remote)
    })
}

/// 测一次线路（与桌面版 `controller_role::run_probe` 相同的做法）。`settle`：先等路径稳定。
async fn run_probe(
    ctl: &Controller,
    em: &Emitter,
    supported: bool,
    ceiling_kbps: u32,
    settle: bool,
) -> ProbeOutcome {
    if !supported {
        return ProbeOutcome::Unsupported;
    }
    stage(em, Stage::Probing, "正在测试网速…");
    if settle {
        let (mut path, mut waited) = ctl.wait_path_settled(quality::PATH_SETTLE_MAX).await;
        let mut direct = path.as_ref().is_some_and(|p| p.kind == PathKind::Direct);
        // 双方网络“容易直连”：打洞多半会成，只是可能还没打通，多等一会儿，免得测到中转路径上去。
        let max = quality::path_settle_max(ctl.direct_outlook().map(|o| o.0));
        if !direct && waited < max && ctl.is_connected() {
            let (p, w) = ctl.wait_path_settled(max - waited).await;
            path = p;
            waited += w;
            direct = path.as_ref().is_some_and(|p| p.kind == PathKind::Direct);
        }
        if waited >= Duration::from_millis(50) {
            tracing::info!(
                "[测速] 等路径稳定用了 {:.1} 秒：{}",
                waited.as_secs_f64(),
                if direct {
                    format!("已切到{}", describe_probe_path(path.as_ref()))
                } else {
                    format!(
                        "没有打通直连，按现在的{}测",
                        describe_probe_path(path.as_ref())
                    )
                }
            );
        }
    }
    match ctl.probe_link(ceiling_kbps).await {
        Ok(r) => {
            tracing::info!("[控制] {}", r.summary());
            tracing::info!("[测速] 各档（{STEPS_LEGEND}）：{}", r.steps_text());
            let n = r.notes_text();
            if !n.is_empty() {
                tracing::info!("[测速] 依据：{n}");
            }
            ProbeOutcome::Measured(r)
        }
        Err(Error::ProbeUnsupported) => ProbeOutcome::Unsupported,
        Err(e) => {
            tracing::info!("[测速] 没成功：{e}");
            ProbeOutcome::Failed(user_message(&e))
        }
    }
}

/// 测的路径和现在的路径类型不同（或测速期间路径变了）：重测一次；还对不上就标成“不确定”
/// （与桌面版 `controller_role::recheck_path` 相同）。
async fn recheck_path(
    ctl: &Controller,
    em: &Emitter,
    supported: bool,
    ceiling_kbps: u32,
    probe: ProbeOutcome,
) -> ProbeOutcome {
    let stale = |r: &vv_agent::ProbeResult, now: Option<&PathInfo>| {
        r.path_changed || matches!((r.path.as_ref(), now), (Some(a), Some(b)) if a.kind != b.kind)
    };
    let ProbeOutcome::Measured(first) = &probe else {
        return probe;
    };
    let now = ctl.current_path();
    if !stale(first, now.as_ref()) {
        return probe;
    }
    tracing::info!(
        "[测速] 测速时走的是{}，现在是{}，按现在的路径重测一次",
        describe_probe_path(first.path.as_ref()),
        describe_probe_path(now.as_ref())
    );
    let again = run_probe(ctl, em, supported, ceiling_kbps, false).await;
    let mut r = match again {
        ProbeOutcome::Measured(r) => r,
        _ => first.clone(),
    };
    let now = ctl.current_path();
    if stale(&r, now.as_ref()) {
        r.confidence = Confidence::Uncertain;
        r.notes.push(format!(
            "测速结果已过时：测的是{}，开始串流时是{}",
            describe_probe_path(r.path.as_ref()),
            describe_probe_path(now.as_ref())
        ));
        tracing::info!("[测速] 路径还在变，这次的测速结果可能不准，按“不确定”处理");
    }
    ProbeOutcome::Measured(r)
}
