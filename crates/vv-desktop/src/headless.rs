//! 无界面模式：`vvremote --headless host` 和 `vvremote --headless connect <设备码>`。
//! 与图形界面走同一套 [`Core`] 流程（包括启动 Sunshine / Moonlight），把进度逐行打印出来。
//! 用于验收测试和在没人点界面的机器上调试。

use std::io::IsTerminal;
use std::time::{Duration, Instant};

use crate::core::settings::{BitrateMode, DisplayMode, Resolution};
use crate::core::state::{CtlPhase, HostPhase, ServerPhase};
use crate::core::{Core, CoreEvent};

/// 两个子命令共用的覆盖项（只在这次运行中生效，不写回设置文件）。
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub server: Option<String>,
    pub access_key: Option<String>,
    pub name: Option<String>,
    /// 路径策略（测试用，两端要一致）。
    pub path: Option<vv_agent::PathMode>,
    /// 同步剪贴板文字（测试用）。无界面模式默认不同步。
    pub clipboard: bool,
    /// 收到的文件放在哪里（不写则按设置）。
    pub receive_dir: Option<std::path::PathBuf>,
    /// 连上之后发给对方的文件。
    pub send_files: Vec<std::path::PathBuf>,
    /// 用连接码给出服务器地址和访问密钥（只在这次运行中生效）。
    pub join_code: Option<String>,
    /// 只在这次运行中把本机当服务器（内置服务器），本机也用它。
    pub builtin_server: bool,
}

/// 串流参数覆盖。
#[derive(Debug, Clone, Default)]
pub struct StreamOverrides {
    pub resolution: Option<String>,
    pub fps: Option<u32>,
    /// `auto`（自动，先测线路）或固定的 Mbps 数。
    pub bitrate: Option<String>,
    /// 自动码率时的最高码率（Mbps）。
    pub max_bitrate: Option<u32>,
    pub display_mode: Option<String>,
    /// 线路变差时自动降低画质（不写则按设置）。
    pub auto_lower: Option<bool>,
    /// 测试用：不请对方平滑发送画面数据（对照用）。
    pub no_pace: bool,
    /// 当作对方的副屏。
    pub extend: bool,
}

struct Printer {
    t0: Instant,
}

impl Printer {
    fn line(&self, s: &str) {
        let t = self.t0.elapsed().as_secs_f64();
        for (i, l) in s.lines().enumerate() {
            if i == 0 {
                println!("[{t:7.1}s] {l}");
            } else {
                println!("           {l}");
            }
        }
    }
}

fn apply(core: &Core, o: &Overrides) -> Result<(), String> {
    if o.builtin_server {
        if o.server.is_some() || o.join_code.is_some() {
            return Err("--builtin-server 不能和 --server、--join-code 一起用".into());
        }
        core.start_builtin_temporarily()?;
    }
    let mut s = core.settings();
    if let Some(v) = &o.join_code {
        let c = vv_proto::joincode::decode(v).map_err(|e| e.to_string())?;
        crate::core::builtin_server::apply_join_code(&mut s, &c);
        s.builtin_server.enabled = false;
    }
    if let Some(v) = &o.server {
        s.server = crate::core::settings::normalize_server(v);
    }
    if let Some(v) = &o.access_key {
        s.access_key = v.clone();
    }
    if let Some(v) = &o.name {
        s.device_name = v.clone();
    }
    // 无界面模式默认不同步剪贴板（设置文件里的开关不算），除非命令行要求。
    s.clipboard_sync = o.clipboard;
    if let Some(d) = &o.receive_dir {
        s.receive_dir = d.display().to_string();
    }
    if s.servers().is_empty() {
        return Err(
            "没有服务器地址：请加 --server http://服务器IP:7843 或 --join-code <连接码>，或先在图形界面里设置"
                .into(),
        );
    }
    core.use_settings_temporarily(s);
    if let Some(m) = o.path {
        core.set_path_mode(m);
    }
    Ok(())
}

/// 无界面模式的文件互传：对方连上后把 `--send-file` 的文件发过去（经中转时不再询问），有文件在传时每 2 秒打印一行进度。
struct Sender {
    files: Vec<std::path::PathBuf>,
    sent: bool,
    last_print: Instant,
}

impl Sender {
    fn new(files: Vec<std::path::PathBuf>) -> Self {
        Self {
            sent: files.is_empty(),
            files,
            last_print: Instant::now(),
        }
    }

    /// `peer` 是现在可以发给的对方（还没有时为 `None`）。
    fn tick(&mut self, core: &Core, p: &Printer, peer: Option<String>) {
        if !self.sent
            && let Some(peer) = peer
            && core.transfer().can_send_to(&peer).is_ok()
        {
            self.sent = true;
            core.request_send(&peer, self.files.clone());
            if core.state().transfers.confirm.is_some() {
                p.line("[文件] 现在经服务器中转，照样发送（无界面模式不询问）");
                core.confirm_send(true);
            }
        }
        if self.last_print.elapsed() >= Duration::from_secs(2) {
            self.last_print = Instant::now();
            for t in core.state().transfers.items {
                if matches!(
                    t.state,
                    vv_agent::TransferState::Running | vv_agent::TransferState::Checking
                ) {
                    p.line(&format!(
                        "[文件] 「{}」{} / {}，{:.1} MB/s{}",
                        t.name,
                        vv_agent::transfer::human_bytes(t.done),
                        vv_agent::transfer::human_bytes(t.size),
                        t.speed / 1e6,
                        if t.relayed {
                            "（经服务器中转）"
                        } else {
                            ""
                        }
                    ));
                }
            }
        }
    }

    /// 要发的文件都发完了（或没有要发的）。
    fn finished(&self, core: &Core) -> bool {
        self.sent && !core.transfers_active()
    }
}

/// 等内置服务器启动好（或失败），打印状态和连接码。失败时返回原因。
async fn print_builtin(core: &Core, p: &Printer) -> Result<(), String> {
    let t = Instant::now();
    loop {
        let st = core.state();
        match &st.builtin.phase {
            ServerPhase::Running => break,
            ServerPhase::Failed(m) => return Err(m.clone()),
            _ if t.elapsed() > Duration::from_secs(15) => {
                return Err("内置服务器 15 秒都没有启动好".into());
            }
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    let st = core.state();
    p.line(&format!(
        "内置服务器在运行：端口 {}；在外面能不能用：{}",
        st.builtin.port,
        st.builtin.reach.sentence()
    ));
    p.line(&format!(
        "别的设备可以用的地址（{} 个）：{}",
        st.builtin.addresses.len(),
        st.builtin.addresses.join("  ")
    ));
    match core.join_code() {
        // 连接码里有访问密钥：只打印到屏幕，不写日志。
        Ok(c) => p.line(&format!("连接码：{c}")),
        Err(e) => p.line(&format!("生成不了连接码：{e}")),
    }
    Ok(())
}

/// `--headless server`：只把本机当服务器（不打开“允许控制本机”），打印连接码，直到 Ctrl+C。
pub async fn run_server(core: Core) -> i32 {
    let p = Printer { t0: Instant::now() };
    let mut ev = core.subscribe();
    if let Err(e) = core.start_builtin_temporarily() {
        p.line(&format!("错误：{e}"));
        return 2;
    }
    p.line(&format!(
        "vv远程 无界面模式：把本机当服务器（数据目录 {}）",
        core.config().data_dir.display()
    ));
    if let Err(e) = print_builtin(&core, &p).await {
        p.line(&format!("失败：{e}"));
        core.shutdown(Duration::from_secs(5)).await;
        return 1;
    }
    let mut quit = crate::platform::quit_signals();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut reach = core.state().builtin.reach;
    let code = loop {
        tokio::select! {
            e = ev.recv() => {
                if let Some(CoreEvent::Progress(l)) = e {
                    p.line(&l);
                }
            }
            _ = tick.tick() => {
                let st = core.state();
                if st.builtin.reach != reach {
                    reach = st.builtin.reach;
                    p.line(&format!("在外面能不能用：{}", reach.sentence()));
                }
                if let ServerPhase::Failed(m) = st.builtin.phase {
                    p.line(&format!("失败：{m}"));
                    break 1;
                }
            }
            Some(sig) = quit.recv() => {
                p.line(&format!("收到 {sig}，正在退出…"));
                break 0;
            }
        }
    };
    core.shutdown(Duration::from_secs(10)).await;
    p.line("已退出");
    code
}

/// `--headless join <连接码>`：用连接码配置服务器并保存到设置文件（和界面上“我有连接码”一样）。
pub fn run_join(core: &Core, code: &str) -> i32 {
    let p = Printer { t0: Instant::now() };
    match core.apply_join_code(code) {
        Ok(c) => {
            if let Err(e) = core.save_settings({
                let mut s = core.settings();
                s.setup_done = true;
                s
            }) {
                p.line(&format!("错误：{e}"));
                return 1;
            }
            p.line(&format!(
                "已保存：服务器{}，{} 个地址（{}），{}",
                c.name.map(|n| format!("「{n}」")).unwrap_or_default(),
                c.servers.len(),
                c.servers.join("  "),
                if c.access_key.is_some() {
                    "带访问密钥"
                } else {
                    "没有访问密钥"
                }
            ));
            0
        }
        Err(e) => {
            p.line(&format!("错误：{e}"));
            2
        }
    }
}

/// `--headless host`：打开“允许控制本机”，直到 Ctrl+C。返回进程退出码。
pub async fn run_host(core: Core, o: Overrides) -> i32 {
    let p = Printer { t0: Instant::now() };
    let mut ev = core.subscribe();
    if let Err(e) = apply(&core, &o) {
        p.line(&format!("错误：{e}"));
        return 2;
    }
    if o.builtin_server
        && let Err(e) = print_builtin(&core, &p).await
    {
        p.line(&format!("失败：{e}"));
        core.shutdown(Duration::from_secs(5)).await;
        return 1;
    }
    p.line(&format!(
        "vv远程 无界面模式：允许控制本机（服务器 {}，数据目录 {}）",
        core.settings().servers().join("、"),
        core.config().data_dir.display()
    ));
    core.start_host_without_remembering();
    p.line(&format!(
        "收到的文件放在：{}",
        core.settings().receive_dir_path().display()
    ));
    if let Some(w) = &core.config().mic_wav {
        p.line(&format!(
            "测试用：对方的麦克风声音写到 {}（不放进任何声音设备）",
            w.display()
        ));
    }
    let mut sender = Sender::new(o.send_files.clone());
    let mut quit = crate::platform::quit_signals();
    let mut tick = tokio::time::interval(Duration::from_millis(300));
    let code = loop {
        tokio::select! {
            e = ev.recv() => {
                if let Some(CoreEvent::Progress(l)) = e {
                    p.line(&l);
                }
            }
            _ = tick.tick() => {
                let st = core.state();
                if let HostPhase::Failed(m) = st.host.phase {
                    p.line(&format!("失败：{m}"));
                    break 1;
                }
                let peer = st
                    .host
                    .connected
                    .first()
                    .map(|c| c.peer_id.clone());
                sender.tick(&core, &p, peer);
            }
            Some(sig) = quit.recv() => {
                tracing::info!("收到 {sig}，按正常流程退出");
                p.line(&format!("收到 {sig}，正在退出…"));
                break 0;
            }
        }
    };
    core.shutdown(Duration::from_secs(20)).await;
    while let Ok(CoreEvent::Progress(l)) = ev.try_recv() {
        p.line(&l);
    }
    p.line("已退出");
    code
}

/// `--headless connect`：连接、（需要时）配对、串流；`stream_seconds` 秒后自动断开。返回进程退出码。
pub async fn run_connect(
    core: Core,
    o: Overrides,
    device_code: String,
    pairing_code: Option<String>,
    so: StreamOverrides,
    stream_seconds: Option<u64>,
) -> i32 {
    let p = Printer { t0: Instant::now() };
    if let Err(e) = apply(&core, &o) {
        p.line(&format!("错误：{e}"));
        return 2;
    }
    let mut s = core.settings();
    if let Some(r) = &so.resolution {
        match Resolution::parse(r) {
            Some(r) => s.stream.resolution = r,
            None => {
                p.line("错误：分辨率只能是 720p、1080p、1440p、4k");
                return 2;
            }
        }
    }
    if let Some(f) = so.fps {
        s.stream.fps = f;
    }
    let limit = s.stream.limit_mbps();
    match so.bitrate.as_deref().map(str::trim) {
        None => {
            if let (Some(m), BitrateMode::Auto { .. }) = (so.max_bitrate, s.stream.bitrate) {
                s.stream.bitrate = BitrateMode::Auto { max_mbps: m };
            }
        }
        Some("auto") => {
            s.stream.bitrate = BitrateMode::Auto {
                max_mbps: so.max_bitrate.unwrap_or(limit),
            }
        }
        Some(v) => match v.parse::<u32>() {
            Ok(m) if (1..=500).contains(&m) => s.stream.bitrate = BitrateMode::Fixed { mbps: m },
            _ => {
                p.line("错误：--bitrate 只能是 auto 或 1～500 之间的整数（Mbps）");
                return 2;
            }
        },
    }
    if let Some(a) = so.auto_lower {
        s.auto_lower_quality = a;
    }
    if let Some(m) = &so.display_mode {
        match DisplayMode::parse(m) {
            Some(m) => s.stream.display_mode = m,
            None => {
                p.line("错误：显示方式只能是 windowed、fullscreen、borderless");
                return 2;
            }
        }
    }
    core.use_settings_temporarily(s.clone());
    if so.no_pace {
        core.set_pacing(false);
    }
    let mut ev = core.subscribe();
    p.line(&format!(
        "vv远程 无界面模式：控制 {}（服务器 {}，画质 {}，线路变差时{}自动降低画质，{}，数据目录 {}）",
        vv_proto::format_code(&device_code),
        s.servers().join("、"),
        s.stream.summary(),
        if s.auto_lower_quality { "" } else { "不" },
        if so.no_pace {
            "不请对方平滑发送（测试用）"
        } else {
            "请对方平滑发送画面数据"
        },
        core.config().data_dir.display()
    ));
    core.connect_with(&device_code, pairing_code, so.extend);
    let mut sender = Sender::new(o.send_files.clone());
    let mut streaming_since: Option<Instant> = None;
    let mut asked_stop = false;
    // 要配对码却没有给：按没连上算（退出码 1），免得脚本以为成功了。
    let mut no_code = false;
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    let interactive = std::io::stdin().is_terminal();
    let mut quit = crate::platform::quit_signals();
    let code = loop {
        tokio::select! {
            e = ev.recv() => match e {
                Some(CoreEvent::Progress(l)) => p.line(&l),
                Some(CoreEvent::NeedPairingCode(_)) => {
                    if interactive {
                        p.line("请输入对方屏幕上显示的 6 位配对码，然后按回车（直接回车放弃）：");
                        let line = tokio::task::spawn_blocking(|| {
                            let mut s = String::new();
                            let _ = std::io::stdin().read_line(&mut s);
                            s
                        })
                        .await
                        .unwrap_or_default();
                        let line = line.trim().to_string();
                        if line.is_empty() {
                            no_code = true;
                            core.disconnect();
                        } else {
                            core.submit_pairing_code(&line);
                        }
                    } else {
                        p.line("需要配对码：请加 --pairing-code <6 位数字> 再运行");
                        no_code = true;
                        core.disconnect();
                    }
                }
                Some(CoreEvent::Milestone(_) | CoreEvent::Mark(_)) => {}
                Some(CoreEvent::SessionEnded(r)) => {
                    break match r {
                        Ok(()) => i32::from(no_code),
                        Err(m) => {
                            p.line(&format!("失败：{m}"));
                            1
                        }
                    };
                }
                None => break 1,
            },
            _ = tick.tick() => {
                let st = core.state();
                if matches!(st.ctl.phase, CtlPhase::Connected { .. }) && streaming_since.is_none() {
                    streaming_since = Some(Instant::now());
                }
                sender.tick(&core, &p, st.ctl.host_peer.clone());
                if let (Some(t), Some(n)) = (streaming_since, stream_seconds)
                    && !asked_stop && t.elapsed() >= Duration::from_secs(n)
                    && sender.finished(&core)
                {
                    asked_stop = true;
                    p.line(&format!("已串流 {n} 秒，按要求断开"));
                    core.disconnect();
                }
            }
            Some(sig) = quit.recv() => {
                if asked_stop {
                    break 1;
                }
                asked_stop = true;
                tracing::info!("收到 {sig}，按正常流程断开");
                p.line(&format!("收到 {sig}，正在断开…"));
                core.disconnect();
            }
        }
    };
    core.shutdown(Duration::from_secs(15)).await;
    while let Ok(CoreEvent::Progress(l)) = ev.try_recv() {
        p.line(&l);
    }
    code
}

/// `--headless host-service`：后台被控进程。在本机通道上提供服务，按数据目录里的设置恢复上次的状态
/// （“把这台电脑当服务器”、“允许控制本机”），直到收到退出信号或通道上的 `shutdown`，然后正常收尾。
///
/// 不把进度打印到屏幕上（进度里有配对码；将来作为系统服务运行时也没有屏幕），日志文件照常写（不含配对码和密钥）。
///
/// `sec` 是通道的访问控制：一般是“只允许当前用户”；Windows 完整安装时（以 SYSTEM 身份运行）由 `main`
/// 按注册表里登记的账号生成（见 `core::winsvc::pipe_sddl`）。
pub async fn run_host_service(
    core: Core,
    addr: crate::core::host_ipc::IpcAddr,
    sec: crate::core::host_ipc::IpcSecurity,
) -> i32 {
    use crate::core::host_ipc;
    let p = Printer { t0: Instant::now() };
    let mut svc = match host_ipc::serve(core.clone(), &addr, &sec).await {
        Ok(s) => s,
        Err(e) => {
            p.line(&format!("失败：{e}"));
            tracing::error!("[通道] 后台服务没能启动：{e}");
            return 1;
        }
    };
    tracing::info!(
        "[通道] 后台被控进程在运行：通道 {addr}，数据目录 {}",
        core.config().data_dir.display()
    );
    p.line(&format!(
        "后台被控进程在运行：通道 {addr}（数据目录 {}）",
        core.config().data_dir.display()
    ));
    host_ipc::restore_from_settings(&core);
    // 没有人在旁边点“重试”：出错停止后自动再试。
    let watchdog = core.start_service_watchdog(crate::core::watchdog::WatchdogOptions::default());
    let mut quit = crate::platform::quit_signals();
    tokio::select! {
        Some(sig) = quit.recv() => {
            tracing::info!("收到 {sig}，后台被控进程按正常流程退出");
            p.line(&format!("收到 {sig}，正在退出…"));
        }
        _ = svc.shutdown_requested() => {
            p.line("收到 shutdown 命令，正在退出…");
        }
    }
    if let Some(w) = watchdog {
        w.abort();
    }
    svc.stop().await;
    core.shutdown(Duration::from_secs(20)).await;
    tracing::info!("[通道] 后台被控进程已退出");
    p.line("已退出");
    0
}

/// `host-ctl` 要做的事。
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CtlAction {
    /// 打印状态摘要
    Status,
    /// 打开“允许控制本机”
    Enable,
    /// 关闭“允许控制本机”
    Disable,
    /// 换一个配对码
    Regenerate,
    /// 让后台被控进程正常退出
    Shutdown,
}

/// `--headless host-ctl`：连上后台被控进程的通道做一件事。返回 0 成功，1 失败。
///
/// `verify_owner`：先核对命名管道的所有者（Windows 完整安装时，见 `host_ipc::ConnectOptions`）。
pub async fn run_host_ctl(
    addr: &crate::core::host_ipc::IpcAddr,
    action: CtlAction,
    show_pairing_code: bool,
    verify_owner: bool,
) -> i32 {
    use crate::core::host_ipc::{Command, Conn, ConnectOptions};
    let mut c = match Conn::open_with(addr, ConnectOptions { verify_owner }).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("连不上后台被控进程（{addr}）：{e}");
            return 1;
        }
    };
    let cmd = match action {
        CtlAction::Status => None,
        CtlAction::Enable => Some(Command::SetHostEnabled { on: true }),
        CtlAction::Disable => Some(Command::SetHostEnabled { on: false }),
        CtlAction::Regenerate => Some(Command::RegeneratePairingCode),
        CtlAction::Shutdown => Some(Command::Shutdown),
    };
    let Some(cmd) = cmd else {
        return match c.next_state().await {
            Ok(st) => {
                print_status(&c, &st, show_pairing_code);
                0
            }
            Err(e) => {
                eprintln!("没拿到状态：{e}");
                1
            }
        };
    };
    match c.call(cmd, |_| {}).await {
        Ok(_) => {
            println!("完成");
            0
        }
        Err(e) => {
            eprintln!("没有完成：{e}");
            1
        }
    }
}

fn print_status(
    c: &crate::core::host_ipc::Conn,
    st: &crate::core::host_ipc::HostSnapshot,
    show_pairing_code: bool,
) {
    let h = &st.host;
    println!(
        "后台被控进程：版本 {}{}",
        c.version,
        if c.blank_identity {
            "（还没有被控身份）"
        } else {
            ""
        }
    );
    println!("本机名称：{}", st.device_name);
    let phase = match &h.phase {
        HostPhase::Off => "已关闭".to_string(),
        HostPhase::Starting(s) => format!("正在开启（{s}）"),
        HostPhase::Running => "已开启".into(),
        HostPhase::Stopping => "正在关闭".into(),
        HostPhase::Failed(m) => format!("出错停止（{m}）"),
    };
    println!("允许控制本机：{phase}");
    if let Some(code) = &h.device_code {
        println!("设备码：{}", vv_proto::format_code(code));
    }
    match (&h.pairing_code, show_pairing_code) {
        (Some(pc), true) => println!("配对码：{pc}"),
        (Some(_), false) => println!("配对码：（不显示；加 --show-pairing-code 才显示）"),
        (None, _) => {}
    }
    if h.paused_until.is_some() {
        println!("新设备配对：暂停中（有人多次输错配对码）");
    }
    if h.connected.is_empty() {
        println!("正在连着本机的设备：没有");
    } else {
        println!("正在连着本机的设备：{} 台", h.connected.len());
        for p in &h.connected {
            println!(
                "  {}（{}）",
                p.name,
                p.path_label.as_deref().unwrap_or("线路未知")
            );
        }
    }
    println!("已信任的设备：{} 台", h.trusted.len());
    for n in h.server_notice.iter().chain(&h.notice) {
        println!("提示：{n}");
    }
    let b = &st.builtin;
    let server = match &b.phase {
        ServerPhase::Off if !st.settings.builtin_server.enabled => "没有打开".to_string(),
        ServerPhase::Off => "打开了但没在运行".into(),
        ServerPhase::Starting => "正在启动".into(),
        ServerPhase::Running => format!("在运行（端口 {}，{}）", b.port, b.reach.sentence()),
        ServerPhase::Failed(m) => format!("没能启动（{m}）"),
    };
    println!("把这台电脑当服务器：{server}");
    println!("别人发到本机的文件放在：{}", st.receive_dir);
}

/// `vvremote --headless audio-devices`：列出本机的声音设备和认出来的虚拟麦克风设备（只列，不打开）。
pub fn run_audio_devices() -> i32 {
    let d = crate::core::mic::list_devices();
    println!(
        "默认输入设备（麦克风）：{}",
        d.default_input.as_deref().unwrap_or("（没有）")
    );
    println!(
        "默认输出设备（播放）：{}",
        d.default_output.as_deref().unwrap_or("（没有）")
    );
    println!("输入设备 {} 个：", d.inputs.len());
    for n in &d.inputs {
        println!("  {n}");
    }
    println!("输出设备 {} 个：", d.outputs.len());
    for n in &d.outputs {
        println!("  {n}");
    }
    match vv_agent::mic::device::pick_cable(&d.outputs, None) {
        Some(i) => println!(
            "认出来的虚拟麦克风设备：{}{}",
            d.outputs[i],
            if vv_agent::mic::device::is_default_output(&d.outputs[i], d.default_output.as_deref())
            {
                "（注意：它同时是默认播放设备）"
            } else {
                ""
            }
        ),
        None => println!(
            "没有认出虚拟麦克风设备（VB-CABLE、Steam Streaming Microphone、BlackHole 2ch）"
        ),
    }
    0
}

/// `vvremote --headless check-update`：查一次有没有新版本，把过程打印出来（不读写任何设置和状态文件）。
/// 返回 0 表示查到了清单（不论有没有新版本），1 表示所有地址都没取到。
pub async fn run_check_update() -> i32 {
    use crate::core::update;
    use vv_client::update::Verdict;
    let (list, overridden) = update::sources();
    println!(
        "当前版本：{}（{}）",
        update::current_version(),
        update::platform().key()
    );
    println!(
        "清单地址{}：",
        if overridden {
            format!("（来自环境变量 {}）", update::ENV_SOURCES)
        } else {
            String::new()
        }
    );
    for s in &list {
        println!("  {s}");
    }
    match update::check(None).await {
        Ok(f) => {
            println!("用的地址：{}", f.source);
            match f.manifest.release(update::platform()) {
                Some(r) => println!("清单里的最新版本：{}", r.version),
                None => println!("清单里没有这个系统的版本"),
            }
            if let Some(m) = &f.manifest.min_supported {
                println!("最低支持版本：{m}");
            }
            match &f.verdict {
                Verdict::Available {
                    version,
                    notes,
                    below_min,
                } => {
                    println!(
                        "结论：{}",
                        vv_client::update::headline(version, update::current_version())
                    );
                    println!("{}", vv_client::update::explain(notes, *below_min));
                    println!("下载页：{}", vv_client::update::DOWNLOAD_PAGE);
                }
                v => println!("结论：{}", update::describe_verdict(v)),
            }
            0
        }
        Err(errs) => {
            println!("没能检查：所有地址都没取到。");
            for (u, e) in errs {
                println!("  {u}：{e}");
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::core::CoreConfig;

    /// 什么也不做的剪贴板（只为让核心建出剪贴板同步）。
    struct NoClip;

    impl vv_agent::ClipboardAccess for NoClip {
        fn change_count(&self) -> Option<u64> {
            None
        }
        fn read_text(&self) -> Result<vv_agent::ClipRead, String> {
            Ok(vv_agent::ClipRead::NotText)
        }
        fn write_text(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// 无界面模式默认不同步剪贴板（不管设置文件里怎么写），加 `--clipboard` 才同步；都不写回设置文件。
    #[tokio::test]
    async fn headless_clipboard_is_off_unless_asked() {
        let dir = std::env::temp_dir().join(format!("vvd-hl-{:016x}", rand::random::<u64>()));
        let store = crate::core::SettingsStore::new(&dir);
        store
            .save(&crate::core::Settings {
                server: "http://10.0.0.1:7843".into(),
                ..Default::default()
            })
            .unwrap();
        let mk = || {
            let mut cfg = CoreConfig::new(dir.clone());
            cfg.clipboard = Some(Arc::new(NoClip));
            Core::new(tokio::runtime::Handle::current(), cfg)
        };
        let core = mk();
        assert_eq!(
            core.clipboard().map(|c| c.enabled()),
            Some(true),
            "图形界面默认开着"
        );
        apply(&core, &Overrides::default()).unwrap();
        assert!(!core.settings().clipboard_sync);
        assert_eq!(core.clipboard().map(|c| c.enabled()), Some(false));
        let core = mk();
        apply(
            &core,
            &Overrides {
                clipboard: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(core.clipboard().map(|c| c.enabled()), Some(true));
        assert!(store.load().clipboard_sync, "设置文件不变");
        // 界面上关掉开关：立即生效。
        let mut s = core.settings();
        s.clipboard_sync = false;
        core.save_settings(s).unwrap();
        assert_eq!(core.clipboard().map(|c| c.enabled()), Some(false));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
