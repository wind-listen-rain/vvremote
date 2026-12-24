//! 主控端角色（“控制远程电脑”）：建隧道 →（第一次）要配对码 → 检查并自动完成 Moonlight 配对 →
//! 启动 Moonlight 串流 → Moonlight 退出时关闭隧道。用户随时可以断开。

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use vv_agent::{
    Confidence, ConnectedInfo, Controller, ControllerConfig, ControllerEvent, ControllerEvents,
    Error, ExtendMode, PathInfo, PathKind, STEPS_LEGEND, TransportOptions,
};
use vv_proto::session::extend_state;

use super::app::{CoreEvent, CtlCmd, Inner, MarkRole, Milestone};
use super::child::Spawned;
use super::errors::friendly;
use super::host_role::path_label;
use super::input_guard;
use super::keymap;
use super::moonlight::{self, ListError, Moonlight};
use super::network;
use super::quality::{
    self, CongestionWatch, History, LineLevel, LinkSample, ProbeOutcome, SegmentLog,
};
use super::settings::{LinkMemo, now_unix};
use super::state::{CtlPhase, LineView};
use super::sunshine::LogTail;
use crate::platform::{self, ListenStrategy};

/// Moonlight 配对时报给对方的客户端名称。
const CLIENT_NAME: &str = "vv远程";
/// 测速前最多等多久让路径稳定下来（`auto` 策略下 iroh 打通直连后才切过去，画面走的是之后的路径）。
/// 已经是直连时不等；这段等待与 `Moonlight list`、配对同时进行。双方网络“容易直连”时等得更久，
/// 见 [`quality::path_settle_max`]。
const PATH_SETTLE_MAX: Duration = quality::PATH_SETTLE_MAX;

/// 配对过程中，设置文件显示还没配对时，`list` 最多隔多久仍运行一次。
const PAIR_LIST_MAX_GAP: Duration = Duration::from_secs(5);
/// 配对过程中多久看一次设置文件。
const PAIR_INI_POLL: Duration = Duration::from_millis(250);

/// 会话的结果。
enum Stop {
    /// 用户取消或断开。
    Cancelled,
    /// 出错（给用户看的说明）。
    Failed(String),
    /// 对方主动停止了被控（给用户看的说明）。
    PeerQuit(String),
    /// 要当对方的副屏，但对方没能准备好（附对方给的原因）。界面上提供“改为普通控制”。
    ExtendRefused(String),
}

impl From<String> for Stop {
    fn from(s: String) -> Self {
        Stop::Failed(s)
    }
}

pub(crate) async fn run(
    inner: Arc<Inner>,
    code_input: String,
    pairing: Option<String>,
    extend: bool,
    mut rx: mpsc::UnboundedReceiver<CtlCmd>,
) {
    let code = vv_proto::normalize_code(&code_input).unwrap_or_else(|| code_input.clone());
    inner.update(|s| {
        s.ctl.extend = super::state::CtlExtendView {
            requested: extend,
            ..Default::default()
        }
    });
    if extend {
        inner.progress("[控制] 这次连接当作对方的副屏");
    }
    let r = session(&inner, &code_input, pairing, extend, &mut rx).await;
    inner.update(|s| {
        s.ctl.host_peer = None;
        s.ctl.mic = Default::default();
    });
    match r {
        Ok(()) | Err(Stop::Cancelled) => {
            inner.update(|s| s.ctl.phase = CtlPhase::Idle);
            inner.progress("[控制] 已断开");
            inner.emit(CoreEvent::SessionEnded(Ok(())));
        }
        Err(Stop::Failed(message)) => {
            inner.progress(format!("[控制] 出错：{message}"));
            inner.update(|s| {
                s.ctl.phase = CtlPhase::Failed {
                    device_code: code,
                    message: message.clone(),
                    ended_by_peer: false,
                }
            });
            inner.emit(CoreEvent::SessionEnded(Err(message)));
        }
        Err(Stop::ExtendRefused(message)) => {
            inner.progress(format!("[控制] 没能当对方的副屏：{message}"));
            inner.update(|s| {
                s.ctl.extend.mode = None;
                s.ctl.extend.refused = Some(message.clone());
                s.ctl.phase = CtlPhase::Failed {
                    device_code: code,
                    message: message.clone(),
                    ended_by_peer: false,
                }
            });
            inner.emit(CoreEvent::SessionEnded(Err(message)));
        }
        Err(Stop::PeerQuit(message)) => {
            inner.progress(format!("[控制] {message}"));
            inner.update(|s| {
                s.ctl.phase = CtlPhase::Failed {
                    device_code: code,
                    message: message.clone(),
                    ended_by_peer: true,
                }
            });
            inner.emit(CoreEvent::SessionEnded(Err(message)));
        }
    }
}

fn set_step(inner: &Inner, code: &str, name: &Option<String>, step: &str) {
    let (c, n, st) = (code.to_string(), name.clone(), step.to_string());
    inner.update(|s| {
        // 保留连接开始时放进去的“上次测得的线路速度”和网络提示。
        let (hint, net_hint) = match &s.ctl.phase {
            CtlPhase::Connecting {
                device_code,
                hint,
                net_hint,
                ..
            } if *device_code == c => (hint.clone(), net_hint.clone()),
            _ => (None, None),
        };
        s.ctl.phase = CtlPhase::Connecting {
            device_code: c,
            name: n,
            step: st,
            hint,
            net_hint,
        }
    });
    inner.progress(format!("[控制] {step}"));
}

/// 本地监听地址。
fn listen_ip(inner: &Inner, code: &str) -> Result<IpAddr, String> {
    if let Some(ip) = inner.cfg.listen_ip {
        return Ok(ip);
    }
    match platform::listen_strategy() {
        ListenStrategy::LoopbackPerHost => {
            let mut got = None;
            inner.modify_settings(|s| got = s.loopback_for(code))?;
            got.map(IpAddr::V4).ok_or_else(|| {
                "本机可分配给远程电脑的地址已用完（最多 253 台）。请删除数据目录里 vvremote.json 的 loopback_map 后重试。".into()
            })
        }
        ListenStrategy::PrimaryInterface => platform::primary_ipv4().map(IpAddr::V4),
    }
}

async fn session(
    inner: &Arc<Inner>,
    code_input: &str,
    mut pairing: Option<String>,
    extend: bool,
    rx: &mut mpsc::UnboundedReceiver<CtlCmd>,
) -> Result<(), Stop> {
    let code = vv_proto::normalize_code(code_input)
        .ok_or_else(|| Stop::Failed("设备码应为 9 位数字，请核对后再输入。".into()))?;
    let settings = inner.settings();
    let servers = settings.servers();
    let Some(server) = servers.first().cloned() else {
        return Err("还没有设置服务器地址，请先在“设置”里填写。"
            .to_string()
            .into());
    };
    let mut name = settings
        .remembered(&code)
        .map(|h| h.display_name().to_string());
    let hint = settings
        .remembered(&code)
        .and_then(|h| h.last_link)
        .map(|m| m.describe());
    {
        let (c, n, h) = (code.clone(), name.clone(), hint.clone());
        inner.update(|s| {
            s.ctl.phase = CtlPhase::Connecting {
                device_code: c,
                name: n,
                step: "正在准备…".into(),
                hint: h,
                net_hint: None,
            }
        });
    }
    if let Some(h) = &hint {
        inner.progress(format!("[控制] {h}"));
    }
    set_step(inner, &code, &name, "正在准备…");

    let moon = if inner.cfg.tunnel_only {
        // 只建隧道（测试用）：用不到 Moonlight。
        Moonlight {
            program: std::path::PathBuf::new(),
            cwd: None,
            log_dir: inner.cfg.data_dir.join("logs"),
        }
    } else {
        let program = match inner.cfg.moonlight_program.clone() {
            Some(p) => p,
            None => platform::locate_moonlight(&settings.moonlight_path)?,
        };
        Moonlight {
            program,
            cwd: if inner.cfg.portable_moonlight {
                Some(platform::portable_moonlight_dir(&inner.cfg.data_dir)?)
            } else {
                platform::moonlight_workdir(&inner.cfg.data_dir)?
            },
            log_dir: inner.cfg.data_dir.join("logs"),
        }
    };
    // Moonlight 只应该经隧道的本地地址去找对方。它会记住 Sunshine 自报的“直接地址”（对方的 127.0.0.1 等），
    // 本机如果也开着“允许控制本机”，这些地址指向的就是本机自己的 Sunshine，所以每次用之前都让它忘掉。
    if let Some(d) = moon.cwd.as_deref() {
        platform::forget_moonlight_direct_addresses(d);
    }
    let ip = listen_ip(inner, &code)?;
    let ccfg = ControllerConfig {
        server,
        server_candidates: servers,
        access_key: settings.access_key_opt(),
        device_name: inner.device_name(),
        data_dir: inner.cfg.data_dir.clone(),
        listen_ip: ip,
        local_base: None,
        path_mode: inner.path_mode(),
        transport: TransportOptions::default(),
        iroh_relay_url: None,
        stats_interval: Some(inner.cfg.stats_interval),
        clipboard: inner.clip.clone(),
        transfer: Some(inner.xfer.clone()),
        mic: true,
    };

    // 1. 建隧道（第一次连接时要配对码）。
    let (ctl, mut ev, info) = loop {
        set_step(
            inner,
            &code,
            &name,
            if pairing.is_some() {
                "正在配对…"
            } else {
                "正在连接对方电脑…"
            },
        );
        let (ctl, mut ev) = Controller::start(ccfg.clone(), &code, pairing.as_deref());
        let outcome = loop {
            tokio::select! {
                e = ev.recv() => match e {
                    Some(ControllerEvent::Connected(info)) => break Ok(info),
                    Some(ControllerEvent::Disconnected { error }) => break Err(error),
                    Some(ControllerEvent::Paired { host_name }) => {
                        inner.progress(format!("[控制] 与「{host_name}」配对成功，以后连接不再需要配对码"));
                    }
                    Some(e) => on_net_event(inner, &ctl, &e),
                    None => break Err(Error::Shutdown),
                },
                c = rx.recv() => match c {
                    Some(CtlCmd::Disconnect) | None => {
                        ctl.shutdown().await;
                        return Err(Stop::Cancelled);
                    }
                    Some(CtlCmd::PairingCode(_) | CtlCmd::LowerQuality | CtlCmd::Mic(_)) => {}
                },
            }
        };
        let message = match outcome {
            Ok(info) => break (ctl, ev, info),
            Err(Error::PairingCodeRequired) => None,
            Err(e @ (Error::PairingFailed { .. } | Error::InvalidPairingCode)) => {
                Some(friendly(&e))
            }
            // 本机记得对方、对方却不认本机了：请用户输入配对码重新配对（以前直接报错结束，再连还是一样，卡死）。
            Err(Error::NotTrusted) => {
                Some(vv_client::mobile::errors::NOT_TRUSTED_REPAIR.to_string())
            }
            Err(e @ Error::HostQuit { .. }) => return Err(tunnel_stop(&e)),
            Err(e) => return Err(friendly(&e).into()),
        };
        drop(ctl);
        let (c, n, m) = (code.clone(), name.clone(), message.clone());
        inner.update(|s| {
            s.ctl.phase = CtlPhase::NeedPairingCode {
                device_code: c,
                name: n,
                message: m,
            }
        });
        inner.progress(match &message {
            Some(m) => format!("[控制] {m}"),
            None => "[控制] 第一次连接这台电脑，需要对方屏幕上的 6 位配对码".into(),
        });
        inner.emit(CoreEvent::NeedPairingCode(message));
        pairing = loop {
            match rx.recv().await {
                Some(CtlCmd::PairingCode(p)) => break Some(p),
                Some(CtlCmd::Disconnect) | None => return Err(Stop::Cancelled),
                Some(CtlCmd::LowerQuality | CtlCmd::Mic(_)) => {}
            }
        };
    };
    let host_name = info.host_name.clone();
    name = Some(
        inner
            .settings()
            .remembered(&code)
            .and_then(|h| h.custom_name.clone())
            .unwrap_or_else(|| host_name.clone()),
    );
    if let Err(e) = inner.modify_settings(|s| s.remember(&code, &host_name, now_unix())) {
        tracing::warn!("{e}");
    }
    if inner.clip.is_some() && settings.clipboard_sync && !info.clipboard_supported {
        inner.progress("[控制] 对方的 vv远程 版本较旧，不支持同步剪贴板文字");
    }
    if !info.file_transfer_supported {
        inner.progress("[控制] 对方的 vv远程 版本较旧，不能互传文件");
    }
    let host_peer = info.host_peer_id.clone();
    inner.update(|s| s.ctl.host_peer = Some(host_peer));
    let addr = info.moonlight_address();
    inner.progress(format!(
        "[控制] 已连上「{host_name}」（{}），本地地址 {addr}",
        describe_path(&info)
    ));
    inner.emit(CoreEvent::Milestone(Milestone::TunnelUp {
        host_name: host_name.clone(),
        local_addr: addr.clone(),
        path_label: info.path.as_ref().map(|p| path_label(p).to_string()),
        rtt_ms: info.path.as_ref().map(|p| p.rtt_ms),
    }));
    if inner.cfg.tunnel_only {
        if let Some(secs) = inner.cfg.mic_tone {
            mic_tone_test(inner, &ctl, &mut ev, rx, secs).await;
        }
        if extend {
            // 只测“请对方准备副屏 → 结束副屏”，不打开画面。
            let r =
                negotiate_extend(inner, &ctl, &info, &mut ev, rx, &code, &name, &settings).await;
            match r {
                Ok(m) => {
                    if let Some(hold) = inner.cfg.extend_hold {
                        inner.progress(format!(
                            "[控制] 对方的副屏已就绪（{}），保持 {} 秒（不打开画面）",
                            m.label(),
                            hold.as_secs()
                        ));
                        let sleep = tokio::time::sleep(hold);
                        tokio::pin!(sleep);
                        loop {
                            tokio::select! {
                                _ = &mut sleep => break,
                                e = ev.recv() => match e {
                                    Some(ControllerEvent::Disconnected { error }) => {
                                        return Err(tunnel_stop(&error));
                                    }
                                    None => return Err("连接中断".to_string().into()),
                                    Some(_) => {}
                                },
                                c = rx.recv() => match c {
                                    Some(CtlCmd::Disconnect) | None => break,
                                    Some(_) => {}
                                },
                            }
                        }
                    }
                    inner.progress(format!(
                        "[控制] 对方的副屏已就绪（{}），只测到这里（--tunnel-only），现在结束副屏并断开",
                        m.label()
                    ));
                    ctl.extend_stop();
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                Err(e) => {
                    ctl.shutdown().await;
                    return Err(e);
                }
            }
        }
        inner.progress(
            "[控制] 只测到隧道建立为止（--tunnel-only），不启动 Moonlight、不打开画面，现在断开",
        );
        ctl.shutdown().await;
        return Ok(());
    }

    // 2. Moonlight 配对，同时测线路（先等路径稳定，最多 1.5 秒，再测约 1.2～1.5 秒；
    //    和 `Moonlight list`、配对一起进行）。
    let stream_settings = settings.stream.clone();
    let ceiling = (stream_settings.limit_mbps() as f64 * 1000.0 * quality::PROBE_HEADROOM) as u32;
    //    键位方案要在 Moonlight 碰到对方的画面服务之前定好（对方换方案时会重启画面服务）。
    publish_net_hint(inner, &ctl);
    //    副屏也一样（对方要建虚拟屏、重启画面服务），排在键位方案之后。
    //    配对这一半出错（包括用户取消、隧道断开）时马上放弃测速，不让用户等它测完。
    let both = tokio::try_join!(
        async {
            let k =
                negotiate_keymap(inner, &ctl, &info, &mut ev, rx, &code, &name, &settings).await?;
            let e = if extend {
                Some(
                    negotiate_extend(inner, &ctl, &info, &mut ev, rx, &code, &name, &settings)
                        .await?,
                )
            } else {
                None
            };
            ensure_paired(inner, &moon, &ctl, &mut ev, &addr, rx, &code, &name).await?;
            Ok::<_, Stop>((k, e))
        },
        async { Ok(run_probe(inner, &ctl, info.probe_supported, ceiling, true).await) }
    );
    let ((keyboard_note, extend_mode), probe) = match both {
        Ok(x) => x,
        Err(e) => {
            if extend {
                ctl.extend_stop();
            }
            ctl.shutdown().await;
            return Err(e);
        }
    };
    // 测的那条路径和现在的不一样（例如测速时还在中转、之后切到了直连）：重测一次。
    let probe = recheck_path(inner, &ctl, info.probe_supported, ceiling, probe).await;
    let hist = history_for(inner, &code, ctl.current_path().as_ref());
    if let Some(t) = &hist.text {
        inner.progress(format!("[控制] 记住的结果：{t}"));
    }
    let mut choice = quality::choose(&stream_settings, &probe, &hist);
    // 副屏：分辨率和帧率按对方虚拟屏的实际模式（不缩放），码率仍按测速。
    if let Some(m) = extend_mode {
        let res = nearest_resolution(m);
        choice.plan.resolution = res;
        choice.plan.fps = m.fps.clamp(10, 240);
        inner.progress(format!(
            "[控制] 副屏：画面按对方虚拟屏的模式 {}（Moonlight 请求 {} · {} 帧）",
            m.label(),
            res.label(),
            choice.plan.fps
        ));
    }
    report_probe(inner, &code, &probe, &choice);
    // 测速测的是哪种路径；串流中途换了路径类型时在日志里说明（码率是按原来那条路径选的）。
    let mut probed_kind = match &probe {
        ProbeOutcome::Measured(r) => r.path.as_ref().map(|p| p.kind),
        _ => None,
    };
    let mut plan = choice.plan.clone();
    let mut view = ConnView {
        code: code.clone(),
        host_name: name.clone().unwrap_or_else(|| host_name.clone()),
        path: info.path.as_ref().map(|p| path_label(p).to_string()),
        rtt: info.path.as_ref().map(|p| p.rtt_ms),
        bitrate: None,
        note: None,
        line: None,
        stream: Some(plan.summary()),
        advice: choice.notice.clone(),
        offer_lower: false,
        keyboard: keyboard_note,
        net_hint: net_hint_now(&ctl),
        // 连上时对方已经受阻的话，事件可能在配对、测速期间就到了（那时没处理），这里按当前状态补上。
        remote_input: ctl.host_input_block().map(input_guard::controller_text),
    };
    if let Some(b) = ctl.host_input_block() {
        inner.progress(format!(
            "[控制] 对方电脑的键盘鼠标被系统拦住（{}），远程操作暂时不起作用",
            input_guard::controller_log(b)
        ));
    }

    if let Some(m) = extend_mode {
        let l = m.label();
        inner.update(|s| s.ctl.extend.mode = Some(l));
    }
    // 3. 串流。线路拥堵时可以降低画质重开 Moonlight（隧道不断），所以是个循环。
    set_step(inner, &code, &name, "正在打开远程画面…");
    let auto_lower = settings.auto_lower_quality;
    let started = Instant::now();
    let mut first = true;
    let mut auto_lowered = 0u32;
    let mut congestion = CongestionWatch::default();
    let mut last_log = Instant::now();
    let mut last_level: Option<LineLevel> = None;
    let mut stats: Option<String>;
    enum End {
        MoonlightExited(String),
        User,
        /// 副屏方式下隧道断过又连上：对方已经结束了副屏。
        ExtendLost,
        Tunnel(Error),
        Lower {
            auto: bool,
            why: Option<quality::Trigger>,
        },
    }
    let capture = keymap::capture_system_keys();
    if let Some(c) = &capture {
        tracing::info!(
            "[控制] Moonlight 加参数 --capture-system-keys {c}（捕获系统快捷键，Command 键才会发给对方）"
        );
    }
    let pacing = inner.pacing();
    if !pacing {
        inner.progress("[控制] 按要求不请对方平滑发送画面数据（测试用 --no-pace）");
    }
    let mut pace_unsupported_said = false;
    // 麦克风：每次连接默认关着，用户在卡片上打开。
    let mut mic = MicCtl::default();
    mic.on_view(inner, ctl.mic_view());
    let result = loop {
        if let Some(d) = moon.cwd.as_deref() {
            platform::forget_moonlight_direct_addresses(d);
        }
        // 平滑发送：码率定好之后、启动 Moonlight 之前请对方按码率的 1.5 倍均匀发出画面数据（每次降画质后按新码率再发）。
        if pacing {
            let k = quality::pace_kbps(plan.bitrate_kbps);
            match ctl.set_pace(k) {
                Ok(()) => inner.progress(format!(
                    "[控制] 已请对方按 {:.1} Mbps 平滑发送画面数据（画面码率的 {} 倍）",
                    k as f64 / 1000.0,
                    quality::PACE_FACTOR
                )),
                Err(Error::PaceUnsupported) => {
                    if !pace_unsupported_said {
                        pace_unsupported_said = true;
                        inner.progress(
                            "[控制] 对方的 vv远程 版本较旧，不支持平滑发送：画面数据会成批突发，线路较差时更容易丢帧。请对方更新到新版本。",
                        );
                    }
                }
                Err(e) => tracing::warn!("请对方平滑发送失败：{e}"),
            }
        }
        if let Some(hook) = &inner.cfg.before_stream {
            hook(moon.cwd.as_deref());
        }
        let (mut ml, out_file) = match moon.start_stream(&addr, &plan, capture.as_deref()) {
            Ok(x) => x,
            Err(e) => {
                ctl.shutdown().await;
                return Err(format!("无法启动 Moonlight：{e}").into());
            }
        };
        inner.mark(MarkRole::Controller, "ml_spawn", "启动 Moonlight stream");
        inner.progress(format!(
            "[控制] 已打开远程画面（{} · {}）",
            plan.summary(),
            plan.display_mode.label()
        ));
        if first {
            first = false;
            inner.emit(CoreEvent::Milestone(Milestone::StreamStarted));
        }
        view.stream = Some(plan.summary());
        view.note = None;
        view.publish(inner);
        // 从现在起重新判断线路（之前积压的统计和重开期间没有画面的几秒都不算）。
        congestion.restart(Instant::now());
        let mut last_line = Instant::now();
        // 这一段串流（同一个码率）的统计，结束时记下“顺利”或“降过”。
        let mut seg = SegmentLog::default();
        let seg_start = Instant::now();
        let mut seg_relay = ctl.current_path().map(|p| p.kind != PathKind::Direct);
        // 计时：隧道里第一次出现 TCP 连接和数据报的时刻，以及 Moonlight 日志里的几个节点。
        let base = ctl.stats();
        let mut watch = StreamWatch::new(&out_file);
        let mut watch_tick = tokio::time::interval(Duration::from_millis(100));
        let can_lower = quality::lower(&plan, &ProbeOutcome::Failed(String::new())).is_some();
        let end = loop {
            tokio::select! {
                ex = ml.wait() => break End::MoonlightExited(ex.text),
                _ = watch_tick.tick(), if !watch.done() => watch.poll(inner, &ctl.stats(), &base),
                e = ev.recv() => match e {
                    Some(ControllerEvent::Stats(r)) => {
                        view.bitrate = Some(r.down_mbps);
                        if let Some(p) = r.paths.first() {
                            view.path = Some(path_label(p).to_string());
                            view.rtt = Some(p.rtt_ms);
                        }
                        let loss = r.link.and_then(|q| q.incoming_delivery).map(|d| 1.0 - d);
                        seg.feed(r.down_mbps, loss);
                        if let Some(p) = r.paths.first() {
                            seg_relay = Some(p.kind != PathKind::Direct);
                        }
                        view.line = loss.map(|l| LineView {
                            level: LineLevel::of(l),
                            loss_pct: l * 100.0,
                        });
                        let level = view.line.map(|l| l.level);
                        // 日志：每 10 秒（线路好坏变化时立即）写一行完整的隧道统计，日志文件夹就足以判断卡顿的原因。
                        if last_log.elapsed() >= Duration::from_secs(10) || level != last_level {
                            last_log = Instant::now();
                            tracing::info!("[隧道] {}", r.line);
                        }
                        last_level = level;
                        inner.emit(CoreEvent::Milestone(Milestone::Stats {
                            path_label: view.path.clone(),
                            bitrate_mbps: r.down_mbps,
                            loss,
                        }));
                        if last_line.elapsed() >= Duration::from_secs(5) {
                            last_line = Instant::now();
                            inner.progress(format!(
                                "[控制] {}，延迟 {}，画面码率 {:.1} Mbps{}",
                                view.path.as_deref().unwrap_or("线路未知"),
                                view.rtt.map_or("未知".into(), |r| format!("{r:.0} 毫秒")),
                                r.down_mbps,
                                view.line.map_or(String::new(), |l| format!("，{}", l.text()))
                            ));
                        }
                        let sample = r.link.as_ref().and_then(LinkSample::of);
                        if let Some(why) = congestion.feed(sample, Instant::now()) {
                            if !can_lower {
                                if !view.offer_lower && view.advice.as_deref() != Some(AT_FLOOR) {
                                    inner.progress(format!("[控制] {AT_FLOOR}"));
                                    view.advice = Some(AT_FLOOR.into());
                                }
                            } else if auto_lower && auto_lowered < quality::MAX_AUTO_LOWER {
                                tracing::info!(
                                    "[控制] {}：画面码率 {:.1} Mbps，{}",
                                    why.text(),
                                    r.down_mbps,
                                    r.link.map_or("没有送达率".to_string(), |q| q.text("↓", "↑"))
                                );
                                break End::Lower { auto: true, why: Some(why) };
                            } else if !view.offer_lower {
                                view.offer_lower = true;
                                inner.progress(format!("[控制] {}，可以点“降低画质并重连”", why.text()));
                            }
                        }
                        view.publish(inner);
                    }
                    Some(ControllerEvent::PathChanged(p)) => {
                        if let Some(k) = probed_kind.filter(|k| *k != p.kind) {
                            inner.progress(format!(
                                "[控制] 路径换成了{}（{}），而码率是按测速时的{}路径选的；线路变差时会按设置降低画质",
                                path_label(&p),
                                p.remote,
                                k.label()
                            ));
                            probed_kind = Some(p.kind);
                        }
                        view.path = Some(path_label(&p).to_string());
                        view.rtt = Some(p.rtt_ms);
                        view.net_hint = net_hint_now(&ctl);
                        view.publish(inner);
                    }
                    Some(ControllerEvent::Server { url, addresses }) => {
                        inner.refresh_candidates(&url, &addresses);
                    }
                    Some(e @ (ControllerEvent::NetworkReport(_) | ControllerEvent::PeerNetwork(_))) => {
                        on_net_event(inner, &ctl, &e);
                        view.net_hint = net_hint_now(&ctl);
                        view.publish(inner);
                    }
                    Some(ControllerEvent::Reconnecting { reason }) => {
                        inner.progress(format!("[控制] 网络不稳定，正在重新连接（{reason}）"));
                        view.note = Some("网络不稳定，正在重新连接…".into());
                        view.publish(inner);
                    }
                    Some(ControllerEvent::Connected(i)) if extend_mode.is_some() && i.reconnect => {
                        // 隧道断过：对方在连接断开时已经结束了副屏（画面服务改回了原来的屏）。
                        break End::ExtendLost;
                    }
                    Some(ControllerEvent::Connected(i)) => {
                        view.note = None;
                        view.path = i.path.as_ref().map(|p| path_label(p).to_string());
                        view.rtt = i.path.as_ref().map(|p| p.rtt_ms);
                        view.publish(inner);
                    }
                    Some(ControllerEvent::HostInput(b)) => {
                        match b {
                            Some(b) => inner.progress(format!(
                                "[控制] 对方电脑的键盘鼠标被系统拦住（{}），远程操作暂时不起作用",
                                input_guard::controller_log(b)
                            )),
                            None if view.remote_input.is_some() => {
                                inner.progress("[控制] 对方电脑的键盘鼠标恢复正常")
                            }
                            None => {}
                        }
                        view.remote_input = b.map(input_guard::controller_text);
                        view.publish(inner);
                    }
                    Some(ControllerEvent::Mic(v)) => mic.on_view(inner, v),
                    Some(ControllerEvent::Disconnected { error }) => break End::Tunnel(error),
                    Some(_) => {}
                    None => break End::Tunnel(Error::Shutdown),
                },
                c = rx.recv() => match c {
                    Some(CtlCmd::Disconnect) | None => break End::User,
                    Some(CtlCmd::LowerQuality) if can_lower => break End::Lower { auto: false, why: None },
                    Some(CtlCmd::Mic(on)) => mic.on_cmd(inner, &ctl, on).await,
                    Some(CtlCmd::LowerQuality | CtlCmd::PairingCode(_)) => {}
                },
            }
        };
        // 记下这一段的结果（下次选码率时参考）。
        let secs = seg_start.elapsed().as_secs() as u32;
        let outcome = match &end {
            End::Lower { .. } => Some(seg.lowered(plan.bitrate_kbps, secs, now_unix(), seg_relay)),
            _ => seg.clean(plan.bitrate_kbps, secs, now_unix(), seg_relay),
        };
        let outcome = outcome.map(|mut o| {
            o.paced = Some(ctl.pace_kbps() > 0);
            o
        });
        if let Some(o) = outcome {
            tracing::info!(
                "[控制] 记下这次串流的结果：{:?}，码率 {}，线路实际约 {:.1} Mbps，{} 秒",
                o.kind,
                quality::mbps_text(o.bitrate_kbps),
                o.wire_kbps as f64 / 1000.0,
                o.secs
            );
            if let Err(e) = inner.modify_settings(|s| s.record_outcome(&code, o)) {
                tracing::warn!("{e}");
            }
        }
        match end {
            End::Lower { auto, why } => {
                inner.progress(match why {
                    Some(w) if auto => {
                        format!("[控制] {}，按设置自动降低画质并重新打开远程画面", w.text())
                    }
                    _ => "[控制] 正在降低画质并重新打开远程画面".to_string(),
                });
                view.note = Some("正在降低画质并重新打开远程画面…".into());
                view.offer_lower = false;
                view.publish(inner);
                stop_stream(&mut ml).await;
                inner.mark(
                    MarkRole::Controller,
                    "ml_exit",
                    "Moonlight 已退出（降低画质）",
                );
                stats = stream_stats(inner, &out_file, "降低画质前").await;
                // 画面停了，线路空出来，按用户的上限再测一次（新码率最多是当前的 70%，见 quality::lower）。
                let probe = run_probe(inner, &ctl, info.probe_supported, ceiling, false).await;
                if let ProbeOutcome::Measured(r) = &probe {
                    remember_probe(inner, &code, r);
                    probed_kind = r.path.as_ref().map(|p| p.kind);
                }
                let Some(next) = quality::lower(&plan, &probe) else {
                    unreachable!("can_lower 为真时总能降")
                };
                plan = next;
                if auto {
                    auto_lowered += 1;
                }
                let text = format!(
                    "{}，已{}降低画质：{}",
                    match why {
                        Some(quality::Trigger::Unstable) => "线路不稳",
                        _ => "线路拥堵",
                    },
                    if auto { "自动" } else { "" },
                    plan.summary()
                );
                inner.progress(format!("[控制] {text}"));
                view.advice = Some(text);
                inner.emit(CoreEvent::Milestone(Milestone::QualityLowered {
                    auto,
                    plan: plan.summary(),
                    stats_before: stats.clone(),
                }));
                view.line = None;
                continue;
            }
            End::User => {
                let c = code.clone();
                inner.update(|s| s.ctl.phase = CtlPhase::Disconnecting { device_code: c });
                inner.mark(MarkRole::Controller, "disconnect_req", "请求断开");
                inner.progress("[控制] 正在断开…");
                stop_stream(&mut ml).await;
                inner.mark(MarkRole::Controller, "ml_exit", "Moonlight 已退出");
                log_final_stats(&ctl);
                if extend_mode.is_some() {
                    ctl.extend_stop();
                }
                ctl.shutdown().await;
                inner.mark(MarkRole::Controller, "tunnel_closed", "隧道已关闭");
                stats = stream_stats(inner, &out_file, "").await;
                break Ok(());
            }
            End::MoonlightExited(text) => {
                inner.mark(MarkRole::Controller, "ml_exit", "Moonlight 已退出");
                inner.progress(format!("[控制] Moonlight 已退出（{text}）"));
                log_final_stats(&ctl);
                if extend_mode.is_some() {
                    ctl.extend_stop();
                }
                ctl.shutdown().await;
                inner.mark(MarkRole::Controller, "tunnel_closed", "隧道已关闭");
                stats = stream_stats(inner, &out_file, "").await;
                break Ok(());
            }
            End::Tunnel(e @ Error::HostQuit { .. }) => {
                // 对方主动停止了被控：像用户关窗口一样结束 Moonlight（它会正常收尾、打印统计）。
                inner.mark(MarkRole::Controller, "peer_quit", "对方已停止被控");
                if let Error::HostQuit { reason } = &e {
                    inner.progress(format!(
                        "[控制] 对方已停止被控（{reason}），正在关闭远程画面"
                    ));
                }
                stop_stream(&mut ml).await;
                inner.mark(
                    MarkRole::Controller,
                    "ml_exit",
                    "Moonlight 已退出（对方已停止被控）",
                );
                log_final_stats(&ctl);
                stats = stream_stats(inner, &out_file, "").await;
                break Err(Stop::PeerQuit(friendly(&e)));
            }
            End::ExtendLost => {
                inner.progress("[控制] 网络中断过，对方已经结束了副屏，正在关闭远程画面");
                stop_stream(&mut ml).await;
                log_final_stats(&ctl);
                ctl.shutdown().await;
                stats = stream_stats(inner, &out_file, "").await;
                break Err(Stop::Failed(
                    "网络中断过，对方已经结束了副屏。请重新连接。".into(),
                ));
            }
            End::Tunnel(e) => {
                ml.stop(Duration::from_secs(5)).await;
                stats = stream_stats(inner, &out_file, "").await;
                break Err(Stop::Failed(format!("连接中断：{}", friendly(&e))));
            }
        }
    };
    inner.progress(format!(
        "[控制] 本次控制时长 {} 秒",
        started.elapsed().as_secs()
    ));
    if let Some(st) = &stats {
        let st = st.clone();
        inner.update(|s| s.ctl.last_stats = Some(st));
    }
    inner.emit(CoreEvent::Milestone(Milestone::StreamEnded { stats }));
    result
}

/// 已经是最低画质、线路仍然拥堵时的提示。
const AT_FLOOR: &str = "线路持续拥堵，画质已经是最低，画面仍会卡。可以换个网络，或请对方检查网络。";

/// 串流期间“正在控制”卡片上的内容。
struct ConnView {
    code: String,
    host_name: String,
    path: Option<String>,
    rtt: Option<f64>,
    bitrate: Option<f64>,
    note: Option<String>,
    line: Option<LineView>,
    stream: Option<String>,
    advice: Option<String>,
    offer_lower: bool,
    keyboard: Option<String>,
    net_hint: Option<String>,
    remote_input: Option<String>,
}

impl ConnView {
    fn publish(&self, inner: &Inner) {
        let phase = CtlPhase::Connected {
            device_code: self.code.clone(),
            host_name: self.host_name.clone(),
            path_label: self.path.clone(),
            rtt_ms: self.rtt,
            bitrate_mbps: self.bitrate,
            note: self.note.clone(),
            line: self.line,
            stream: self.stream.clone(),
            advice: self.advice.clone(),
            offer_lower: self.offer_lower,
            keyboard: self.keyboard.clone(),
            net_hint: self.net_hint.clone(),
            remote_input: self.remote_input.clone(),
        };
        inner.update(|s| s.ctl.phase = phase);
    }
}

fn describe_probe_path(p: Option<&PathInfo>) -> String {
    p.map_or("未知路径".to_string(), |p| {
        format!("{} {}", path_label(p), p.remote)
    })
}

/// 测一次线路，把结果和每档明细写进日志。`settle`：先等路径稳定（最多 [`PATH_SETTLE_MAX`]）。
async fn run_probe(
    inner: &Inner,
    ctl: &Controller,
    supported: bool,
    ceiling_kbps: u32,
    settle: bool,
) -> ProbeOutcome {
    if !supported {
        return ProbeOutcome::Unsupported;
    }
    if settle {
        let (mut path, mut waited) = ctl.wait_path_settled(PATH_SETTLE_MAX).await;
        let mut direct = path.as_ref().is_some_and(|p| p.kind == PathKind::Direct);
        // 双方网络“容易直连”：打洞多半会成，只是可能还没打通，多等一会儿，免得测到中转路径上去。
        // 一打通就立即继续（wait_path_settled 看到直连就返回）。
        let max = quality::path_settle_max(ctl.direct_outlook().map(|o| o.0));
        if !direct && waited < max && ctl.is_connected() {
            let (p, w) = ctl.wait_path_settled(max - waited).await;
            path = p;
            waited += w;
            direct = path.as_ref().is_some_and(|p| p.kind == PathKind::Direct);
        }
        if waited >= Duration::from_millis(50) {
            inner.progress(format!(
                "[测速] 等路径稳定用了 {:.1} 秒：{}",
                waited.as_secs_f64(),
                if direct {
                    format!("已切到{}", describe_probe_path(path.as_ref()))
                } else {
                    format!(
                        "{:.1} 秒内没有打通直连，按现在的{}测",
                        waited.as_secs_f64(),
                        describe_probe_path(path.as_ref())
                    )
                }
            ));
        }
    }
    inner.mark(MarkRole::Controller, "probe_start", "开始线路测速");
    let r = ctl.probe_link(ceiling_kbps).await;
    inner.mark(MarkRole::Controller, "probe_end", "线路测速结束");
    match r {
        Ok(r) => {
            inner.progress(format!("[控制] {}", r.summary()));
            tracing::info!("[测速] 各档（{STEPS_LEGEND}）：{}", r.steps_text());
            let n = r.notes_text();
            if !n.is_empty() {
                tracing::info!("[测速] 依据：{n}");
            }
            ProbeOutcome::Measured(r)
        }
        Err(Error::ProbeUnsupported) => ProbeOutcome::Unsupported,
        Err(e) => ProbeOutcome::Failed(friendly(&e)),
    }
}

/// 测的路径和现在的路径类型不同（或测速期间路径变了）：重测一次；重测后还是对不上，就把结果标成“不确定”。
async fn recheck_path(
    inner: &Inner,
    ctl: &Controller,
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
    inner.progress(format!(
        "[测速] 测速时走的是{}，现在是{}，按现在的路径重测一次",
        describe_probe_path(first.path.as_ref()),
        describe_probe_path(now.as_ref())
    ));
    let again = run_probe(inner, ctl, supported, ceiling_kbps, false).await;
    let mut r = match again {
        ProbeOutcome::Measured(r) => r,
        // 重测没成功：用第一次的结果，但它测的不是现在的路径。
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
        inner.progress(format!(
            "[测速] 路径还在变（现在是{}），这次的测速结果可能不准，按“不确定”处理",
            describe_probe_path(now.as_ref())
        ));
    }
    ProbeOutcome::Measured(r)
}

/// 这台电脑记住的串流结果（只看与现在同一种路径的）。
fn history_for(inner: &Inner, code: &str, path: Option<&PathInfo>) -> History {
    let settings = inner.settings();
    let outcomes = settings
        .remembered(code)
        .map(|h| h.outcomes.clone())
        .unwrap_or_default();
    History::from_outcomes(
        &outcomes,
        path.map(|p| p.kind != PathKind::Direct),
        now_unix(),
    )
}

/// 记住这台电脑的测速结果（下次连接时先显示）。
fn remember_probe(inner: &Inner, code: &str, r: &vv_agent::ProbeResult) {
    let memo = LinkMemo {
        estimate_kbps: r.estimate_kbps,
        at_least: r.at_least,
        rtt_ms: r.rtt_ms.map(|x| x.round() as u32),
        measured_at: now_unix(),
    };
    if let Err(e) = inner.modify_settings(|s| s.remember_link(code, memo)) {
        tracing::warn!("{e}");
    }
}

/// 打印测速结果和选定的画质，记住测速结果，发出节点事件。
fn report_probe(inner: &Inner, code: &str, probe: &ProbeOutcome, choice: &quality::Choice) {
    let (summary, est, at_least, clean) = match probe {
        ProbeOutcome::Measured(r) => {
            // 摘要和每档明细在 run_probe 里已经写过。
            remember_probe(inner, code, r);
            (
                r.summary(),
                Some(r.estimate_kbps),
                r.at_least,
                Some(r.clean_kbps),
            )
        }
        ProbeOutcome::Unsupported => {
            let t = "对方的 vv远程 版本较旧，不支持线路测速，按设置的码率串流".to_string();
            inner.progress(format!("[控制] {t}"));
            (t, None, false, None)
        }
        ProbeOutcome::Failed(e) => {
            let t = format!("线路测速没成功（{e}），按设置的码率串流");
            inner.progress(format!("[控制] {t}"));
            (t, None, false, None)
        }
    };
    inner.progress(format!(
        "[控制] 画质：{}（{}）",
        choice.plan.summary(),
        choice.reason
    ));
    if let Some(n) = &choice.notice {
        inner.progress(format!("[控制] {n}"));
    }
    inner.emit(CoreEvent::Milestone(Milestone::Probe {
        summary,
        estimate_kbps: est,
        at_least,
        clean_kbps: clean,
        chosen: choice.plan.summary(),
        chosen_kbps: choice.plan.bitrate_kbps,
        notice: choice.notice.clone(),
    }));
}

/// 串流结束时把隧道的累计统计写进日志。
fn log_final_stats(ctl: &Controller) {
    let s = ctl.stats();
    tracing::info!(
        "[隧道] 本次累计：数据报 发 {} 收 {}，分片 发 {} 收 {} 超时丢 {}，丢弃 过大 {} 缓冲满 {} 无对端 {} 其它 {}，测速包 收 {} 拒收 {}{}",
        s.dgram_tx,
        s.dgram_rx,
        s.frag_tx,
        s.frag_rx,
        s.reasm_expired,
        s.drop_too_large,
        s.drop_buffer_full,
        s.drop_no_peer,
        s.drop_other,
        s.probe_rx,
        s.probe_rejected,
        ctl.link_quality()
            .map_or(String::new(), |q| format!("，{}", q.text("↓", "↑")))
    );
}

/// Moonlight 退出后读出它的串流统计并打印。`when` 例如“降低画质前”。
async fn stream_stats(inner: &Inner, out_file: &std::path::Path, when: &str) -> Option<String> {
    // Moonlight 退出后它的日志才写完整。
    tokio::time::sleep(Duration::from_millis(300)).await;
    let log = moonlight::read_stream_log(out_file);
    let stats = moonlight::extract_video_stats(&log);
    let when = if when.is_empty() {
        String::new()
    } else {
        format!("（{when}）")
    };
    match &stats {
        Some(st) => inner.progress(format!("[控制] Moonlight 的串流统计{when}：\n{st}")),
        None => inner.progress(format!(
            "[控制] Moonlight 没有输出串流统计{when}（它一帧都没有收全，或退出太慢被强制结束）"
        )),
    }
    stats
}

fn describe_path(info: &ConnectedInfo) -> String {
    match &info.path {
        Some(p) => format!("{}，延迟 {:.0} 毫秒", path_label(p), p.rtt_ms),
        None => "线路未知".into(),
    }
}

/// 结束串流：像用户关窗口一样请 Moonlight 退出（Unix 上发 SIGTERM，Windows 上向它的窗口发 WM_CLOSE），
/// 它会正常收尾、打印统计，并因为 `--quit-after` 通知被控端结束会话；几秒内没退出再强制结束。
///
/// 这里不能像 `list`、`pair` 那样直接强制结束：那样键盘鼠标捕获可能来不及释放、对方的会话也不会结束。
/// Moonlight 6.2.0 退出时的崩溃（见 moonlight.rs 开头）理论上这里也可能碰上；2026-12-04 在本机
/// 加 220 毫秒往返延迟反复测试 `stream` + SIGTERM 时没有出现过。
async fn stop_stream(ml: &mut Spawned) {
    let asked = ml.pid().is_some_and(platform::request_close);
    if !asked {
        tracing::warn!("没能请 Moonlight 正常退出（找不到它的窗口），改为强制结束");
    }
    let grace = if asked {
        Duration::from_secs(6)
    } else {
        Duration::ZERO
    };
    if tokio::time::timeout(grace, ml.wait()).await.is_err() || !asked {
        ml.kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), ml.wait()).await;
    }
}

/// 串流开始后的计时观察：隧道计数和 Moonlight 日志。
struct StreamWatch {
    tails: Vec<LogTail>,
    redirected: bool,
    first_tcp: bool,
    first_dgram: bool,
    launch: bool,
    rtsp: bool,
    first_video: bool,
}

impl StreamWatch {
    fn new(out_file: &std::path::Path) -> Self {
        Self {
            tails: vec![LogTail::new(out_file)],
            redirected: false,
            first_tcp: false,
            first_dgram: false,
            launch: false,
            rtsp: false,
            first_video: false,
        }
    }

    fn done(&self) -> bool {
        self.first_tcp && self.first_dgram && self.first_video
    }

    fn poll(&mut self, inner: &Inner, now: &vv_agent::Snapshot, base: &vv_agent::Snapshot) {
        let m = |k, l: &str| inner.mark(MarkRole::Controller, k, l);
        if !self.first_tcp && now.tcp_total > base.tcp_total {
            self.first_tcp = true;
            m("first_tcp", "隧道里出现第一个 TCP 连接");
        }
        if !self.first_dgram && now.dgram_rx > base.dgram_rx {
            self.first_dgram = true;
            m("first_dgram", "隧道里收到第一个数据报");
        }
        let mut lines = Vec::new();
        for t in &mut self.tails {
            lines.extend(t.poll());
        }
        for l in lines {
            if !self.redirected
                && let Some(p) = moonlight::redirected_log_path(&l)
            {
                self.redirected = true;
                self.tails.push(LogTail::new(&p));
            }
            if !self.launch && (l.contains("/launch?") || l.contains("/resume?")) {
                self.launch = true;
                m("ml_launch", "Moonlight 请求启动桌面");
            }
            if !self.rtsp && l.contains("Starting RTSP handshake") {
                self.rtsp = true;
                m("ml_rtsp", "Moonlight 开始 RTSP 握手");
            }
            if !self.first_video && l.contains("Received first video packet") {
                self.first_video = true;
                m("ml_first_video", "Moonlight 收到第一个画面数据包");
            }
        }
    }
}

/// 运行一次 `Moonlight list`，期间照样听着“取消”和隧道断开（丢掉还没结束的 `list` 会结束那个进程）。
async fn check_paired(
    inner: &Inner,
    moon: &Moonlight,
    ctl: &Controller,
    ev: &mut ControllerEvents,
    addr: &str,
    rx: &mut mpsc::UnboundedReceiver<CtlCmd>,
    timeout: Duration,
) -> Result<Result<bool, ListError>, Stop> {
    let check = moon.is_paired(addr, timeout);
    tokio::pin!(check);
    loop {
        tokio::select! {
            r = &mut check => return Ok(r),
            e = ev.recv() => match e {
                Some(ControllerEvent::Disconnected { error }) => return Err(tunnel_stop(&error)),
                None => return Err("连接中断".to_string().into()),
                Some(e) => on_net_event(inner, ctl, &e),
            },
            c = rx.recv() => match c {
                Some(CtlCmd::Disconnect) | None => return Err(Stop::Cancelled),
                Some(CtlCmd::PairingCode(_) | CtlCmd::LowerQuality | CtlCmd::Mic(_)) => {}
            },
        }
    }
}

/// 确保本机的 Moonlight 已与对方的 Sunshine 配对；没有就自动配对。
#[allow(clippy::too_many_arguments)]
async fn ensure_paired(
    inner: &Inner,
    moon: &Moonlight,
    ctl: &Controller,
    ev: &mut ControllerEvents,
    addr: &str,
    rx: &mut mpsc::UnboundedReceiver<CtlCmd>,
    code: &str,
    name: &Option<String>,
) -> Result<(), Stop> {
    set_step(inner, code, name, "正在检查画面配对…");
    inner.mark(
        MarkRole::Controller,
        "list_start",
        "运行 Moonlight list（检查是否已配对）",
    );
    let limit = inner.cfg.list_timeout;
    let mut first = check_paired(inner, moon, ctl, ev, addr, rx, limit).await?;
    if first == Err(ListError::Slow) {
        // 安装后第一次运行时常要等安全软件扫描完：再试一次，多等一会儿。
        inner.progress("[控制] 本机的画面客户端启动较慢，再试一次…");
        first = check_paired(inner, moon, ctl, ev, addr, rx, limit * 2).await?;
    }
    let paired = first.map_err(|e| e.to_string())?;
    inner.mark(MarkRole::Controller, "list_end", "Moonlight list 结束");
    if paired {
        inner.progress("[控制] 本机与对方已完成过画面配对");
        inner.emit(CoreEvent::Milestone(Milestone::MoonlightPaired {
            already: true,
        }));
        return Ok(());
    }
    set_step(inner, code, name, "正在自动完成画面配对…");
    let pin = moonlight::random_pin();
    inner.mark(MarkRole::Controller, "pair_start", "运行 Moonlight pair");
    let mut pair = moon
        .start_pair(addr, &pin)
        .map_err(|e| format!("无法启动 Moonlight：{e}"))?;
    let r = pair_loop(inner, moon, ctl, ev, addr, rx, &pin, &mut pair).await;
    // `pair` 不会自己退出，由我们结束。直接强制结束：配对结果已经由 `list` 从设置文件里确认过，
    // 它没有需要收尾的事；而请它正常退出时，它和 `list` 一样可能在退出过程中崩溃（见 moonlight.rs 开头）。
    let ex = pair.kill_and_wait().await;
    tracing::debug!("Moonlight pair 已结束：{}", ex.text);
    if r.is_ok() {
        inner.mark(MarkRole::Controller, "pair_end", "画面配对完成");
        inner.progress("[控制] 画面配对完成");
        inner.emit(CoreEvent::Milestone(Milestone::MoonlightPaired {
            already: false,
        }));
    }
    r
}

#[allow(clippy::too_many_arguments)]
async fn pair_loop(
    inner: &Inner,
    moon: &Moonlight,
    ctl: &Controller,
    ev: &mut ControllerEvents,
    addr: &str,
    rx: &mut mpsc::UnboundedReceiver<CtlCmd>,
    pin: &str,
    pair: &mut Spawned,
) -> Result<(), Stop> {
    // 等 `pair` 把请求发到对方，再把 PIN 交给对方的 Sunshine。PIN 只写一次：多写的行会被下一次配对吃掉。
    let mut pin_sent = false;
    let send_at = tokio::time::Instant::now() + inner.cfg.pin_delay;
    let deadline = tokio::time::Instant::now() + inner.cfg.pin_delay + inner.cfg.pair_timeout;
    let mut next_check = send_at + inner.cfg.pair_poll;
    // 设置文件里还没有对方的证书时，配对肯定还没完成，不必运行 `list`（每多运行一次 Moonlight，
    // 就多一次它退出时崩溃的机会，而且这时 `pair` 正在用同一个设置文件）。为防万一（例如设置文件位置
    // 与我们以为的不同），距上次运行超过 PAIR_LIST_MAX_GAP 仍运行一次。
    let mut last_list = tokio::time::Instant::now();
    loop {
        let wake = if pin_sent { next_check } else { send_at };
        tokio::select! {
            _ = tokio::time::sleep_until(wake) => {
                if !pin_sent {
                    pin_sent = true;
                    if let Err(e) = ctl.submit_sunshine_pin(pin, CLIENT_NAME).await {
                        return Err(format!("对方电脑没能完成画面配对：{}", friendly(&e)).into());
                    }
                    continue;
                }
                let skip = moon.has_server_cert(addr) == Some(false)
                    && last_list.elapsed() < PAIR_LIST_MAX_GAP;
                if !skip {
                    last_list = tokio::time::Instant::now();
                    match check_paired(inner, moon, ctl, ev, addr, rx, inner.cfg.list_timeout).await? {
                        Ok(true) => return Ok(()),
                        // 这一次太慢：当作还没配好，接着等总时限。
                        Ok(false) | Err(ListError::Slow) => {}
                        Err(e) => return Err(e.to_string().into()),
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err("画面配对超时：对方电脑上的画面服务没有回应。请稍后重试；如果一直这样，请让对方关闭再打开“允许控制本机”。".to_string().into());
                }
                // 跳过时只是读一下文件，可以看得勤一些，证书一出现就去确认。
                next_check = tokio::time::Instant::now()
                    + if skip { PAIR_INI_POLL.min(inner.cfg.pair_poll) } else { inner.cfg.pair_poll };
            }
            // `pair` 正常时不会自己退出。它先退出了：马上看一次是不是其实已经配好，不是就不用再等——
            // 问题在本机（缺运行库、被安全软件拦下等），不能让用户去折腾对方的电脑。
            ex = pair.wait() => {
                if check_paired(inner, moon, ctl, ev, addr, rx, inner.cfg.list_timeout).await? == Ok(true) {
                    return Ok(());
                }
                return Err(format!(
                    "本机的画面客户端（Moonlight）意外退出（{}），没能完成画面配对。请再试一次；一直这样的话，请看看它是不是被安全软件拦住了，或者重新安装 vv远程。",
                    ex.text
                ).into());
            }
            e = ev.recv() => match e {
                Some(ControllerEvent::Disconnected { error }) => {
                    return Err(tunnel_stop(&error));
                }
                None => return Err("连接中断".to_string().into()),
                Some(e) => on_net_event(inner, ctl, &e),
            },
            c = rx.recv() => match c {
                Some(CtlCmd::Disconnect) | None => return Err(Stop::Cancelled),
                Some(CtlCmd::PairingCode(_) | CtlCmd::LowerQuality | CtlCmd::Mic(_)) => {}
            },
        }
    }
}

/// 连接期间的错误：对方主动停止被控时单独说明，其它照旧是“连接中断”。
fn tunnel_stop(e: &Error) -> Stop {
    match e {
        Error::HostQuit { .. } => Stop::PeerQuit(friendly(e)),
        _ => Stop::Failed(format!("连接中断：{}", friendly(e))),
    }
}

/// 现在该显示的“双方网络”提示：已经直连、或者还不知道对方的情况时为 `None`。
fn net_hint_now(ctl: &Controller) -> Option<String> {
    if ctl
        .current_path()
        .is_some_and(|p| p.kind == PathKind::Direct)
    {
        return None;
    }
    ctl.peer_network()?;
    let (o, _) = ctl.direct_outlook()?;
    network::pair_sentence(o)
}

/// 正在连接时，把“双方网络”提示放进连接中的状态。
fn publish_net_hint(inner: &Inner, ctl: &Controller) {
    let h = net_hint_now(ctl);
    inner.update(|s| {
        if let CtlPhase::Connecting { net_hint, .. } = &mut s.ctl.phase {
            *net_hint = h;
        }
    });
}

/// 网络诊断的事件：记下结论（导出日志用），更新主界面上关于本机网络的一句话。详细情况连接库已写进日志。
fn on_net_event(inner: &Inner, ctl: &Controller, e: &ControllerEvent) {
    match e {
        ControllerEvent::NetworkReport(r) => {
            let pair = ctl
                .peer_network()
                .and_then(|_| ctl.direct_outlook())
                .map(|(o, t)| format!("{}，{t}", o.label()));
            network::save_latest(&inner.cfg.data_dir, "控制远程电脑", r, pair.as_deref());
            let line = network::local_sentence(r);
            inner.update(|s| s.local_net = line);
        }
        ControllerEvent::PeerNetwork(_) => {
            if let Some((o, t)) = ctl
                .direct_outlook()
                .filter(|_| ctl.network_report().is_some())
            {
                network::append_pair(&inner.cfg.data_dir, &format!("{}，{t}", o.label()));
            }
        }
        // 打通了直连：不再需要“双方网络”那句话。
        ControllerEvent::PathChanged(_) => {}
        ControllerEvent::Server { url, addresses } => {
            inner.refresh_candidates(url, addresses);
            return;
        }
        _ => return,
    }
    // 还在连接时，连接中的状态里也更新“双方网络”那句话（已经在控制时由串流循环更新）。
    publish_net_hint(inner, ctl);
}

/// 告诉对方按哪种键位方案处理按键（macOS 上打开了“按 Mac 的习惯使用快捷键”时是 Mac 习惯，否则是默认）。
/// 对方换方案时会重启它的画面服务，要等它准备好。没换成、对方不支持、等不到回复都只提示，不阻止连接；
/// 返回要在“正在控制”卡片上显示的一句话（没什么要说时为 `None`）。
#[allow(clippy::too_many_arguments)]
async fn negotiate_keymap(
    inner: &Inner,
    ctl: &Controller,
    info: &ConnectedInfo,
    ev: &mut ControllerEvents,
    rx: &mut mpsc::UnboundedReceiver<CtlCmd>,
    code: &str,
    name: &Option<String>,
    settings: &super::settings::Settings,
) -> Result<Option<String>, Stop> {
    let scheme = keymap::requested_scheme(settings.mac_shortcuts);
    let mac = scheme == keymap::MAC;
    if !info.keymap_supported {
        if mac {
            let t = "对方的 vv远程 版本较旧，不能按 Mac 的习惯处理快捷键：Command 键会被当作 Windows 徽标键。请对方更新到新版本。";
            inner.progress(format!("[控制] {t}"));
            return Ok(Some(t.into()));
        }
        tracing::info!("[控制] 对方的版本不支持键位方案，按键原样交给对方");
        return Ok(None);
    }
    inner.mark(MarkRole::Controller, "keymap_start", "请对方使用键位方案");
    let t0 = Instant::now();
    let req = ctl.set_keymap(scheme, keymap::CONTROLLER_WAIT);
    tokio::pin!(req);
    let slow = tokio::time::sleep(Duration::from_secs(1));
    tokio::pin!(slow);
    let mut slow_said = false;
    let r = loop {
        tokio::select! {
            r = &mut req => break r,
            _ = &mut slow, if !slow_said => {
                // 一秒还没回复，多半是对方在重启画面服务：告诉用户在等什么。
                slow_said = true;
                set_step(
                    inner,
                    code,
                    name,
                    &format!("对方正在改用「{}」，需要重启画面服务，请稍候（约几秒到半分钟）…", keymap::label(scheme)),
                );
            }
            e = ev.recv() => match e {
                Some(ControllerEvent::Disconnected { error }) => return Err(tunnel_stop(&error)),
                None => return Err("连接中断".to_string().into()),
                Some(e) => on_net_event(inner, ctl, &e),
            },
            c = rx.recv() => match c {
                Some(CtlCmd::Disconnect) | None => return Err(Stop::Cancelled),
                Some(CtlCmd::PairingCode(_) | CtlCmd::LowerQuality | CtlCmd::Mic(_)) => {}
            },
        }
    };
    inner.mark(MarkRole::Controller, "keymap_end", "对方回复了键位方案");
    let secs = t0.elapsed().as_secs_f64();
    let label = keymap::label(scheme);
    Ok(match r {
        Ok(rep) if rep.applied => {
            inner.progress(format!(
                "[控制] 对方已按「{label}」处理按键（用时 {secs:.1} 秒）"
            ));
            None
        }
        Ok(rep) if rep.is_busy() => {
            inner.progress(format!(
                "[控制] 对方没有改用「{label}」：{}",
                rep.message.as_deref().unwrap_or("另一台设备正在使用")
            ));
            mac.then(|| "对方电脑正被另一台设备使用，这次没能按 Mac 的习惯处理快捷键：Command 键会被当作 Windows 徽标键。".to_string())
        }
        Ok(rep) => {
            inner.progress(format!(
                "[控制] 对方没有改用「{label}」（{}）",
                rep.message.as_deref().unwrap_or("原因不明")
            ));
            mac.then(|| {
                "这次没能按 Mac 的习惯处理快捷键：Command 键会被当作 Windows 徽标键。".to_string()
            })
        }
        Err(Error::Timeout) => {
            inner.progress(format!(
                "[控制] 等了 {secs:.0} 秒对方都没有回复键位方案，照常继续"
            ));
            mac.then(|| "对方迟迟没有回应，快捷键可能没有按 Mac 的习惯处理。".to_string())
        }
        Err(e @ Error::HostQuit { .. }) => return Err(tunnel_stop(&e)),
        Err(e) => {
            inner.progress(format!(
                "[控制] 没能请对方改用「{label}」：{}",
                friendly(&e)
            ));
            None
        }
    })
}

/// 副屏的模式对应的标准档（Moonlight 按它请求）：宽和高都对得上的那一档，对不上时取面积最接近的。
fn nearest_resolution(m: ExtendMode) -> vv_client::stream::Resolution {
    use vv_client::stream::Resolution;
    let area = m.width as i64 * m.height as i64;
    Resolution::ALL
        .iter()
        .copied()
        .find(|r| r.size() == (m.width, m.height))
        .unwrap_or_else(|| {
            *Resolution::ALL
                .iter()
                .min_by_key(|r| {
                    let (w, h) = r.size();
                    (w as i64 * h as i64 - area).abs()
                })
                .expect("至少有一档")
        })
}

/// 主控端最多等被控端准备副屏多久（建屏、重启画面服务，失败时还要恢复再重启一次）。
const EXTEND_WAIT: Duration = keymap::CONTROLLER_WAIT;

/// 请对方准备副屏（按本机设置的分辨率和帧率请求）。准备好时返回实际的模式；对方不支持、没装驱动、
/// 正忙、失败时返回 [`Stop::ExtendRefused`]（附对方的原因），由界面提供“改为普通控制”。
#[allow(clippy::too_many_arguments)]
async fn negotiate_extend(
    inner: &Inner,
    ctl: &Controller,
    info: &ConnectedInfo,
    ev: &mut ControllerEvents,
    rx: &mut mpsc::UnboundedReceiver<CtlCmd>,
    code: &str,
    name: &Option<String>,
    settings: &super::settings::Settings,
) -> Result<ExtendMode, Stop> {
    if !info.extend_supported {
        return Err(Stop::ExtendRefused(
            "对方的 vv远程 版本较旧（或不是电脑版），不能当副屏。请对方更新到新版本。".into(),
        ));
    }
    let (w, h) = settings.stream.resolution.size();
    let want = ExtendMode {
        width: w,
        height: h,
        fps: settings.stream.fps.clamp(10, 240),
    };
    inner.mark(MarkRole::Controller, "extend_start", "请对方准备副屏");
    inner.progress(format!("[控制] 请对方准备副屏（{}）", want.label()));
    set_step(
        inner,
        code,
        name,
        "对方正在建虚拟屏并重启画面服务，请稍候（约几秒到半分钟）…",
    );
    let t0 = Instant::now();
    let req = ctl.extend_start(want, EXTEND_WAIT);
    tokio::pin!(req);
    let r = loop {
        tokio::select! {
            r = &mut req => break r,
            e = ev.recv() => match e {
                Some(ControllerEvent::Disconnected { error }) => return Err(tunnel_stop(&error)),
                None => return Err("连接中断".to_string().into()),
                Some(e) => on_net_event(inner, ctl, &e),
            },
            c = rx.recv() => match c {
                Some(CtlCmd::Disconnect) | None => {
                    ctl.extend_stop();
                    return Err(Stop::Cancelled);
                }
                Some(CtlCmd::PairingCode(_) | CtlCmd::LowerQuality | CtlCmd::Mic(_)) => {}
            },
        }
    };
    inner.mark(MarkRole::Controller, "extend_end", "对方回复了副屏请求");
    let secs = t0.elapsed().as_secs_f64();
    match r {
        Ok(rep) if rep.is_ready() => {
            inner.progress(format!(
                "[控制] 对方的副屏已就绪：{}（从请求到就绪 {secs:.1} 秒）",
                rep.mode.label()
            ));
            Ok(rep.mode)
        }
        Ok(rep) => {
            let why = rep
                .message
                .clone()
                .unwrap_or_else(|| match rep.state.as_str() {
                    extend_state::DRIVER_MISSING => "对方电脑没有装虚拟显示器驱动".into(),
                    extend_state::BUSY => "对方电脑正被另一台设备使用".into(),
                    extend_state::UNSUPPORTED => "对方电脑不支持副屏".into(),
                    _ => "原因不明".into(),
                });
            tracing::info!(
                "[控制] 对方没能准备副屏（{}，用时 {secs:.1} 秒）：{why}",
                rep.state
            );
            let head = match rep.state.as_str() {
                extend_state::DRIVER_MISSING => "对方电脑还没有装虚拟显示器驱动，不能当它的副屏。",
                extend_state::BUSY => "对方电脑正忙，这次不能当它的副屏。",
                extend_state::UNSUPPORTED => "对方电脑不支持副屏。",
                _ => "对方没能准备好副屏。",
            };
            Err(Stop::ExtendRefused(format!("{head}（对方说：{why}）")))
        }
        Err(Error::Timeout) => Err(Stop::ExtendRefused(format!(
            "等了 {secs:.0} 秒对方都没有准备好副屏"
        ))),
        Err(e @ Error::HostQuit { .. }) => Err(tunnel_stop(&e)),
        Err(e) => Err(Stop::ExtendRefused(friendly(&e))),
    }
}

/// 控制远程电脑时的麦克风：用户开关、对方的状态、本机的采集。采集只在开着时进行，关掉、对方说不能用、
/// 会话结束（这个对象被丢掉）时立即停止。
#[derive(Default)]
struct MicCtl {
    capture: Option<super::mic::Capture>,
    view: super::state::CtlMicView,
}

impl MicCtl {
    fn publish(&self, inner: &Inner) {
        let v = self.view.clone();
        inner.update(|s| s.ctl.mic = v);
    }

    /// 用户点了开关。
    async fn on_cmd(&mut self, inner: &Inner, ctl: &Controller, on: bool) {
        self.view.error = None;
        if !on {
            if let Err(e) = ctl.set_mic(false) {
                tracing::debug!("[麦克风] {e}");
            }
            if let Some(c) = self.capture.take() {
                inner.progress(format!("[控制] 已关闭麦克风（{}）", c.device));
            }
            self.view.input = None;
            self.on_view(inner, ctl.mic_view());
            return;
        }
        if self.capture.is_some() {
            return;
        }
        // 先打开本机的麦克风（macOS 第一次会弹系统的授权框），再请对方打开。
        let input = ctl.mic_input();
        let name = inner.settings().mic_input;
        let cap = tokio::task::spawn_blocking(move || super::mic::start_capture(&name, input))
            .await
            .unwrap_or_else(|_| Err("内部错误".into()));
        let cap = match cap {
            Ok(c) => c,
            Err(e) => {
                let mut text = format!("打不开本机的麦克风：{e}");
                if cfg!(target_os = "macos") {
                    text.push_str(
                        "。如果是第一次用，请在“系统设置 → 隐私与安全性 → 麦克风”里允许 vv远程。",
                    );
                }
                inner.progress(format!("[控制] {text}"));
                self.view.error = Some(text);
                self.publish(inner);
                return;
            }
        };
        match ctl.set_mic(true) {
            Ok(()) => {
                inner.progress(format!("[控制] 已打开麦克风（{}）", cap.device));
                self.view.input = Some(cap.device.clone());
                self.capture = Some(cap);
            }
            Err(e) => {
                let text = super::errors::friendly(&e);
                inner.progress(format!("[控制] 没能打开麦克风：{text}"));
                self.view.error = Some(text);
            }
        }
        self.on_view(inner, ctl.mic_view());
    }

    /// 连接库说麦克风的情况变了。本机开着而对方说不能用时连接库已经自动关掉，这里停止采集并说明原因。
    fn on_view(&mut self, inner: &Inner, v: vv_agent::MicView) {
        if !v.on
            && let Some(c) = self.capture.take()
        {
            self.view.input = None;
            let why = v
                .host
                .as_ref()
                .filter(|h| !h.is_ready())
                .map(|h| h.controller_text());
            match why {
                Some(w) => {
                    inner.progress(format!("[控制] 麦克风已自动关闭：{w}"));
                    self.view.error = Some(format!("麦克风已自动关闭：{w}"));
                }
                None => inner.progress(format!("[控制] 已关闭麦克风（{}）", c.device)),
            }
        }
        self.view.supported = v.supported;
        self.view.on = v.on;
        self.view.sending = v.sending;
        self.view.host = v.host;
        self.publish(inner);
    }
}

/// 测试用（`--tunnel-only --mic-tone 秒`）：打开麦克风，发一段测试音代替真麦克风，关掉，打印统计。
async fn mic_tone_test(
    inner: &Inner,
    ctl: &Controller,
    ev: &mut ControllerEvents,
    rx: &mut mpsc::UnboundedReceiver<CtlCmd>,
    secs: f64,
) {
    let t0 = Instant::now();
    // 等对方说麦克风的状态（最多 5 秒）。
    while ctl.mic_view().host.is_none() && t0.elapsed() < Duration::from_secs(5) {
        let _ = tokio::time::timeout(Duration::from_millis(100), ev.recv()).await;
    }
    let v = ctl.mic_view();
    inner.progress(format!(
        "[麦克风] {}",
        match &v.host {
            Some(h) => h.controller_text(),
            None if v.supported => "对方没有说麦克风的状态".into(),
            None => "对方不支持麦克风".into(),
        }
    ));
    if let Err(e) = ctl.set_mic(true) {
        inner.progress(format!("[麦克风] 打不开：{e}"));
        return;
    }
    let t1 = Instant::now();
    while !ctl.mic_view().sending && t1.elapsed() < Duration::from_secs(5) {
        let _ = tokio::time::timeout(Duration::from_millis(20), ev.recv()).await;
    }
    if !ctl.mic_view().sending {
        inner.progress(format!("[麦克风] 对方没有打开麦克风：{:?}", ctl.mic_view()));
        let _ = ctl.set_mic(false);
        return;
    }
    inner.progress(format!(
        "[麦克风] 测试用：发 {secs} 秒 440 Hz 的测试音代替麦克风（开始于 Unix 时间 {} 毫秒）",
        unix_ms()
    ));
    let input = ctl.mic_input();
    // 发的时候也听用户的断开（无界面模式按 Ctrl+C）：直接结束，不先关麦克风（测“主控端退出时对方立即停止”）。
    let ended = async {
        loop {
            match ev.recv().await {
                Some(ControllerEvent::Disconnected { error }) => return error.to_string(),
                None => return "连接已结束".to_string(),
                Some(_) => {}
            }
        }
    };
    let n = tokio::select! {
        n = vv_agent::mic::tone::play_tone(&input, 440.0, 0.3, secs) => n,
        why = ended => {
            inner.progress(format!(
                "[麦克风] 测试音发到一半连接就结束了（{why}）：{}（Unix 时间 {} 毫秒）",
                ctl.mic_stats().text(),
                unix_ms()
            ));
            return;
        }
        c = rx.recv() => {
            if matches!(c, Some(CtlCmd::Disconnect) | None) {
                inner.progress(format!(
                    "[麦克风] 测试音发到一半就要断开：{}（Unix 时间 {} 毫秒）",
                    ctl.mic_stats().text(),
                    unix_ms()
                ));
                return;
            }
            0
        }
    };
    // 让最后几个包送到再关。
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = ctl.set_mic(false);
    inner.progress(format!(
        "[麦克风] 测试音发完：交进去 {n} 帧；{}",
        ctl.mic_stats().text()
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// 现在的 Unix 时间（毫秒），测试日志里对时间用。
fn unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}
