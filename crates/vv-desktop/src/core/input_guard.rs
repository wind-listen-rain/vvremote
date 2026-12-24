//! Windows 被控端“键盘鼠标被系统拦住”的判断（与系统调用分开，所有系统上都能测试）。
//!
//! 背景：前台窗口属于完整性级别更高（管理员）的程序时，普通权限的程序（我们启动的 Sunshine）注入的
//! 键盘鼠标会被系统悄悄丢弃，不报错；屏幕上出现“用户账户控制”确认框或锁屏时，输入切到了另一个
//! “安全桌面”，远程同样操作不了。这里根据 `platform::input_probe` 查到的事实判断属于哪种，
//! **任何一步说不准时一律当作没有受阻**（宁可漏报，不能因为检测出错而误报）。

use vv_agent::InputBlock;

/// Windows 的完整性级别（`SECURITY_MANDATORY_*_RID`）。
pub mod level {
    pub const UNTRUSTED: u32 = 0x0000;
    pub const LOW: u32 = 0x1000;
    pub const MEDIUM: u32 = 0x2000;
    pub const MEDIUM_PLUS: u32 = 0x2100;
    pub const HIGH: u32 = 0x3000;
    pub const SYSTEM: u32 = 0x4000;
    pub const PROTECTED: u32 = 0x5000;
}

/// 前台窗口所属的进程查到了什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Foreground {
    /// 现在没有前台窗口（例如正在切换窗口）。
    None,
    /// 查到了它的完整性级别；`exe` 是程序文件名（只有文件名，不含路径；取不到时为 `None`）。
    Level { level: u32, exe: Option<String> },
    /// 打开它的进程或令牌时被“拒绝访问”：它的权限比本进程高。
    AccessDenied { exe: Option<String> },
    /// 其它失败，说不准。
    Failed,
}

/// 当前的输入桌面查到了什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputDesktop {
    /// 桌面名称（普通桌面是 `Default`，权限确认框和锁屏是 `Winlogon`，屏幕保护是 `Screen-saver`）。
    Name(String),
    /// 打开输入桌面被“拒绝访问”：输入在安全桌面上（普通权限的程序打不开它）。
    AccessDenied,
    /// 其它失败，说不准。
    Failed,
}

/// 一次检测查到的事实（`platform::input_probe` 的结果）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputFacts {
    /// 本进程的完整性级别（查不到为 `None`）。
    pub self_level: Option<u32>,
    /// 本进程是否以管理员身份运行（令牌已提升；查不到为 `None`）。
    pub self_elevated: Option<bool>,
    pub foreground: Foreground,
    pub desktop: InputDesktop,
}

/// 受阻的种类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    /// 前台窗口的程序权限比本程序高；`exe` 是它的程序文件名（取不到时为 `None`）。
    Elevated { exe: Option<String> },
    /// 权限确认框、锁屏、登录界面（安全桌面）。
    SecureDesktop,
}

/// 被控端的提示后面都带上的办法（完整安装由系统服务运行，管理员窗口、权限确认框、锁屏都拦不住它）。
const FULL_INSTALL_HINT: &str =
    "重新运行 vv远程 的安装程序、选“完整安装”，以后就能远程操作这类窗口。";

impl Blocked {
    /// 告诉主控端的种类（不带程序名）。
    pub fn wire(&self) -> InputBlock {
        match self {
            Blocked::Elevated { .. } => InputBlock::ElevatedWindow,
            Blocked::SecureDesktop => InputBlock::SecureDesktop,
        }
    }

    /// 写日志用的说明（含程序文件名，不含窗口标题）。
    pub fn log_text(&self) -> String {
        match self {
            Blocked::Elevated { exe } => format!(
                "最前面的窗口属于权限更高（管理员）的程序 {}，本程序没有管理员权限，系统会丢弃远程的键盘鼠标",
                exe.as_deref().unwrap_or("（取不到程序名）")
            ),
            Blocked::SecureDesktop => {
                "屏幕上正在显示权限确认框、锁屏或登录界面（安全桌面），远程的键盘鼠标到不了那里"
                    .into()
            }
        }
    }

    /// 被控端界面上显示的一句话。
    pub fn host_text(&self) -> String {
        match self {
            Blocked::Elevated { exe } => {
                let name = exe
                    .as_deref()
                    .map(|e| format!("（{}）", friendly_program(e)))
                    .unwrap_or_default();
                format!(
                    "现在最前面的窗口{name}需要管理员权限，远程的键盘鼠标控制不了它。{FULL_INSTALL_HINT}"
                )
            }
            Blocked::SecureDesktop => format!(
                "屏幕上正在显示权限确认框或锁屏，远程无法操作，需要有人在这台电脑前处理。{FULL_INSTALL_HINT}"
            ),
        }
    }
}

/// 常见程序的中文名（其它的显示文件名）。
fn friendly_program(exe: &str) -> String {
    let known = [
        ("taskmgr.exe", "任务管理器"),
        ("regedit.exe", "注册表编辑器"),
        ("mmc.exe", "系统管理工具"),
        ("cmd.exe", "命令提示符"),
        ("powershell.exe", "PowerShell"),
        ("pwsh.exe", "PowerShell"),
        ("windowsterminal.exe", "终端"),
        ("msiexec.exe", "安装程序"),
        ("systemsettingsadminflows.exe", "系统设置"),
    ];
    let lower = exe.to_lowercase();
    known
        .iter()
        .find(|(k, _)| *k == lower)
        .map_or_else(|| exe.to_string(), |(_, v)| v.to_string())
}

/// 主控端“正在控制”卡片上的一句话（文字与移动端共用）。
pub fn controller_text(b: InputBlock) -> String {
    vv_client::mobile::errors::input_block_text(b).to_string()
}

/// 主控端日志里的说法。
pub fn controller_log(b: InputBlock) -> &'static str {
    match b {
        InputBlock::ElevatedWindow => "最前面的窗口需要管理员权限",
        InputBlock::SecureDesktop => "正在显示权限确认框或锁屏",
        _ => "原因不明（对方版本更新）",
    }
}

/// 根据查到的事实判断是否受阻。说不准的一律当作没有受阻。
pub fn classify(f: &InputFacts) -> Option<Blocked> {
    // 本进程是 SYSTEM（Windows 完整安装：系统服务在用户的会话里以 SYSTEM 身份拉起的后台进程，
    // Sunshine 也是 SYSTEM）：权限确认框、锁屏所在的安全桌面和管理员窗口都拦不住它，一律不算受阻。
    if f.self_level.is_some_and(|l| l >= level::SYSTEM) {
        return None;
    }
    match &f.desktop {
        InputDesktop::Name(n) if !n.eq_ignore_ascii_case("Default") => {
            return Some(Blocked::SecureDesktop);
        }
        InputDesktop::AccessDenied => return Some(Blocked::SecureDesktop),
        // 普通桌面，或者查不出来（说不准）：接着看前台窗口。
        InputDesktop::Name(_) | InputDesktop::Failed => {}
    }
    // 本进程已经是管理员：管理员窗口不再拦它。
    if f.self_elevated == Some(true) {
        return None;
    }
    let mine = f.self_level?;
    if mine >= level::HIGH {
        return None;
    }
    match &f.foreground {
        Foreground::Level { level, exe } if *level > mine => {
            Some(Blocked::Elevated { exe: exe.clone() })
        }
        Foreground::AccessDenied { exe } => Some(Blocked::Elevated { exe: exe.clone() }),
        Foreground::Level { .. } | Foreground::None | Foreground::Failed => None,
    }
}

/// 去抖：同一个结果连续出现 `need` 次才算数，免得来回切换窗口时刷屏。
#[derive(Debug, Clone)]
pub struct Debouncer {
    need: u32,
    stable: Option<Blocked>,
    pending: Option<(Option<Blocked>, u32)>,
}

impl Debouncer {
    pub fn new(need: u32) -> Self {
        Self {
            need: need.max(1),
            stable: None,
            pending: None,
        }
    }

    /// 现在认定的状态。
    pub fn current(&self) -> Option<&Blocked> {
        self.stable.as_ref()
    }

    /// 喂一次检测结果。认定的状态变了时返回 `Some(新状态)`。
    pub fn feed(&mut self, now: Option<Blocked>) -> Option<Option<Blocked>> {
        if now == self.stable {
            self.pending = None;
            return None;
        }
        let n = match &mut self.pending {
            Some((p, n)) if *p == now => {
                *n += 1;
                *n
            }
            _ => {
                self.pending = Some((now.clone(), 1));
                1
            }
        };
        if n >= self.need {
            self.pending = None;
            self.stable = now;
            return Some(self.stable.clone());
        }
        None
    }

    /// 不再检测（主控端都断开了）：回到“没有受阻”，返回之前认定的状态。
    pub fn reset(&mut self) -> Option<Blocked> {
        self.pending = None;
        self.stable.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(
        self_level: Option<u32>,
        self_elevated: Option<bool>,
        foreground: Foreground,
        desktop: InputDesktop,
    ) -> InputFacts {
        InputFacts {
            self_level,
            self_elevated,
            foreground,
            desktop,
        }
    }

    fn lv(level: u32) -> Foreground {
        Foreground::Level {
            level,
            exe: Some("Taskmgr.exe".into()),
        }
    }

    fn default_desk() -> InputDesktop {
        InputDesktop::Name("Default".into())
    }

    #[test]
    fn every_combination() {
        use level::*;
        let elevated = Some(Blocked::Elevated {
            exe: Some("Taskmgr.exe".into()),
        });
        let m = Some(MEDIUM);
        let no = Some(false);
        // 普通桌面、前台是同级或更低的程序：没有受阻。
        for l in [UNTRUSTED, LOW, MEDIUM] {
            assert_eq!(
                classify(&facts(m, no, lv(l), default_desk())),
                None,
                "{l:#x}"
            );
        }
        // 前台的级别更高：受阻（中等以上一点、高、系统、受保护都算）。
        for l in [MEDIUM_PLUS, HIGH, SYSTEM, PROTECTED] {
            assert_eq!(
                classify(&facts(m, no, lv(l), default_desk())),
                elevated,
                "{l:#x}"
            );
        }
        // 打开前台进程被拒绝访问：也算更高（取不到程序名时没有名字）。
        assert_eq!(
            classify(&facts(
                m,
                no,
                Foreground::AccessDenied { exe: None },
                default_desk()
            )),
            Some(Blocked::Elevated { exe: None })
        );
        // 其它失败、没有前台窗口：说不准，不算。
        for fg in [Foreground::Failed, Foreground::None] {
            assert_eq!(classify(&facts(m, no, fg, default_desk())), None);
        }
        // 本进程已经是管理员（令牌已提升，或级别已是高）：前台再高也不算。
        assert_eq!(
            classify(&facts(Some(HIGH), Some(true), lv(SYSTEM), default_desk())),
            None
        );
        assert_eq!(
            classify(&facts(m, Some(true), lv(HIGH), default_desk())),
            None
        );
        assert_eq!(
            classify(&facts(Some(HIGH), None, lv(SYSTEM), default_desk())),
            None
        );
        assert_eq!(
            classify(&facts(
                Some(HIGH),
                None,
                Foreground::AccessDenied { exe: None },
                default_desk()
            )),
            None
        );
        // 本进程的级别查不到：说不准，不算（不知道是否已提升也一样）。
        assert_eq!(classify(&facts(None, no, lv(HIGH), default_desk())), None);
        assert_eq!(classify(&facts(None, None, lv(HIGH), default_desk())), None);
        // 不知道是否已提升，但级别是中等：照常比较。
        assert_eq!(
            classify(&facts(m, None, lv(HIGH), default_desk())),
            elevated
        );
        // 安全桌面：不管前台、不管本进程是不是管理员，都算（权限确认框和锁屏连管理员也操作不了）。
        for d in [
            InputDesktop::Name("Winlogon".into()),
            InputDesktop::Name("Screen-saver".into()),
            InputDesktop::AccessDenied,
        ] {
            for (sl, se, fg) in [
                (m, no, lv(MEDIUM)),
                (Some(HIGH), Some(true), lv(MEDIUM)),
                (None, None, Foreground::Failed),
            ] {
                assert_eq!(
                    classify(&facts(sl, se, fg, d.clone())),
                    Some(Blocked::SecureDesktop),
                    "{d:?}"
                );
            }
            // 但本进程是 SYSTEM（完整安装的后台进程）时安全桌面也拦不住它：不算。
            for fg in [lv(PROTECTED), Foreground::AccessDenied { exe: None }] {
                assert_eq!(
                    classify(&facts(Some(SYSTEM), Some(true), fg, d.clone())),
                    None,
                    "{d:?}"
                );
            }
        }
        // 桌面名大小写不同也是普通桌面；查不出桌面时只看前台。
        assert_eq!(
            classify(&facts(
                m,
                no,
                lv(MEDIUM),
                InputDesktop::Name("default".into())
            )),
            None
        );
        assert_eq!(
            classify(&facts(m, no, lv(MEDIUM), InputDesktop::Failed)),
            None
        );
        assert_eq!(
            classify(&facts(m, no, lv(HIGH), InputDesktop::Failed)),
            elevated
        );
    }

    #[test]
    fn texts() {
        let b = Blocked::Elevated {
            exe: Some("Taskmgr.exe".into()),
        };
        assert_eq!(
            b.host_text(),
            "现在最前面的窗口（任务管理器）需要管理员权限，远程的键盘鼠标控制不了它。重新运行 vv远程 的安装程序、选“完整安装”，以后就能远程操作这类窗口。"
        );
        assert!(Blocked::SecureDesktop.host_text().contains("完整安装"));
        assert!(b.log_text().contains("Taskmgr.exe"));
        assert_eq!(b.wire(), InputBlock::ElevatedWindow);
        let other = Blocked::Elevated {
            exe: Some("setup-tool.exe".into()),
        };
        assert!(other.host_text().contains("（setup-tool.exe）"));
        assert!(!Blocked::Elevated { exe: None }.host_text().contains('（'));
        assert_eq!(Blocked::SecureDesktop.wire(), InputBlock::SecureDesktop);
        assert!(
            Blocked::SecureDesktop
                .host_text()
                .contains("权限确认框或锁屏")
        );
        assert!(controller_text(InputBlock::ElevatedWindow).contains("管理员身份运行"));
        assert!(controller_text(InputBlock::Unknown).contains("暂时不接受"));
    }

    #[test]
    fn debouncer_needs_repeated_results() {
        let e = |x: &str| {
            Some(Blocked::Elevated {
                exe: Some(x.into()),
            })
        };
        let mut d = Debouncer::new(2);
        assert_eq!(d.feed(None), None);
        // 只出现一次（例如一闪而过的窗口）：不算。
        assert_eq!(d.feed(e("a.exe")), None);
        assert_eq!(d.feed(None), None);
        assert_eq!(d.current(), None);
        // 连续两次：认定受阻。
        assert_eq!(d.feed(e("a.exe")), None);
        assert_eq!(d.feed(e("a.exe")), Some(e("a.exe")));
        assert_eq!(d.feed(e("a.exe")), None);
        // 来回切换：中间的一次不算，也不打断认定的状态。
        assert_eq!(d.feed(None), None);
        assert_eq!(d.feed(e("a.exe")), None);
        assert_eq!(d.feed(Some(Blocked::SecureDesktop)), None);
        assert_eq!(d.feed(None), None);
        assert_eq!(d.current(), e("a.exe").as_ref());
        // 换了一个管理员程序：也是变化（日志里要写新的程序名）。
        assert_eq!(d.feed(e("b.exe")), None);
        assert_eq!(d.feed(e("b.exe")), Some(e("b.exe")));
        // 恢复。
        assert_eq!(d.feed(None), None);
        assert_eq!(d.feed(None), Some(None));
        // 主控端都断开：清掉。
        d.feed(Some(Blocked::SecureDesktop));
        assert_eq!(
            d.feed(Some(Blocked::SecureDesktop)),
            Some(Some(Blocked::SecureDesktop))
        );
        assert_eq!(d.reset(), Some(Blocked::SecureDesktop));
        assert_eq!(d.current(), None);
        // need=1：立即生效。
        let mut d = Debouncer::new(1);
        assert_eq!(
            d.feed(Some(Blocked::SecureDesktop)),
            Some(Some(Blocked::SecureDesktop))
        );
    }
}
