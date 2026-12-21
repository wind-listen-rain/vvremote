//! Windows 系统服务（“完整安装”）里与系统无关、能在任何系统上测试的部分：名字和注册表项、目录布局、
//! 各处的访问控制（SDDL）、身份标识（SID）的校验、子进程的命令行、重新拉起的退避时间、
//! “界面是否进入后台服务方式”的判断、服务自己的日志文件。
//!
//! 真正调用系统的部分在 `platform::service_windows`（只在 Windows 上编译）。结构：
//!
//! ```text
//! 系统服务 vvremote（LocalSystem，会话 0，`vvremote.exe --headless service`）
//!   └─ 在当前控制台会话里以 SYSTEM 身份拉起 `vvremote.exe --data-dir <数据目录> --headless host-service`
//!        └─ Sunshine（同样是会话里的 SYSTEM 进程）
//! 界面（普通用户）──命名管道──> host-service
//! ```

use std::path::{Path, PathBuf};
use std::time::Duration;

/// 服务名（服务控制管理器里的键名）。
pub const SERVICE_NAME: &str = "vvremote";
/// 服务的显示名。
pub const SERVICE_DISPLAY_NAME: &str = "vv远程 后台服务";
/// 服务的说明（“服务”管理工具里显示）。
pub const SERVICE_DESCRIPTION: &str = "让这台电脑在锁屏、弹出权限确认框、停在登录界面时也能被 vv远程 控制。由 vv远程 的完整安装装上，卸载 vv远程 时一并删除。停止它之后，别人暂时不能控制这台电脑。";

/// 注册表里的登记位置（`HKEY_LOCAL_MACHINE` 下，64 位视图）。
pub const REG_KEY: &str = r"SOFTWARE\vvremote";
/// 注册表值名。
pub const REG_MODE: &str = "Mode";
pub const REG_OWNER_SID: &str = "OwnerSid";
pub const REG_INSTALL_DIR: &str = "InstallDir";
pub const REG_DATA_DIR: &str = "DataDir";
pub const REG_PIPE_NAME: &str = "PipeName";
/// `Mode` 的值：完整安装（有系统服务）。
pub const MODE_SERVICE: &str = "service";

/// `%ProgramData%` 下的文件夹名。
pub const PROGRAMDATA_SUBDIR: &str = "vvremote";
/// 服务自己的日志文件名（在 `<根>\logs` 里）。
pub const SERVICE_LOG: &str = "service.log";
/// 服务日志超过这么大时改名为 `.old` 再重新写。
pub const SERVICE_LOG_MAX: u64 = 1024 * 1024;

/// 本地系统账号（LocalSystem）。
pub const SID_SYSTEM: &str = "S-1-5-18";
/// 本机的 Administrators 组。
pub const SID_ADMINS: &str = "S-1-5-32-544";

/// 服务请后台进程正常退出后，最多等多久再强制结束。
pub const CHILD_GRACE: Duration = Duration::from_secs(20);
/// 服务向服务控制管理器报告“正在停止”时给的预计时间（要大于 [`CHILD_GRACE`] 加强制结束的时间）。
pub const STOP_WAIT_HINT: Duration = Duration::from_secs(30);
/// 系统关机前服务最多能用多久收尾（`SERVICE_CONFIG_PRESHUTDOWN_INFO`）。
pub const PRESHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------------------------
// 目录布局

/// 完整安装的数据都在 `%ProgramData%\vvremote` 下：
///
/// | 位置 | 内容 | 谁能访问 |
/// |---|---|---|
/// | `data` | 后台进程的数据目录（身份、设置、Sunshine 的凭据和日志） | 只有 SYSTEM、Administrators |
/// | `data\received` | 别人发到本机的文件 | 另加安装它的账号：只读、可删除 |
/// | `logs` | 服务自己的日志 | 另加安装它的账号：只读 |
/// | `exports` | 后台进程导出的日志压缩包 | 另加安装它的账号：只读 |
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceLayout {
    pub root: PathBuf,
}

impl ServiceLayout {
    /// `programdata` 是 `%ProgramData%`（例如 `C:\ProgramData`）。
    pub fn under(programdata: &Path) -> Self {
        Self {
            root: programdata.join(PROGRAMDATA_SUBDIR),
        }
    }

    pub fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    pub fn received(&self) -> PathBuf {
        super::host_ipc::service_receive_dir(&self.data())
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn exports(&self) -> PathBuf {
        self.root.join(super::log_export::EXPORT_DIR)
    }

    pub fn service_log(&self) -> PathBuf {
        self.logs().join(SERVICE_LOG)
    }

    /// 数据目录正好是某个布局里的 `data` 时，返回那个布局（后台进程据此找导出目录和服务日志）。
    pub fn of_data_dir(data_dir: &Path) -> Option<Self> {
        if data_dir.file_name()? != "data" {
            return None;
        }
        let root = data_dir.parent()?;
        if root.as_os_str().is_empty() {
            return None;
        }
        Some(Self {
            root: root.to_path_buf(),
        })
    }
}

/// 后台进程导出日志时：压缩包放在哪里、另外收哪些日志（压缩包里的文件夹名, 路径）。
///
/// 数据目录是完整安装布局里的 `data` 时，放到同一布局的 `exports`（安装它的账号能读，数据目录本身它读不了），
/// 另收服务自己的日志；否则（开发、测试）放在 `<数据目录>/exports`，不另收。
pub fn host_service_export_target(data_dir: &Path) -> (PathBuf, Vec<(String, PathBuf)>) {
    match ServiceLayout::of_data_dir(data_dir) {
        Some(l) => {
            let log = l.service_log();
            let old = l.logs().join(format!("{SERVICE_LOG}.old"));
            (
                l.exports(),
                vec![("service".to_string(), old), ("service".to_string(), log)],
            )
        }
        None => (data_dir.join(super::log_export::EXPORT_DIR), Vec::new()),
    }
}

// ---------------------------------------------------------------------------------------------
// 身份标识（SID）

/// 字符串形式的 SID 是否合法：`S-1-<标识机构>-<子机构>…`，标识机构是不超过 48 位的十进制数，
/// 子机构 1 到 15 个、每个是 32 位无符号十进制数，不允许前导的 `+`、空白和多余的连字符。
pub fn valid_sid(s: &str) -> bool {
    if s.len() > 200 {
        return false;
    }
    let mut parts = s.split('-');
    if parts.next() != Some("S") || parts.next() != Some("1") {
        return false;
    }
    let digits = |p: &str| !p.is_empty() && p.len() <= 15 && p.bytes().all(|b| b.is_ascii_digit());
    let Some(auth) = parts.next() else {
        return false;
    };
    if !digits(auth) || auth.parse::<u64>().map_or(true, |v| v >= 1 << 48) {
        return false;
    }
    let mut n = 0;
    for p in parts {
        if !digits(p) || p.len() > 10 || p.parse::<u64>().map_or(true, |v| v > u64::from(u32::MAX))
        {
            return false;
        }
        n += 1;
    }
    (1..=15).contains(&n)
}

/// 能不能当“安装它的账号”（owner）：格式合法，而且是一个具体的用户账号——本机或域账号
/// （`S-1-5-21-…`）、或 Microsoft Entra ID 账号（`S-1-12-1-…`）。Everyone、Users、Authenticated Users、
/// SYSTEM、Administrators 之类的组和内置账号一律不行（否则等于把通道和收到的文件开放给一大群人）。
pub fn valid_owner_sid(s: &str) -> bool {
    valid_sid(s) && (s.starts_with("S-1-5-21-") || s.starts_with("S-1-12-1-"))
}

// ---------------------------------------------------------------------------------------------
// 访问控制（SDDL）
//
// 写法说明：`D:P` 表示受保护的 DACL（不继承上级）；`(A;标志;权限;;;SID)` 是允许，`(D;…)` 是拒绝；
// 标志 `OICI` 让子文件和子文件夹继承，`IO` 表示只给子项、不作用于自己；`FA` 是文件的全部权限，`GA` 是全部权限；
// `SY` 是 SYSTEM，`BA` 是 Administrators，`NU` 是网络登录的用户。`O:BA` 把所有者设成 Administrators。

/// 管道上给 owner 的权限：`FILE_GENERIC_READ (0x120089) | FILE_WRITE_DATA (0x2) | FILE_WRITE_ATTRIBUTES (0x100)
/// | FILE_WRITE_EA (0x10)`，也就是 `FILE_GENERIC_READ | FILE_GENERIC_WRITE` 去掉 `FILE_APPEND_DATA (0x4)`。
/// 对命名管道来说 `FILE_APPEND_DATA` 就是 `FILE_CREATE_PIPE_INSTANCE`：有了它就能给同名管道再建一个服务端实例，
/// 抢在后台进程前面接住界面的连接。所以 owner 只能连、读、写，不能建实例。
pub const PIPE_CLIENT_RIGHTS: &str = "0x12019b";

/// 收到的文件夹本身给 owner 的权限：`FILE_GENERIC_READ | FILE_GENERIC_EXECUTE`（列目录、进入）。
pub const DIR_READ_RIGHTS: &str = "0x1200a9";
/// 收到的文件给 owner 的权限：读、执行，加 `DELETE (0x10000)`（可以删掉，不能新建或改写）。
pub const FILE_READ_DELETE_RIGHTS: &str = "0x1300a9";

/// 后台进程的命名管道：所有者明确设为 SYSTEM（界面据此认出它，见 [`trusted_pipe_owner`]；不写的话取建它的进程令牌里的
/// 默认所有者，结果不够确定），SYSTEM 和 Administrators 完全访问，owner 只能连接、读写（不能建实例），
/// 网络登录的一律拒绝，其他账号没有任何权限。（创建时还会加“拒绝远程客户端”和“必须是第一个实例”两个标志。）
pub fn pipe_sddl(owner: &str) -> String {
    format!("O:SYD:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;GA;;;BA)(A;;{PIPE_CLIENT_RIGHTS};;;{owner})")
}

/// `%ProgramData%\vvremote` 本身：SYSTEM、Administrators 完全控制（并传给子项）；owner 只能看这一层
/// （找到 logs、exports；不传给子项）。
pub fn root_dir_sddl(owner: &str) -> String {
    format!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;{DIR_READ_RIGHTS};;;{owner})")
}

/// 数据目录：只有 SYSTEM 和 Administrators。
pub fn data_dir_sddl() -> String {
    "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)".to_string()
}

/// 收到的文件：SYSTEM、Administrators 完全控制；owner 能列出、打开、复制走、删除，不能新建或改写
/// （防止在高权限进程写文件的文件夹里事先放好链接之类的东西）。
pub fn received_dir_sddl(owner: &str) -> String {
    format!(
        "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;{DIR_READ_RIGHTS};;;{owner})(A;OICIIO;{FILE_READ_DELETE_RIGHTS};;;{owner})"
    )
}

/// 日志、导出：SYSTEM、Administrators 完全控制；owner 只读（含子项）。
pub fn owner_read_dir_sddl(owner: &str) -> String {
    format!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;{DIR_READ_RIGHTS};;;{owner})")
}

/// 命名管道的所有者是不是可信的（SYSTEM 或 Administrators；普通用户建的管道所有者是他自己）。
pub fn trusted_pipe_owner(sid: &str) -> bool {
    sid == SID_SYSTEM || sid == SID_ADMINS
}

// ---------------------------------------------------------------------------------------------
// 命令行

/// 服务拉起后台进程的命令行：`"<exe>" --data-dir "<数据目录>" --headless host-service`。
/// 程序路径总是加引号（`CreateProcessAsUserW` 另外也直接给了程序路径），其余参数按 `CommandLineToArgvW` 的规则转义。
pub fn child_command_line(exe: &Path, data_dir: &Path) -> String {
    let exe = exe.display().to_string();
    let rest = crate::platform::windows_command_line(&[
        "--data-dir".into(),
        data_dir.as_os_str().to_owned(),
        "--headless".into(),
        "host-service".into(),
    ]);
    // Windows 的路径里不会有双引号；万一有，就当作不合法，不加（调用方会因为找不到程序而失败，不会拼出别的命令）。
    format!("\"{}\" {rest}", exe.replace('"', ""))
}

/// 服务控制管理器里登记的命令行：`"<exe>" --headless service`。
pub fn service_binary_path(exe: &Path) -> String {
    format!(
        "\"{}\" --headless service",
        exe.display().to_string().replace('"', "")
    )
}

// ---------------------------------------------------------------------------------------------
// 退避

/// 后台进程自己退出后，隔多久重新拉起：3 秒起步，每连续失败一次翻倍，最多 60 秒；
/// 上一次正常运行超过 60 秒时从头算起。
#[derive(Debug, Default, Clone)]
pub struct Backoff {
    failures: u32,
}

impl Backoff {
    pub const FIRST: Duration = Duration::from_secs(3);
    pub const MAX: Duration = Duration::from_secs(60);
    /// 运行超过这么久算“正常运行过”，退避清零。
    pub const HEALTHY: Duration = Duration::from_secs(60);

    pub fn new() -> Self {
        Self::default()
    }

    /// 子进程运行了 `ran_for` 之后退出：返回要等多久再拉起。
    pub fn after_exit(&mut self, ran_for: Duration) -> Duration {
        if ran_for >= Self::HEALTHY {
            self.failures = 0;
        }
        let d = Self::FIRST
            .saturating_mul(1u32 << self.failures.min(5))
            .min(Self::MAX);
        self.failures = self.failures.saturating_add(1);
        d
    }

    /// 拉起失败（还没运行起来）：按一次失败算。
    pub fn after_spawn_failure(&mut self) -> Duration {
        self.after_exit(Duration::ZERO)
    }
}

// ---------------------------------------------------------------------------------------------
// 界面是否进入后台服务方式

/// 从 `HKLM\SOFTWARE\vvremote` 读到的内容（读不到的值为 `None`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceRegistry {
    pub mode: Option<String>,
    pub owner_sid: Option<String>,
    pub install_dir: Option<String>,
    pub data_dir: Option<String>,
    pub pipe_name: Option<String>,
}

/// 管道名是否可以用：`\\.\pipe\` 开头、后面非空、不太长、没有控制字符。
pub fn valid_pipe_name(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.starts_with(r"\\.\pipe\")
        && s.len() > r"\\.\pipe\".len()
        && s.len() <= 256
        && !s.chars().any(char::is_control)
}

/// Windows 路径规范化后比较用：去掉 `\\?\` 前缀，`/` 换成 `\`，去掉末尾的 `\`，不分大小写。
pub fn normalize_windows_path(p: &str) -> String {
    let s = p.trim();
    let s = s.strip_prefix(r"\\?\").unwrap_or(s);
    let s = s.replace('/', "\\");
    let s = s.trim_end_matches('\\');
    s.to_lowercase()
}

/// `child` 是不是在 `dir` 里（或者就是它）。按 Windows 的规则不分大小写。
pub fn windows_path_within(child: &str, dir: &str) -> bool {
    let c = normalize_windows_path(child);
    let d = normalize_windows_path(dir);
    !d.is_empty() && (c == d || c.starts_with(&format!("{d}\\")))
}

/// 界面（和 `host-ctl`）要不要进入“后台服务方式”：注册表里登记的是完整安装、当前程序就在登记的安装目录里
/// （直接在里面，不是子文件夹），返回要连的管道名；否则 `None`（照常在本进程里跑被控）。
///
/// 当前程序不在安装目录里（例如另外解压了一份压缩包版）时不进入：那一份不是这次安装的程序。
/// `current_exe` 是当前程序的完整路径（Windows 写法；按字符串处理，这样在任何系统上都能测试）。
pub fn service_pipe_for(reg: &ServiceRegistry, current_exe: &str) -> Option<String> {
    if !reg
        .mode
        .as_deref()
        .is_some_and(|m| m.trim().eq_ignore_ascii_case(MODE_SERVICE))
    {
        return None;
    }
    let install = reg
        .install_dir
        .as_deref()
        .filter(|s| !s.trim().is_empty())?;
    let exe = current_exe.trim().replace('/', "\\");
    let exe_dir = &exe[..exe.rfind('\\')?];
    if normalize_windows_path(exe_dir) != normalize_windows_path(install) {
        return None;
    }
    match reg.pipe_name.as_deref() {
        Some(p) if valid_pipe_name(p.trim()) => Some(p.trim().to_string()),
        Some(_) => None,
        None => Some(super::host_ipc::DEFAULT_PIPE_NAME.to_string()),
    }
}

/// `service-install` 只接受装在“Program Files”里的程序：那里只有管理员能写，服务以 SYSTEM 身份运行的程序
/// 不能是普通用户能替换的文件。`program_files` 是 64 位的 Program Files 文件夹。
pub fn install_dir_allowed(exe_dir: &str, program_files: &str) -> Result<(), String> {
    if windows_path_within(exe_dir, program_files)
        && normalize_windows_path(exe_dir) != normalize_windows_path(program_files)
    {
        Ok(())
    } else {
        Err(format!(
            "完整安装的程序必须放在 {program_files} 里面（只有管理员能修改的位置），现在在 {exe_dir}。请用 vv远程 的安装程序选“完整安装”，不要手动拷贝。"
        ))
    }
}

// ---------------------------------------------------------------------------------------------
// 服务自己的日志

/// 追加写一行到日志文件；文件超过 `max` 字节时先改名为 `<名字>.old`（覆盖旧的），再从头写。
/// 只写调用方给的文字（调用方保证不含任何密钥）。写不进去就算了（服务不能因为日志失败而停）。
pub fn append_log_line(path: &Path, max: u64, line: &str) {
    use std::io::Write;
    if std::fs::metadata(path).is_ok_and(|m| m.len() > max) {
        let mut old = path.as_os_str().to_owned();
        old.push(".old");
        let _ = std::fs::rename(path, PathBuf::from(old));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let t = super::log_export::LocalTime::now().display();
        let _ = writeln!(f, "{t} {}", line.replace(['\r', '\n'], " "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "S-1-5-21-1004336348-1177238915-682003330-1001";

    #[test]
    fn sid_format() {
        for ok in [
            "S-1-5-18",
            "S-1-5-32-544",
            OWNER,
            "S-1-12-1-1234567890-1234567890-1234567890-1234567890",
            "S-1-0-0",
        ] {
            assert!(valid_sid(ok), "{ok}");
        }
        for bad in [
            "",
            "S-1",
            "S-1-5",
            "S-2-5-18",
            "s-1-5-18",
            "S-1-5-18-",
            "S-1--5-18",
            "S-1-5-+18",
            "S-1-5- 18",
            "S-1-5-18\n",
            "S-1-5-4294967296",
            "S-1-281474976710656-1",
            "S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15-16",
            "S-1-5-21-1;(A;;GA;;;WD)",
            "S-1-5-21-1)(A;;GA;;;WD",
            "D:P(A;;GA;;;WD)",
        ] {
            assert!(!valid_sid(bad), "{bad:?}");
        }
    }

    #[test]
    fn owner_sid_must_be_a_user_account() {
        assert!(valid_owner_sid(OWNER));
        assert!(valid_owner_sid("S-1-12-1-1-2-3-4"));
        for group in [
            "S-1-1-0",      // Everyone
            "S-1-5-11",     // Authenticated Users
            "S-1-5-32-545", // Users
            "S-1-5-32-544", // Administrators
            "S-1-5-18",     // SYSTEM
            "S-1-5-4",      // Interactive
            "S-1-5-7",      // Anonymous
            "S-1-5-21",     // 不完整
            "S-1-5-21-x",
        ] {
            assert!(!valid_owner_sid(group), "{group}");
        }
    }

    #[test]
    fn sddl_strings() {
        assert_eq!(
            pipe_sddl(OWNER),
            format!("O:SYD:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12019b;;;{OWNER})")
        );
        assert_eq!(data_dir_sddl(), "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        assert_eq!(
            received_dir_sddl(OWNER),
            format!(
                "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;0x1200a9;;;{OWNER})(A;OICIIO;0x1300a9;;;{OWNER})"
            )
        );
        assert_eq!(
            owner_read_dir_sddl(OWNER),
            format!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;{OWNER})")
        );
        assert_eq!(
            root_dir_sddl(OWNER),
            format!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;0x1200a9;;;{OWNER})")
        );
        // 权限数值本身：管道给 owner 的没有 FILE_CREATE_PIPE_INSTANCE（0x4），文件夹给 owner 的没有任何写权限。
        let pipe = u32::from_str_radix(&PIPE_CLIENT_RIGHTS[2..], 16).unwrap();
        assert_eq!(pipe, 0x120089 | 0x2 | 0x100 | 0x10);
        assert_eq!(pipe & 0x4, 0, "不能有 FILE_CREATE_PIPE_INSTANCE");
        assert_eq!(
            pipe & (0x40000 | 0x80000),
            0,
            "不能有 WRITE_DAC、WRITE_OWNER"
        );
        let dir = u32::from_str_radix(&DIR_READ_RIGHTS[2..], 16).unwrap();
        assert_eq!(dir, 0x120089 | 0x1200a0);
        let fdel = u32::from_str_radix(&FILE_READ_DELETE_RIGHTS[2..], 16).unwrap();
        assert_eq!(fdel, dir | 0x10000);
        // 写数据、追加/建子文件夹、写扩展属性、写属性、删除子项、改权限、改所有者：一个都没有。
        for r in [dir, fdel] {
            assert_eq!(r & (0x2 | 0x4 | 0x10 | 0x100 | 0x40 | 0x40000 | 0x80000), 0);
        }
        // 所有给 owner 的字符串里都没有 Everyone（WD）、Users（BU）、Authenticated Users（AU）。
        for s in [
            pipe_sddl(OWNER),
            data_dir_sddl(),
            received_dir_sddl(OWNER),
            owner_read_dir_sddl(OWNER),
            root_dir_sddl(OWNER),
        ] {
            for g in [";WD)", ";BU)", ";AU)", ";IU)"] {
                assert!(!s.contains(g), "{s} 含有 {g}");
            }
            assert!(s.contains("D:P"), "{s} 要是受保护的 DACL");
        }
    }

    #[test]
    fn pipe_owner_trust() {
        assert!(trusted_pipe_owner(SID_SYSTEM));
        assert!(trusted_pipe_owner(SID_ADMINS));
        assert!(!trusted_pipe_owner(OWNER));
        assert!(!trusted_pipe_owner(""));
    }

    #[test]
    fn command_lines_are_quoted() {
        let exe = Path::new(r"C:\Program Files\vvremote\vvremote.exe");
        let data = Path::new(r"C:\ProgramData\vvremote\data");
        assert_eq!(
            child_command_line(exe, data),
            r#""C:\Program Files\vvremote\vvremote.exe" --data-dir C:\ProgramData\vvremote\data --headless host-service"#
        );
        let data2 = Path::new(r"C:\Program Data\vv remote\data");
        assert_eq!(
            child_command_line(exe, data2),
            r#""C:\Program Files\vvremote\vvremote.exe" --data-dir "C:\Program Data\vv remote\data" --headless host-service"#
        );
        // 没有空格的程序路径也加引号。
        assert_eq!(
            service_binary_path(Path::new(r"D:\vv\vvremote.exe")),
            r#""D:\vv\vvremote.exe" --headless service"#
        );
        assert_eq!(
            service_binary_path(exe),
            r#""C:\Program Files\vvremote\vvremote.exe" --headless service"#
        );
    }

    #[test]
    fn backoff_grows_and_resets() {
        let mut b = Backoff::new();
        let quick = Duration::from_secs(1);
        let got: Vec<u64> = (0..8).map(|_| b.after_exit(quick).as_secs()).collect();
        assert_eq!(got, vec![3, 6, 12, 24, 48, 60, 60, 60]);
        // 正常运行超过 60 秒后从头算起。
        assert_eq!(b.after_exit(Duration::from_secs(61)).as_secs(), 3);
        assert_eq!(b.after_exit(quick).as_secs(), 6);
        assert_eq!(b.after_exit(Duration::from_secs(60)).as_secs(), 3);
        assert_eq!(b.after_spawn_failure().as_secs(), 6);
        // 很多次也不会溢出。
        for _ in 0..1000 {
            assert!(b.after_exit(quick) <= Backoff::MAX);
        }
    }

    fn reg(mode: &str, dir: &str, pipe: Option<&str>) -> ServiceRegistry {
        ServiceRegistry {
            mode: Some(mode.into()),
            owner_sid: Some(OWNER.into()),
            install_dir: Some(dir.into()),
            data_dir: Some(r"C:\ProgramData\vvremote\data".into()),
            pipe_name: pipe.map(str::to_string),
        }
    }

    #[test]
    fn service_mode_decision() {
        let exe = r"C:\Program Files\vvremote\vvremote.exe";
        let r = reg(
            "service",
            r"C:\Program Files\vvremote",
            Some(r"\\.\pipe\vvremote-host"),
        );
        assert_eq!(
            service_pipe_for(&r, exe).as_deref(),
            Some(r"\\.\pipe\vvremote-host")
        );
        // 大小写、末尾的反斜杠、\\?\ 前缀不影响。
        let r2 = reg("SERVICE", r"c:\program files\VVREMOTE\", None);
        assert_eq!(
            service_pipe_for(&r2, r"\\?\C:\Program Files\vvremote\vvremote.exe").as_deref(),
            Some(super::super::host_ipc::DEFAULT_PIPE_NAME)
        );
        // 不是完整安装。
        assert_eq!(
            service_pipe_for(&reg("user", r"C:\Program Files\vvremote", None), exe),
            None
        );
        assert_eq!(service_pipe_for(&ServiceRegistry::default(), exe), None);
        // 程序不在安装目录里（另一份压缩包版、子文件夹里的程序）。
        assert_eq!(
            service_pipe_for(&r, r"D:\vvremote-windows-x64\vvremote.exe"),
            None
        );
        assert_eq!(
            service_pipe_for(&r, r"C:\Program Files\vvremote\tools\vvremote.exe"),
            None
        );
        assert_eq!(
            service_pipe_for(&r, r"C:\Program Files\vvremote2\vvremote.exe"),
            None
        );
        // 安装目录是空的、管道名不对。
        assert_eq!(service_pipe_for(&reg("service", "", None), exe), None);
        assert_eq!(
            service_pipe_for(
                &reg(
                    "service",
                    r"C:\Program Files\vvremote",
                    Some("vvremote-host")
                ),
                exe
            ),
            None
        );
        assert_eq!(
            service_pipe_for(
                &reg("service", r"C:\Program Files\vvremote", Some(r"\\.\pipe\")),
                exe
            ),
            None
        );
        assert_eq!(
            service_pipe_for(
                &reg(
                    "service",
                    r"C:\Program Files\vvremote",
                    Some("\\\\.\\pipe\\a\nb")
                ),
                exe
            ),
            None
        );
    }

    #[test]
    fn paths_within() {
        assert!(windows_path_within(
            r"C:\Program Files\vvremote",
            r"C:\Program Files"
        ));
        assert!(windows_path_within(
            r"c:\program files\vvremote\",
            r"C:\Program Files\"
        ));
        assert!(!windows_path_within(
            r"C:\Program Files (x86)\vvremote",
            r"C:\Program Files"
        ));
        assert!(!windows_path_within(
            r"C:\Users\a\AppData\Local\Programs\vvremote",
            r"C:\Program Files"
        ));
        assert!(!windows_path_within(r"C:\x", ""));
        assert!(install_dir_allowed(r"C:\Program Files\vvremote", r"C:\Program Files").is_ok());
        assert!(install_dir_allowed(r"C:\Program Files", r"C:\Program Files").is_err());
        assert!(
            install_dir_allowed(
                r"C:\Users\a\AppData\Local\Programs\vvremote",
                r"C:\Program Files"
            )
            .is_err()
        );
        assert!(install_dir_allowed(r"D:\vvremote", r"C:\Program Files").is_err());
        assert!(install_dir_allowed(r"C:\ProgramData\vvremote", r"C:\Program Files").is_err());
    }

    #[test]
    fn layout_and_export_target() {
        let l = ServiceLayout::under(Path::new("/pd"));
        assert_eq!(l.data(), Path::new("/pd/vvremote/data"));
        assert_eq!(l.received(), Path::new("/pd/vvremote/data/received"));
        assert_eq!(l.logs(), Path::new("/pd/vvremote/logs"));
        assert_eq!(l.exports(), Path::new("/pd/vvremote/exports"));
        assert_eq!(l.service_log(), Path::new("/pd/vvremote/logs/service.log"));
        assert_eq!(ServiceLayout::of_data_dir(&l.data()), Some(l.clone()));
        assert_eq!(ServiceLayout::of_data_dir(Path::new("/x/y")), None);
        assert_eq!(ServiceLayout::of_data_dir(Path::new("data")), None);
        let (out, extra) = host_service_export_target(&l.data());
        assert_eq!(out, l.exports());
        assert_eq!(extra.len(), 2);
        assert!(extra.iter().any(|(_, p)| p == &l.service_log()));
        let (out, extra) = host_service_export_target(Path::new("/tmp/svc"));
        assert_eq!(out, Path::new("/tmp/svc/exports"));
        assert!(extra.is_empty());
    }

    #[test]
    fn service_log_rotates() {
        let dir = std::env::temp_dir().join(format!("vv-svclog-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(SERVICE_LOG);
        append_log_line(&p, 100, "第一行");
        append_log_line(&p, 100, "第二行\n带换行");
        let t = std::fs::read_to_string(&p).unwrap();
        assert_eq!(t.lines().count(), 2);
        assert!(t.contains("第二行 带换行"));
        // 超过上限：先改名为 .old，再从头写。
        append_log_line(&p, 10, "第三行");
        let old = std::fs::read_to_string(dir.join("service.log.old")).unwrap();
        assert!(old.contains("第一行"));
        let t = std::fs::read_to_string(&p).unwrap();
        assert_eq!(t.lines().count(), 1);
        assert!(t.contains("第三行"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
