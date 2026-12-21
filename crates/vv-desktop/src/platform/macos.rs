//! macOS。
//!
//! 正式发给用户的是应用包 `vv远程.app`（由 `scripts/package-mac.sh` 生成），官方的 Moonlight.app
//! 和 Sunshine.app 都原样放在包内的 `Contents/Helpers/` 里。
//!
//! Sunshine 的“录屏”“辅助功能”等系统权限要记在它自己的开发者签名名下才好用：系统设置里显示
//! Sunshine，升级 vv远程 之后不用重新授权。vv远程 自己只有临时签名，权限记在它名下的话每次升级都失效。
//! 为此要同时做到两件事（2026-12-08 在 macOS 27 上对照系统的权限日志确认）：
//! - 经 `open` 启动它，而不是当作子进程直接启动（子进程的权限算在启动它的程序头上）；
//!   标准输入接一个命名管道（FIFO），见 `docs/技术说明.md`“在同一台 Mac 上单机测试”。
//! - 它不能位于 vv远程.app 里面：放在别的应用包里的程序，即使经 `open` 启动，权限也算在外层应用头上
//!   （日志里 `subject=com.vvremote.desktop`）。所以“允许控制本机”时先把包里的 Sunshine.app 原样拷到
//!   包外的固定位置（[`prepare_sunshine`]），从那里启动（日志里 `subject=dev.lizardbyte.app.Sunshine`）。

use std::ffi::CString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use super::FontCandidate;
use crate::core::child::{ChildCtl, ExitInfo, ProcessSpec, SpawnFn, Spawned, spawn};

/// 请一个图形界面程序正常退出：发 SIGTERM（Moonlight 收到后会正常收尾并打印统计）。
pub fn request_close(pid: u32) -> bool {
    // SAFETY: 向我们自己启动的进程发信号。
    unsafe { libc::kill(pid as i32, libc::SIGTERM) == 0 }
}

/// 随附的程序在本程序应用包里的位置（相对 `vv远程.app/Contents/`）。
/// 放在 `Helpers/` 而不是 `Resources/`：苹果的代码签名规范要求包内的其它程序放在这类位置，
/// 外层签名时把它当作“嵌套代码”记录，不会改动它自己的开发者签名。
const BUNDLED_MOONLIGHT: &str = "Helpers/Moonlight.app/Contents/MacOS/Moonlight";
const BUNDLED_SUNSHINE: &str = "Helpers/Sunshine.app/Contents/MacOS/Sunshine";
const SYSTEM_MOONLIGHT: &str = "/Applications/Moonlight.app/Contents/MacOS/Moonlight";
const SYSTEM_SUNSHINE: &str = "/Applications/Sunshine.app/Contents/MacOS/Sunshine";

/// 本程序可执行文件的位置：原样的和解析过符号链接的（可能相同）。
///
/// 应用被系统“转移”（App Translocation：从下载位置直接打开、没有拖进“应用程序”时，系统把整个应用包
/// 映射到一个随机的只读路径上运行）时，这里拿到的就是那个随机路径；包里的其它文件也在同一个映射里，
/// 所以按相对位置找随附程序照样成立。
fn exe_paths() -> Vec<PathBuf> {
    let Ok(exe) = std::env::current_exe() else {
        return Vec::new();
    };
    let mut v = vec![exe.clone()];
    if let Ok(real) = exe.canonicalize()
        && real != exe
    {
        v.push(real);
    }
    v
}

/// 可执行文件 `exe` 如果位于 `<某某>.app/Contents/MacOS/` 里，返回 `<某某>.app/Contents`。
fn bundle_contents(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    let is_app = bundle
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("app"));
    (macos.file_name()? == "MacOS" && contents.file_name()? == "Contents" && is_app)
        .then(|| contents.to_path_buf())
}

/// 按顺序列出候选位置：本程序应用包里的 → 可执行文件旁边的 `<名称>.app`（旧的文件夹包）→ `system`。
fn candidates(exes: &[PathBuf], in_bundle: &str, app: &str, system: &str) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for exe in exes {
        if let Some(c) = bundle_contents(exe) {
            v.push(c.join(in_bundle));
        }
    }
    for exe in exes {
        if let Some(dir) = exe.parent() {
            v.push(
                dir.join(format!("{app}.app"))
                    .join("Contents/MacOS")
                    .join(app),
            );
        }
    }
    v.push(PathBuf::from(system));
    v.dedup();
    v
}

/// 取第一个存在的候选；都不存在时取第一个（程序在应用包里时就是包内的位置，出错提示里显示它）。
fn first_existing(cands: Vec<PathBuf>, exists: impl Fn(&Path) -> bool) -> PathBuf {
    cands
        .iter()
        .find(|p| exists(p))
        .or(cands.first())
        .cloned()
        .unwrap_or_default()
}

/// 本程序是否在应用包里运行。
fn running_in_bundle() -> bool {
    exe_paths().iter().any(|e| bundle_contents(e).is_some())
}

/// 应用是否正被系统“转移”到随机路径上运行（见 `exe_paths`）。
fn is_translocated(exe: &Path) -> bool {
    exe.to_string_lossy().contains("/AppTranslocation/")
}

pub fn default_sunshine() -> PathBuf {
    first_existing(
        candidates(&exe_paths(), BUNDLED_SUNSHINE, "Sunshine", SYSTEM_SUNSHINE),
        Path::is_file,
    )
}

pub fn default_moonlight() -> PathBuf {
    first_existing(
        candidates(
            &exe_paths(),
            BUNDLED_MOONLIGHT,
            "Moonlight",
            SYSTEM_MOONLIGHT,
        ),
        Path::is_file,
    )
}

pub fn missing_sunshine_message(p: &Path) -> String {
    if running_in_bundle() {
        format!(
            "找不到 vv远程 自带的画面服务 Sunshine（{}）。0.3.1 及更早的 Mac 版不带它，\
             只能用来控制别的电脑；请下载并安装新版的 vv远程（把新的 vv远程 拖进“应用程序”文件夹，\
             替换旧的）。如果你在设置里填写过 Sunshine 的位置，请检查或清空它。",
            p.display()
        )
    } else {
        format!(
            "找不到画面服务 Sunshine（{}）。开发测试时请把 Sunshine.app 装进“应用程序”文件夹，\
             或在设置里填写它的位置。",
            p.display()
        )
    }
}

pub fn missing_moonlight_message(p: &Path) -> String {
    format!(
        "找不到 vv远程 自带的画面程序 Moonlight（{}）。vv远程 可能没有安装完整，\
         请重新下载并安装 vv远程（把新的 vv远程 拖进“应用程序”文件夹，替换旧的）。\
         如果你在设置里填写过 Moonlight 的位置，请检查或清空它。",
        p.display()
    )
}

pub fn computer_name() -> Option<String> {
    std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn configure_command(cmd: &mut tokio::process::Command) {
    // 自成一个进程组：终端里按 Ctrl+C 时不直接打到子进程，由我们按顺序关闭。
    cmd.process_group(0);
}

pub fn check_sunshine_folder(_program: &Path) -> Result<(), String> {
    Ok(())
}

/// 环境变量（测试用）：包里的 Sunshine 装到哪个文件夹，代替默认的位置。
pub const ENV_SUNSHINE_INSTALL_DIR: &str = "VV_SUNSHINE_INSTALL_DIR";

/// 包里的 Sunshine 装到哪个文件夹：`~/Library/Application Support/vvremote`。
/// 不随数据目录变（测试时换数据目录不用每次再拷一份），路径里也没有中文。
fn standalone_dir() -> Option<PathBuf> {
    if let Some(d) =
        std::env::var_os(ENV_SUNSHINE_INSTALL_DIR).filter(|s| !s.is_empty() && !super::env_locked())
    {
        return Some(PathBuf::from(d));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support/vvremote"))
}

/// `program` 如果是放在另一个应用包里面的 `<某某>.app/Contents/MacOS/<程序>`，返回里面那个 `<某某>.app`。
fn nested_bundle(program: &Path) -> Option<PathBuf> {
    let inner = bundle_contents(program)?.parent()?.to_path_buf();
    let is_app = |p: &Path| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("app"));
    inner.parent()?.ancestors().any(is_app).then_some(inner)
}

/// 用来判断两份应用包是不是同一个版本：Info.plist、签名里的资源清单（含包内每个文件的摘要）、
/// 主程序的大小。读不出来时为 `None`。
fn bundle_fingerprint(
    bundle: &Path,
    exe_name: &std::ffi::OsStr,
) -> Option<(Vec<u8>, Vec<u8>, u64)> {
    let c = bundle.join("Contents");
    Some((
        std::fs::read(c.join("Info.plist")).ok()?,
        std::fs::read(c.join("_CodeSignature/CodeResources")).ok()?,
        std::fs::metadata(c.join("MacOS").join(exe_name))
            .ok()?
            .len(),
    ))
}

/// 把应用包 `src` 原样装到 `dir` 里（已有同一个版本时什么都不做），返回装好的那份里的程序路径。
/// 用系统的 `ditto` 拷：保留符号链接、扩展属性和代码签名需要的一切。先拷到临时名字再改名，
/// 中途失败不会留下半份。
fn install_standalone(src: &Path, dir: &Path, program: &Path) -> Result<PathBuf, String> {
    let (Some(name), Some(exe_name)) = (src.file_name(), program.file_name()) else {
        return Err(format!("画面服务的位置不对：{}", program.display()));
    };
    let dst = dir.join(name);
    let dst_exe = dst.join("Contents/MacOS").join(exe_name);
    let want = bundle_fingerprint(src, exe_name);
    if want.is_some() && bundle_fingerprint(&dst, exe_name) == want {
        return Ok(dst_exe);
    }
    tracing::info!("把自带的画面服务装到 {}", dst.display());
    let fail = |what: &str, e: &dyn std::fmt::Display| {
        format!(
            "准备画面服务时{what}失败（{}）：{e}。请确认磁盘还有空间，然后重新打开“允许控制本机”。",
            dir.display()
        )
    };
    std::fs::create_dir_all(dir).map_err(|e| fail("建立文件夹", &e))?;
    let tag = std::process::id();
    let with_suffix = |s: &str| {
        let mut n = std::ffi::OsString::from(".");
        n.push(name);
        n.push(format!(".{s}-{tag}"));
        dir.join(n)
    };
    let tmp = with_suffix("new");
    let _ = std::fs::remove_dir_all(&tmp);
    let copied = std::process::Command::new("/usr/bin/ditto")
        .arg(src)
        .arg(&tmp)
        .output();
    match copied {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(fail("拷贝", &String::from_utf8_lossy(&o.stderr).trim()));
        }
        Err(e) => return Err(fail("拷贝", &e)),
    }
    if dst.exists() {
        let old = with_suffix("old");
        let _ = std::fs::remove_dir_all(&old);
        std::fs::rename(&dst, &old).map_err(|e| fail("替换旧版本", &e))?;
        let _ = std::fs::remove_dir_all(&old);
    }
    std::fs::rename(&tmp, &dst).map_err(|e| fail("改名", &e))?;
    Ok(dst_exe)
}

/// 已经装到包外的 Sunshine.app（[`prepare_sunshine`] 装的那份）；还没装过时为 `None`。
pub fn installed_sunshine_bundle() -> Option<PathBuf> {
    let p = standalone_dir()?.join("Sunshine.app");
    p.is_dir().then_some(p)
}

/// 系统设置里对应页面的地址。
fn privacy_url(pane: super::PrivacyPane) -> &'static str {
    match pane {
        super::PrivacyPane::Accessibility => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        }
        super::PrivacyPane::ScreenCapture => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        }
    }
}

/// 打开“系统设置 → 隐私与安全性”里的那一页。
pub fn open_privacy_settings(pane: super::PrivacyPane) {
    let _ = std::process::Command::new("/usr/bin/open")
        .arg(privacy_url(pane))
        .spawn();
}

/// 启动 Sunshine 前的准备：`program` 在 vv远程.app 里面时，把它所在的 Sunshine.app 装到包外
/// （原因见本文件开头），返回装好的那份；别处的 Sunshine（“应用程序”里的、设置里填的、测试用的假程序）
/// 原样返回。会拷约 90 MB 的文件（只在第一次和升级后），要在阻塞线程里调用。
pub fn prepare_sunshine(program: &Path) -> Result<PathBuf, String> {
    let Some(src) = nested_bundle(program) else {
        return Ok(program.to_path_buf());
    };
    let dir = standalone_dir().ok_or("找不到用户目录")?;
    install_standalone(&src, &dir, program)
}

pub fn sunshine_extra_config() -> Vec<(&'static str, &'static str)> {
    Vec::new()
}

pub fn moonlight_workdir(_data_dir: &Path) -> Result<Option<PathBuf>, String> {
    // macOS 上直接用已安装的 Moonlight 的普通设置。
    Ok(None)
}

pub fn attach_parent_console() {}

/// 上次遗留的 Sunshine（例如本程序崩溃后）：确认进程名后结束它。
pub fn kill_stale_sunshine(pid_file: &Path) {
    let Some(pid) = std::fs::read_to_string(pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
    else {
        return;
    };
    let cmd = ps()
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    if cmd.contains("unshine") {
        tracing::warn!("结束上次遗留的 Sunshine（pid {pid}）");
        // SAFETY: 向确认过的进程号发信号。
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let _ = std::fs::remove_file(pid_file);
    // 没记下进程号的残留（例如系统的确认框还没点、我们已经等超时，之后它才真正启动）：
    // 按“用的是这个数据目录里的配置文件”再找一遍。
    if let Some(dir) = pid_file.parent() {
        let marker = dir.join("sunshine.conf").to_string_lossy().to_string();
        for _ in 0..4 {
            let Some(pid) =
                find_pid_matching(None, "/Sunshine.app/Contents/MacOS/Sunshine ", &marker)
            else {
                break;
            };
            tracing::warn!("结束上次遗留的 Sunshine（pid {pid}，没有记下进程号的）");
            signal(Some(pid), libc::SIGKILL);
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

/// 程序在 .app 包里时经 `open` 启动，否则直接启动（例如测试用的假程序）。
pub fn sunshine_spawner(program: &Path) -> SpawnFn {
    let s = program.to_string_lossy().to_string();
    // 取最后一个：Sunshine 将来放进 vv远程.app 里时，路径里有两层 `.app`。
    match s.rfind(".app/Contents/MacOS/") {
        Some(i) => {
            let bundle = PathBuf::from(&s[..i + 4]);
            let exe = program.to_path_buf();
            Arc::new(move |spec: &ProcessSpec| spawn_via_open(spec, &bundle, &exe))
        }
        None => Arc::new(spawn),
    }
}

fn mkfifo(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    if let Ok(m) = std::fs::metadata(path) {
        if m.file_type().is_fifo() {
            return Ok(());
        }
        std::fs::remove_file(path)?;
    }
    let c = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: c 是合法的 C 字符串。
    if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `ps` 命令。从访达打开的应用没有 `LANG` 等语言环境变量，这时 `ps` 会把路径里的中文
/// （例如 `vv远程.app`）转义成 `M-fM-5…` 这样的形式，和真实路径对不上；所以明确指定 UTF-8。
fn ps() -> std::process::Command {
    let mut c = std::process::Command::new("/bin/ps");
    c.env("LC_ALL", "en_US.UTF-8");
    c
}

/// `exe` 是 `…/<某某>.app/Contents/MacOS/<程序>` 时，返回 `/<某某>.app/Contents/MacOS/<程序> `
/// （前面带斜杠、后面带空格），用来在命令行里认出“同一个应用包里的同一个程序”而不管它在哪个文件夹。
fn bundle_tail(exe: &Path) -> Option<String> {
    let contents = bundle_contents(exe)?;
    let bundle = contents
        .parent()?
        .file_name()?
        .to_string_lossy()
        .to_string();
    let name = exe.file_name()?.to_string_lossy().to_string();
    Some(format!("/{bundle}/Contents/MacOS/{name} "))
}

/// 一行 `ps` 输出（`进程号 命令行`）是不是要找的进程：命令行以 `exe` 开头，或者含有 `tail`
/// （见 [`bundle_tail`]），并且参数里含有 `marker`。
fn ps_line_matches(line: &str, exe: Option<&str>, tail: Option<&str>, marker: &str) -> Option<u32> {
    let (pid, cmd) = line.trim_start().split_once(' ')?;
    let is_program =
        exe.is_some_and(|e| cmd.starts_with(e)) || tail.is_some_and(|t| cmd.contains(t));
    (is_program && cmd.contains(marker))
        .then(|| pid.parse().ok())
        .flatten()
}

fn find_pid_matching(exe: Option<&str>, tail: &str, marker: &str) -> Option<u32> {
    let out = ps().args(["-axo", "pid=,command="]).output().ok()?;
    let tail = (!tail.is_empty()).then_some(tail);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| ps_line_matches(l, exe, tail, marker))
}

/// 在 `ps` 的输出里找程序 `exe`、且参数里含有 `marker` 的进程。
///
/// 不要求路径和 `exe` 一模一样：带隔离属性（从网上下载）的应用，系统可能把它“转移”到一个随机路径上
/// 运行，这时命令行里是那个随机路径，但末尾的 `<某某>.app/Contents/MacOS/<程序>` 不变。
fn find_pid(exe: &Path, marker: &str) -> Option<u32> {
    let tail = bundle_tail(exe).unwrap_or_default();
    find_pid_matching(Some(exe.to_string_lossy().as_ref()), &tail, marker)
}

fn signal(pid: Option<u32>, sig: i32) {
    if let Some(p) = pid {
        // SAFETY: 向我们自己启动的进程发信号。
        unsafe {
            libc::kill(p as i32, sig);
        }
    }
}

/// `open -W -n -g -a <包> --stdin <FIFO> --stdout <日志> --stderr <日志> --args <参数…>`。
/// `open -W` 在程序退出时才返回，用它判断 Sunshine 是否退出；进程号从 `ps` 里找。
fn spawn_via_open(spec: &ProcessSpec, bundle: &Path, exe: &Path) -> io::Result<Spawned> {
    let out = spec
        .output
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("vv-sunshine.log"));
    let dir = out
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&dir)?;
    let fifo = dir.join("pin.fifo");
    mkfifo(&fifo)?;
    // 以读写方式打开：不会阻塞，也让 Sunshine 那一端永远读不到“文件结束”。
    let mut writer = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&out)?;
    let mut cmd = tokio::process::Command::new("/usr/bin/open");
    cmd.arg("-W")
        .arg("-n")
        .arg("-g")
        .arg("-a")
        .arg(bundle)
        .arg("--stdin")
        .arg(&fifo)
        .arg("--stdout")
        .arg(&out)
        .arg("--stderr")
        .arg(&out)
        .arg("--args")
        .args(&spec.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    configure_command(&mut cmd);
    let mut child = cmd.spawn()?;
    crate::core::child::register_pid("open", child.id());
    // 第一个参数是我们的配置文件路径，用它认出“我们的” Sunshine。
    let marker = spec
        .args
        .first()
        .map(|a| a.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut pid = None;
    for _ in 0..50 {
        pid = find_pid(exe, &marker);
        if pid.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    tracing::info!("经 open 启动 Sunshine（pid {pid:?}）：{}", spec.display());
    crate::core::child::register_pid("Sunshine", pid);
    if pid.is_none() {
        tracing::warn!("没有找到经 open 启动的 Sunshine 进程");
    }
    let (exit_tx, exit_rx) = watch::channel(None);
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ChildCtl>();
    let exe = exe.to_path_buf();
    tokio::spawn(async move {
        let mut ctl_open = true;
        let mut pid = pid;
        loop {
            tokio::select! {
                st = child.wait() => {
                    let info = match st {
                        Ok(_) => ExitInfo::other("Sunshine 已退出"),
                        Err(e) => ExitInfo::other(format!("等待进程失败：{e}")),
                    };
                    tracing::info!("Sunshine（经 open 启动，pid {pid:?}）已退出");
                    let _ = exit_tx.send(Some(info));
                    break;
                }
                c = ctl_rx.recv(), if ctl_open => {
                    if pid.is_none() {
                        pid = find_pid(&exe, &marker);
                    }
                    match c {
                        None => {
                            ctl_open = false;
                            signal(pid, libc::SIGKILL);
                            let _ = child.start_kill();
                        }
                        Some(ChildCtl::Kill) => {
                            signal(pid, libc::SIGKILL);
                            let _ = child.start_kill();
                        }
                        Some(ChildCtl::Terminate) => {
                            if pid.is_some() {
                                signal(pid, libc::SIGTERM);
                            } else {
                                let _ = child.start_kill();
                            }
                        }
                        Some(ChildCtl::Write(text, tx)) => {
                            let r = writer.write_all(text.as_bytes()).and_then(|_| writer.flush());
                            let _ = tx.send(r);
                        }
                    }
                }
            }
        }
    });
    Ok(Spawned::from_parts(pid, exit_rx, ctl_tx))
}

pub fn cjk_fonts() -> Vec<FontCandidate> {
    let f = |p: &str, index: u32, bold: bool| FontCandidate {
        path: PathBuf::from(p),
        index,
        bold,
        fallback: false,
        y_offset_factor: 0.1,
    };
    // 序号来自字体文件的 name 表：Hiragino Sans GB 的 0 = W3、2 = W6；STHeiti 的 1 = 简体（SC）。
    vec![
        f("/System/Library/Fonts/PingFang.ttc", 0, false),
        f("/System/Library/Fonts/Hiragino Sans GB.ttc", 0, false),
        f("/System/Library/Fonts/STHeiti Light.ttc", 1, false),
        f("/System/Library/Fonts/Hiragino Sans GB.ttc", 2, true),
        f("/System/Library/Fonts/STHeiti Medium.ttc", 1, true),
        FontCandidate {
            path: PathBuf::from("/System/Library/Fonts/AppleSDGothicNeo.ttc"),
            index: 0,
            bold: false,
            fallback: true,
            y_offset_factor: 0.0,
        },
    ]
}

fn autostart_plist() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Library/LaunchAgents/com.vvremote.desktop.plist"))
}

/// 开机自启登记的程序路径（plist 里的）；没有登记或读不出来时为 `None`。
pub fn registered_autostart_program() -> Option<String> {
    let text = std::fs::read_to_string(autostart_plist()?).ok()?;
    super::plist_program(&text)
}

/// 能不能把 `exe` 登记为开机自启：被系统“转移”到临时路径运行时不能。
pub fn can_register_autostart(exe: &Path) -> bool {
    !is_translocated(exe)
}

/// 登录时自动启动：写 `~/Library/LaunchAgents/` 下的 plist（下次登录生效）。
pub fn set_autostart(enable: bool) -> Result<(), String> {
    let path = autostart_plist().ok_or("找不到用户目录")?;
    if !enable {
        match std::fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("无法删除 {}：{e}", path.display())),
        }
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // 被系统“转移”时的路径是临时的，下次登录时已不存在，写进去也启动不了。
    if is_translocated(&exe) {
        return Err(
            "vv远程 现在是从下载的位置直接打开的，这样设置开机自动启动不会生效。\
                    请先把 vv远程 拖进“应用程序”文件夹，从那里重新打开，再开启这个选项。"
                .into(),
        );
    }
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.vvremote.desktop</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>--autostart</string></array>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
"#,
        esc(&exe.to_string_lossy())
    );
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, plist).map_err(|e| format!("无法写入 {}：{e}", path.display()))
}

pub fn pid_alive(pid: u32) -> bool {
    super::unix_pid_alive(pid)
}

pub fn os_description() -> String {
    let get = |k: &str| {
        std::process::Command::new("/usr/bin/sw_vers")
            .arg(k)
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    };
    format!(
        "{} {}（内部版本 {}，{}）",
        get("-productName"),
        get("-productVersion"),
        get("-buildVersion"),
        std::env::consts::ARCH
    )
}

/// 显卡名称（`system_profiler` 约需一秒）。
pub fn gpu_names() -> Vec<String> {
    let out = std::process::Command::new("/usr/sbin/system_profiler")
        .arg("SPDisplaysDataType")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    out.lines()
        .filter_map(|l| l.trim().strip_prefix("Chipset Model:"))
        .map(|s| s.trim().to_string())
        .collect()
}

/// 自检用的会合服务器程序：与 vvremote 在同一个文件夹（cargo 的 target 目录）。
pub fn default_server_bin() -> PathBuf {
    super::exe_dir().join("vv-server")
}

/// 用系统默认浏览器打开网址（只用于程序里写死的地址，例如下载页）。
pub fn open_url(url: &str) {
    let _ = std::process::Command::new("/usr/bin/open").arg(url).spawn();
}

pub fn open_folder(path: &Path) {
    let _ = std::process::Command::new("/usr/bin/open")
        .arg(path)
        .spawn();
}

/// 在访达里打开文件所在的文件夹并选中它（不打开文件本身）。
pub fn reveal_file(path: &Path) {
    let _ = std::process::Command::new("/usr/bin/open")
        .arg("-R")
        .arg(path)
        .spawn();
}

// ---------------------------------------------------------------- 剪贴板

/// macOS 的剪贴板（NSPasteboard 的“通用”剪贴板）。
///
/// 关于 macOS 的剪贴板隐私（SDK 头文件 NSPasteboard.h 里 `NSPasteboardAccessBehavior` 的说明）：
/// 程序在没有用户操作的情况下读取通用剪贴板的**内容**时，系统默认会询问用户（`accessBehavior`
/// 为“默认”或“询问”时）；只读变更计数（`changeCount`）、内容类型（`types`）不算读取内容。
/// 2026-12-04 在 macOS 27.0（26A425）上实测：命令行程序和一个从没运行过的新应用包，
/// `accessBehavior` 都报告“总是允许”（2），后台读取文字没有弹出任何询问，系统日志里也只有一行
/// “data requested for type public.utf8-plain-text”，没有权限检查的记录。所以：
/// - 只在变更计数变了（用户刚复制过）时才读一次内容，从不定时读；
/// - 用户在系统设置里选了“拒绝”时（`accessBehavior` 为 3）不读，报告 [`ClipRead::Denied`]；
/// - “默认”“询问”时照常读：每次复制最多触发一次系统询问，用户可以选择允许。
pub struct MacClipboard;

/// `NSPasteboardAccessBehavior` 的取值。
const ACCESS_ALWAYS_DENY: isize = 3;

/// 密码管理器等用来标记“不要被别的程序记录”的类型（http://nspasteboard.org）。
const CONCEALED_TYPES: [&str; 2] = [
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.TransientType",
];

impl vv_agent::ClipboardAccess for MacClipboard {
    fn change_count(&self) -> Option<u64> {
        objc2::rc::autoreleasepool(|_| {
            let pb = objc2_app_kit::NSPasteboard::generalPasteboard();
            Some(pb.changeCount() as u64)
        })
    }

    fn read_text(&self) -> Result<vv_agent::ClipRead, String> {
        use vv_agent::ClipRead;
        objc2::rc::autoreleasepool(|_| {
            let pb = objc2_app_kit::NSPasteboard::generalPasteboard();
            if pb.accessBehavior().0 == ACCESS_ALWAYS_DENY {
                return Ok(ClipRead::Denied);
            }
            let types: Vec<String> = pb
                .types()
                .map(|a| a.iter().map(|t| t.to_string()).collect())
                .unwrap_or_default();
            if types.iter().any(|t| CONCEALED_TYPES.contains(&t.as_str())) {
                return Ok(ClipRead::Concealed);
            }
            // SAFETY: NSPasteboardTypeString 是 AppKit 导出的常量。
            let ty = unsafe { objc2_app_kit::NSPasteboardTypeString };
            Ok(match pb.stringForType(ty) {
                Some(s) => ClipRead::Text(s.to_string()),
                None => ClipRead::NotText,
            })
        })
    }

    fn write_text(&self, text: &str) -> Result<(), String> {
        objc2::rc::autoreleasepool(|_| {
            let pb = objc2_app_kit::NSPasteboard::generalPasteboard();
            pb.clearContents();
            // SAFETY: 同上。
            let ty = unsafe { objc2_app_kit::NSPasteboardTypeString };
            if pb.setString_forType(&objc2_foundation::NSString::from_str(text), ty) {
                Ok(())
            } else {
                Err("系统没有接受写入".into())
            }
        })
    }
}

/// 本机的剪贴板。
pub fn system_clipboard() -> Option<Arc<dyn vv_agent::ClipboardAccess>> {
    Some(Arc::new(MacClipboard))
}

// ---------------------------------------------------------------- 键盘鼠标受阻、管理员身份（只有 Windows 有）

/// macOS 上没有“前台窗口权限更高就丢弃输入”这回事（远程控制靠辅助功能权限），不检测。
pub fn input_probe() -> Option<crate::core::input_guard::InputFacts> {
    None
}

/// （能否以管理员身份重新启动，是否正以管理员身份运行）：macOS 上都不适用。
pub fn admin_status() -> (bool, bool) {
    (false, false)
}

pub fn relaunch_as_admin(_args: &[std::ffi::OsString]) -> Result<(), super::RelaunchError> {
    Err(super::RelaunchError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = "/Applications/vv远程.app/Contents/MacOS/vvremote";

    /// 用本机真正的剪贴板（单端）：读、写、只读计数不改计数、别的程序（pbcopy）写入时计数变化、
    /// 写入后别的程序（pbpaste）读得到、标记为保密的内容读成“保密”。会改动剪贴板，所以默认不运行；
    /// 手工运行前后要自己保存、恢复剪贴板的内容。不打印剪贴板内容。
    #[test]
    #[ignore = "会改动本机真正的剪贴板，只在手工验证时运行"]
    fn real_pasteboard_single_end() {
        use std::io::Write;
        use vv_agent::{ClipRead, ClipboardAccess};
        let c = MacClipboard;
        let n0 = c.change_count().expect("应能读到变更计数");
        // 读当前内容（不打印），读不改计数。
        let t = std::time::Instant::now();
        let r = c.read_text().expect("应能读取");
        println!(
            "读取当前内容：{}，用时 {:?}",
            match &r {
                ClipRead::Text(s) => format!("文字 {} 字节", s.len()),
                other => format!("{other:?}"),
            },
            t.elapsed()
        );
        assert_eq!(c.change_count(), Some(n0), "只读不应改变计数");
        // 本程序写入：计数加一，读回一样，别的程序（pbpaste）也读到一样的。
        let text = "vv远程剪贴板测试 ✓ 😀\r\n第二行\t\"引号\"";
        c.write_text(text).unwrap();
        let n1 = c.change_count().unwrap();
        assert!(n1 > n0, "{n0} → {n1}");
        assert_eq!(c.read_text().unwrap(), ClipRead::Text(text.into()));
        let out = std::process::Command::new("/usr/bin/pbpaste")
            .env("LANG", "en_US.UTF-8")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), text);
        // 别的程序（pbcopy）写入：计数变化，读到它写的。
        let mut p = std::process::Command::new("/usr/bin/pbcopy")
            .env("LANG", "en_US.UTF-8")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        p.stdin
            .take()
            .unwrap()
            .write_all("别的程序复制的".as_bytes())
            .unwrap();
        assert!(p.wait().unwrap().success());
        let n2 = c.change_count().unwrap();
        assert!(n2 > n1, "{n1} → {n2}");
        assert_eq!(
            c.read_text().unwrap(),
            ClipRead::Text("别的程序复制的".into())
        );
        // 密码管理器的写法：同时放一个 org.nspasteboard.ConcealedType。
        objc2::rc::autoreleasepool(|_| {
            let pb = objc2_app_kit::NSPasteboard::generalPasteboard();
            pb.clearContents();
            let ty = unsafe { objc2_app_kit::NSPasteboardTypeString };
            pb.setString_forType(&objc2_foundation::NSString::from_str("假装是密码"), ty);
            pb.setString_forType(
                &objc2_foundation::NSString::from_str(""),
                &objc2_foundation::NSString::from_str("org.nspasteboard.ConcealedType"),
            );
        });
        assert_eq!(c.read_text().unwrap(), ClipRead::Concealed);
        // 空的剪贴板：不是文字。
        objc2::rc::autoreleasepool(|_| {
            objc2_app_kit::NSPasteboard::generalPasteboard().clearContents();
        });
        assert_eq!(c.read_text().unwrap(), ClipRead::NotText);
        println!(
            "计数：开始 {n0}，本程序写入后 {n1}，pbcopy 写入后 {n2}，accessBehavior = {:?}",
            objc2::rc::autoreleasepool(
                |_| objc2_app_kit::NSPasteboard::generalPasteboard().accessBehavior()
            )
        );
    }

    /// 用本机真正的剪贴板跑同步引擎的单端部分：别的程序（pbcopy）复制后，引擎只看计数就发现变化、
    /// 读一次内容（这里没有对方，看不到发送；能看到的是引擎在没有对方时不读）。见 vv-agent 的测试。
    #[test]
    #[ignore = "会改动本机真正的剪贴板，只在手工验证时运行"]
    fn real_pasteboard_change_detection_is_cheap() {
        use vv_agent::ClipboardAccess;
        let c = MacClipboard;
        // 只看计数：1000 次用时（不读内容）。
        let t = std::time::Instant::now();
        let mut last = 0;
        for _ in 0..1000 {
            last = c.change_count().unwrap();
        }
        println!(
            "看 1000 次变更计数用时 {:?}（最后一次 {last}）",
            t.elapsed()
        );
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn 在进程列表里认出我们启动的程序() {
        let exe =
            "/Users/a/Library/Application Support/vvremote/Sunshine.app/Contents/MacOS/Sunshine";
        let tail = bundle_tail(Path::new(exe)).unwrap();
        assert_eq!(tail, "/Sunshine.app/Contents/MacOS/Sunshine ");
        assert_eq!(bundle_tail(Path::new("/tmp/fake-sunshine")), None);
        let marker = "/Users/a/.vv/sunshine/sunshine.conf";
        let m = |line: &str| ps_line_matches(line, Some(exe), Some(&tail), marker);
        // 原位置运行。
        assert_eq!(m(&format!("  812 {exe} {marker} -0")), Some(812));
        // 被系统转移到随机路径上运行。
        assert_eq!(
            m(&format!(
                "90211 /private/var/folders/ab/T/AppTranslocation/0A1B/d/Sunshine.app/Contents/MacOS/Sunshine {marker} -0"
            )),
            Some(90211)
        );
        // 别的数据目录的 Sunshine、用来启动它的 open、别的程序：都不是。
        assert_eq!(
            m(&format!("813 {exe} /Users/a/other/sunshine.conf -0")),
            None
        );
        assert_eq!(
            m(&format!(
                "814 /usr/bin/open -W -n -g -a /Users/a/Library/Application Support/vvremote/Sunshine.app --stdin x --args {marker} -0"
            )),
            None
        );
        assert_eq!(m(&format!("815 /usr/bin/tail -f {marker}")), None);
    }

    #[test]
    fn 认出放在别的应用包里的程序() {
        let nested =
            "/Applications/vv远程.app/Contents/Helpers/Sunshine.app/Contents/MacOS/Sunshine";
        assert_eq!(
            nested_bundle(Path::new(nested)),
            Some(PathBuf::from(
                "/Applications/vv远程.app/Contents/Helpers/Sunshine.app"
            ))
        );
        // 独立安装的、不在应用包里的：不用动。
        assert_eq!(nested_bundle(Path::new(SYSTEM_SUNSHINE)), None);
        assert_eq!(nested_bundle(Path::new("/tmp/fake-sunshine")), None);
        assert_eq!(
            prepare_sunshine(Path::new("/tmp/fake-sunshine")),
            Ok(PathBuf::from("/tmp/fake-sunshine"))
        );
    }

    /// 造一个假的应用包（放在另一个应用包里），装到包外：第一次拷，版本没变时不动，版本变了就换。
    #[test]
    fn 把包里的程序装到包外() {
        let root = std::env::temp_dir().join(format!("vv-nest-{:x}", rand::random::<u64>()));
        let src = root.join("外层.app/Contents/Helpers/Fake.app");
        let c = src.join("Contents");
        std::fs::create_dir_all(c.join("MacOS")).unwrap();
        std::fs::create_dir_all(c.join("_CodeSignature")).unwrap();
        std::fs::write(c.join("Info.plist"), "版本一").unwrap();
        std::fs::write(c.join("_CodeSignature/CodeResources"), "清单一").unwrap();
        std::fs::write(c.join("MacOS/Fake"), "程序").unwrap();
        std::os::unix::fs::symlink("MacOS", c.join("链接")).unwrap();
        let program = c.join("MacOS/Fake");
        assert_eq!(nested_bundle(&program), Some(src.clone()));

        let dir = root.join("装到这里/vvremote");
        let exe = install_standalone(&src, &dir, &program).unwrap();
        assert_eq!(exe, dir.join("Fake.app/Contents/MacOS/Fake"));
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "程序");
        assert_eq!(nested_bundle(&exe), None, "装好的那份不在任何应用包里");
        // 符号链接照原样保留（不是拷成文件夹）。
        let link = dir.join("Fake.app/Contents/链接");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // 版本没变：不重新拷（我们放进去的记号还在）。
        let mark = dir.join("Fake.app/记号");
        std::fs::write(&mark, "").unwrap();
        assert_eq!(install_standalone(&src, &dir, &program).unwrap(), exe);
        assert!(mark.exists());

        // 版本变了：换成新的，不留临时文件夹。
        std::fs::write(c.join("_CodeSignature/CodeResources"), "清单二").unwrap();
        assert_eq!(install_standalone(&src, &dir, &program).unwrap(), exe);
        assert!(!mark.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("Fake.app/Contents/_CodeSignature/CodeResources"))
                .unwrap(),
            "清单二"
        );
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("Fake.app")]);

        // 源头读不出来（例如包不完整）：报错，不动已经装好的。
        std::fs::remove_dir_all(&src).unwrap();
        assert!(install_standalone(&src, &dir, &program).is_err());
        assert!(exe.is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 认出应用包() {
        assert_eq!(
            bundle_contents(Path::new(EXE)),
            Some(PathBuf::from("/Applications/vv远程.app/Contents"))
        );
        assert_eq!(
            bundle_contents(Path::new("/Users/a/vvremote-mac/vvremote")),
            None
        );
        assert_eq!(
            bundle_contents(Path::new("/x/Contents/MacOS/vvremote")),
            None
        );
    }

    #[test]
    fn 优先用应用包里的() {
        let c = candidates(
            &[PathBuf::from(EXE)],
            BUNDLED_MOONLIGHT,
            "Moonlight",
            SYSTEM_MOONLIGHT,
        );
        let inside = PathBuf::from(
            "/Applications/vv远程.app/Contents/Helpers/Moonlight.app/Contents/MacOS/Moonlight",
        );
        assert_eq!(c.first(), Some(&inside));
        assert_eq!(c.last(), Some(&PathBuf::from(SYSTEM_MOONLIGHT)));
        // 系统的“应用程序”文件夹里也装着 Moonlight 时，仍然用包里的。
        let all = c.clone();
        assert_eq!(first_existing(all, |_| true), inside);
        // 包里的不在时退到 /Applications；都不在时显示包里的位置。
        assert_eq!(
            first_existing(c.clone(), |p| p == Path::new(SYSTEM_MOONLIGHT)),
            PathBuf::from(SYSTEM_MOONLIGHT)
        );
        assert_eq!(first_existing(c, |_| false), inside);
    }

    #[test]
    fn 被转移时按相对位置找() {
        let exe = PathBuf::from(
            "/private/var/folders/ab/cd/T/AppTranslocation/0A1B/d/vv远程.app/Contents/MacOS/vvremote",
        );
        assert!(is_translocated(&exe));
        let c = candidates(&[exe], BUNDLED_MOONLIGHT, "Moonlight", SYSTEM_MOONLIGHT);
        assert!(
            c[0].starts_with("/private/var/folders/ab/cd/T/AppTranslocation/0A1B/d/vv远程.app")
        );
        assert!(!is_translocated(Path::new(EXE)));
    }

    #[test]
    fn 旧的文件夹包() {
        let exe = PathBuf::from("/Users/a/Desktop/vvremote-mac/vvremote");
        let c = candidates(&[exe], BUNDLED_MOONLIGHT, "Moonlight", SYSTEM_MOONLIGHT);
        assert_eq!(
            c[0],
            PathBuf::from("/Users/a/Desktop/vvremote-mac/Moonlight.app/Contents/MacOS/Moonlight")
        );
        assert_eq!(c.len(), 2);
    }
}
