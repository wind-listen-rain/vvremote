//! 平台差异：随附程序的位置、启动子进程的方式、本地监听地址、中文字体、开机自启、打开文件夹。
//!
//! 每个系统一个子模块（`windows`、`macos`、`other`），对外的函数签名相同。
//! Windows 部分是在 Mac 上交叉编译的，已在真实的 Windows 11 电脑上运行过；验证得还不充分的地方见 `docs/项目现状.md`。

use std::net::{Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as imp;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

#[cfg(target_os = "macos")]
pub mod display_macos;
#[cfg(windows)]
mod display_windows;

#[cfg(not(any(windows, target_os = "macos")))]
mod other;
#[cfg(not(any(windows, target_os = "macos")))]
use other as imp;

pub use imp::{
    admin_status, attach_parent_console, check_sunshine_folder, cjk_fonts, configure_command,
    default_server_bin, gpu_names, input_probe, kill_stale_sunshine, moonlight_workdir,
    os_description, pid_alive, prepare_sunshine, request_close, sunshine_extra_config,
    sunshine_spawner, system_clipboard,
};

#[cfg(windows)]
pub mod service_windows;

// ---------------------------------------------------------------------------------------------
// 后台被控进程里的两道闸
//
// 后台被控进程（`host-service`）在完整安装下以 SYSTEM 身份运行在用户的会话里：它弹出来的任何窗口、
// 打开的任何文件夹或网页都是以 SYSTEM 身份运行的，等于给了用户一个提权的入口；它读的环境变量也可能
// 决定它去执行哪个程序、读写哪个目录。所以 `main` 在启动后台被控进程时先关上这两道闸，下面的函数在闸关着时
// 什么都不做（只记一行日志）。核心里对应的方法另外也各自检查（见 `Core` 里 `cfg.host_service` 的判断）。

static NO_UI_ACTIONS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static ENV_LOCKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 从此本进程不再打开任何窗口、对话框、文件夹、网页，不再启动“以管理员身份运行”，不改开机自启。
pub fn forbid_ui_actions() {
    NO_UI_ACTIONS.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// 闸是否关着。
pub fn ui_actions_forbidden() -> bool {
    NO_UI_ACTIONS.load(std::sync::atomic::Ordering::SeqCst)
}

/// 从此本进程不再读会改变“执行哪个程序、读写哪个目录”的环境变量（`VV_DATA_DIR`、`VV_SUNSHINE`、
/// `VV_MOONLIGHT`、`VV_SUNSHINE_INSTALL_DIR`）。
pub fn lock_env_overrides() {
    ENV_LOCKED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// 环境变量覆盖项是否被锁住。
pub fn env_locked() -> bool {
    ENV_LOCKED.load(std::sync::atomic::Ordering::SeqCst)
}

fn refused(what: &str) -> bool {
    if ui_actions_forbidden() {
        tracing::warn!("[安全] 后台被控进程不{what}，已忽略");
        true
    } else {
        false
    }
}

/// 用系统默认浏览器打开网址（只用于程序里写死的地址）。后台被控进程里什么都不做。
pub fn open_url(url: &str) {
    if !refused("打开网页") {
        imp::open_url(url);
    }
}

/// 用系统的文件管理器打开文件夹。后台被控进程里什么都不做。
pub fn open_folder(path: &Path) {
    if !refused("打开文件夹") {
        imp::open_folder(path);
    }
}

/// 打开文件所在的文件夹并选中它。后台被控进程里什么都不做。
pub fn reveal_file(path: &Path) {
    if !refused("打开文件夹") {
        imp::reveal_file(path);
    }
}

/// 打开或关闭开机自启。后台被控进程里不做（返回错误）。
pub fn set_autostart(enable: bool) -> Result<(), String> {
    if refused("改开机自启") {
        return Err("后台服务不能改开机自启".into());
    }
    imp::set_autostart(enable)
}

/// 以管理员身份重新启动本程序。后台被控进程里不做。
pub fn relaunch_as_admin(args: &[std::ffi::OsString]) -> Result<(), RelaunchError> {
    if refused("以管理员身份重新启动") {
        return Err(RelaunchError::Unsupported);
    }
    imp::relaunch_as_admin(args)
}

/// 完整安装（有系统服务）时界面要连的后台服务：只在 Windows 上、注册表里登记了完整安装、
/// 而且当前程序就在登记的安装目录里时才有（见 `core::winsvc::service_pipe_for`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInstallInfo {
    /// 后台进程的命名管道名。
    pub pipe: String,
    /// 后台进程导出日志的固定位置（`%ProgramData%\vvremote\exports`）。
    pub exports_dir: Option<PathBuf>,
}

/// 见 [`ServiceInstallInfo`]。其它系统上总是 `None`。
pub fn installed_service_mode() -> Option<ServiceInstallInfo> {
    #[cfg(windows)]
    {
        service_windows::installed_service_mode()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 本进程是不是以 LocalSystem（SYSTEM）身份运行。只有 Windows 上可能是。
pub fn running_as_system() -> bool {
    #[cfg(windows)]
    {
        service_windows::running_as_system()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 本机的副屏后端（虚拟屏怎么建）：macOS 用 `CGVirtualDisplay`，Windows 用用户自己装的 Virtual Display Driver，
/// 其它系统不支持。`data_dir` 是数据目录（Windows 后端在里面放崩溃恢复记号）。
pub fn display_backend(data_dir: &Path) -> std::sync::Arc<dyn crate::core::extend::DisplayBackend> {
    #[cfg(target_os = "macos")]
    {
        let _ = data_dir;
        std::sync::Arc::new(display_macos::MacBackend)
    }
    #[cfg(windows)]
    {
        std::sync::Arc::new(display_windows::VddBackend::new(data_dir))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = data_dir;
        std::sync::Arc::new(crate::core::extend::Unsupported(
            "这个系统上的 vv远程 暂时不能当副屏的被控端（只支持 Windows 和 macOS）",
        ))
    }
}

/// 本机主屏的标识（Sunshine 的 `output_name` 写法；测试用后端用它把主屏当作“副屏”）。拿不到时为 `None`。
pub fn main_output_name() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        display_macos::main_output_name()
    }
    #[cfg(windows)]
    {
        display_windows::main_output_name()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

/// 副屏要先装驱动的系统（只有 Windows），设置页上显示说明和下载地址。
pub const EXTEND_NEEDS_DRIVER: bool = cfg!(windows);

/// macOS“系统设置 → 隐私与安全性”里和被控有关的两页。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyPane {
    /// 辅助功能：没有它，对方能看到画面、指针也会动，但点击和键盘都不起作用。
    Accessibility,
    /// 录屏与系统录音：没有它，画面服务启动不了。
    ScreenCapture,
}

/// 被控端没有虚拟麦克风设备时，告诉用户装什么（vv远程 不捆绑、也不自动安装任何驱动）。
pub const MIC_CABLE_HELP: &str = if cfg!(target_os = "macos") {
    "要让对方用麦克风，这台 Mac 需要一个虚拟音频设备：可以装免费开源的 BlackHole 2ch（github.com/ExistentialAudio/BlackHole），安装要管理员密码。装好后不用重启 vv远程，过一会儿这里会显示找到了。"
} else {
    "要让对方用麦克风，这台电脑需要一个虚拟麦克风设备：可以装 VB-CABLE（vb-audio.com/Cable，VB-Audio 的捐赠软件，个人免费，在公司或机构里使用要向作者购买授权）。安装要管理员权限，装完要重启电脑。已经装了 Steam 的，“Steam Streaming Microphone”也能用。"
};

/// 被控端要用户自己到系统设置里给画面服务开权限的系统（只有 macOS）。
pub const HOST_NEEDS_PRIVACY_SETUP: bool = cfg!(target_os = "macos");

/// 打开系统设置里对应的那一页（只有 macOS 上有动作）。
pub fn open_privacy_settings(pane: PrivacyPane) {
    if refused("打开系统设置") {
        return;
    }
    #[cfg(target_os = "macos")]
    imp::open_privacy_settings(pane);
    #[cfg(not(target_os = "macos"))]
    let _ = pane;
}

/// 装在应用包外面的画面服务（macOS 上的 Sunshine.app，见 `prepare_sunshine`）；还没装过、
/// 或者别的系统上为 `None`。界面用它提供“在访达中显示”，方便用户把它加进权限列表。
pub fn installed_host_service() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        imp::installed_sunshine_bundle()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 弹系统的“选择文件”对话框（可以多选），返回选中的文件；用户取消时为 `None`。
/// 只在 macOS、Windows 上有（用 rfd），其它系统总是 `None`。会阻塞调用的线程直到对话框关闭。
pub fn pick_files(title: &str) -> Option<Vec<PathBuf>> {
    if refused("弹出选择文件的对话框") {
        return None;
    }
    #[cfg(any(target_os = "macos", windows))]
    {
        rfd::FileDialog::new().set_title(title).pick_files()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = title;
        None
    }
}

/// 弹系统的“选择文件夹”对话框，从 `start` 开始；用户取消时为 `None`。只在 macOS、Windows 上有。
pub fn pick_folder(title: &str, start: &Path) -> Option<PathBuf> {
    if refused("弹出选择文件夹的对话框") {
        return None;
    }
    #[cfg(any(target_os = "macos", windows))]
    {
        let mut d = rfd::FileDialog::new().set_title(title);
        if start.is_dir() {
            d = d.set_directory(start);
        }
        d.pick_folder()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (title, start);
        None
    }
}

/// 这个系统上是否检测“键盘鼠标被系统拦住”（只有 Windows）。
pub fn input_probe_supported() -> bool {
    cfg!(windows)
}

/// 以管理员身份重新启动没有成功的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelaunchError {
    /// 用户在权限确认框里点了“否”（或关掉了它）。
    Cancelled,
    /// 这个系统上没有这回事。
    Unsupported,
    /// 其它原因（给人看的说明）。
    Failed(String),
}

/// 以管理员身份重新启动时传给新实例的参数：沿用原来的参数，但数据目录总是显式写上（用绝对路径；
/// 权限确认框里输入的如果是另一个管理员账户，新实例的用户文件夹会变，不写的话就成了另一台“新设备”），
/// 再加上 `--elevated-relaunch`（新实例据此等旧实例退出、放开单实例锁）。
pub fn relaunch_args(orig: &[std::ffi::OsString], data_dir: &Path) -> Vec<std::ffi::OsString> {
    let mut out = Vec::new();
    let mut skip_value = false;
    for a in orig {
        if skip_value {
            skip_value = false;
            continue;
        }
        let s = a.to_string_lossy();
        if s == "--data-dir" {
            skip_value = true;
            continue;
        }
        if s.starts_with("--data-dir=") || s == "--elevated-relaunch" {
            continue;
        }
        out.push(a.clone());
    }
    let dir = std::path::absolute(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    out.push("--data-dir".into());
    out.push(dir.into_os_string());
    out.push("--elevated-relaunch".into());
    out
}

/// 把参数拼成 Windows 的命令行（`ShellExecuteW` 的 `lpParameters`），按 `CommandLineToArgvW`
/// 的规则加引号、转义：含空白或引号的参数用双引号括起来，引号前的反斜杠加倍再加一个，
/// 末尾的反斜杠加倍（免得吃掉收尾的引号）。
// 只有 Windows 用到，拼法在所有系统上都测试。
#[allow(dead_code)]
pub(crate) fn windows_command_line(args: &[std::ffi::OsString]) -> String {
    fn quote(arg: &str) -> String {
        if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
            return arg.to_string();
        }
        let mut out = String::from('"');
        let mut slashes = 0usize;
        for c in arg.chars() {
            match c {
                '\\' => slashes += 1,
                '"' => {
                    out.push_str(&"\\".repeat(slashes * 2 + 1));
                    out.push('"');
                    slashes = 0;
                }
                c => {
                    out.push_str(&"\\".repeat(slashes));
                    out.push(c);
                    slashes = 0;
                }
            }
        }
        out.push_str(&"\\".repeat(slashes * 2));
        out.push('"');
        out
    }
    args.iter()
        .map(|a| quote(&a.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 手柄驱动授权服务的占位管道（只在 Windows 上有作用，见 `windows.rs` 里的说明）：
/// 被控端持有它期间，Sunshine 启动时的授权检查立即结束，不再白等约 7.8 秒。
#[cfg(windows)]
pub use imp::{BrokerPipePlaceholder, broker_placeholder_status};

/// 其它系统上什么都不做。
#[cfg(not(windows))]
pub struct BrokerPipePlaceholder;

#[cfg(not(windows))]
impl BrokerPipePlaceholder {
    pub fn start() -> Self {
        Self
    }
}

/// 占位管道的状态（自检报告用）；其它系统上没有这一项。
#[cfg(not(windows))]
pub fn broker_placeholder_status() -> Option<String> {
    None
}

#[cfg(unix)]
pub(crate) fn unix_pid_alive(pid: u32) -> bool {
    // SAFETY: 只是探测进程是否存在。
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// 本进程每次被要求退出，就从返回的通道里收到一次原因（写日志用）：Unix 上是 SIGTERM 或 SIGINT（Ctrl+C），
/// 其它系统上是 Ctrl+C（Windows 的图形界面程序没有控制台，收不到它；那里的关闭请求走窗口消息）。
/// 收到信号后不再按系统默认方式立即结束进程，由调用方按正常流程收尾。要在 tokio 运行时里调用。
pub fn quit_signals() -> tokio::sync::mpsc::UnboundedReceiver<&'static str> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) {
            (Ok(mut term), Ok(mut int)) => {
                tokio::spawn(async move {
                    loop {
                        let name = tokio::select! {
                            Some(()) = term.recv() => "SIGTERM",
                            Some(()) = int.recv() => "SIGINT",
                            else => break,
                        };
                        if tx.send(name).is_err() {
                            break;
                        }
                    }
                });
            }
            (t, i) => tracing::warn!(
                "无法监听退出信号（SIGTERM：{:?}，SIGINT：{:?}）",
                t.err(),
                i.err()
            ),
        }
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        loop {
            if let Err(e) = tokio::signal::ctrl_c().await {
                tracing::warn!("无法监听 Ctrl+C：{e}");
                break;
            }
            if tx.send("Ctrl+C").is_err() {
                break;
            }
        }
    });
    rx
}

/// 开机自启登记的程序和现在运行的不是同一个时（程序被挪动过、换了文件夹），按现在的位置重写一次。
/// 只应在设置里“开机自启”开着时调用（图形界面启动时）。返回一句要写进日志的话（没做什么时为 `None`）。
///
/// 系统里没有登记（被用户在系统设置里删掉了）或读不出来时不动它。macOS 上如果现在是被系统“转移”到
/// 临时路径运行的，也不写（那个路径下次登录时已经不存在）。
pub fn refresh_autostart() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let registered = imp::registered_autostart_program()?;
    if same_program(&registered, &exe) {
        return None;
    }
    if !imp::can_register_autostart(&exe) {
        return Some(format!(
            "开机自启登记的是 {registered}，现在的程序在临时位置 {}，不改登记",
            exe.display()
        ));
    }
    Some(match set_autostart(true) {
        Ok(()) => format!(
            "开机自启登记的是 {registered}，和现在的程序 {} 不同（程序被挪动过），已改为现在的位置",
            exe.display()
        ),
        Err(e) => format!(
            "开机自启登记的是 {registered}，和现在的程序 {} 不同，但没能改写：{e}",
            exe.display()
        ),
    })
}

/// 登记的程序路径和现在的是否是同一个文件（Windows 上不分大小写；能解析时按解析符号链接后的路径比）。
pub(crate) fn same_program(registered: &str, current: &Path) -> bool {
    let norm = |p: &Path| -> String {
        let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let s = p.to_string_lossy().to_string();
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
        if cfg!(windows) { s.to_lowercase() } else { s }
    };
    let r = registered.trim();
    !r.is_empty() && norm(Path::new(r)) == norm(current)
}

/// macOS 的 LaunchAgent plist 里 `ProgramArguments` 的第一项（我们写的就是程序路径）。
// 每个系统只用到其中一个，解析在所有系统上都测试。
#[allow(dead_code)]
pub(crate) fn plist_program(text: &str) -> Option<String> {
    let after = text.split("<key>ProgramArguments</key>").nth(1)?;
    let after = after.split("<string>").nth(1)?;
    let raw = after.split("</string>").next()?;
    Some(
        raw.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

/// Windows 启动项（`"程序路径" --autostart`）里的程序路径。
// 每个系统只用到其中一个，解析在所有系统上都测试。
#[allow(dead_code)]
pub(crate) fn run_value_program(v: &str) -> Option<String> {
    let v = v.trim();
    if let Some(rest) = v.strip_prefix('"') {
        return rest.split('"').next().map(str::to_string);
    }
    // 没加引号的旧写法：到第一个“ --”为止。
    let p = v.split(" --").next()?.trim();
    (!p.is_empty()).then(|| p.to_string())
}

/// Linux 自启 `.desktop` 文件里 `Exec="程序路径" --autostart` 的程序路径。
// 每个系统只用到其中一个，解析在所有系统上都测试。
#[allow(dead_code)]
pub(crate) fn desktop_exec_program(text: &str) -> Option<String> {
    let line = text.lines().find_map(|l| l.trim().strip_prefix("Exec="))?;
    run_value_program(line)
}

/// 环境变量：覆盖数据目录（同一台机器上分别运行两个角色时用）。
pub const ENV_DATA_DIR: &str = "VV_DATA_DIR";
/// 环境变量：覆盖 Sunshine 程序位置（开发用）。
pub const ENV_SUNSHINE: &str = "VV_SUNSHINE";
/// 环境变量：覆盖 Moonlight 程序位置（开发用）。
pub const ENV_MOONLIGHT: &str = "VV_MOONLIGHT";

/// 主控端的本地监听地址怎么选。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenStrategy {
    /// 每台远程电脑一个固定的 127.0.0.x（Windows、Linux）。
    LoopbackPerHost,
    /// 本机网卡的 IPv4 地址（macOS：127.0.0.2 默认不可用，而 127.0.0.1 被本机的 Sunshine 占着；
    /// 所以 macOS 上同一时间只能控制一台）。
    PrimaryInterface,
}

pub fn listen_strategy() -> ListenStrategy {
    if cfg!(target_os = "macos") {
        ListenStrategy::PrimaryInterface
    } else {
        ListenStrategy::LoopbackPerHost
    }
}

/// 本机主网卡的 IPv4 地址（不发任何数据包：只是让系统为一个 UDP 套接字选路由）。
pub fn primary_ipv4() -> Result<Ipv4Addr, String> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
    s.connect((Ipv4Addr::new(1, 1, 1, 1), 53))
        .map_err(|e| format!("本机没有可用的网络：{e}"))?;
    match s.local_addr().map_err(|e| e.to_string())?.ip() {
        std::net::IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Ok(v4),
        other => Err(format!("找不到本机的网卡地址（{other}）")),
    }
}

/// 数据目录：环境变量 `VV_DATA_DIR`，否则与连接库相同（`~/.vv`，Windows 为 `%USERPROFILE%\.vv`）。
pub fn default_data_dir() -> PathBuf {
    std::env::var_os(ENV_DATA_DIR)
        .filter(|s| !s.is_empty() && !env_locked())
        .map(PathBuf::from)
        .unwrap_or_else(vv_agent::default_dir)
}

/// 本程序所在的文件夹。
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn pick(env: &str, setting: &str, default: PathBuf) -> PathBuf {
    if let Some(v) = std::env::var_os(env).filter(|s| !s.is_empty() && !env_locked()) {
        return PathBuf::from(v);
    }
    if !setting.trim().is_empty() {
        return PathBuf::from(setting.trim());
    }
    default
}

/// Sunshine 程序：环境变量 `VV_SUNSHINE` > 设置 > 默认位置。
pub fn locate_sunshine(setting: &str) -> Result<PathBuf, String> {
    locate_sunshine_with(setting, true)
}

/// 同 [`locate_sunshine`]；`allow_env` 为假时不看环境变量 `VV_SUNSHINE`（后台被控进程的发布版：
/// 不让环境变量决定以高权限运行哪个程序，见 `core::host_ipc::env_overrides_allowed`）。
pub fn locate_sunshine_with(setting: &str, allow_env: bool) -> Result<PathBuf, String> {
    let p = if allow_env {
        pick(ENV_SUNSHINE, setting, imp::default_sunshine())
    } else if !setting.trim().is_empty() {
        PathBuf::from(setting.trim())
    } else {
        imp::default_sunshine()
    };
    if p.is_file() {
        Ok(p)
    } else {
        Err(imp::missing_sunshine_message(&p))
    }
}

/// Moonlight 程序：环境变量 `VV_MOONLIGHT` > 设置 > 默认位置。
pub fn locate_moonlight(setting: &str) -> Result<PathBuf, String> {
    let p = pick(ENV_MOONLIGHT, setting, imp::default_moonlight());
    if p.is_file() {
        Ok(p)
    } else {
        Err(imp::missing_moonlight_message(&p))
    }
}

/// 默认位置（设置页里作为提示显示）。
pub fn default_sunshine_path() -> PathBuf {
    imp::default_sunshine()
}

pub fn default_moonlight_path() -> PathBuf {
    imp::default_moonlight()
}

/// 计算机名（作为默认的本机名称）。
pub fn computer_name() -> String {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let n = imp::computer_name().unwrap_or_else(vv_agent::default_device_name);
        let n = vv_proto::session::sanitize_name(&n);
        // 后台被控进程不启动别的程序（见 forbid_ui_actions），这里也不去问 hostname。
        if n == "未命名设备" && !ui_actions_forbidden() {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or(n)
        } else {
            n
        }
    })
    .clone()
}

/// 一个候选的中文字体。
#[derive(Debug, Clone)]
pub struct FontCandidate {
    pub path: PathBuf,
    /// 字体集合（.ttc）里的序号。
    pub index: u32,
    /// 是否是粗体（用于标题和设备码）。
    pub bold: bool,
    /// 只作为补充（覆盖其它文字，例如计算机名里的韩文）。
    pub fallback: bool,
    /// 字形整体下移（字号的倍数）：有的中文字体上下留白不对称，文字在按钮和输入框里显得偏上。
    pub y_offset_factor: f32,
}

/// Moonlight 便携模式的数据目录：`<数据目录>/moonlight`，里面放 `portable.dat`，并在设置里关掉 mDNS。
/// Windows 上总是这样用；自检在所有系统上都这样用（免得 Moonlight 经局域网广播绕过隧道直接找到本机的 Sunshine）。
pub fn portable_moonlight_dir(data_dir: &Path) -> Result<PathBuf, String> {
    let dir = data_dir.join("moonlight");
    let err = |e: std::io::Error| format!("无法准备 Moonlight 的数据文件夹 {}：{e}", dir.display());
    std::fs::create_dir_all(&dir).map_err(err)?;
    let marker = dir.join("portable.dat");
    if !marker.exists() {
        std::fs::write(&marker, b"").map_err(err)?;
    }
    for ini in moonlight_ini_paths(&dir) {
        if let Some(d) = ini.parent() {
            std::fs::create_dir_all(d).map_err(err)?;
        }
        let text = std::fs::read_to_string(&ini).unwrap_or_default();
        let new = set_ini_general(&text, "mdns", "false");
        // 关掉 Moonlight 的“配置提示”。我们总是用“远程桌面鼠标模式”，Moonlight 会为此在每次串流前
        // 弹一条提示并等它显示完（3.5 秒）才开始连接；2026-12-02 在用户的 Windows 电脑上实测到这段等待。
        let new = set_ini_general(&new, "confwarnings", "false");
        if new != text {
            std::fs::write(&ini, new).map_err(err)?;
        }
    }
    Ok(dir)
}

/// 便携模式下 Moonlight 设置文件可能的位置（Qt 的 IniFormat + UserScope，路径相对工作目录）：
/// Windows 上按组织名 `Moonlight Game Streaming Project\Moonlight.ini`（未在真机上核对）；
/// macOS 上按组织域名 `moonlight-stream.com/Moonlight.ini`（2026-12-02 在本机看到）。两处都写。
pub fn moonlight_ini_paths(dir: &Path) -> [PathBuf; 2] {
    [
        dir.join("Moonlight Game Streaming Project")
            .join("Moonlight.ini"),
        dir.join("moonlight-stream.com").join("Moonlight.ini"),
    ]
}

/// 自检专用：让 Moonlight 忘掉它从 Sunshine 那里学到的“直接地址”（本机地址、IPv6、外网地址），
/// 只留手工添加的那个（也就是隧道的本地地址）。两端在同一台电脑上时，Moonlight 会用学到的 127.0.0.1
/// 直接找到本机的 Sunshine，绕过隧道；两台电脑之间没有这个问题。
pub fn forget_moonlight_direct_addresses(dir: &Path) {
    const KEYS: [&str; 6] = [
        "localaddress",
        "localport",
        "ipv6address",
        "ipv6port",
        "remoteaddress",
        "remoteport",
    ];
    for ini in moonlight_ini_paths(dir) {
        let Ok(text) = std::fs::read_to_string(&ini) else {
            continue;
        };
        let kept: Vec<&str> = text
            .lines()
            .filter(|l| {
                let key = l.split('=').next().unwrap_or("");
                let leaf = key.rsplit('\\').next().unwrap_or("");
                !(key.contains('\\') && KEYS.contains(&leaf))
            })
            .collect();
        let mut new = kept.join("\n");
        new.push('\n');
        if new != text {
            let _ = std::fs::write(&ini, new);
        }
    }
}

/// 单实例锁：同一个数据目录只允许一个 vvremote 在运行。成功时返回的文件要一直持有。
pub fn acquire_instance_lock(data_dir: &Path) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let path = data_dir.join("vvremote.lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("无法打开 {}：{e}", path.display()))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(std::fs::TryLockError::WouldBlock) => Err("vv远程 已经在运行".into()),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("无法加锁 {}：{e}", path.display())),
    }
}

/// 第二次启动时，请正在运行的那个把窗口调到前面（它定时检查这个文件）。
pub fn show_request_file(data_dir: &Path) -> PathBuf {
    data_dir.join("vvremote.show")
}

/// 本机时区相对协调世界时的偏移（秒，东八区为 +28800）。读不到时为 0。
///
/// Unix 上用 `localtime_r`；Windows 上读注册表里的 `ActiveTimeBias`（已含夏令时，单位分钟，
/// 协调世界时 = 本地时间 + 它）。只用于给文件起名和写说明，不影响任何逻辑。
pub fn local_utc_offset_secs() -> i64 {
    #[cfg(unix)]
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()) as libc::time_t;
        // SAFETY: localtime_r 只写我们给的 tm 结构。
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&now, &mut tm).is_null() {
                0
            } else {
                tm.tm_gmtoff as i64
            }
        }
    }
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_LOCAL_MACHINE;
        RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey(r"SYSTEM\CurrentControlSet\Control\TimeZoneInformation")
            .and_then(|k| k.get_value::<u32, _>("ActiveTimeBias"))
            .map_or(0, |bias| -(bias as i32 as i64) * 60)
    }
    #[cfg(not(any(unix, windows)))]
    {
        0
    }
}

/// 在 INI 文本的 `[General]` 段里设置一个键。
pub(crate) fn set_ini_general(text: &str, key: &str, value: &str) -> String {
    let mut out = Vec::new();
    let mut in_general = false;
    let mut done = false;
    let mut saw_general = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            if in_general && !done {
                out.push(format!("{key}={value}"));
                done = true;
            }
            in_general = t.eq_ignore_ascii_case("[General]");
            saw_general |= in_general;
        } else if in_general && t.split('=').next().map(str::trim) == Some(key) {
            if !done {
                out.push(format!("{key}={value}"));
                done = true;
            }
            continue;
        }
        out.push(line.to_string());
    }
    if !done {
        if !saw_general {
            out.insert(0, "[General]".into());
            out.insert(1, format!("{key}={value}"));
        } else {
            out.push(format!("{key}={value}"));
        }
    }
    let mut s = out.join("\r\n");
    s.push_str("\r\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autostart_entries_are_parsed() {
        let plist = r#"<plist version="1.0">
<dict>
  <key>Label</key><string>com.vvremote.desktop</string>
  <key>ProgramArguments</key>
  <array><string>/Applications/vv远程 &amp; 工具.app/Contents/MacOS/vvremote</string><string>--autostart</string></array>
  <key>RunAtLoad</key><true/>
</dict>
</plist>"#;
        assert_eq!(
            plist_program(plist).as_deref(),
            Some("/Applications/vv远程 & 工具.app/Contents/MacOS/vvremote")
        );
        assert_eq!(plist_program("<plist></plist>"), None);
        assert_eq!(
            run_value_program(r#""C:\Program Filesv远程vremote.exe" --autostart"#).as_deref(),
            Some(r"C:\Program Filesv远程vremote.exe")
        );
        assert_eq!(
            run_value_program(r"D:vvremote.exe --autostart").as_deref(),
            Some(r"D:vvremote.exe")
        );
        assert_eq!(run_value_program("  "), None);
        assert_eq!(
            desktop_exec_program(
                "[Desktop Entry]\nType=Application\nExec=\"/opt/vv/vvremote\" --autostart\n"
            )
            .as_deref(),
            Some("/opt/vv/vvremote")
        );
        // 同一个文件（经符号链接也算），不同的文件。
        let d = std::env::temp_dir().join(format!("vv-as-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&d).unwrap();
        let a = d.join("vvremote");
        std::fs::write(&a, b"x").unwrap();
        assert!(same_program(&a.to_string_lossy(), &a));
        assert!(!same_program(&d.join("old").to_string_lossy(), &a));
        assert!(!same_program("", &a));
        #[cfg(unix)]
        {
            let l = d.join("link");
            std::os::unix::fs::symlink(&a, &l).unwrap();
            assert!(same_program(&l.to_string_lossy(), &a));
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn relaunch_command_line() {
        use std::ffi::OsString;
        let os = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        // 原来的数据目录参数（两种写法）和旧的标记被换掉，其它参数保留。
        let args = relaunch_args(
            &os(&[
                "--minimized",
                "--data-dir",
                "D:\\旧",
                "--data-dir=E:\\x",
                "--elevated-relaunch",
                "--autostart",
            ]),
            Path::new("/数据 目录"),
        );
        assert_eq!(
            args,
            os(&[
                "--minimized",
                "--autostart",
                "--data-dir",
                "/数据 目录",
                "--elevated-relaunch"
            ])
        );
        // 相对路径变成绝对路径。
        let a = relaunch_args(&[], Path::new("rel"));
        assert!(Path::new(&a[1]).is_absolute());
        assert_eq!(
            windows_command_line(&os(&[
                "--data-dir",
                "C:\\Users\\张 三\\.vv",
                "--elevated-relaunch"
            ])),
            r#"--data-dir "C:\Users\张 三\.vv" --elevated-relaunch"#
        );
        // 末尾的反斜杠要加倍；引号要转义；空参数要写成 ""。
        assert_eq!(
            windows_command_line(&os(&["C:\\有 空格\\", "a\"b", "", "x\\y"])),
            r#""C:\有 空格\\" "a\"b" "" x\y"#
        );
        assert_eq!(windows_command_line(&os(&["a\\\"b c"])), r#""a\\\"b c""#);
    }

    #[test]
    fn ini_editing() {
        assert_eq!(
            set_ini_general("", "mdns", "false"),
            "[General]\r\nmdns=false\r\n"
        );
        assert_eq!(
            set_ini_general("[General]\r\nmdns=true\r\nx=1\r\n", "mdns", "false"),
            "[General]\r\nmdns=false\r\nx=1\r\n"
        );
        assert_eq!(
            set_ini_general("[General]\nx=1\n[hosts]\ny=2\n", "mdns", "false"),
            "[General]\r\nx=1\r\nmdns=false\r\n[hosts]\r\ny=2\r\n"
        );
        let d = std::env::temp_dir().join(format!("vv-ml-{:x}", rand::random::<u64>()));
        let [_, ini] = moonlight_ini_paths(&d);
        std::fs::create_dir_all(ini.parent().unwrap()).unwrap();
        std::fs::write(
            &ini,
            "[hosts]\n1\\hostname=a\n1\\localaddress=127.0.0.1\n1\\localport=47989\n1\\manualaddress=127.0.0.2\n1\\ipv6address=::1\nsize=1\n",
        )
        .unwrap();
        forget_moonlight_direct_addresses(&d);
        assert_eq!(
            std::fs::read_to_string(&ini).unwrap(),
            "[hosts]\n1\\hostname=a\n1\\manualaddress=127.0.0.2\nsize=1\n"
        );
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(
            set_ini_general("[hosts]\ny=2\n", "mdns", "false"),
            "[General]\r\nmdns=false\r\n[hosts]\r\ny=2\r\n"
        );
    }
}
