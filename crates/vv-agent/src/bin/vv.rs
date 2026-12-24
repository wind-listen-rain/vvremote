//! `vv` 命令行：`vv host`（被控端）、`vv connect`（主控端），以及管理已配对设备的几个子命令。
//!
//! 全部建立在 `vv_agent` 库的公开接口上：订阅事件并打印。

use std::io::IsTerminal;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use tokio::io::AsyncBufReadExt;
use tokio::sync::mpsc;
use vv_agent::{
    CcMode, Controller, ControllerConfig, ControllerEvent, Error, FileTransfer, Host, HostConfig,
    HostEvent, PairingCodeReason, PathMode, STEPS_LEGEND, SunshinePinRequest, SustainPlan,
    TransferEvent, TransferSettings, TransferState, TransportOptions, sunshine_pin_handler,
};

/// vv远程 连接代理：在 Sunshine 与 Moonlight 之间建立点对点加密隧道。
#[derive(Debug, Parser)]
#[command(name = "vv", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// 被控端：与 Sunshine 同机运行，显示设备码和配对码
    Host {
        #[command(flatten)]
        common: CommonArgs,
        /// Sunshine 的基准端口（Sunshine 设置里的 port，默认 47989）
        #[arg(long, default_value_t = vv_proto::ports::DEFAULT_BASE_PORT)]
        base_port: u16,
        /// 收到主控端的 Sunshine PIN 时，把“PIN + 换行”写入这个文件（可以是喂给 `Sunshine -0` 的 FIFO）；
        /// 不填则把 PIN 打印出来，由你在 Sunshine 里输入
        #[arg(long)]
        sunshine_pin_file: Option<PathBuf>,
        /// 测试用：接收主控端的麦克风，把声音写成这个 WAV 文件（48 kHz 单声道 16 位），代替虚拟麦克风设备；
        /// 第二次打开写到“名字-2.wav”，依次类推
        #[arg(long, value_name = "文件")]
        mic_wav: Option<PathBuf>,
    },
    /// 主控端：与 Moonlight 同机运行，按设备码连接被控端
    Connect {
        /// 被控端显示的 9 位设备码（可带空格，如 "123 456 789"）
        code: String,
        #[command(flatten)]
        common: CommonArgs,
        /// 被控端显示的 6 位配对码（第一次连接这台被控端时需要；不填且在终端里运行时会提示输入）
        #[arg(long)]
        pairing_code: Option<String>,
        /// 本地监听地址；本机同时运行 Sunshine 时用 127.0.0.2（Windows）
        #[arg(long, default_value = "127.0.0.1")]
        listen: IpAddr,
        /// 本地监听的基准端口（默认与被控端相同；Moonlight 正常使用时必须相同，仅测试时修改）
        #[arg(long)]
        base_port: Option<u16>,
        /// 连上后把这个 4 位 PIN 交给被控端的 Sunshine（配合 `moonlight pair <地址> --pin <PIN>`）
        #[arg(long)]
        sunshine_pin: Option<String>,
        /// 与 --sunshine-pin 一起使用的 Moonlight 客户端名称
        #[arg(long, default_value = "vv远程")]
        client_name: String,
        /// 连上后测一次“被控端 → 主控端”方向能跑多少（约 1～2 秒），打印结果
        #[arg(long)]
        probe: bool,
        /// 测速最高测到多少（Mbps）
        #[arg(long, default_value_t = 26.0)]
        probe_max_mbps: f64,
    },
    /// 判断本机网络是否利于直连：NAT 类型（经会合服务器的两个反射端点）和有没有全球 IPv6
    Netcheck {
        /// 会合服务器地址，例如 http://1.2.3.4:7843（不需要访问密钥）
        #[arg(long)]
        server: String,
    },
    /// 列出本机信任的主控端（被控端用）和记住的被控端（主控端用）
    Devices {
        #[command(flatten)]
        dir: DataDirArg,
    },
    /// 被控端：移除对一台主控端的信任（正在运行的 vv host 会在约 2 秒内断开它）
    Revoke {
        /// 主控端身份（可以只写开头几位，见 vv devices）
        peer_id: String,
        #[command(flatten)]
        dir: DataDirArg,
    },
    /// 主控端：忘记某个设备码对应的被控端（对方重装后需要先忘记，再用新的配对码重新配对）
    Forget {
        /// 设备码
        code: String,
        #[command(flatten)]
        dir: DataDirArg,
    },
}

#[derive(Debug, Args)]
struct DataDirArg {
    /// 数据目录（密钥、设备码、信任列表等），默认 ~/.vv（Windows 为 %USERPROFILE%\.vv）
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

impl DataDirArg {
    fn path(&self) -> PathBuf {
        self.data_dir.clone().unwrap_or_else(vv_agent::default_dir)
    }
}

#[derive(Debug, Args)]
struct CommonArgs {
    /// 会合服务器地址，例如 http://1.2.3.4:7843
    #[arg(long)]
    server: String,
    /// 会合服务器的访问密钥（也可用环境变量 VV_ACCESS_KEY）
    #[arg(long, env = "VV_ACCESS_KEY", hide_env_values = true)]
    access_key: Option<String>,
    /// 本机名称（配对时告诉对方），默认为计算机名
    #[arg(long)]
    name: Option<String>,
    #[command(flatten)]
    dir: DataDirArg,
    /// 路径策略：auto（打洞成功走直连，否则走中转）、direct（只直连）、relay（只走中转，测试用，两端都要设）
    #[arg(long, value_enum, default_value_t = PathMode::Auto)]
    path: PathMode,
    /// 自建 iroh 中继地址（走 TCP，不推荐；不填则不用）
    #[arg(long)]
    iroh_relay_url: Option<String>,
    /// 拥塞控制算法
    #[arg(long, value_enum, default_value_t = CcMode::Fixed)]
    cc: CcMode,
    /// QUIC 数据报发送缓冲区（字节），满了就丢新包；建议约为 码率/帧率 的 1.5 倍
    #[arg(long, default_value_t = 256 * 1024)]
    dgram_buf: usize,
    /// 关闭路径 MTU 探测（调试分片用）
    #[arg(long)]
    no_pmtud: bool,
    /// 统计行打印间隔（秒），0 表示不打印
    #[arg(long, default_value_t = 5)]
    stats_secs: u64,
    /// 收到的文件放在哪里（默认系统“下载”文件夹下的 vv远程）
    #[arg(long)]
    recv_dir: Option<PathBuf>,
    /// 不接收对方发来的文件
    #[arg(long)]
    no_receive: bool,
    /// 经服务器中转时传文件的速度上限（Mbps），0 为不限
    #[arg(long, default_value_t = vv_agent::transfer::DEFAULT_RELAY_LIMIT_MBPS)]
    relay_file_mbps: u32,
}

impl CommonArgs {
    fn transport(&self) -> TransportOptions {
        TransportOptions {
            cc: self.cc,
            dgram_send_buf: self.dgram_buf,
            pmtud: !self.no_pmtud,
            ..Default::default()
        }
    }

    fn device_name(&self) -> String {
        self.name.clone().unwrap_or_else(system_name)
    }

    fn stats_interval(&self) -> Option<Duration> {
        (self.stats_secs > 0).then(|| Duration::from_secs(self.stats_secs))
    }

    /// 文件互传（必须在 tokio 运行时里调用）。
    fn file_transfer(&self) -> FileTransfer {
        let mut s = TransferSettings {
            allow_receive: !self.no_receive,
            relay_limit: vv_agent::transfer::mbps_to_bytes(self.relay_file_mbps),
            ..Default::default()
        };
        if let Some(d) = &self.recv_dir {
            s.receive_dir = d.clone();
        }
        let ft = FileTransfer::new(s);
        ft.set_listener(print_transfer_event);
        tokio::spawn(print_transfer_progress(ft.clone()));
        ft
    }
}

/// 打印文件互传的事件。
fn print_transfer_event(e: TransferEvent) {
    match e {
        TransferEvent::Updated => {}
        TransferEvent::ReceiveStarted {
            id,
            peer_name,
            name,
            size,
        } => println!(
            "[文件] #{id} 开始接收「{peer_name}」发来的「{name}」（{}）",
            vv_agent::transfer::human_bytes(size)
        ),
        TransferEvent::Received {
            id,
            peer_name,
            path,
        } => println!(
            "[文件] #{id} 已收好「{peer_name}」发来的文件，校验一致，保存在 {}",
            path.display()
        ),
        TransferEvent::Sent {
            id,
            peer_name,
            name,
        } => println!("[文件] #{id} 「{name}」已发给「{peer_name}」，对方校验一致"),
        TransferEvent::Failed {
            id, name, reason, ..
        } => println!("[文件] #{id} 「{name}」没传成：{reason}"),
    }
}

/// 有文件在传时每 2 秒打印一次进度。
async fn print_transfer_progress(ft: FileTransfer) {
    let mut iv = tokio::time::interval(Duration::from_secs(2));
    loop {
        iv.tick().await;
        for t in ft.list() {
            if matches!(t.state, TransferState::Running | TransferState::Checking) {
                println!("[文件] {}", transfer_line(&t));
            }
        }
    }
}

/// 一行传输情况。
fn transfer_line(t: &vv_agent::TransferInfo) -> String {
    use vv_agent::transfer::human_bytes;
    let dir = match t.direction {
        vv_agent::Direction::Send => "发给",
        vv_agent::Direction::Receive => "收自",
    };
    let state = match &t.state {
        TransferState::Queued => "排队中".to_string(),
        TransferState::Waiting(w) => w.clone(),
        TransferState::Checking => "正在核对已传的部分".to_string(),
        TransferState::Running => format!(
            "{:.1}%，{:.1} MB/s{}",
            if t.size == 0 {
                100.0
            } else {
                t.done as f64 * 100.0 / t.size as f64
            },
            t.speed / 1e6,
            t.eta
                .map_or(String::new(), |e| format!("，还要约 {} 秒", e.as_secs()))
        ),
        TransferState::Done => "完成".to_string(),
        TransferState::Failed(w) => format!("失败：{w}"),
        TransferState::Cancelled { by_peer: true } => "对方取消了".to_string(),
        TransferState::Cancelled { by_peer: false } => "已取消".to_string(),
    };
    format!(
        "#{} {dir}「{}」「{}」 {} / {}，{state}{}",
        t.id,
        t.peer_name,
        t.name,
        human_bytes(t.done),
        human_bytes(t.size),
        if t.relayed {
            "（经服务器中转）"
        } else {
            ""
        }
    )
}

/// 文件互传的交互命令（`send`、`files`、`cancel`、`retry`）。`peer` 是发送的对象；返回是否认识这条命令。
fn transfer_command(ft: &FileTransfer, peer: Option<&str>, line: &str) -> bool {
    let line = line.trim();
    let (cmd, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    match cmd {
        "send" => {
            if rest.is_empty() {
                println!("用法：send <文件路径>（路径里有空格也没关系，整行都算路径）");
                return true;
            }
            let path = PathBuf::from(rest.trim_matches(['"', '\'']));
            let Some(peer) = peer else {
                println!("[文件] 现在没有连着能互传文件的对方");
                return true;
            };
            match ft.send_file(peer, &path) {
                Ok(id) => println!("[文件] #{id} 已加入发送队列：{}", path.display()),
                Err(e) => println!("[文件] {e}"),
            }
        }
        "files" => {
            let l = ft.list();
            if l.is_empty() {
                println!("[文件] 还没有传过文件");
            }
            for t in &l {
                println!("[文件] {}", transfer_line(t));
            }
        }
        "cancel" | "retry" => match rest.trim_start_matches('#').parse::<u64>() {
            Ok(id) if cmd == "cancel" => ft.cancel(id),
            Ok(id) => ft.retry(id),
            Err(_) => println!("用法：{cmd} <编号>（编号见 files）"),
        },
        _ => return false,
    }
    true
}

/// 文件互传的交互命令说明。
const TRANSFER_HELP: &str =
    "send <文件路径>（发文件给对方）、files（列出传输）、cancel <编号>、retry <编号>";

/// 计算机名：优先环境变量，其次 `hostname` 命令。
fn system_name() -> String {
    let n = vv_agent::default_device_name();
    if n != "未命名设备" {
        return n;
    }
    std::process::Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(n)
}

fn short(id: &str) -> &str {
    id.get(..10).unwrap_or(id)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();
    let cli = Cli::parse();
    let code = match run(cli).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("错误：{e}");
            1
        }
    };
    // 直接退出：tokio 读标准输入用的是无法取消的阻塞读，等运行时自然结束会卡到用户按回车。
    std::process::exit(code);
}

/// 后台逐行读取标准输入（用于交互命令）。标准输入关闭后不再产生。
fn stdin_lines() -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel(8);
    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if tx.send(l).await.is_err() {
                break;
            }
        }
    });
    rx
}

async fn run(cli: Cli) -> Result<(), Error> {
    match cli.cmd {
        Cmd::Host {
            common,
            base_port,
            sunshine_pin_file,
            mic_wav,
        } => run_host(common, base_port, sunshine_pin_file, mic_wav).await,
        Cmd::Connect {
            code,
            common,
            pairing_code,
            listen,
            base_port,
            sunshine_pin,
            client_name,
            probe,
            probe_max_mbps,
        } => {
            run_connect(
                code,
                common,
                pairing_code,
                listen,
                base_port,
                sunshine_pin,
                client_name,
                probe.then_some(probe_max_mbps),
            )
            .await
        }
        Cmd::Netcheck { server } => {
            let r = vv_agent::check_network(&server).await?;
            println!("NAT 类型：{}", r.nat.label());
            println!("详细：{}", r.details());
            println!("结论：{}", r.summary());
            Ok(())
        }
        Cmd::Devices { dir } => {
            let d = dir.path();
            let t = vv_agent::trusted_devices(&d)?;
            println!(
                "本机（被控端）信任的主控端：{}",
                if t.is_empty() { "无" } else { "" }
            );
            for (i, x) in t.iter().enumerate() {
                println!("  {}. {}  身份 {}", i + 1, x.name, x.peer_id);
            }
            let k = vv_agent::known_hosts(&d)?;
            println!(
                "本机（主控端）记住的被控端：{}",
                if k.is_empty() { "无" } else { "" }
            );
            for x in &k {
                println!(
                    "  设备码 {}  {}  身份 {}",
                    vv_proto::format_code(&x.device_code),
                    x.name,
                    x.peer_id
                );
            }
            Ok(())
        }
        Cmd::Revoke { peer_id, dir } => {
            match vv_agent::revoke_trusted_device(&dir.path(), &peer_id)? {
                Some(d) => println!("已移除对「{}」（{}）的信任", d.name, short(&d.peer_id)),
                None => println!("信任列表里没有以 {peer_id} 开头的设备"),
            }
            Ok(())
        }
        Cmd::Forget { code, dir } => {
            if vv_agent::forget_host(&dir.path(), &code)? {
                println!(
                    "已忘记设备码 {} 对应的被控端，下次连接需要配对码",
                    code.trim()
                );
            } else {
                println!("没有记住设备码 {} 对应的被控端", code.trim());
            }
            Ok(())
        }
    }
}

fn reason_text(r: PairingCodeReason) -> &'static str {
    match r {
        PairingCodeReason::Initial => "",
        PairingCodeReason::Manual => "（已更换）",
        PairingCodeReason::TooManyFailures => "（连续输错次数过多，已自动更换）",
    }
}

async fn run_host(
    common: CommonArgs,
    base_port: u16,
    pin_file: Option<PathBuf>,
    mic_wav: Option<PathBuf>,
) -> Result<(), Error> {
    let cfg = HostConfig {
        server: common.server.clone(),
        server_candidates: Vec::new(),
        access_key: common.access_key.clone(),
        device_name: common.device_name(),
        data_dir: common.dir.path(),
        base_port,
        path_mode: common.path,
        transport: common.transport(),
        iroh_relay_url: common.iroh_relay_url.clone(),
        stats_interval: common.stats_interval(),
        pairing_limits: Default::default(),
        accept_controllers: true,
        clipboard: None,
        transfer: Some(common.file_transfer()),
        mic: mic_wav.clone().map(|p| {
            Arc::new(vv_agent::mic::wav::WavBackend::new(p)) as Arc<dyn vv_agent::MicBackend>
        }),
        // 命令行的被控端不管画面服务，做不了副屏。
        extend_display: false,
        legacy_peer: false,
    };
    if let Some(p) = &mic_wav {
        println!(
            "[麦克风] 测试用：主控端的麦克风声音写到 {}（不放进任何声音设备）",
            p.display()
        );
    }
    println!(
        "vv host：本机名称「{}」，Sunshine 基准端口 {base_port}，路径策略 {}，拥塞控制 {}，数据目录 {}",
        cfg.device_name,
        cfg.path_mode.name(),
        cfg.transport.cc.name(),
        cfg.data_dir.display()
    );
    let ft = cfg.transfer.clone().expect("上面刚设置");
    println!(
        "收到的文件放在：{}{}",
        ft.settings().receive_dir.display(),
        if ft.settings().allow_receive {
            ""
        } else {
            "（不接收文件）"
        }
    );
    let (host, mut events) = Host::start(cfg).await?;
    println!("本机身份：{}", host.peer_id());
    host.set_sunshine_pin_handler(sunshine_pin_handler(move |req: SunshinePinRequest| {
        let pin_file = pin_file.clone();
        async move {
            match pin_file {
                Some(path) => write_pin_file(path, req.pin).await,
                None => {
                    println!();
                    println!(
                        "[Sunshine] 主控端「{}」请求为 Moonlight 客户端「{}」配对，PIN：{}",
                        req.peer_name, req.client_name, req.pin
                    );
                    println!(
                        "           请在本机 Sunshine 的网页管理界面（PIN 页面）或 Sunshine 控制台输入这个 PIN。"
                    );
                    Ok(())
                }
            }
        }
    }));
    println!(
        "交互命令：list（列出信任的设备）、revoke <序号或身份前缀>、code（更换配对码）、resume（恢复配对）、{TRANSFER_HELP}、help、quit"
    );
    let mut lines = stdin_lines();
    let mut stdin_open = true;
    loop {
        tokio::select! {
            ev = events.recv() => {
                let Some(ev) = ev else { break };
                print_host_event(ev);
            }
            line = lines.recv(), if stdin_open => {
                let Some(line) = line else { stdin_open = false; continue };
                // 文件发给连着的主控端（连着几台时发给名字排在最前的那台）。
                let peer = ft.peers().into_iter().next().map(|p| p.peer_id);
                if transfer_command(&ft, peer.as_deref(), &line) {
                    continue;
                }
                if host_command(&host, line.trim()) {
                    break;
                }
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    println!("正在退出…");
    host.shutdown().await;
    Ok(())
}

async fn write_pin_file(path: PathBuf, pin: String) -> Result<(), String> {
    let p = path.clone();
    let job = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write;
        // 对 FIFO 来说，打开会一直等到有人在读。
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&p)?;
        writeln!(f, "{pin}")?;
        f.flush()
    });
    match tokio::time::timeout(Duration::from_secs(10), job).await {
        Ok(Ok(Ok(()))) => {
            println!("[Sunshine] 已把 PIN 写入 {}", path.display());
            Ok(())
        }
        Ok(Ok(Err(e))) => Err(format!("写入 PIN 文件 {} 失败：{e}", path.display())),
        Ok(Err(e)) => Err(format!("写入 PIN 文件失败：{e}")),
        Err(_) => Err(format!(
            "10 秒内无法写入 {}（如果是 FIFO，可能没有程序在读取它）",
            path.display()
        )),
    }
}

/// 处理一条交互命令；返回 `true` 表示退出。
fn host_command(host: &Host, line: &str) -> bool {
    let mut it = line.split_whitespace();
    match it.next() {
        None => {}
        Some("quit" | "exit" | "q") => return true,
        Some("list" | "ls") => match host.trusted_devices() {
            Ok(l) if l.is_empty() => println!("信任列表为空"),
            Ok(l) => {
                for (i, d) in l.iter().enumerate() {
                    println!("  {}. {}  身份 {}", i + 1, d.name, d.peer_id);
                }
            }
            Err(e) => println!("[错误] {e}"),
        },
        Some("revoke") => {
            let Some(arg) = it.next() else {
                println!("用法：revoke <序号或身份前缀>");
                return false;
            };
            let list = host.trusted_devices().unwrap_or_default();
            let target = match arg.parse::<usize>() {
                Ok(n) if n >= 1 && n <= list.len() => Some(list[n - 1].peer_id.clone()),
                _ => {
                    let m: Vec<_> = list.iter().filter(|d| d.peer_id.starts_with(arg)).collect();
                    match m.as_slice() {
                        [one] => Some(one.peer_id.clone()),
                        [] => {
                            println!("没有匹配 {arg} 的设备");
                            None
                        }
                        _ => {
                            println!("{arg} 匹配到多台设备，请写得更长一些");
                            None
                        }
                    }
                }
            };
            if let Some(t) = target
                && let Err(e) = host.revoke(&t)
            {
                println!("[错误] {e}");
            }
        }
        Some("code") => {
            host.regenerate_pairing_code();
        }
        Some("resume") => {
            if host.pairing_paused_until().is_none() {
                println!("现在没有暂停配对");
            }
            host.resume_pairing();
        }
        Some(_) => {
            println!(
                "交互命令：list、revoke <序号或身份前缀>、code、resume、{TRANSFER_HELP}、help、quit"
            );
        }
    }
    false
}

fn print_host_event(ev: HostEvent) {
    match ev {
        HostEvent::Registered { device_code } => {
            println!();
            println!("==============================");
            println!("  设备码：{}", vv_proto::format_code(&device_code));
            println!("==============================");
            println!("在主控端运行：vv connect {device_code} --server <服务器地址>");
        }
        HostEvent::PairingCodeChanged {
            pairing_code,
            reason,
        } => {
            println!(
                "  配对码：{} {}{}",
                &pairing_code[..3],
                &pairing_code[3..],
                reason_text(reason)
            );
            println!("  （第一次连接本机时，对方需要输入这个配对码；配对码不会发给服务器）");
            println!();
        }
        HostEvent::Paired { peer_id, name } => {
            println!(
                "[配对] 主控端「{name}」（{}）配对成功，已加入信任列表",
                short(&peer_id)
            );
        }
        HostEvent::PairingFailed {
            peer_id,
            consecutive_failures,
        } => println!(
            "[配对] 来自 {} 的配对失败（配对码错误），连续失败 {consecutive_failures} 次",
            short(&peer_id)
        ),
        HostEvent::PairingPaused { until } => {
            let mins = until
                .duration_since(std::time::SystemTime::now())
                .map_or(0, |d| d.as_secs().div_ceil(60));
            println!(
                "[配对] 短时间内配对失败次数过多，已更换配对码，并暂停接受新设备配对约 {mins} 分钟（已信任的设备不受影响；输入 resume 可立即恢复）"
            );
        }
        HostEvent::PairingResumed { reason } => println!(
            "[配对] 已恢复接受新设备配对{}",
            match reason {
                vv_agent::PairingResumeReason::Expired => "（暂停时间已到）",
                vv_agent::PairingResumeReason::Manual => "",
            }
        ),
        HostEvent::PairingRefusedWhilePaused { peer_id } => {
            println!("[配对] 暂停期间拒绝了来自 {} 的配对请求", short(&peer_id))
        }
        HostEvent::ControllerConnected {
            peer_id,
            name,
            path,
        } => println!(
            "[隧道] 主控端「{name}」（{}）已连上，路径：{}",
            short(&peer_id),
            path.map_or("未知".to_string(), |p| p.to_string())
        ),
        HostEvent::ControllerDisconnected {
            peer_id,
            name,
            reason,
        } => println!(
            "[隧道] 主控端「{name}」（{}）已断开：{reason}",
            short(&peer_id)
        ),
        HostEvent::PathChanged { peer_id, path } => {
            println!("[路径] {} 当前使用：{path}", short(&peer_id))
        }
        HostEvent::Revoked { peer_id, name } => {
            println!(
                "[信任] 已移除「{name}」（{}），它的连接已断开",
                short(&peer_id)
            )
        }
        HostEvent::SunshinePinRequested {
            name, client_name, ..
        } => {
            println!("[Sunshine] 主控端「{name}」发来 Moonlight 客户端「{client_name}」的配对 PIN")
        }
        HostEvent::Stats(s) => println!("{}", s.line),
        HostEvent::ServerContact { error: Some(e), .. } => {
            println!(
                "[服务器] 与会合服务器失去联系，新的主控端暂时连不进来（已连上的不受影响）：{e}"
            )
        }
        HostEvent::ServerContact { .. } => println!("[服务器] 又联系上会合服务器了"),
        HostEvent::Warning(w) => println!("[警告] {w}"),
        HostEvent::MicStarted { name, device, .. } => {
            println!("[麦克风] 「{name}」打开了麦克风，声音放进「{device}」")
        }
        HostEvent::MicStopped { name, reason, .. } => {
            println!("[麦克风] 「{name}」的麦克风已停止（{reason}）")
        }
        HostEvent::NetworkReport(r) => {
            println!("[网络] 本机：{}", r.details());
            println!("[网络] {}", r.summary());
        }
        HostEvent::PeerNetwork { name, network, .. } => println!(
            "[网络] 主控端「{name}」：{}，{}",
            network.nat.label(),
            if network.ipv6 {
                "有全球 IPv6"
            } else {
                "没有全球 IPv6"
            }
        ),
        other => println!("{other:?}"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_connect(
    code: String,
    common: CommonArgs,
    mut pairing_code: Option<String>,
    listen: IpAddr,
    base_port: Option<u16>,
    mut sunshine_pin: Option<String>,
    client_name: String,
    mut probe_at_start: Option<f64>,
) -> Result<(), Error> {
    let cfg = ControllerConfig {
        server: common.server.clone(),
        server_candidates: Vec::new(),
        access_key: common.access_key.clone(),
        device_name: common.device_name(),
        data_dir: common.dir.path(),
        listen_ip: listen,
        local_base: base_port,
        path_mode: common.path,
        transport: common.transport(),
        iroh_relay_url: common.iroh_relay_url.clone(),
        stats_interval: common.stats_interval(),
        clipboard: None,
        transfer: Some(common.file_transfer()),
        mic: true,
    };
    let ft = cfg.transfer.clone().expect("上面刚设置");
    println!(
        "vv connect：本机名称「{}」，本地监听 {listen}，路径策略 {}，拥塞控制 {}",
        cfg.device_name,
        cfg.path_mode.name(),
        cfg.transport.cc.name()
    );
    let interactive = std::io::stdin().is_terminal();
    let mut lines = stdin_lines();
    let mut stdin_open = true;
    'session: loop {
        let (ctl, mut events) = Controller::start(cfg.clone(), &code, pairing_code.as_deref());
        let mut pending_retry = false;
        loop {
            tokio::select! {
                ev = events.recv() => {
                    let Some(ev) = ev else { break 'session };
                    match ev {
                        ControllerEvent::Connected(info) => {
                            println!();
                            println!(
                                "[隧道] 已{}连上被控端「{}」，路径：{}",
                                if info.reconnect { "重新" } else { "" },
                                info.host_name,
                                info.path.as_ref().map_or("未知".to_string(), |p| p.to_string())
                            );
                            println!("现在可以在 Moonlight 里添加电脑：{}", info.moonlight_address());
                            if info.local_base != vv_proto::ports::DEFAULT_BASE_PORT {
                                println!("（非默认基准端口 {}，被控端 Sunshine 的基准端口是 {}）", info.local_base, info.host_base);
                            }
                            println!("交互命令：{CONNECT_HELP}");
                            println!();
                            if !info.file_transfer_supported {
                                println!("[文件] 被控端的版本较旧，不能互传文件");
                            }
                            if !info.probe_supported {
                                println!("[测速] 被控端的版本较旧，不支持测速");
                            } else if !info.sustain_supported {
                                println!("[测速] 被控端的版本不支持持续发送测试（sustain），只能测速");
                            } else if !info.pace_supported {
                                println!("[平滑] 被控端的版本不支持平滑发送（pace）和按帧突发的持续发送测试");
                            }
                            if let Some(m) = probe_at_start.take() {
                                print_probe(&ctl, m).await;
                            }
                            if let Some(pin) = sunshine_pin.take() {
                                match ctl.submit_sunshine_pin(&pin, &client_name).await {
                                    Ok(()) => println!("[Sunshine] 被控端已接收 PIN"),
                                    Err(e) => println!("[Sunshine] {e}"),
                                }
                            }
                        }
                        ControllerEvent::Paired { host_name } => {
                            println!("[配对] 与被控端「{host_name}」配对成功，以后连接不再需要配对码");
                        }
                        ControllerEvent::PairingCodeRequired => {
                            if interactive && stdin_open {
                                println!("第一次连接这台电脑，请输入对方屏幕上显示的 6 位配对码：");
                                pending_retry = true;
                            }
                        }
                        ControllerEvent::PairingFailed { .. } => {
                            if interactive && stdin_open {
                                pending_retry = true;
                            }
                        }
                        ControllerEvent::PathChanged(p) => println!("[路径] 当前使用：{p}"),
                        ControllerEvent::Stats(s) => println!("{}", s.line),
                        ControllerEvent::Reconnecting { reason } => {
                            println!("[隧道] {reason}，正在重连…");
                        }
                        ControllerEvent::Warning(w) => println!("[警告] {w}"),
                        ControllerEvent::Mic(v) => println!(
                            "[麦克风] {}；对方：{}",
                            if v.sending { "开着，正在发" } else if v.on { "开着，等对方" } else { "关着" },
                            match &v.host {
                                Some(h) => h.controller_text(),
                                None if v.supported => "还没说".into(),
                                None => "不支持麦克风".into(),
                            }
                        ),
                        ControllerEvent::NetworkReport(r) => {
                            println!("[网络] 本机：{}", r.details());
                            println!("[网络] {}", r.summary());
                        }
                        ControllerEvent::PeerNetwork(_) => {
                            if let Some((o, text)) = ctl.direct_outlook() {
                                println!("[网络] 双方合起来：{}，{text}", o.label());
                            }
                        }
                        ControllerEvent::Disconnected { error } => {
                            if pending_retry {
                                if !matches!(error, Error::PairingCodeRequired) {
                                    println!("{error}");
                                    println!("请重新输入配对码（直接回车退出）：");
                                }
                                // 等用户输入配对码。
                                let line = lines.recv().await;
                                match line.map(|l| l.trim().to_string()) {
                                    Some(l) if !l.is_empty() => {
                                        pairing_code = Some(l);
                                        continue 'session;
                                    }
                                    _ => return Err(error),
                                }
                            }
                            if error == Error::Shutdown {
                                break 'session;
                            }
                            return Err(error);
                        }
                        other => println!("{other:?}"),
                    }
                }
                line = lines.recv(), if stdin_open => {
                    let Some(line) = line else { stdin_open = false; continue };
                    let peer = ctl.connected_info().map(|i| i.host_peer_id);
                    if transfer_command(&ft, peer.as_deref(), &line) {
                        continue;
                    }
                    let mut it = line.split_whitespace();
                    match it.next() {
                        Some("quit" | "exit" | "q") => {
                            println!("正在退出…");
                            ctl.shutdown().await;
                            break 'session;
                        }
                        Some("pin") => {
                            let Some(pin) = it.next() else {
                                println!("用法：pin <4位PIN> [客户端名]");
                                continue;
                            };
                            let name = it.next().unwrap_or(&client_name).to_string();
                            match ctl.submit_sunshine_pin(pin, &name).await {
                                Ok(()) => println!("[Sunshine] 被控端已接收 PIN"),
                                Err(e) => println!("[Sunshine] {e}"),
                            }
                        }
                        Some("probe") => {
                            let m = it.next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(26.0);
                            print_probe(&ctl, m).await;
                        }
                        Some("pace") => match it.next() {
                            Some("off" | "0") => match ctl.set_pace(0) {
                                Ok(()) => println!("[平滑] 已请被控端关闭平滑发送"),
                                Err(e) => println!("[平滑] {e}"),
                            },
                            Some(x) => match x.parse::<f64>() {
                                Ok(m) if m > 0.0 && m <= 1000.0 => {
                                    let kbps = (m * 1000.0).round() as u32;
                                    match ctl.set_pace(kbps) {
                                        Ok(()) => println!("[平滑] 已请被控端按 {m} Mbps 平滑发送画面数据（以及按帧突发的 sustain 测试包）"),
                                        Err(e) => println!("[平滑] {e}"),
                                    }
                                }
                                _ => println!("用法：pace <Mbps|off>，例如 pace 9"),
                            },
                            None => println!(
                                "[平滑] 现在{}；用法：pace <Mbps|off>",
                                match ctl.pace_kbps() {
                                    0 => "没有请被控端平滑发送".to_string(),
                                    k => format!("请被控端按 {:.1} Mbps 平滑发送", k as f64 / 1000.0),
                                }
                            ),
                        },
                        Some("burst") => {
                            // 诊断用：每 <周期> 档（每档 20 毫秒）里第一档按 <峰值> 发，其余几档几乎不发，共 32 档。
                            // 走测速的发送路径（自己控制节奏），不经过平滑发送。
                            let peak = it.next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(40.0);
                            let period = it.next().and_then(|x| x.parse::<usize>().ok()).unwrap_or(5).max(1);
                            let plan = vv_agent::ProbePlan {
                                steps_kbps: (0..32)
                                    .map(|k| if k % period == 0 { (peak * 1000.0) as u32 } else { 500 })
                                    .collect(),
                                step_ms: 20,
                                packet_size: 1043,
                            };
                            match ctl.probe_with_plan(&plan).await {
                                Ok(r) => {
                                    let (mut bs, mut br, mut is, mut ir) = (0u32, 0u32, 0u32, 0u32);
                                    let mut per = Vec::new();
                                    for (k, st) in r.steps.iter().enumerate() {
                                        if k % period == 0 {
                                            bs += st.sent;
                                            br += st.received;
                                            per.push(format!("{}/{}", st.received, st.sent));
                                        } else {
                                            is += st.sent;
                                            ir += st.received;
                                        }
                                    }
                                    println!(
                                        "[突发] 峰值 {peak} Mbps × 20 毫秒，每 {} 毫秒一次：突发档收 {br}/{bs}（丢 {:.1}%），空闲档收 {ir}/{is}；各次突发 收/发：{}",
                                        period * 20,
                                        if bs > 0 { 100.0 * (bs.saturating_sub(br)) as f64 / bs as f64 } else { 0.0 },
                                        per.join(" ")
                                    );
                                }
                                Err(e) => println!("[突发] {e}"),
                            }
                        }
                        Some("mic") => match it.next() {
                            Some(x @ ("on" | "off")) => match ctl.set_mic(x == "on") {
                                Ok(()) => {}
                                Err(e) => println!("[麦克风] {e}"),
                            },
                            _ => println!("用法：mic on|off（本机没有麦克风时可以用 tone 发测试音）"),
                        },
                        Some("tone") => {
                            // 测试用：打开麦克风，发一段正弦波代替真麦克风，发完关掉并打印统计。
                            let secs = it.next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(10.0).clamp(0.1, 600.0);
                            let hz = it.next().and_then(|x| x.parse::<f64>().ok()).unwrap_or(440.0);
                            if let Err(e) = ctl.set_mic(true) {
                                println!("[麦克风] {e}");
                                continue;
                            }
                            // 等对方打开设备、说“可以用”（最多 5 秒）。
                            let t0 = std::time::Instant::now();
                            while !ctl.mic_view().sending && t0.elapsed() < Duration::from_secs(5) {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                            if !ctl.mic_view().sending {
                                println!("[麦克风] 对方没有打开麦克风：{:?}", ctl.mic_view());
                                let _ = ctl.set_mic(false);
                                continue;
                            }
                            println!("[麦克风] 开始发 {secs} 秒 {hz} Hz 的测试音");
                            let n = vv_agent::mic::tone::play_tone(&ctl.mic_input(), hz, 0.3, secs).await;
                            let _ = ctl.set_mic(false);
                            println!("[麦克风] 交进去 {n} 帧；{}", ctl.mic_stats().text());
                        }
                        Some("sustain") => {
                            let mbps = it.next().and_then(|x| x.parse::<f64>().ok());
                            let secs = it.next().and_then(|x| x.parse::<u32>().ok());
                            let frames = match it.next() {
                                None => Some(0),
                                Some("frames") => match it.next() {
                                    None => Some(60),
                                    Some(f) => f.parse::<u32>().ok().filter(|f| *f > 0),
                                },
                                Some(_) => None,
                            };
                            match (mbps, secs, frames) {
                                (Some(m), Some(s), Some(f)) => run_sustain(&ctl, m, s, f).await,
                                _ => println!("用法：sustain <Mbps> <秒> [frames [帧率=60]]，例如 sustain 8 20、sustain 6 10 frames（最长 60 秒；按 Ctrl+C 中途停止）"),
                            }
                        }
                        Some(_) => println!("交互命令：{CONNECT_HELP}"),
                        None => {}
                    }
                }
                _ = tokio::signal::ctrl_c() => {
                    println!("正在退出…");
                    ctl.shutdown().await;
                    break 'session;
                }
            }
        }
    }
    Ok(())
}

/// `vv connect` 连上之后的交互命令。
const CONNECT_HELP: &str = "pin <4位PIN> [客户端名]（把 Moonlight 配对 PIN 交给对方的 Sunshine）、\
probe [最高 Mbps]（测速）、\
sustain <Mbps> <秒> [frames [帧率=60]]（持续发送测试；加 frames 时按帧成批发，模拟 Sunshine，并经过被控端的平滑发送）、\
pace <Mbps|off>（请被控端按这个速率平滑发送画面数据）、\
burst <峰值Mbps> <周期档数>（诊断：每 周期×20 毫秒 按峰值速率突发 20 毫秒，看突发丢多少）、\
mic on|off（麦克风）、tone [秒=10] [Hz=440]（测试：发一段正弦波代替麦克风）、\
send <文件路径>（发文件给对方）、files（列出传输）、cancel <编号>、retry <编号>、quit";

/// 测速前最多等多久让路径稳定下来（直连打通）。
const SETTLE_MAX: Duration = Duration::from_millis(1500);

/// 测速并打印结果。
async fn print_probe(ctl: &Controller, max_mbps: f64) {
    let ceiling = (max_mbps.clamp(0.1, 1000.0) * 1000.0) as u32;
    let (path, waited) = ctl.wait_path_settled(SETTLE_MAX).await;
    println!(
        "[测速] 正在测“被控端 → 主控端”方向，最高 {max_mbps} Mbps，路径：{}{}……",
        path.as_ref().map_or("未知".to_string(), |p| p.to_string()),
        if waited >= Duration::from_millis(50) {
            format!("（等路径稳定 {:.1} 秒）", waited.as_secs_f64())
        } else {
            String::new()
        }
    );
    match ctl.probe_link(ceiling).await {
        Ok(r) => {
            println!("[测速] {}", r.summary());
            println!("[测速] 各档（{STEPS_LEGEND}）：{}", r.steps_text());
            let n = r.notes_text();
            if !n.is_empty() {
                println!("[测速] 依据：{n}");
            }
        }
        Err(e) => println!("[测速] {e}"),
    }
}

/// 持续发送测试：每秒打印一行，最后打印汇总。Ctrl+C 中途停止（会请被控端停下）。`fps` 不为 0 时按帧突发。
async fn run_sustain(ctl: &Controller, mbps: f64, secs: u32, fps: u32) {
    let mut plan = SustainPlan::new(mbps, secs);
    if fps > 0 {
        plan = plan.frames(fps);
    }
    if let Err(e) = plan.validate() {
        println!("[持续] {e}");
        return;
    }
    let path = ctl.current_path();
    println!(
        "[持续] 请被控端以 {mbps} Mbps 持续发送 {secs} 秒（{}，共约 {:.1} MB），路径：{}；按 Ctrl+C 中途停止",
        plan.mode_text(),
        plan.planned_bytes() as f64 / 1e6,
        path.as_ref().map_or("未知".to_string(), |p| p.to_string())
    );
    if fps > 0 {
        println!(
            "[持续] 被控端平滑发送：{}",
            match ctl.pace_kbps() {
                0 => "关（每帧的包一次性发出）".to_string(),
                k => format!("开，{:.1} Mbps", k as f64 / 1000.0),
            }
        );
    }
    let test = ctl.sustain_test(plan, |s| println!("[持续] {}", s.line()));
    tokio::select! {
        r = test => match r {
            Ok(rep) => {
                for l in rep.summary().lines() {
                    println!("[持续] {l}");
                }
                if let Some(p) = ctl.current_path().filter(|p| path.as_ref().is_some_and(|a| a.kind != p.kind || a.remote != p.remote)) {
                    println!("[持续] 注意：测试期间路径变成了 {p}");
                }
            }
            Err(e) => println!("[持续] {e}"),
        },
        _ = tokio::signal::ctrl_c() => println!("[持续] 已停止（已请被控端停止发送）"),
    }
}
