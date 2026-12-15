//! 其它系统（Linux 等）：不是产品目标，只保证能编译、能用于开发测试。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::FontCandidate;
use crate::core::child::{SpawnFn, spawn};

pub fn request_close(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: 向我们自己启动的进程发信号。
        unsafe { libc::kill(pid as i32, libc::SIGTERM) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

pub fn default_sunshine() -> PathBuf {
    PathBuf::from("/usr/bin/sunshine")
}

pub fn default_moonlight() -> PathBuf {
    PathBuf::from("/usr/bin/moonlight")
}

pub fn missing_sunshine_message(p: &Path) -> String {
    format!(
        "找不到画面服务 Sunshine（{}），请在设置里填写它的位置。",
        p.display()
    )
}

pub fn missing_moonlight_message(p: &Path) -> String {
    format!(
        "找不到画面客户端 Moonlight（{}），请在设置里填写它的位置。",
        p.display()
    )
}

pub fn computer_name() -> Option<String> {
    std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty())
}

pub fn configure_command(cmd: &mut tokio::process::Command) {
    #[cfg(unix)]
    cmd.process_group(0);
}

/// 启动前的准备：只有 macOS 上要做事（把包里的 Sunshine 装到包外），这里原样返回。
pub fn prepare_sunshine(program: &Path) -> Result<PathBuf, String> {
    Ok(program.to_path_buf())
}

pub fn check_sunshine_folder(_program: &Path) -> Result<(), String> {
    Ok(())
}

pub fn sunshine_extra_config() -> Vec<(&'static str, &'static str)> {
    Vec::new()
}

pub fn sunshine_spawner(_program: &Path) -> SpawnFn {
    Arc::new(spawn)
}

pub fn moonlight_workdir(_data_dir: &Path) -> Result<Option<PathBuf>, String> {
    Ok(None)
}

pub fn kill_stale_sunshine(pid_file: &Path) {
    let _ = std::fs::remove_file(pid_file);
}

pub fn attach_parent_console() {}

pub fn cjk_fonts() -> Vec<FontCandidate> {
    [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    ]
    .iter()
    .map(|p| FontCandidate {
        path: PathBuf::from(p),
        index: 0,
        bold: false,
        fallback: false,
        y_offset_factor: 0.0,
    })
    .collect()
}

/// 开机自启登记的程序路径；没有登记或读不出来时为 `None`。
pub fn registered_autostart_program() -> Option<String> {
    let home = std::env::var_os("HOME")?;
    let text =
        std::fs::read_to_string(PathBuf::from(home).join(".config/autostart/vvremote.desktop"))
            .ok()?;
    super::desktop_exec_program(&text)
}

pub fn can_register_autostart(_exe: &Path) -> bool {
    true
}

pub fn set_autostart(enable: bool) -> Result<(), String> {
    let home = std::env::var_os("HOME").ok_or("找不到用户目录")?;
    let path = PathBuf::from(home).join(".config/autostart/vvremote.desktop");
    if !enable {
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    std::fs::write(
        &path,
        format!(
            "[Desktop Entry]\nType=Application\nName=vv远程\nExec=\"{}\" --autostart\n",
            exe.display()
        ),
    )
    .map_err(|e| e.to_string())
}

pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        super::unix_pid_alive(pid)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

pub fn os_description() -> String {
    format!("{}（{}）", std::env::consts::OS, std::env::consts::ARCH)
}

pub fn gpu_names() -> Vec<String> {
    Vec::new()
}

pub fn default_server_bin() -> PathBuf {
    super::exe_dir().join("vv-server")
}

/// 用系统默认浏览器打开网址（只用于程序里写死的地址，例如下载页）。
pub fn open_url(url: &str) {
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

pub fn open_folder(path: &Path) {
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

/// 打开文件所在的文件夹（不打开文件本身）。
pub fn reveal_file(path: &Path) {
    if let Some(dir) = path.parent() {
        open_folder(dir);
    }
}

/// 其它系统不同步剪贴板。
pub fn system_clipboard() -> Option<Arc<dyn vv_agent::ClipboardAccess>> {
    None
}

/// 其它系统不检测键盘鼠标是否受阻。
pub fn input_probe() -> Option<crate::core::input_guard::InputFacts> {
    None
}

/// （能否以管理员身份重新启动，是否正以管理员身份运行）：其它系统上都不适用。
pub fn admin_status() -> (bool, bool) {
    (false, false)
}

pub fn relaunch_as_admin(_args: &[std::ffi::OsString]) -> Result<(), super::RelaunchError> {
    Err(super::RelaunchError::Unsupported)
}
