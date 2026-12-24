//! Windows（产品目标）。在 Mac 上交叉编译；2026-12 起在真机上用过（标准安装和完整安装都能被控制）。
//!
//! 依据 docs/bundling-notes.md：
//! - 程序布局：`<程序目录>\sunshine\sunshine.exe`、`<程序目录>\moonlight\Moonlight.exe`；
//! - Sunshine 的文件夹必须可写（它要在旁边建 `config`），否则打印 “Do not run Sunshine.exe manually” 后退出；
//! - 子进程用 `CREATE_NO_WINDOW` 启动，不闪黑窗口；
//! - Moonlight 的便携模式取决于“当前工作目录”里有没有 `portable.dat`，设置里写 `mdns=false`；
//! - 结束 Sunshine 目前是强制结束（正常退出需要附着到它的控制台发 Ctrl+C，还没做）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::FontCandidate;
use crate::core::child::{SpawnFn, spawn};

/// 不弹出控制台窗口。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn default_sunshine() -> PathBuf {
    super::exe_dir().join("sunshine").join("sunshine.exe")
}

pub fn default_moonlight() -> PathBuf {
    super::exe_dir().join("moonlight").join("Moonlight.exe")
}

pub fn missing_sunshine_message(p: &Path) -> String {
    format!(
        "找不到画面服务（{}）。vv远程 本应自带它，可能是文件不全：请重新安装 vv远程；用压缩包版的，请完整解压后再运行，不要只拷贝 vvremote.exe。",
        p.display()
    )
}

pub fn missing_moonlight_message(p: &Path) -> String {
    format!(
        "找不到画面客户端（{}）。vv远程 本应自带它，可能是文件不全：请重新安装 vv远程；用压缩包版的，请完整解压后再运行，不要只拷贝 vvremote.exe。",
        p.display()
    )
}

pub fn computer_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok().filter(|s| !s.is_empty())
}

pub fn configure_command(cmd: &mut tokio::process::Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// Sunshine 要在自己的文件夹里建 `config`；放在 Program Files 之类的位置会失败。
/// 启动前的准备：只有 macOS 上要做事（把包里的 Sunshine 装到包外），这里原样返回。
pub fn prepare_sunshine(program: &Path) -> Result<PathBuf, String> {
    Ok(program.to_path_buf())
}

pub fn check_sunshine_folder(program: &Path) -> Result<(), String> {
    let dir = program.parent().unwrap_or(Path::new("."));
    let cfg = dir.join("config");
    let test = cfg.join(".vv-write-test");
    let ok = std::fs::create_dir_all(&cfg).is_ok() && std::fs::write(&test, b"ok").is_ok();
    let _ = std::fs::remove_file(&test);
    if ok {
        Ok(())
    } else {
        Err("画面服务无法在它自己的文件夹里写文件。请重新安装 vv远程，安装位置用默认的即可；用压缩包版的，请把整个文件夹放到桌面、D 盘等普通位置（不要放在 Program Files 里），再重新打开。".into())
    }
}

pub fn sunshine_extra_config() -> Vec<(&'static str, &'static str)> {
    vec![
        // 不弹出选择手柄驱动的提示。
        ("gamepad_driver", "vigembus"),
        // 不改动 NVIDIA 的全局设置。
        ("nvenc_opengl_vulkan_on_dxgi", "disabled"),
        ("nvenc_latency_over_power", "disabled"),
    ]
}

pub fn sunshine_spawner(_program: &Path) -> SpawnFn {
    Arc::new(spawn)
}

/// Moonlight 的便携数据目录：`<数据目录>\moonlight`，里面放 `portable.dat`，并在设置里关掉 mDNS。
pub fn moonlight_workdir(data_dir: &Path) -> Result<Option<PathBuf>, String> {
    super::portable_moonlight_dir(data_dir).map(Some)
}

/// 上次遗留的 sunshine.exe：确认进程名后强制结束（直接调用系统接口，不再启动 tasklist / taskkill）。
pub fn kill_stale_sunshine(pid_file: &Path) {
    let Some(pid) = std::fs::read_to_string(pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    else {
        return;
    };
    let _ = std::fs::remove_file(pid_file);
    let name = process_image_name(pid).unwrap_or_default().to_lowercase();
    if !name.ends_with("sunshine.exe") {
        return;
    }
    tracing::warn!("结束上次遗留的 Sunshine（pid {pid}）");
    const PROCESS_TERMINATE: u32 = 0x0001;
    // SAFETY: 标准的 Win32 调用；句柄用完即关。
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 1);
            WaitForSingleObject(h, 3000);
            CloseHandle(h);
        }
    }
}

/// 进程的完整程序路径。
fn process_image_name(pid: u32) -> Option<String> {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: 缓冲区和长度匹配；句柄用完即关。
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(cb: unsafe extern "system" fn(isize, isize) -> i32, lparam: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
    fn IsWindowVisible(hwnd: isize) -> i32;
    fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
}

struct WindowSearch {
    pid: u32,
    found: Vec<isize>,
}

unsafe extern "system" fn collect_windows(hwnd: isize, lparam: isize) -> i32 {
    // SAFETY: lparam 是 request_close 里传入的 &mut WindowSearch，在 EnumWindows 返回前一直有效。
    unsafe {
        let search = &mut *(lparam as *mut WindowSearch);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == search.pid && IsWindowVisible(hwnd) != 0 {
            search.found.push(hwnd);
        }
    }
    1
}

/// 像用户点窗口右上角的“关闭”一样请一个程序退出：向它所有可见的顶层窗口发 WM_CLOSE。
/// 找到窗口返回 `true`。Moonlight 收到后会正常结束串流、打印统计后退出。
pub fn request_close(pid: u32) -> bool {
    const WM_CLOSE: u32 = 0x0010;
    let mut search = WindowSearch {
        pid,
        found: Vec::new(),
    };
    // SAFETY: 回调只在 EnumWindows 执行期间使用 search。
    unsafe {
        EnumWindows(collect_windows, &mut search as *mut WindowSearch as isize);
        for h in &search.found {
            PostMessageW(*h, WM_CLOSE, 0, 0);
        }
    }
    tracing::info!(
        "向 pid {pid} 的 {} 个窗口发送了关闭请求",
        search.found.len()
    );
    !search.found.is_empty()
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn AttachConsole(process_id: u32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
    fn GetExitCodeProcess(handle: *mut std::ffi::c_void, code: *mut u32) -> i32;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    fn TerminateProcess(handle: *mut std::ffi::c_void, code: u32) -> i32;
    fn WaitForSingleObject(handle: *mut std::ffi::c_void, millis: u32) -> u32;
    fn QueryFullProcessImageNameW(
        handle: *mut std::ffi::c_void,
        flags: u32,
        name: *mut u16,
        size: *mut u32,
    ) -> i32;
}

/// 进程是否还在运行（打不开进程句柄视为已退出）。
pub fn pid_alive(pid: u32) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: 标准的 Win32 调用；句柄用完即关。
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        ok && code == STILL_ACTIVE
    }
}

/// 系统名称与版本（读注册表；Windows 11 的 ProductName 仍写着 Windows 10，所以按内部版本号判断）。
pub fn os_description() -> String {
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;
    let Ok(k) = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
    else {
        return "Windows（读不到版本信息）".into();
    };
    let get = |n: &str| k.get_value::<String, _>(n).unwrap_or_default();
    let build = get("CurrentBuild");
    let name = get("ProductName");
    let name = if build.parse::<u32>().is_ok_and(|b| b >= 22000) {
        name.replace("Windows 10", "Windows 11")
    } else {
        name
    };
    format!(
        "{name}（版本 {}，内部版本 {build}，{}）",
        get("DisplayVersion"),
        std::env::consts::ARCH
    )
}

/// 显卡名称：读显示适配器类的注册表项（不启动任何程序）。
pub fn gpu_names() -> Vec<String> {
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;
    let Ok(class) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(
        r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}",
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for i in 0..16 {
        if let Ok(k) = class.open_subkey(format!("{i:04}"))
            && let Ok(d) = k.get_value::<String, _>("DriverDesc")
            && !out.contains(&d)
        {
            out.push(d);
        }
    }
    out
}

/// 自检用的会合服务器程序：`<程序目录>\tools\vv-server.exe`。
pub fn default_server_bin() -> PathBuf {
    super::exe_dir().join("tools").join("vv-server.exe")
}

/// 无界面模式：程序是“窗口程序”，没有控制台；附着到启动它的命令行窗口，才能看到输出。
pub fn attach_parent_console() {
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // SAFETY: 普通的 Win32 调用，没有指针参数。
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

pub fn cjk_fonts() -> Vec<FontCandidate> {
    let fonts = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    let f = |name: &str, bold: bool, fallback: bool| FontCandidate {
        path: fonts.join(name),
        index: 0,
        bold,
        fallback,
        // 微软雅黑的上下留白是否需要调整，还没在真机上看过。
        y_offset_factor: 0.0,
    };
    // msyh.ttc 的 0 号是“微软雅黑”，msyhbd.ttc 的 0 号是“微软雅黑 粗体”。
    vec![
        f("msyh.ttc", false, false),
        f("msyh.ttf", false, false),
        f("simhei.ttf", false, false),
        f("simsun.ttc", false, false),
        f("msyhbd.ttc", true, false),
        f("msyhbd.ttf", true, false),
        f("malgun.ttf", false, true),
    ]
}

/// 开机自启登记的程序路径（启动项里的）；没有登记或读不出来时为 `None`（不动它）。
pub fn registered_autostart_program() -> Option<String> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE};
    let run = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(
            r"Software\Microsoft\Windows\CurrentVersion\Run",
            KEY_QUERY_VALUE,
        )
        .ok()?;
    let v: String = run.get_value("vvremote").ok()?;
    super::run_value_program(&v)
}

/// Windows 上总可以登记。
pub fn can_register_autostart(_exe: &Path) -> bool {
    true
}

/// 登录时自动启动：写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`。
pub fn set_autostart(enable: bool) -> Result<(), String> {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
    let run = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(
            r"Software\Microsoft\Windows\CurrentVersion\Run",
            KEY_SET_VALUE,
        )
        .map_err(|e| format!("无法打开启动项设置：{e}"))?;
    if enable {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        run.set_value("vvremote", &format!("\"{}\" --autostart", exe.display()))
            .map_err(|e| format!("无法写入启动项：{e}"))
    } else {
        match run.delete_value("vvremote") {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("无法删除启动项：{e}")),
        }
    }
}

/// 用系统默认浏览器打开网址（只用于程序里写死的地址，例如下载页）。
/// 用 `rundll32 url.dll,FileProtocolHandler`：不经过命令行解释器，也不会闪黑窗口。
pub fn open_url(url: &str) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("rundll32.exe")
        .arg("url.dll,FileProtocolHandler")
        .arg(url)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

pub fn open_folder(path: &Path) {
    let _ = std::process::Command::new("explorer").arg(path).spawn();
}

/// 在资源管理器里打开文件所在的文件夹并选中它（不打开文件本身）。
/// explorer 要求写成 `/select,"完整路径"`，不能按普通参数加引号，所以原样拼命令行（Windows 路径里不会有引号）。
pub fn reveal_file(path: &Path) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn();
}

// ---------------------------------------------------------------- 手柄驱动授权服务的占位管道

type Handle = *mut std::ffi::c_void;

/// Win32 的 OVERLAPPED。中间的联合体（Offset/OffsetHigh 或 Pointer）按两个 u32 写，
/// 32 位和 64 位下的大小、对齐都与 SDK 一致（64 位 32 字节，32 位 20 字节）。
#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: Handle,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_buffer_size: u32,
        in_buffer_size: u32,
        default_timeout: u32,
        security_attributes: *mut std::ffi::c_void,
    ) -> Handle;
    fn ConnectNamedPipe(pipe: Handle, overlapped: *mut Overlapped) -> i32;
    fn DisconnectNamedPipe(pipe: Handle) -> i32;
    fn CancelIo(file: Handle) -> i32;
    fn GetOverlappedResult(
        file: Handle,
        overlapped: *mut Overlapped,
        transferred: *mut u32,
        wait: i32,
    ) -> i32;
    fn CreateEventW(
        security_attributes: *mut std::ffi::c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> Handle;
    fn SetEvent(event: Handle) -> i32;
    fn ResetEvent(event: Handle) -> i32;
    fn WaitForMultipleObjects(
        count: u32,
        handles: *const Handle,
        wait_all: i32,
        millis: u32,
    ) -> u32;
}

/// 手柄驱动授权服务的管道名（Sunshine 随附的 libvirtualhid：
/// `third-party/libvirtualhid/src/platform/windows/shared/lvh_windows_broker_protocol.h` 里的
/// `LVH_WINDOWS_BROKER_PIPE_PATH`）。
const BROKER_PIPE: &str = r"\\.\pipe\libvirtualhid-broker";

/// 占位管道的状态（自检报告里打印）。
static BROKER_STATUS: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// 本次运行期间被连接的次数。
static BROKER_SERVED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn set_broker_status(s: String) {
    if let Ok(mut g) = BROKER_STATUS.lock() {
        *g = s;
    }
}

/// 占位管道现在的状态。
pub fn broker_placeholder_status() -> Option<String> {
    let s = BROKER_STATUS.lock().map(|g| g.clone()).unwrap_or_default();
    let n = BROKER_SERVED.load(std::sync::atomic::Ordering::Relaxed);
    Some(match s.as_str() {
        "" => "还没有启动".into(),
        "active" => format!("已启用（被连接 {n} 次，每次都立即断开）"),
        "stopped" => format!("已停止（运行期间被连接 {n} 次）"),
        _ => s,
    })
}

/// 手柄驱动授权服务的占位管道。持有期间生效，丢弃时停止（不会卡住）。
pub struct BrokerPipePlaceholder {
    /// （停止事件，服务线程）。没能创建管道时为 `None`。
    running: Option<(usize, std::thread::JoinHandle<()>)>,
}

impl BrokerPipePlaceholder {
    /// 为什么有这个占位管道：
    ///
    /// Sunshine v2026.914.233613 在 Windows 上启动时无条件调用 `lvh::get_license_status()`
    /// （Sunshine `src/main.cpp:291`）。它要打开一个付费手柄驱动的授权服务的命名管道
    /// （`third-party/libvirtualhid/src/platform/windows/windows_broker_client.cpp` 的
    /// `connect_to_broker_pipe()`）；没装那个驱动时管道不存在，它以 `Sleep(10)` 重试 500 次，
    /// 每次启动 Sunshine 白等约 7.8 秒（2026-12-02 在用户的 Windows 11 笔记本上实测三次，7.69～7.73 秒）。
    ///
    /// 管道能打开时，它立刻用 `verify_broker_service()` 经服务管理器核对管道的服务端进程是不是已安装并
    /// 正在运行的 `libvirtualhid_broker` 服务；不是就立即失败，按“未授权”继续——和现在白等之后的结果一样。
    /// 所以这里由本程序自己占住这个管道名：Sunshine 一打开就成功，接着被它自己的核对立即拒绝。
    /// 我们每接受一个连接就立即断开，不读也不写；Sunshine 在核对失败后直接关掉句柄返回，不会等我们的数据。
    ///
    /// 用 `FILE_FLAG_FIRST_PIPE_INSTANCE` 创建：这个名字已经有主（真装了那个驱动）时创建失败，什么都不做。
    /// 用默认的安全设置（只有同一用户和系统能写）。
    ///
    /// 如果以后 Sunshine / libvirtualhid 不再为不存在的服务等待，就删掉这一整段。
    pub fn start() -> Self {
        const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
        const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
        const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
        const PIPE_TYPE_MESSAGE: u32 = 0x0000_0004;
        const PIPE_READMODE_MESSAGE: u32 = 0x0000_0002;
        const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_PIPE_BUSY: i32 = 231;
        let invalid = usize::MAX as Handle;
        BROKER_SERVED.store(0, std::sync::atomic::Ordering::Relaxed);
        let name: Vec<u16> = BROKER_PIPE.encode_utf16().chain(Some(0)).collect();
        // SAFETY: 名字以 0 结尾；安全属性传空指针表示默认。
        let pipe = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                0,
                0,
                std::ptr::null_mut(),
            )
        };
        if pipe == invalid || pipe.is_null() {
            let e = std::io::Error::last_os_error();
            let s = match e.raw_os_error() {
                Some(ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY) => {
                    "未启用：这个管道名已被别的程序占用（可能装了手柄驱动的授权服务），不做处理"
                        .to_string()
                }
                c => format!("未启用：创建失败（错误码 {}：{e}）", c.unwrap_or_default()),
            };
            tracing::info!("手柄驱动授权检查的占位管道{s}");
            set_broker_status(s);
            return Self { running: None };
        }
        // SAFETY: 普通的 Win32 调用；失败时关掉已建的管道。
        let (stop, conn) = unsafe {
            let stop = CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null());
            let conn = CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null());
            if stop.is_null() || conn.is_null() {
                let e = std::io::Error::last_os_error();
                for h in [stop, conn] {
                    if !h.is_null() {
                        CloseHandle(h);
                    }
                }
                CloseHandle(pipe);
                let s = format!("未启用：创建事件失败（{e}）");
                tracing::warn!("手柄驱动授权检查的占位管道{s}");
                set_broker_status(s);
                return Self { running: None };
            }
            (stop, conn)
        };
        let (p, s, c) = (pipe as usize, stop as usize, conn as usize);
        let spawned = std::thread::Builder::new()
            .name("vv-broker-placeholder".into())
            .spawn(move || serve_broker_placeholder(p as Handle, s as Handle, c as Handle));
        match spawned {
            Ok(t) => {
                tracing::info!("手柄驱动授权检查的占位管道已启用（{BROKER_PIPE}）");
                set_broker_status("active".into());
                Self {
                    running: Some((s, t)),
                }
            }
            Err(e) => {
                // SAFETY: 线程没起来，句柄仍归这里。
                unsafe {
                    CloseHandle(pipe);
                    CloseHandle(stop);
                    CloseHandle(conn);
                }
                let s = format!("未启用：无法启动线程（{e}）");
                tracing::warn!("手柄驱动授权检查的占位管道{s}");
                set_broker_status(s);
                Self { running: None }
            }
        }
    }
}

impl Drop for BrokerPipePlaceholder {
    fn drop(&mut self) {
        if let Some((stop, t)) = self.running.take() {
            // SAFETY: stop 是 start() 建的事件，线程结束后才关。
            unsafe { SetEvent(stop as Handle) };
            let _ = t.join();
            // SAFETY: 同上。
            unsafe { CloseHandle(stop as Handle) };
            if BROKER_STATUS.lock().is_ok_and(|g| *g == "active") {
                set_broker_status("stopped".into());
            }
            tracing::info!(
                "手柄驱动授权检查的占位管道已停止（被连接 {} 次）",
                BROKER_SERVED.load(std::sync::atomic::Ordering::Relaxed)
            );
        }
    }
}

/// 服务线程出错退出（Sunshine 之后打开不到管道，又会白等，所以要记下来）。
fn broker_failed(why: &str) {
    tracing::warn!("手柄驱动授权检查的占位管道停止服务：{why}");
    set_broker_status(format!(
        "中途停止：{why}（之前被连接 {} 次）",
        BROKER_SERVED.load(std::sync::atomic::Ordering::Relaxed)
    ));
}

/// 服务线程：等连接（重叠 I/O，同时等停止事件），连上就立即断开，循环。退出前关掉管道和连接事件。
fn serve_broker_placeholder(pipe: Handle, stop: Handle, conn: Handle) {
    const ERROR_NO_DATA: i32 = 232;
    const ERROR_PIPE_CONNECTED: i32 = 535;
    const ERROR_IO_PENDING: i32 = 997;
    const WAIT_OBJECT_0: u32 = 0;
    const INFINITE: u32 = u32::MAX;
    loop {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            event: conn,
        };
        // SAFETY: ov 在本轮里一直有效；挂起的连接在离开本轮前要么完成，要么取消并等到取消完成。
        let connected = unsafe {
            ResetEvent(conn);
            if ConnectNamedPipe(pipe, &mut ov) != 0 {
                true
            } else {
                let e = std::io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(ERROR_PIPE_CONNECTED | ERROR_NO_DATA) => true,
                    Some(ERROR_IO_PENDING) => {
                        let hs = [conn, stop];
                        let w = WaitForMultipleObjects(2, hs.as_ptr(), 0, INFINITE);
                        let mut n = 0u32;
                        if w == WAIT_OBJECT_0 {
                            // 连接完成（成功，或对方已经关掉：都只需断开后继续等下一个）。
                            GetOverlappedResult(pipe, &mut ov, &mut n, 0);
                            true
                        } else {
                            if w != WAIT_OBJECT_0 + 1 {
                                let e = std::io::Error::last_os_error();
                                broker_failed(&format!("等待连接出错（{e}）"));
                            }
                            // 要停止（或等待出错）：取消挂起的连接并等它真正结束，再释放 ov。
                            CancelIo(pipe);
                            GetOverlappedResult(pipe, &mut ov, &mut n, 1);
                            false
                        }
                    }
                    _ => {
                        broker_failed(&format!("等待连接出错（{e}）"));
                        false
                    }
                }
            }
        };
        if !connected {
            break;
        }
        BROKER_SERVED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // SAFETY: 普通的 Win32 调用。
        let stopping = unsafe {
            DisconnectNamedPipe(pipe);
            WaitForSingleObject(stop, 0) == WAIT_OBJECT_0
        };
        if stopping {
            break;
        }
    }
    // SAFETY: 这两个句柄归本线程，此后不再使用。
    unsafe {
        CloseHandle(pipe);
        CloseHandle(conn);
    }
}

// ---------------------------------------------------------------- 剪贴板
//
// 文字的读写用 arboard（它会在剪贴板被别的程序占着时自己重试一会儿）；变更计数和“保密内容”的标记
// 直接调系统函数。下面每个声明都对照过微软文档（learn.microsoft.com，winuser.h / winbase.h）：
//
// - `DWORD GetClipboardSequenceNumber(void)`（user32）：不用打开剪贴板，只读计数。
// - `UINT RegisterClipboardFormatW(LPCWSTR)`（user32）：失败返回 0。
// - `BOOL IsClipboardFormatAvailable(UINT)`（user32）：不用打开剪贴板。
// - `BOOL OpenClipboard(HWND)`、`BOOL CloseClipboard(void)`、`HANDLE GetClipboardData(UINT)`（user32）。
// - `LPVOID GlobalLock(HGLOBAL)`、`BOOL GlobalUnlock(HGLOBAL)`、`SIZE_T GlobalSize(HGLOBAL)`（kernel32）。

#[link(name = "user32")]
unsafe extern "system" {
    fn GetClipboardSequenceNumber() -> u32;
    fn RegisterClipboardFormatW(name: *const u16) -> u32;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn OpenClipboard(owner: isize) -> i32;
    fn CloseClipboard() -> i32;
    fn GetClipboardData(format: u32) -> Handle;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalLock(mem: Handle) -> *mut std::ffi::c_void;
    fn GlobalUnlock(mem: Handle) -> i32;
    fn GlobalSize(mem: Handle) -> usize;
}

/// 注册（或取得）一个自定义剪贴板格式的编号；失败返回 0。
fn clipboard_format(name: &str) -> u32 {
    let w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: 名字以 0 结尾。
    unsafe { RegisterClipboardFormatW(w.as_ptr()) }
}

/// 剪贴板里是否有密码管理器等放的“不要被别的程序记录”的标记：
/// - `ExcludeClipboardContentFromMonitorProcessing`：有这个格式就表示不要被监视剪贴板的程序处理；
/// - `CanIncludeInClipboardHistory`、`CanUploadToCloudClipboard`：内容是一个 DWORD，为 0 表示不要记录。
///
/// 查不准（打不开剪贴板等）时按“没有标记”处理，但第一条不需要打开剪贴板，总能查到。
fn clipboard_concealed() -> bool {
    let exclude = clipboard_format("ExcludeClipboardContentFromMonitorProcessing");
    // SAFETY: 普通的 Win32 调用。
    if exclude != 0 && unsafe { IsClipboardFormatAvailable(exclude) } != 0 {
        return true;
    }
    let flags: Vec<u32> = ["CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"]
        .into_iter()
        .map(clipboard_format)
        // SAFETY: 同上。
        .filter(|f| *f != 0 && unsafe { IsClipboardFormatAvailable(*f) } != 0)
        .collect();
    if flags.is_empty() {
        return false;
    }
    // SAFETY: 打开后一定关闭；GlobalLock 成功才读，读之前确认大小至少 4 字节；读完解锁。
    unsafe {
        if OpenClipboard(0) == 0 {
            return false;
        }
        let mut no = false;
        for f in flags {
            let h = GetClipboardData(f);
            if h.is_null() || GlobalSize(h) < 4 {
                continue;
            }
            let p = GlobalLock(h) as *const u32;
            if !p.is_null() {
                no |= std::ptr::read_unaligned(p) == 0;
                GlobalUnlock(h);
            }
        }
        CloseClipboard();
        no
    }
}

/// Windows 的剪贴板。
pub struct WinClipboard;

impl vv_agent::ClipboardAccess for WinClipboard {
    fn change_count(&self) -> Option<u64> {
        // SAFETY: 没有参数。返回 0 表示没有权限读计数（例如不在交互式桌面上）：当作不支持。
        let n = unsafe { GetClipboardSequenceNumber() };
        (n != 0).then_some(n as u64)
    }

    fn read_text(&self) -> Result<vv_agent::ClipRead, String> {
        use vv_agent::ClipRead;
        if clipboard_concealed() {
            return Ok(ClipRead::Concealed);
        }
        let mut cb = arboard::Clipboard::new().map_err(clip_err)?;
        match cb.get_text() {
            Ok(t) => Ok(ClipRead::Text(t)),
            Err(arboard::Error::ContentNotAvailable) => Ok(ClipRead::NotText),
            Err(e) => Err(clip_err(e)),
        }
    }

    fn write_text(&self, text: &str) -> Result<(), String> {
        let mut cb = arboard::Clipboard::new().map_err(clip_err)?;
        cb.set_text(text).map_err(clip_err)
    }
}

/// arboard 的错误说明（不含剪贴板内容）。
fn clip_err(e: arboard::Error) -> String {
    match e {
        arboard::Error::ClipboardOccupied => "剪贴板正被别的程序占用".into(),
        arboard::Error::ContentNotAvailable => "剪贴板里没有文字".into(),
        arboard::Error::ConversionFailure => "剪贴板里的文字格式不对".into(),
        other => format!("{other}"),
    }
}

/// 本机的剪贴板。
pub fn system_clipboard() -> Option<Arc<dyn vv_agent::ClipboardAccess>> {
    Some(Arc::new(WinClipboard))
}

// ---------------------------------------------------------------- 键盘鼠标是否被系统拦住
//
// 判断逻辑在 core::input_guard（与这里分开，在所有系统上测试）；这里只查事实，任何一步失败都如实报告
// “说不准”，由判断逻辑当作没有受阻。逐个对照过微软文档的声明：
//
// - `HWND GetForegroundWindow(void)`（user32）：没有前台窗口时返回 NULL。HWND 按指针大小的整数（isize）声明，
//   与本文件里已有的 `GetWindowThreadProcessId(HWND, LPDWORD) -> DWORD` 一致。
// - `HDESK OpenInputDesktop(DWORD dwFlags, BOOL fInherit, ACCESS_MASK dwDesiredAccess)`（user32）：
//   输入桌面是安全桌面（Winlogon）时，普通程序得到 ERROR_ACCESS_DENIED（5）。
// - `BOOL GetUserObjectInformationW(HANDLE hObj, int nIndex, PVOID pvInfo, DWORD nLength, LPDWORD lpnLengthNeeded)`（user32），
//   `UOI_NAME` = 2，`nLength` 以字节计。
// - `BOOL CloseDesktop(HDESK)`（user32）。
// - `HANDLE OpenProcess(DWORD, BOOL, DWORD)`、`BOOL CloseHandle(HANDLE)`、`HANDLE GetCurrentProcess(void)`
//   （kernel32；前两个在本文件上面已声明）。`PROCESS_QUERY_LIMITED_INFORMATION` = 0x1000。
// - `BOOL OpenProcessToken(HANDLE ProcessHandle, DWORD DesiredAccess, PHANDLE TokenHandle)`（advapi32），
//   `TOKEN_QUERY` = 0x0008。
// - `BOOL GetTokenInformation(HANDLE TokenHandle, TOKEN_INFORMATION_CLASS TokenInformationClass, LPVOID TokenInformation,
//   DWORD TokenInformationLength, PDWORD ReturnLength)`（advapi32）：`TOKEN_INFORMATION_CLASS` 是 C 的枚举（int），
//   `TokenElevation` = 20，`TokenIntegrityLevel` = 25。缓冲区不够时返回 FALSE、错误码 122，并在 ReturnLength 里给出所需大小。
// - `PUCHAR GetSidSubAuthorityCount(PSID)`、`PDWORD GetSidSubAuthority(PSID, DWORD nSubAuthority)`（advapi32）：
//   完整性级别是标签 SID 的最后一个子授权（`SECURITY_MANDATORY_*_RID`）。

#[link(name = "user32")]
unsafe extern "system" {
    fn GetForegroundWindow() -> isize;
    fn OpenInputDesktop(flags: u32, inherit: i32, desired_access: u32) -> Handle;
    fn GetUserObjectInformationW(
        obj: Handle,
        index: i32,
        info: *mut std::ffi::c_void,
        length: u32,
        length_needed: *mut u32,
    ) -> i32;
    fn CloseDesktop(desktop: Handle) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> Handle;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: Handle, desired_access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: i32,
        info: *mut std::ffi::c_void,
        length: u32,
        return_length: *mut u32,
    ) -> i32;
    fn GetSidSubAuthorityCount(sid: *mut std::ffi::c_void) -> *mut u8;
    fn GetSidSubAuthority(sid: *mut std::ffi::c_void, index: u32) -> *mut u32;
}

const ERROR_ACCESS_DENIED: i32 = 5;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_ELEVATION_CLASS: i32 = 20;
const TOKEN_INTEGRITY_LEVEL_CLASS: i32 = 25;

/// SID_AND_ATTRIBUTES：`PSID Sid; DWORD Attributes;`。64 位下 16 字节（指针 8 + DWORD 4 + 补齐 4）、
/// 按 8 对齐；32 位下 8 字节、按 4 对齐。与 SDK 一致。
#[repr(C)]
struct SidAndAttributes {
    sid: *mut std::ffi::c_void,
    attributes: u32,
}

/// TOKEN_MANDATORY_LABEL：只有一个 `SID_AND_ATTRIBUTES Label;`（后面紧跟着 SID 本身的数据）。
#[repr(C)]
struct TokenMandatoryLabel {
    label: SidAndAttributes,
}

/// TOKEN_ELEVATION：只有一个 `DWORD TokenIsElevated;`，4 字节。
#[repr(C)]
struct TokenElevation {
    token_is_elevated: u32,
}

const _: () = {
    assert!(
        std::mem::size_of::<SidAndAttributes>() == 2 * std::mem::size_of::<usize>()
            && std::mem::align_of::<SidAndAttributes>() == std::mem::align_of::<usize>()
    );
    assert!(std::mem::size_of::<TokenMandatoryLabel>() == std::mem::size_of::<SidAndAttributes>());
    assert!(std::mem::size_of::<TokenElevation>() == 4);
};

/// 令牌的完整性级别（RID）。
///
/// # Safety
/// `token` 是有 TOKEN_QUERY 权限的有效令牌句柄。
unsafe fn token_integrity(token: Handle) -> Option<u32> {
    // SAFETY: 第一次只问大小；第二次用按 8 字节对齐、足够大的缓冲区；读出的 SID 指针指向缓冲区内部。
    unsafe {
        let mut need = 0u32;
        GetTokenInformation(
            token,
            TOKEN_INTEGRITY_LEVEL_CLASS,
            std::ptr::null_mut(),
            0,
            &mut need,
        );
        if (need as usize) < std::mem::size_of::<TokenMandatoryLabel>() || need > 4096 {
            return None;
        }
        let mut buf = vec![0u64; (need as usize).div_ceil(8)];
        if GetTokenInformation(
            token,
            TOKEN_INTEGRITY_LEVEL_CLASS,
            buf.as_mut_ptr().cast(),
            (buf.len() * 8) as u32,
            &mut need,
        ) == 0
        {
            return None;
        }
        let label = &*(buf.as_ptr() as *const TokenMandatoryLabel);
        let sid = label.label.sid;
        if sid.is_null() {
            return None;
        }
        let count = GetSidSubAuthorityCount(sid);
        if count.is_null() || *count == 0 {
            return None;
        }
        let rid = GetSidSubAuthority(sid, u32::from(*count) - 1);
        (!rid.is_null()).then(|| *rid)
    }
}

/// 令牌是否已提升（以管理员身份运行）。
///
/// # Safety
/// 同上。
unsafe fn token_elevated(token: Handle) -> Option<bool> {
    let mut e = TokenElevation {
        token_is_elevated: 0,
    };
    let mut len = 0u32;
    // SAFETY: 缓冲区就是 e，大小与结构体一致。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_ELEVATION_CLASS,
            (&mut e as *mut TokenElevation).cast(),
            std::mem::size_of::<TokenElevation>() as u32,
            &mut len,
        )
    };
    (ok != 0).then_some(e.token_is_elevated != 0)
}

/// 本进程的（完整性级别，是否已提升）。
fn self_token_info() -> (Option<u32>, Option<bool>) {
    let mut tok: Handle = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess 返回伪句柄，不用关；令牌句柄用完即关。
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return (None, None);
        }
        let r = (token_integrity(tok), token_elevated(tok));
        CloseHandle(tok);
        r
    }
}

/// 进程句柄对应的程序文件名（只要文件名）。
fn image_file_name(h: Handle) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: 缓冲区和长度匹配。
    let ok = unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) } != 0;
    if !ok {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    full.rsplit(['\\', '/']).next().map(str::to_string)
}

/// 前台窗口所属进程的完整性级别。
fn foreground_facts() -> crate::core::input_guard::Foreground {
    use crate::core::input_guard::Foreground;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    // SAFETY: 普通的 Win32 调用；每个打开的句柄都在离开前关闭；错误码在失败的调用之后立即读取。
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd == 0 {
            return Foreground::None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return Foreground::Failed;
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(ERROR_ACCESS_DENIED) => Foreground::AccessDenied { exe: None },
                _ => Foreground::Failed,
            };
        }
        let mut tok: Handle = std::ptr::null_mut();
        let opened = OpenProcessToken(h, TOKEN_QUERY, &mut tok) != 0;
        let err = (!opened).then(|| std::io::Error::last_os_error().raw_os_error());
        let exe = image_file_name(h);
        let r = if opened {
            let lvl = token_integrity(tok);
            CloseHandle(tok);
            match lvl {
                Some(level) => Foreground::Level { level, exe },
                None => Foreground::Failed,
            }
        } else if err == Some(Some(ERROR_ACCESS_DENIED)) {
            Foreground::AccessDenied { exe }
        } else {
            Foreground::Failed
        };
        CloseHandle(h);
        r
    }
}

/// 当前输入桌面的名字。
fn desktop_facts() -> crate::core::input_guard::InputDesktop {
    use crate::core::input_guard::InputDesktop;
    const DESKTOP_READOBJECTS: u32 = 0x0001;
    const UOI_NAME: i32 = 2;
    // SAFETY: 普通的 Win32 调用；缓冲区长度按字节传；桌面句柄用完即关；错误码在失败后立即读取。
    unsafe {
        let d = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if d.is_null() {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(ERROR_ACCESS_DENIED) => InputDesktop::AccessDenied,
                _ => InputDesktop::Failed,
            };
        }
        let mut buf = [0u16; 256];
        let mut need = 0u32;
        let ok = GetUserObjectInformationW(
            d,
            UOI_NAME,
            buf.as_mut_ptr().cast(),
            (buf.len() * 2) as u32,
            &mut need,
        ) != 0;
        CloseDesktop(d);
        if !ok {
            return InputDesktop::Failed;
        }
        let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        InputDesktop::Name(String::from_utf16_lossy(&buf[..end]))
    }
}

/// 查一次：本进程的权限、前台窗口所属进程的权限、当前的输入桌面。开销很小（几次系统调用）。
pub fn input_probe() -> Option<crate::core::input_guard::InputFacts> {
    let (self_level, self_elevated) = self_token_info();
    Some(crate::core::input_guard::InputFacts {
        self_level,
        self_elevated,
        foreground: foreground_facts(),
        desktop: desktop_facts(),
    })
}

// ---------------------------------------------------------------- 以管理员身份重新启动
//
// - `HINSTANCE ShellExecuteW(HWND hwnd, LPCWSTR lpOperation, LPCWSTR lpFile, LPCWSTR lpParameters,
//   LPCWSTR lpDirectory, INT nShowCmd)`（shell32）：返回值大于 32 才是成功；否则是错误值，
//   这时 GetLastError 给出原因，用户在权限确认框里点“否”时是 ERROR_CANCELLED（1223）。
// - 文档要求调用前初始化 COM：`HRESULT CoInitializeEx(LPVOID pvReserved, DWORD dwCoInit)`，
//   `void CoUninitialize(void)`（ole32）。只在新开的线程里做，不影响别的线程。

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteW(
        hwnd: isize,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show_cmd: i32,
    ) -> isize;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *mut std::ffi::c_void, co_init: u32) -> i32;
    fn CoUninitialize();
}

/// （能否以管理员身份重新启动，是否正以管理员身份运行）。
pub fn admin_status() -> (bool, bool) {
    (true, self_token_info().1 == Some(true))
}

/// 以管理员身份重新启动本程序（参数见 `platform::relaunch_args`）。会弹出系统的权限确认框，
/// 等用户回答后才返回。成功只表示新实例已经启动。
pub fn relaunch_as_admin(args: &[std::ffi::OsString]) -> Result<(), super::RelaunchError> {
    use super::RelaunchError;
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const SW_SHOWNORMAL: i32 = 1;
    const ERROR_CANCELLED: i32 = 1223;
    let exe = std::env::current_exe()
        .map_err(|e| RelaunchError::Failed(format!("找不到本程序的位置：{e}")))?;
    let wide = |s: &std::ffi::OsStr| -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().chain(Some(0)).collect()
    };
    let file = wide(exe.as_os_str());
    let params = wide(std::ffi::OsStr::new(&super::windows_command_line(args)));
    let verb = wide(std::ffi::OsStr::new("runas"));
    let r = std::thread::spawn(move || {
        // SAFETY: 字符串都以 0 结尾、在调用期间有效；COM 只在这个新线程里初始化和释放。
        unsafe {
            let hr = CoInitializeEx(
                std::ptr::null_mut(),
                COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
            );
            let ret = ShellExecuteW(
                0,
                verb.as_ptr(),
                file.as_ptr(),
                params.as_ptr(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
            // 紧接着读错误码（之后的调用可能改掉它）。
            let err = std::io::Error::last_os_error();
            if hr >= 0 {
                CoUninitialize();
            }
            (ret, err)
        }
    })
    .join()
    .map_err(|_| RelaunchError::Failed("启动新实例的线程出了意外".into()))?;
    let (ret, err) = r;
    if ret > 32 {
        return Ok(());
    }
    if err.raw_os_error() == Some(ERROR_CANCELLED) {
        return Err(RelaunchError::Cancelled);
    }
    Err(RelaunchError::Failed(format!(
        "系统没能启动它（返回值 {ret}，{err}）"
    )))
}
