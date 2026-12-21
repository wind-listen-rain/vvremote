//! `vvremote`：vv远程 桌面程序。
//!
//! - 不带参数：图形界面；
//! - `--headless host` / `--headless connect <设备码>`：无界面模式（验收测试、调试）；
//!   `--headless server` 只把本机当服务器，`--headless join <连接码>` 用连接码配置服务器；
//!   `--headless check-update` 检查有没有新版本；
//! - `--screenshot <目录>`：用示例数据截取主窗口的几种状态；
//! - `--export-logs`：把日志打成一个压缩包，打印它的路径后退出。

// Windows 上是“窗口程序”，双击不出现黑色控制台窗口。
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use vv_desktop::core::{Core, CoreConfig};
use vv_desktop::headless::{self, Overrides, StreamOverrides};
use vv_desktop::platform;
use vv_desktop::ui::{self, VvApp, theme};

/// vv远程：远程控制别的电脑，或允许别人控制本机。
#[derive(Debug, Parser)]
#[command(name = "vvremote", version)]
struct Cli {
    /// 不显示窗口，在命令行里运行（需要再写 host 或 connect）
    #[arg(long)]
    headless: bool,
    /// 用示例数据截取主窗口的几种状态，保存为 PNG 后退出
    #[arg(long, value_name = "目录")]
    screenshot: Option<PathBuf>,
    /// 把排查问题需要的日志打成一个压缩包（放在 <数据目录>/exports），打印它的路径后退出
    #[arg(long)]
    export_logs: bool,
    /// 数据目录（设置、密钥、信任列表、日志），默认 ~/.vv（Windows 为 %USERPROFILE%\.vv）；也可用环境变量 VV_DATA_DIR
    #[arg(long, value_name = "目录")]
    data_dir: Option<PathBuf>,
    /// 启动时最小化窗口
    #[arg(long)]
    minimized: bool,
    /// 开机自启动时由系统传入
    #[arg(long, hide = true)]
    autostart: bool,
    /// 以管理员身份重新启动时由旧实例传入：等旧实例退出、放开单实例锁（最多等 60 秒）
    #[arg(long, hide = true)]
    elevated_relaunch: bool,
    /// 后台服务方式：“允许控制本机”由后台被控进程（host-service）负责，本程序经这个本机通道看它、操作它
    /// （Unix 上是套接字文件的路径，Windows 上是命名管道名）
    #[arg(long, value_name = "地址", global = true)]
    host_ipc: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// 允许控制本机：启动 Sunshine 和连接服务，打印设备码和配对码，直到 Ctrl+C
    Host {
        #[command(flatten)]
        common: CommonArgs,
        /// 同时把本机当服务器（内置服务器，只在这次运行中生效），本机也用它；打印别的设备用的连接码
        #[arg(long)]
        builtin_server: bool,
        /// 测试用：把对方的麦克风声音写成这个 WAV 文件（48 kHz 单声道 16 位），代替虚拟麦克风设备；
        /// 对方第二次打开写到“名字-2.wav”，依次类推
        #[arg(long, value_name = "文件")]
        mic_wav: Option<PathBuf>,
        /// 测试用：副屏不建虚拟屏，改用测试后端。ok：把本机现有的主屏当作“副屏”（不改动任何显示器，
        /// 用来走通“写配置、重启画面服务、恢复”的流程）；missing：假装没装驱动；fail：假装建屏失败
        #[arg(long, value_name = "ok|missing|fail", hide = true)]
        test_extend: Option<String>,
    },
    /// 只把本机当服务器（内置服务器，只在这次运行中生效，不改设置），打印连接码，直到 Ctrl+C
    Server,
    /// 用连接码配置服务器地址和访问密钥，保存到设置文件后退出（和界面上的“我有连接码”一样）
    Join {
        /// 连接码（以 VV1 开头）
        code: String,
    },
    /// 控制远程电脑：连接、（第一次）配对、启动 Moonlight 串流
    Connect {
        /// 对方的 9 位设备码（可带空格）
        device_code: String,
        /// 对方屏幕上的 6 位配对码（第一次连接时需要）
        #[arg(long)]
        pairing_code: Option<String>,
        #[command(flatten)]
        common: CommonArgs,
        /// 分辨率：720p、1080p、1440p、4k
        #[arg(long)]
        resolution: Option<String>,
        /// 帧率
        #[arg(long)]
        fps: Option<u32>,
        /// 码率：auto（自动：连接时先测线路，按测得的速度选，线路窄时降低分辨率和帧率）或固定的 Mbps 数
        #[arg(long, value_name = "auto|Mbps")]
        bitrate: Option<String>,
        /// 自动码率时的最高码率（Mbps）
        #[arg(long, value_name = "Mbps")]
        max_bitrate: Option<u32>,
        /// 线路变差时不自动降低画质（只在界面上提示；默认按设置，设置默认是自动降低）
        #[arg(long)]
        no_auto_lower: bool,
        /// 测试用：不请对方平滑发送画面数据（对照用，看不平滑时丢帧多少）
        #[arg(long)]
        no_pace: bool,
        /// 显示方式：windowed、fullscreen、borderless
        #[arg(long)]
        display_mode: Option<String>,
        /// 串流这么多秒后自动断开（不写则一直到 Moonlight 窗口关闭或 Ctrl+C）
        #[arg(long)]
        stream_seconds: Option<u64>,
        /// 测试用：只连到隧道建立为止（不启动 Moonlight、不打开画面），然后断开
        #[arg(long)]
        tunnel_only: bool,
        /// 测试用（要和 --tunnel-only 一起用）：隧道建好后打开麦克风，发这么多秒的 440 Hz 测试音代替真麦克风，
        /// 发完关掉麦克风再断开
        #[arg(long, value_name = "秒", requires = "tunnel_only")]
        mic_tone: Option<f64>,
        /// 当作对方的副屏：请对方建一块虚拟屏（扩展屏），远程画面显示那块屏（对方要是新版本；
        /// Windows 电脑要先装 Virtual Display Driver）
        #[arg(long)]
        extend: bool,
        /// 测试用（要和 --tunnel-only、--extend 一起用）：对方的副屏准备好之后保持这么多秒再结束
        #[arg(
            long,
            value_name = "秒",
            requires = "tunnel_only",
            requires = "extend",
            hide = true
        )]
        extend_hold: Option<u64>,
    },
    /// 手动测试（只有 macOS）：真的建一块虚拟屏、保持几秒再删掉，打印前后的显示器列表。
    /// **会改变这台电脑的显示器**（没接显示器的 Mac 上会替掉原来的屏，远程桌面连接可能断开），
    /// 必须同时写 --confirm-create-virtual-display 才会运行
    #[command(hide = true)]
    VirtualDisplayTest {
        /// 确认要建虚拟屏
        #[arg(long)]
        confirm_create_virtual_display: bool,
        /// 保持多少秒
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        #[arg(long, default_value_t = 1920)]
        width: u32,
        #[arg(long, default_value_t = 1080)]
        height: u32,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// 建屏后让虚拟屏临时当主屏这么多秒再换回去（模拟副屏时画面服务启动前后的那两步），前后各打印一次显示器列表。
        /// 这台 Mac 只有虚拟屏一块屏时跳过
        #[arg(long)]
        as_main_seconds: Option<u64>,
    },
    /// 内部用（只有 macOS）：让编号为 --id 的显示器当主屏（所有屏一起平移，相对位置不变），把换之前和之后的布局
    /// 打印成一行 JSON。副屏时由 vv远程 自己以子进程方式调用（同一进程里换主屏会让它之后看不到显示器的增减）。
    /// 不碰数据目录、不写日志文件、不拿单实例锁
    #[command(hide = true)]
    DisplaySetMain {
        /// 显示器编号
        #[arg(long)]
        id: u32,
    },
    /// 后台被控进程：只负责“允许控制本机”和“把这台电脑当服务器”，在本机通道上给界面提供服务，直到收到
    /// 退出信号或通道上的 shutdown 命令。按数据目录里的设置恢复上次的状态
    #[command(hide = true)]
    HostService {
        /// 通道地址（默认 Unix 上是 <数据目录>/host.sock，Windows 上是 \\.\pipe\vvremote-host）
        #[arg(long, value_name = "地址")]
        ipc: Option<String>,
    },
    /// 内部用（只有 Windows）：系统服务本体，由 Windows 的服务管理器启动（完整安装时登记的命令就是它）。
    /// 在当前控制台会话里以 SYSTEM 身份拉起 host-service，看着它，会话变了就换到新会话里
    #[command(hide = true)]
    Service,
    /// 完整安装用（只有 Windows，要管理员权限，由安装程序调用）：准备数据目录和权限、写注册表、建立并启动系统服务
    #[command(hide = true)]
    ServiceInstall {
        /// 安装它的那个账号的 SID（只有这个账号能经本机通道操作“允许控制本机”），例如 S-1-5-21-…
        #[arg(long, value_name = "SID")]
        owner_sid: String,
    },
    /// 完整安装用（只有 Windows，要管理员权限）：停止并删除系统服务、删掉注册表项
    #[command(hide = true)]
    ServiceUninstall {
        /// 同时删除 %ProgramData%\vvremote（设备身份、设置、收到的文件、日志）；默认保留
        #[arg(long)]
        purge: bool,
    },
    /// 只有 Windows：打印系统服务是否安装、是否在运行、注册表里的登记、当前账号是不是管理它的账号（不需要管理员权限）
    #[command(hide = true)]
    ServiceStatus,
    /// 只有 Windows，要管理员权限：停止系统服务并等它停稳（覆盖安装前用；不删除）
    #[command(hide = true)]
    ServiceStop,
    /// 只有 Windows，要管理员权限：启动系统服务并等它运行起来
    #[command(hide = true)]
    ServiceStart,
    /// 连上后台被控进程的通道做一件事（排错、测试用）：status、enable、disable、regenerate、shutdown
    HostCtl {
        /// 要做的事
        #[arg(value_enum)]
        action: headless::CtlAction,
        /// 通道地址（默认同 host-service）
        #[arg(long, value_name = "地址")]
        ipc: Option<String>,
        /// status 时也打印配对码（默认不打印）
        #[arg(long)]
        show_pairing_code: bool,
    },
    /// 检查有没有新版本：打印当前版本、查到的版本和用的是哪个地址（不改任何设置，不下载任何东西）
    CheckUpdate,
    /// 列出本机的声音设备，以及认出来的虚拟麦克风设备（排查麦克风问题用；不打开任何设备，不出声音）
    AudioDevices,
    /// 自检：在本机同时扮演两端，自己连接自己并串流，生成一份报告
    Selftest {
        /// 第一次串流多少秒
        #[arg(long, default_value_t = 15)]
        stream_seconds: u64,
        /// 报告文件（默认 <数据目录>/selftest/report-<时间>.txt）
        #[arg(long, value_name = "文件")]
        report: Option<PathBuf>,
        /// 会合服务器程序（默认 Windows 上为 <程序目录>\tools\vv-server.exe，其它系统为程序旁边的 vv-server）
        #[arg(long, value_name = "文件")]
        server_bin: Option<PathBuf>,
        /// 结束后保留这次自检的数据目录（失败时总会保留）
        #[arg(long)]
        keep_data: bool,
    },
}

#[derive(Debug, Args)]
struct CommonArgs {
    /// 服务器地址（只在这次运行中生效），例如 http://1.2.3.4:7843
    #[arg(long)]
    server: Option<String>,
    /// 服务器访问密钥（只在这次运行中生效；也可用环境变量 VV_ACCESS_KEY）
    #[arg(long, env = "VV_ACCESS_KEY", hide_env_values = true)]
    access_key: Option<String>,
    /// 连接码（只在这次运行中生效）：代替 --server 和 --access-key；也可用环境变量 VV_JOIN_CODE
    #[arg(long, env = "VV_JOIN_CODE", hide_env_values = true)]
    join_code: Option<String>,
    /// 本机名称（只在这次运行中生效）
    #[arg(long)]
    name: Option<String>,
    /// 路径策略（测试用）：auto（默认）、direct（只直连）、relay（只走服务器中转）；两端要设成一样
    #[arg(long, value_enum)]
    path: Option<vv_agent::PathMode>,
    /// 同步剪贴板文字（测试用；无界面模式默认不同步，会用到本机真正的剪贴板）
    #[arg(long)]
    clipboard: bool,
    /// 收到的文件放在哪里（只在这次运行中生效；默认按设置，设置默认是“下载”文件夹下的 vv远程）
    #[arg(long, value_name = "目录")]
    recv_dir: Option<PathBuf>,
    /// 连上之后把这个文件发给对方（可以写多次；被控端发给第一台连上来的主控端）。发完才按 --stream-seconds 断开
    #[arg(long, value_name = "文件")]
    send_file: Vec<PathBuf>,
}

impl CommonArgs {
    fn overrides(&self) -> Overrides {
        Overrides {
            server: self.server.clone(),
            access_key: self.access_key.clone(),
            name: self.name.clone(),
            path: self.path,
            clipboard: self.clipboard,
            receive_dir: self.recv_dir.clone(),
            send_files: self.send_file.clone(),
            join_code: self.join_code.clone(),
            builtin_server: false,
        }
    }
}

/// 日志写到 `<数据目录>/logs/vvremote.log`（超过 5 MB 时先改名为 .old）。
fn init_logging(data_dir: &std::path::Path) {
    init_logging_to(&data_dir.join("logs").join("vvremote.log"));
}

fn init_logging_to(path: &std::path::Path) {
    let dir = path
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();
    let _ = std::fs::create_dir_all(&dir);
    let path = path.to_path_buf();
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 5 * 1024 * 1024) {
        let _ = std::fs::rename(&path, dir.join("vvremote.log.old"));
    }
    let filter = tracing_subscriber::EnvFilter::try_from_env("VV_LOG").unwrap_or_else(|_| {
        "info,wgpu_core=warn,wgpu_hal=warn,naga=warn,eframe=warn,egui_wgpu=warn".into()
    });
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(f) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(Mutex::new(f))
                .try_init();
        }
        Err(_) => {
            let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
        }
    }
    tracing::info!("vvremote {} 启动", env!("CARGO_PKG_VERSION"));
}

fn native_options(visible_title: &str) -> eframe::NativeOptions {
    let mut wgpu_options = eframe::WgpuConfiguration::default();
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(c) = &mut wgpu_options.wgpu_setup {
        // 小界面不需要独立显卡；用集成显卡省电，也少和 Sunshine 抢编码器。
        c.power_preference = eframe::wgpu::PowerPreference::LowPower;
    }
    eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(visible_title)
            .with_inner_size([420.0, 680.0])
            .with_min_inner_size([380.0, 520.0])
            .with_max_inner_size([720.0, 1200.0])
            .with_icon(theme::icon()),
        wgpu_options,
        centered: true,
        ..Default::default()
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| {
        a == "--headless"
            || a == "--screenshot"
            || a == "--export-logs"
            || a == "--help"
            || a == "-h"
            || a == "--version"
            || a == "-V"
    }) {
        platform::attach_parent_console();
    }
    let cli = Cli::parse();
    std::process::exit(run(cli));
}

fn run(cli: Cli) -> i32 {
    if let Some(dir) = &cli.screenshot {
        return match ui::screenshot::run(dir, native_options("vv远程")) {
            Ok(files) => {
                for f in &files {
                    println!("{}", f.display());
                }
                println!("共 {} 张截图", files.len());
                0
            }
            Err(e) => {
                eprintln!("截图失败：{e}");
                1
            }
        };
    }
    if cli.cmd.is_some() && !cli.headless {
        // 子命令都只在无界面模式下有意义。漏写 --headless 时以前会悄悄打开图形界面（用真正的数据目录）。
        eprintln!("子命令要和 --headless 一起用，例如：vvremote --headless host");
        return 2;
    }
    // 换主屏的子进程：在被控端运行期间被调用，所以放在任何初始化（数据目录、日志、单实例锁）之前分发。
    if let Some(Cmd::DisplaySetMain { id }) = &cli.cmd {
        return display_set_main(*id);
    }
    // 系统服务相关的命令：不碰用户的数据目录、不拿单实例锁、不写 vvremote.log。
    if let Some(code) = service_command(&cli.cmd) {
        return code;
    }
    // 后台被控进程：先关上“打开窗口、文件夹、网页”的闸；发布版还不读改变程序位置、数据位置的环境变量
    // （见 platform::forbid_ui_actions 的说明）。要在算数据目录之前做。
    let is_host_service = cli.headless && matches!(cli.cmd, Some(Cmd::HostService { .. }));
    if is_host_service {
        platform::forbid_ui_actions();
        if !cfg!(debug_assertions) {
            platform::lock_env_overrides();
        }
    }
    let mut data_dir = cli
        .data_dir
        .clone()
        .unwrap_or_else(platform::default_data_dir);
    // 完整安装：以 SYSTEM 身份运行的后台被控进程只用固定的数据目录（%ProgramData%\vvremote\data），
    // 不看命令行和环境变量（系统服务传来的本来就是它）。
    let system_host_service = is_host_service && platform::running_as_system();
    if system_host_service {
        match service_data_dir() {
            Some(d) => data_dir = d,
            None => {
                eprintln!("找不到 ProgramData 文件夹");
                return 1;
            }
        }
    }
    if cli.export_logs {
        // 不拿单实例锁、不写日志：界面正开着时也能导出（正在写的日志以共享方式读）。
        return match vv_desktop::core::log_export::export(&data_dir, None) {
            Ok(r) => {
                for s in &r.skipped {
                    eprintln!("未收：{s}");
                }
                println!("{}", r.zip_path.display());
                0
            }
            Err(e) => {
                eprintln!("导出日志失败：{e}");
                1
            }
        };
    }
    if cli.headless
        && let Some(Cmd::VirtualDisplayTest {
            confirm_create_virtual_display,
            seconds,
            width,
            height,
            fps,
            as_main_seconds,
        }) = &cli.cmd
    {
        return virtual_display_test(
            *confirm_create_virtual_display,
            *seconds,
            vv_agent::ExtendMode {
                width: *width,
                height: *height,
                fps: *fps,
            },
            *as_main_seconds,
        );
    }
    let ipc_addr = |v: &Option<String>| match v {
        Some(a) => vv_desktop::core::host_ipc::IpcAddr::parse(a),
        None => vv_desktop::core::host_ipc::IpcAddr::default_for(&data_dir),
    };
    if cli.headless
        && let Some(Cmd::HostCtl {
            action,
            ipc,
            show_pairing_code,
        }) = &cli.cmd
    {
        // 只是通道的客户端：不拿单实例锁、不写日志文件。
        // 没写 --ipc 时：Windows 完整安装（注册表里登记了、本程序就在安装目录里）连系统服务的通道，并核对管道的所有者。
        let (addr, verify_owner) = match (ipc, platform::installed_service_mode()) {
            (None, Some(info)) => (vv_desktop::core::host_ipc::IpcAddr::parse(&info.pipe), true),
            _ => (ipc_addr(ipc), false),
        };
        return match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt.block_on(headless::run_host_ctl(
                &addr,
                *action,
                *show_pairing_code,
                verify_owner,
            )),
            Err(e) => {
                eprintln!("无法启动：{e}");
                1
            }
        };
    }
    if cli.headless && matches!(cli.cmd, Some(Cmd::AudioDevices)) {
        return headless::run_audio_devices();
    }
    if cli.headless && matches!(cli.cmd, Some(Cmd::CheckUpdate)) {
        // 只联网取一个公开的小文件，不碰数据目录、不拿单实例锁、不写日志文件。
        return match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt.block_on(headless::run_check_update()),
            Err(e) => {
                eprintln!("无法启动：{e}");
                1
            }
        };
    }
    if cli.headless
        && let Some(Cmd::Selftest {
            stream_seconds,
            report,
            server_bin,
            keep_data,
        }) = &cli.cmd
    {
        // 自检用自己的全新数据目录，不拿真正数据目录的单实例锁（反而要检查它是否被占用）。
        let stamp = vv_desktop::selftest::timestamp();
        let mut opts = vv_desktop::selftest::SelftestOptions::new(data_dir.clone(), &stamp);
        opts.stream_seconds = *stream_seconds;
        opts.report = report.clone();
        opts.server_bin = server_bin.clone();
        opts.keep_data = *keep_data;
        // 日志放在自检目录外面：Windows 上打开着的文件删不掉，而自检目录通过后要删除。
        let log = data_dir.join("selftest").join(format!("log-{stamp}.txt"));
        init_logging_to(&log);
        opts.log_file = Some(log);
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("无法启动：{e}");
                return 1;
            }
        };
        let r = rt.block_on(vv_desktop::selftest::run(opts, rt.handle().clone()));
        rt.shutdown_timeout(Duration::from_secs(2));
        return if r.passed { 0 } else { 1 };
    }
    let lock = match acquire_lock(&data_dir, cli.elevated_relaunch) {
        Ok(l) => l,
        Err(e) => {
            if cli.headless {
                eprintln!(
                    "{e}（数据目录 {}）。同一个数据目录只能运行一个 vv远程。",
                    data_dir.display()
                );
                return 3;
            }
            // 请已经在运行的那个把窗口调到前面。
            let _ = std::fs::write(platform::show_request_file(&data_dir), b"1");
            return 0;
        }
    };
    init_logging(&data_dir);
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("无法启动：{e}");
            return 1;
        }
    };
    if cli.elevated_relaunch {
        tracing::info!("[权限] 这是以管理员身份重新启动的实例");
    }
    let mut cfg = CoreConfig::new(data_dir.clone());
    cfg.clipboard = platform::system_clipboard();
    let service_addr = match &cli.cmd {
        Some(Cmd::HostService { ipc }) if cli.headless => {
            if cli.host_ipc.is_some() {
                eprintln!(
                    "host-service 本身就是后台被控进程，不能再写 --host-ipc（通道地址用 --ipc）"
                );
                return 2;
            }
            cfg.host_service = true;
            if system_host_service {
                // 完整安装：通道名固定，访问控制按注册表里登记的账号生成；生成不了就不启动（不退而求其次）。
                match host_service_sddl() {
                    Ok(sddl) => Some((
                        vv_desktop::core::host_ipc::IpcAddr::parse(
                            vv_desktop::core::host_ipc::DEFAULT_PIPE_NAME,
                        ),
                        vv_desktop::core::host_ipc::IpcSecurity::Sddl(sddl),
                    )),
                    Err(e) => {
                        tracing::error!("[通道] 后台服务没能启动：{e}");
                        eprintln!("{e}");
                        return 1;
                    }
                }
            } else {
                Some((
                    ipc_addr(ipc),
                    vv_desktop::core::host_ipc::IpcSecurity::default(),
                ))
            }
        }
        _ => None,
    };
    if let Some(a) = &cli.host_ipc {
        cfg.host_backend = vv_desktop::core::HostBackend::Remote {
            addr: vv_desktop::core::host_ipc::IpcAddr::parse(a),
        };
    } else if cli.cmd.is_none()
        && !cli.headless
        && let Some(info) = platform::installed_service_mode()
    {
        // Windows 完整安装：“允许控制本机”由系统服务负责，界面经它的通道操作（先核对管道的所有者）。
        tracing::info!(
            "[通道] 这是完整安装，“允许控制本机”由后台服务负责（通道 {}）",
            info.pipe
        );
        cfg.host_backend = vv_desktop::core::HostBackend::Remote {
            addr: vv_desktop::core::host_ipc::IpcAddr::parse(&info.pipe),
        };
        cfg.host_ipc_verify_owner = true;
        cfg.host_service_exports = info.exports_dir;
    }
    cfg.launch_args = std::env::args_os().skip(1).collect();
    cfg.tunnel_only = matches!(
        cli.cmd,
        Some(Cmd::Connect {
            tunnel_only: true,
            ..
        })
    ) && cli.headless;
    if cli.headless {
        match &cli.cmd {
            Some(Cmd::Host {
                mic_wav: Some(p), ..
            }) => cfg.mic_wav = Some(p.clone()),
            Some(Cmd::Connect {
                mic_tone: Some(s), ..
            }) => cfg.mic_tone = Some(s.clamp(0.1, 600.0)),
            _ => {}
        }
        if let Some(Cmd::Connect {
            extend_hold: Some(s),
            ..
        }) = &cli.cmd
        {
            cfg.extend_hold = Some(Duration::from_secs((*s).min(3600)));
        }
        if let Some(Cmd::Host {
            test_extend: Some(k),
            ..
        }) = &cli.cmd
        {
            use vv_desktop::core::extend::{FakeBackend, FakeKind};
            match FakeKind::parse(k) {
                Some(kind) => {
                    let name = platform::main_output_name();
                    tracing::info!(
                        "[副屏] 测试用后端：{kind:?}，“副屏”借用本机的屏 {}",
                        name.as_deref()
                            .unwrap_or("（拿不到编号，不写 output_name）")
                    );
                    cfg.extend_backend = Some(Arc::new(FakeBackend::new(kind, name)));
                }
                None => {
                    eprintln!("--test-extend 只能是 ok、missing 或 fail");
                    return 2;
                }
            }
        }
    }
    let core = Core::new(rt.handle().clone(), cfg);
    let code = if cli.headless {
        match cli.cmd {
            None => {
                eprintln!(
                    "--headless 需要再写 host、connect、selftest 或 check-update，例如：vvremote --headless host"
                );
                2
            }
            Some(
                Cmd::Selftest { .. }
                | Cmd::CheckUpdate
                | Cmd::AudioDevices
                | Cmd::VirtualDisplayTest { .. }
                | Cmd::DisplaySetMain { .. }
                | Cmd::HostCtl { .. }
                | Cmd::Service
                | Cmd::ServiceInstall { .. }
                | Cmd::ServiceUninstall { .. }
                | Cmd::ServiceStatus
                | Cmd::ServiceStop
                | Cmd::ServiceStart,
            ) => {
                unreachable!("前面已处理")
            }
            Some(Cmd::HostService { .. }) => {
                let (addr, sec) = service_addr.expect("上面已设置");
                rt.block_on(headless::run_host_service(core, addr, sec))
            }
            Some(Cmd::Host {
                common,
                builtin_server,
                mic_wav: _,
                test_extend: _,
            }) => {
                let mut o = common.overrides();
                o.builtin_server = builtin_server;
                rt.block_on(headless::run_host(core, o))
            }
            Some(Cmd::Server) => rt.block_on(headless::run_server(core)),
            Some(Cmd::Join { code }) => headless::run_join(&core, &code),
            Some(Cmd::Connect {
                device_code,
                pairing_code,
                common,
                resolution,
                fps,
                bitrate,
                max_bitrate,
                no_auto_lower,
                no_pace,
                display_mode,
                stream_seconds,
                tunnel_only: _,
                mic_tone: _,
                extend,
                extend_hold: _,
            }) => rt.block_on(headless::run_connect(
                core,
                common.overrides(),
                device_code,
                pairing_code,
                StreamOverrides {
                    resolution,
                    fps,
                    bitrate,
                    max_bitrate,
                    display_mode,
                    auto_lower: no_auto_lower.then_some(false),
                    no_pace,
                    extend,
                },
                stream_seconds,
            )),
        }
    } else {
        run_gui(&core, &data_dir, &cli, rt.handle())
    };
    drop(lock);
    rt.shutdown_timeout(Duration::from_secs(2));
    code
}

/// 系统服务相关的命令（只有 Windows 上有实现）。不是这类命令时返回 `None`。
fn service_command(cmd: &Option<Cmd>) -> Option<i32> {
    let report = |r: Result<(), String>| match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("失败：{e}");
            1
        }
    };
    #[cfg(windows)]
    {
        use platform::service_windows as sw;
        let logged = |name: &str, r: Result<(), String>| {
            if let Err(e) = &r {
                sw::log_command_error(name, e);
            }
            report(r)
        };
        Some(match cmd {
            Some(Cmd::Service) => sw::run_dispatcher(),
            Some(Cmd::ServiceInstall { owner_sid }) => {
                logged("service-install", sw::install(owner_sid))
            }
            Some(Cmd::ServiceUninstall { purge }) => {
                logged("service-uninstall", sw::uninstall(*purge))
            }
            Some(Cmd::ServiceStatus) => sw::status(),
            Some(Cmd::ServiceStop) => logged("service-stop", sw::stop()),
            Some(Cmd::ServiceStart) => logged("service-start", sw::start()),
            _ => return None,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = report;
        match cmd {
            Some(
                Cmd::Service
                | Cmd::ServiceInstall { .. }
                | Cmd::ServiceUninstall { .. }
                | Cmd::ServiceStatus
                | Cmd::ServiceStop
                | Cmd::ServiceStart,
            ) => {
                eprintln!("系统服务（完整安装）只在 Windows 上可用");
                Some(2)
            }
            _ => None,
        }
    }
}

/// 完整安装时后台被控进程的数据目录（只有 Windows 上有）。
fn service_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        platform::service_windows::service_data_dir()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 完整安装时后台被控进程通道的访问控制（只有 Windows 上有）。
fn host_service_sddl() -> Result<String, String> {
    #[cfg(windows)]
    {
        platform::service_windows::host_service_pipe_sddl()
    }
    #[cfg(not(windows))]
    {
        Err("只在 Windows 上有".into())
    }
}

/// `display-set-main`：只做换主屏这一件事（见 `platform::display_macos::set_main_command`）。
fn display_set_main(id: u32) -> i32 {
    #[cfg(target_os = "macos")]
    {
        platform::display_macos::set_main_command(id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = id;
        eprintln!("display-set-main 只有 macOS 上有");
        2
    }
}

/// `virtual-display-test`：手动建一块虚拟屏（只有 macOS）。没有确认参数时什么都不做。
fn virtual_display_test(
    confirm: bool,
    secs: u64,
    mode: vv_agent::ExtendMode,
    as_main_secs: Option<u64>,
) -> i32 {
    if !confirm {
        eprintln!(
            "这个命令会真的建一块虚拟屏，改变这台电脑的显示器（没接显示器的 Mac 上会替掉原来的屏，远程桌面连接可能断开）。\n确认要做时再加上 --confirm-create-virtual-display。"
        );
        return 2;
    }
    #[cfg(target_os = "macos")]
    {
        match platform::display_macos::manual_test(
            mode,
            secs.clamp(1, 600),
            as_main_secs.map(|n| n.clamp(1, 600)),
        ) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("失败：{e}");
                1
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (secs, mode, as_main_secs);
        eprintln!(
            "这个手动测试只有 macOS 上有（Windows 上的副屏用 Virtual Display Driver，没有手动测试命令）"
        );
        2
    }
}

/// 拿单实例锁。以管理员身份重新启动的新实例（`--elevated-relaunch`）先等旧实例收尾退出（最多 60 秒）。
fn acquire_lock(data_dir: &std::path::Path, wait: bool) -> Result<std::fs::File, String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        match platform::acquire_instance_lock(data_dir) {
            Ok(l) => return Ok(l),
            Err(e) if !wait || std::time::Instant::now() >= deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
    }
}

/// 图形界面收到退出信号（SIGTERM、SIGINT）时：请窗口不再询问、直接关闭，关闭时照常收尾
/// （停止 Sunshine / Moonlight、断开连接，见 `VvApp::on_exit`）。界面迟迟不退出（例如卡住），
/// 或又收到一次信号时，在这里直接收尾并结束进程。
fn watch_quit_signals(
    rt: &tokio::runtime::Handle,
    core: &Core,
    quit: Arc<AtomicBool>,
    ctx: Arc<Mutex<Option<eframe::egui::Context>>>,
) {
    let _g = rt.enter();
    let mut sigs = platform::quit_signals();
    let core = core.clone();
    rt.spawn(async move {
        let Some(sig) = sigs.recv().await else {
            return;
        };
        tracing::info!("收到 {sig}，按正常关闭流程退出（停止子进程、断开连接）");
        quit.store(true, Ordering::SeqCst);
        let wake = || {
            if let Some(c) = ctx.lock().expect("锁中毒").as_ref() {
                c.request_repaint();
            }
        };
        wake();
        // 正常情况下窗口很快关闭、收尾最多 20 秒，之后整个运行时连同这个任务一起结束。
        match tokio::time::timeout(Duration::from_secs(45), sigs.recv()).await {
            Ok(Some(again)) => tracing::warn!("又收到 {again}，不再等界面，直接收尾后退出"),
            Ok(None) => std::future::pending::<()>().await,
            Err(_) => tracing::warn!("界面 45 秒内没有退出，直接收尾后退出"),
        }
        core.shutdown(Duration::from_secs(10)).await;
        tracing::info!("收尾完成，退出");
        std::process::exit(1);
    });
}

fn run_gui(core: &Core, data_dir: &std::path::Path, cli: &Cli, rt: &tokio::runtime::Handle) -> i32 {
    let settings = core.settings();
    // 开机自启开着、但登记的是旧位置（程序被挪动过）时，按现在的位置重写。
    if settings.autostart
        && let Some(msg) = platform::refresh_autostart()
    {
        tracing::info!("{msg}");
    }
    // 顺带判断一次本机网络（主界面上显示一句话；打开“允许控制本机”或连接时还会更新）。
    if settings.setup_done {
        core.refresh_network();
    }
    // 新版本提醒：先按上次的结果显示，启动约 30 秒后在后台检查（设置里可以关）。
    core.start_update_checks();
    let minimize = cli.minimized || (cli.autostart && settings.start_minimized);
    // 内置服务器先起（被控端要连它）。后台服务方式下两者都由后台进程自己按它的设置恢复。
    if !core.is_remote_host() {
        if settings.setup_done && settings.builtin_server.enabled {
            core.start_builtin();
        }
        if settings.setup_done && settings.host_enabled {
            core.set_host_enabled(true);
        }
    }
    let quit = Arc::new(AtomicBool::new(false));
    let ctx_slot: Arc<Mutex<Option<eframe::egui::Context>>> = Arc::new(Mutex::new(None));
    watch_quit_signals(rt, core, quit.clone(), ctx_slot.clone());
    let core2 = core.clone();
    let dir = data_dir.to_path_buf();
    let r = eframe::run_native(
        "vv远程",
        native_options("vv远程"),
        Box::new(move |cc| {
            if !theme::install_fonts(&cc.egui_ctx) {
                tracing::warn!("没有找到中文字体");
            }
            theme::apply_style(&cc.egui_ctx);
            let ctx = cc.egui_ctx.clone();
            *ctx_slot.lock().expect("锁中毒") = Some(ctx.clone());
            core2.set_repaint(move || ctx.request_repaint());
            // 信号可能在窗口建好之前就到了：标志已置位时，第一次运行 logic 就会关闭窗口。
            cc.egui_ctx.request_repaint();
            Ok(Box::new(
                VvApp::live(core2, dir, minimize).with_quit_flag(quit),
            ))
        }),
    );
    match r {
        Ok(()) => 0,
        Err(e) => {
            tracing::error!("无法打开窗口：{e}");
            eprintln!("无法打开窗口：{e}");
            // 窗口没打开时也要停掉可能已经启动的子进程。
            core.shutdown_blocking(Duration::from_secs(20));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 换主屏的子命令：被控端拼出来的参数能被解析成它（带 --headless，否则会被“漏写 --headless”那条检查拦下）。
    #[test]
    fn display_set_main_args_parse() {
        let args = ["vvremote", "--headless", "display-set-main", "--id", "7"];
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(cli.headless);
        assert!(matches!(cli.cmd, Some(Cmd::DisplaySetMain { id: 7 })));
        #[cfg(target_os = "macos")]
        {
            let mut v = vec!["vvremote".to_string()];
            v.extend(platform::display_macos::set_main_args(4_242));
            let cli = Cli::try_parse_from(v).unwrap();
            assert!(cli.headless);
            assert!(matches!(cli.cmd, Some(Cmd::DisplaySetMain { id: 4_242 })));
        }
        // 缺编号、编号不是数字：解析失败。
        assert!(Cli::try_parse_from(["vvremote", "--headless", "display-set-main"]).is_err());
        assert!(
            Cli::try_parse_from(["vvremote", "--headless", "display-set-main", "--id", "x"])
                .is_err()
        );
        // 系统服务的几个内部命令：能解析；--owner-sid 必填。
        let cli = Cli::try_parse_from([
            "vvremote",
            "--headless",
            "service-install",
            "--owner-sid",
            "S-1-5-21-1-2-3-1001",
        ])
        .unwrap();
        assert!(
            matches!(cli.cmd, Some(Cmd::ServiceInstall { ref owner_sid }) if owner_sid == "S-1-5-21-1-2-3-1001")
        );
        assert!(Cli::try_parse_from(["vvremote", "--headless", "service-install"]).is_err());
        let cli = Cli::try_parse_from(["vvremote", "--headless", "service-uninstall", "--purge"])
            .unwrap();
        assert!(matches!(
            cli.cmd,
            Some(Cmd::ServiceUninstall { purge: true })
        ));
        for c in ["service", "service-status", "service-stop", "service-start"] {
            let cli = Cli::try_parse_from(["vvremote", "--headless", c]).unwrap();
            #[cfg(not(windows))]
            assert_eq!(run(cli), 2, "{c} 只在 Windows 上有");
            #[cfg(windows)]
            let _ = cli;
        }
        // 漏写 --headless：在做任何事之前就报错退出（不会去换主屏）。
        let cli = Cli::try_parse_from(["vvremote", "display-set-main", "--id", "7"]).unwrap();
        assert_eq!(run(cli), 2);
    }
}
