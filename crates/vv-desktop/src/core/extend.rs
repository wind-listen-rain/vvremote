//! 副屏：把主控设备当作这台电脑（被控端）的一块额外的扩展屏。
//!
//! 做法（见 `docs/技术说明.md` 的“副屏”一节）：被控端先建一块虚拟屏，再把我们生成的 `sunshine.conf` 的
//! `output_name` 指向它并重启 Sunshine，主控端照常打开 Moonlight。结束时删屏、把配置改回原样再重启。
//! 不改 Sunshine 和 Moonlight。
//!
//! 这个模块只放与系统无关的部分：虚拟屏后端的抽象（[`DisplayBackend`]、[`VirtualScreen`]）、
//! 选模式的规则、测试用后端、崩溃后下次启动时的清理记号。各系统的实现在 `platform` 下：
//! - macOS：私有接口 `CGVirtualDisplay`（`platform/display_macos.rs`）；
//! - Windows：用户自己装的 Virtual Display Driver（VDD），经它的命名管道控制（`platform/display_windows.rs`，
//!   与系统调用无关的解析和计算在 [`super::vdd`]）；
//! - 其它系统：不支持。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use vv_agent::ExtendMode;
use vv_proto::session::extend_state;

/// Virtual Display Driver 的项目地址（Windows 上没装驱动时让用户自己去装）。
pub const VDD_URL: &str = "https://github.com/VirtualDrivers/Virtual-Display-Driver";

/// 没装驱动时给用户看的说明（被控端的设置页、主控端收到的原因都用它）。
pub const VDD_HELP: &str = "要把别的设备当作这台电脑的副屏，需要先装免费开源的 Virtual Display Driver（虚拟显示器驱动，MIT 许可）。安装要管理员权限；vv远程 不会自动安装，也不会往系统里导入任何证书。装好后不用重启 vv远程，重新连接一次就能用。";

/// 两边的人同时操作会抢同一个鼠标指针（系统本身的限制），界面上提醒一句。
pub const SHARED_POINTER_NOTE: &str =
    "副屏主要用来显示：两边同时操作时会抢同一个鼠标指针，键盘输入进的是当前有焦点的窗口。";

/// 这台电脑能不能做副屏。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    /// 能做（附后端的名字，例如“Virtual Display Driver”）。
    Ready(String),
    /// 要先装驱动（附给用户看的说明）。
    DriverMissing(String),
    /// 这个系统做不了（附原因）。
    Unsupported(String),
}

impl Availability {
    /// 线上的结果代码（不能用时）。
    pub fn refusal(&self) -> Option<(&'static str, String)> {
        match self {
            Self::Ready(_) => None,
            Self::DriverMissing(m) => Some((extend_state::DRIVER_MISSING, m.clone())),
            Self::Unsupported(m) => Some((extend_state::UNSUPPORTED, m.clone())),
        }
    }
}

/// 建屏失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateError {
    /// 结果代码（[`extend_state`] 里的 `driver_missing`、`unsupported` 或 `failed`）。
    pub state: &'static str,
    /// 给人看的说明（已经恢复原样时也写明）。
    pub message: String,
}

impl CreateError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            state: extend_state::FAILED,
            message: message.into(),
        }
    }
    pub fn driver_missing(message: impl Into<String>) -> Self {
        Self {
            state: extend_state::DRIVER_MISSING,
            message: message.into(),
        }
    }
}

/// 一块建好的虚拟屏（或测试用后端借用的现有的屏）。所有方法都可能阻塞（调系统接口），要在阻塞线程里调用。
pub trait VirtualScreen: Send {
    /// 实际的模式。
    fn mode(&self) -> ExtendMode;
    /// 让 Sunshine 采集这块屏要写进 `sunshine.conf` 的几项（`output_name`，Windows 上还有 `dd_*`）。
    fn sunshine_conf(&self) -> Vec<(String, String)>;
    /// 写日志用的一句话，例如“虚拟屏 \\.\DISPLAY3（1920×1080）”。
    fn describe(&self) -> String;
    /// 删掉这块屏、恢复建屏前改过的系统设置。只能调一次；出错时返回原因（已尽量恢复）。
    fn remove(self: Box<Self>) -> Result<(), String>;
    /// 画面服务（Sunshine）即将（重新）启动：需要的话做点临时调整，让它启动时认对这块屏。
    /// macOS 上是让虚拟屏临时当主屏（原因见 `platform/display_macos.rs` 的说明）；默认什么都不做。
    /// 出错时返回原因，调用方只记日志、副屏照常进行。
    fn before_sunshine_start(&mut self) -> Result<(), String> {
        Ok(())
    }
    /// 画面服务已就绪（开始监听），或者这次没能启动：撤销 [`Self::before_sunshine_start`] 的临时调整。
    /// 没调整过时什么都不做；默认什么都不做。出错时返回原因，调用方只记日志。
    fn after_sunshine_start(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// 虚拟屏后端。所有方法都可能阻塞，要在阻塞线程里调用。
pub trait DisplayBackend: Send + Sync {
    /// 后端的名字（日志用）。
    fn name(&self) -> &'static str;
    /// 现在能不能做副屏（Windows 上会去连驱动的管道，最多一两秒）。
    fn availability(&self) -> Availability;
    /// 建一块接近 `want` 的虚拟屏，摆成扩展屏放在主屏右边。失败时已恢复原样。
    fn create(&self, want: ExtendMode) -> Result<Box<dyn VirtualScreen>, CreateError>;
    /// 上次没有正常结束（程序崩溃、被强行结束）时留下的改动：按记号恢复。返回写日志的一句话（没有要做的为 `None`）。
    fn recover(&self) -> Option<String>;
}

/// 持有一块虚拟屏：正常结束时调用 [`ScreenGuard::remove`]；任何时候被丢掉（出错返回、任务被取消、panic）都会在
/// `Drop` 里删屏，保证不会留下虚拟屏。
///
/// 屏放在共享的锁里，好让 [`ScreenHooks`]（重启画面服务前后的两步）在别的任务里用；删屏后那两步什么都不做。
pub struct ScreenGuard(Arc<Mutex<Option<Box<dyn VirtualScreen>>>>);

type Slot = Arc<Mutex<Option<Box<dyn VirtualScreen>>>>;

fn lock_slot(s: &Slot) -> std::sync::MutexGuard<'_, Option<Box<dyn VirtualScreen>>> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

impl ScreenGuard {
    pub fn new(s: Box<dyn VirtualScreen>) -> Self {
        Self(Arc::new(Mutex::new(Some(s))))
    }

    pub fn mode(&self) -> ExtendMode {
        lock_slot(&self.0)
            .as_ref()
            .map(|s| s.mode())
            .unwrap_or(ExtendMode {
                width: 0,
                height: 0,
                fps: 0,
            })
    }

    pub fn sunshine_conf(&self) -> Vec<(String, String)> {
        lock_slot(&self.0)
            .as_ref()
            .map(|s| s.sunshine_conf())
            .unwrap_or_default()
    }

    pub fn describe(&self) -> String {
        lock_slot(&self.0)
            .as_ref()
            .map(|s| s.describe())
            .unwrap_or_default()
    }

    /// 重启画面服务前后要调用的两步（可以克隆、交给别的任务）。
    pub fn hooks(&self) -> ScreenHooks {
        ScreenHooks(self.0.clone())
    }

    /// 删屏（阻塞）。
    pub fn remove(self) -> Result<(), String> {
        let s = lock_slot(&self.0).take();
        match s {
            Some(s) => s.remove(),
            None => Ok(()),
        }
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        let s = lock_slot(&self.0).take();
        if let Some(s) = s {
            let d = s.describe();
            match s.remove() {
                Ok(()) => tracing::info!("[副屏] 已删掉{d}（收尾时）"),
                Err(e) => tracing::warn!("[副屏] 收尾时删{d}没有完全成功：{e}"),
            }
        }
    }
}

/// 副屏生效期间每次启动画面服务都要包在这两步之间：[`Self::before_sunshine_start`] → 启动并等它就绪
/// （或失败）→ [`Self::after_sunshine_start`]。都会阻塞（改显示配置），要在阻塞线程里调用；出错只记日志。
/// 虚拟屏已经删掉时什么都不做。
#[derive(Clone)]
pub struct ScreenHooks(Slot);

impl ScreenHooks {
    pub fn before_sunshine_start(&self) {
        let mut g = lock_slot(&self.0);
        if let Some(s) = g.as_mut()
            && let Err(e) = s.before_sunshine_start()
        {
            tracing::warn!(
                "[副屏] 启动画面服务前的调整没有成功（不影响副屏，只是点击可能落不到副屏上）：{e}"
            );
        }
    }

    pub fn after_sunshine_start(&self) {
        let mut g = lock_slot(&self.0);
        if let Some(s) = g.as_mut()
            && let Err(e) = s.after_sunshine_start()
        {
            tracing::warn!("[副屏] 画面服务启动后没能完全撤销临时调整：{e}");
        }
    }
}

/// 副屏方式下 Sunshine 的附加配置：虚拟屏那几项，加上不传声音（副屏用不着声音，电脑的声音留在电脑上；
/// `stream_audio` 关掉后 Sunshine 也不会去切换默认的播放设备）。
pub fn sunshine_conf_for(screen: &[(String, String)]) -> Vec<(String, String)> {
    let mut v = screen.to_vec();
    v.push(("stream_audio".into(), "disabled".into()));
    v
}

/// Windows 上 Sunshine 采集虚拟屏要写的几项：`output_name`，以及“屏没开就打开它”（**绝不能用**
/// `ensure_primary`、`ensure_only_display`：前者会把虚拟屏设成主屏，后者会关掉其它所有屏），
/// 分辨率和刷新率按 Moonlight 请求的自动切换。
pub fn windows_conf(output_name: &str) -> Vec<(String, String)> {
    vec![
        ("output_name".into(), output_name.to_string()),
        ("dd_configuration_option".into(), "ensure_active".into()),
        ("dd_resolution_option".into(), "auto".into()),
        ("dd_refresh_rate_option".into(), "auto".into()),
    ]
}

/// 标准档（16:9），主控端只会请求这几档。
pub const STANDARD_SIZES: [(u32, u32); 4] = [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)];

/// 按驱动支持的模式选：请求的分辨率在列表里就用它；否则在列表里的标准档中取不超过请求的最大一档
/// （都超过时取最小的一档；列表里一个标准档都没有时，在全部里按同样的规则选）。帧率：在列表里就用，
/// 否则取不超过请求的最高一档，都超过时取最低的；列表为空时用 60。`sizes` 为空时原样返回请求。
pub fn pick_mode(want: ExtendMode, sizes: &[(u32, u32)], rates: &[u32]) -> ExtendMode {
    let (w, h) = if sizes.is_empty() || sizes.contains(&(want.width, want.height)) {
        (want.width, want.height)
    } else {
        let std: Vec<(u32, u32)> = sizes
            .iter()
            .copied()
            .filter(|s| STANDARD_SIZES.contains(s))
            .collect();
        let pool = if std.is_empty() { sizes.to_vec() } else { std };
        let area = |s: &(u32, u32)| s.0 as u64 * s.1 as u64;
        pool.iter()
            .copied()
            .filter(|s| s.0 <= want.width && s.1 <= want.height)
            .max_by_key(area)
            .or_else(|| pool.iter().copied().min_by_key(area))
            .unwrap_or((want.width, want.height))
    };
    let fps = if rates.is_empty() {
        if want.fps == 0 { 60 } else { want.fps }
    } else if rates.contains(&want.fps) {
        want.fps
    } else {
        rates
            .iter()
            .copied()
            .filter(|r| *r <= want.fps)
            .max()
            .or_else(|| rates.iter().copied().min())
            .unwrap_or(60)
    };
    ExtendMode {
        width: w,
        height: h,
        fps,
    }
}

/// 主控端请求的模式是否合理（防止对方发来离谱的值）。
pub fn sane_request(m: ExtendMode) -> bool {
    (320..=7680).contains(&m.width)
        && (240..=4320).contains(&m.height)
        && (10..=240).contains(&m.fps)
}

// ---------------------------------------------------------------------------------------------
// 崩溃后的清理记号

/// 副屏开着时在数据目录里放的记号文件：正常结束时删掉；下次启动时还在，说明上次没有正常结束。
pub const ACTIVE_MARKER: &str = "extend-active.json";

/// 记下“副屏正开着”（给谁、什么屏）。写不进去只记日志：记号只用于下次启动时说明情况，真正的恢复
/// 由各后端自己的记号负责（Windows 的 VDD 后端另有记号）。
pub fn write_marker(data_dir: &Path, peer: &str, describe: &str) {
    let p = data_dir.join(ACTIVE_MARKER);
    let v = serde_json::json!({
        "peer": peer,
        "screen": describe,
        "since": super::settings::now_unix(),
    });
    if let Err(e) = std::fs::write(&p, v.to_string()) {
        tracing::warn!("[副屏] 没能写记号文件 {}：{e}", p.display());
    }
}

pub fn clear_marker(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(ACTIVE_MARKER));
}

/// 启动被控端时调用：上次副屏没有正常结束时，让后端按它的记号恢复，删掉记号。返回写日志的话。
pub fn recover_after_crash(data_dir: &Path, backend: &dyn DisplayBackend) -> Vec<String> {
    let mut out = Vec::new();
    let marker = data_dir.join(ACTIVE_MARKER);
    if let Ok(text) = std::fs::read_to_string(&marker) {
        let peer = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v["peer"].as_str().map(str::to_string))
            .unwrap_or_else(|| "某台设备".into());
        out.push(format!(
            "上次给「{peer}」当副屏时 vv远程 没有正常结束；画面服务的配置每次启动都会重新生成，已恢复采集原来的屏"
        ));
        clear_marker(data_dir);
    }
    if let Some(m) = backend.recover() {
        out.push(m);
    }
    out
}

// ---------------------------------------------------------------------------------------------
// 测试用后端

/// 测试用后端怎么表现（只在无界面模式的测试参数 `--test-extend` 下用，界面上不出现）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeKind {
    /// 不建屏，把本机现有的主屏当作“副屏”（`output_name` 指向它）：用来走通整个流程而不改动任何显示器。
    UseMainScreen,
    /// 假装没装驱动。
    NoDriver,
    /// 假装建屏失败。
    CreateFails,
}

impl FakeKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ok" | "main" => Some(Self::UseMainScreen),
            "missing" | "no-driver" => Some(Self::NoDriver),
            "fail" => Some(Self::CreateFails),
            _ => None,
        }
    }
}

/// 测试用后端发生了什么（测试里核对用）。
#[derive(Debug, Default)]
pub struct FakeLog {
    pub created: u32,
    pub removed: u32,
    pub recovered: u32,
    /// 虚拟屏上各方法的调用顺序：`("before" | "after" | "removed", 调用时 [`FakeBackend::probe`] 的读数)`。
    /// 没设 `probe` 时读数为 0。
    pub calls: Vec<(&'static str, usize)>,
}

/// 测试里用来给调用记一个外部读数（例如画面服务已经启动了几次），好核对先后顺序。
pub type FakeProbe = Arc<dyn Fn() -> usize + Send + Sync>;

/// 测试用后端。`output_name` 由调用方给（正式运行时取本机主屏的编号，见 `platform::main_output_name`；
/// 拿不到时不写 `output_name`，Sunshine 照常采集主屏）。
pub struct FakeBackend {
    pub kind: FakeKind,
    pub output_name: Option<String>,
    pub log: Arc<Mutex<FakeLog>>,
    /// 记号文件（模拟 Windows 后端“改过系统设置要在崩溃后恢复”的记号）；`None` 不写。
    pub marker: Option<PathBuf>,
    /// 见 [`FakeLog::calls`]。
    pub probe: Option<FakeProbe>,
}

impl FakeBackend {
    pub fn new(kind: FakeKind, output_name: Option<String>) -> Self {
        Self {
            kind,
            output_name,
            log: Arc::default(),
            marker: None,
            probe: None,
        }
    }
}

struct FakeScreen {
    mode: ExtendMode,
    output_name: Option<String>,
    log: Arc<Mutex<FakeLog>>,
    marker: Option<PathBuf>,
    probe: Option<FakeProbe>,
}

impl FakeScreen {
    fn record(&self, what: &'static str) {
        let n = self.probe.as_ref().map_or(0, |p| p());
        self.log.lock().expect("锁中毒").calls.push((what, n));
    }
}

impl VirtualScreen for FakeScreen {
    fn mode(&self) -> ExtendMode {
        self.mode
    }
    fn sunshine_conf(&self) -> Vec<(String, String)> {
        match &self.output_name {
            Some(n) => vec![("output_name".into(), n.clone())],
            None => Vec::new(),
        }
    }
    fn describe(&self) -> String {
        format!(
            "测试用的“副屏”（借用本机现有的屏 {}，没有建屏）",
            self.output_name.as_deref().unwrap_or("主屏")
        )
    }
    fn remove(self: Box<Self>) -> Result<(), String> {
        self.record("removed");
        self.log.lock().expect("锁中毒").removed += 1;
        if let Some(m) = &self.marker {
            let _ = std::fs::remove_file(m);
        }
        Ok(())
    }
    fn before_sunshine_start(&mut self) -> Result<(), String> {
        self.record("before");
        Ok(())
    }
    fn after_sunshine_start(&mut self) -> Result<(), String> {
        self.record("after");
        Ok(())
    }
}

impl DisplayBackend for FakeBackend {
    fn name(&self) -> &'static str {
        "测试用后端"
    }
    fn availability(&self) -> Availability {
        match self.kind {
            FakeKind::NoDriver => Availability::DriverMissing(VDD_HELP.into()),
            _ => Availability::Ready("测试用后端".into()),
        }
    }
    fn create(&self, want: ExtendMode) -> Result<Box<dyn VirtualScreen>, CreateError> {
        match self.kind {
            FakeKind::NoDriver => Err(CreateError::driver_missing(VDD_HELP)),
            FakeKind::CreateFails => {
                Err(CreateError::failed("测试：假装建虚拟屏失败（已恢复原样）"))
            }
            FakeKind::UseMainScreen => {
                self.log.lock().expect("锁中毒").created += 1;
                if let Some(m) = &self.marker {
                    let _ = std::fs::write(m, "fake");
                }
                Ok(Box::new(FakeScreen {
                    mode: want,
                    output_name: self.output_name.clone(),
                    log: self.log.clone(),
                    marker: self.marker.clone(),
                    probe: self.probe.clone(),
                }))
            }
        }
    }
    fn recover(&self) -> Option<String> {
        let m = self.marker.as_ref()?;
        if std::fs::remove_file(m).is_ok() {
            self.log.lock().expect("锁中毒").recovered += 1;
            Some("测试用后端：按记号恢复了上次留下的改动".into())
        } else {
            None
        }
    }
}

/// 不支持副屏的系统。
pub struct Unsupported(pub &'static str);

impl DisplayBackend for Unsupported {
    fn name(&self) -> &'static str {
        "不支持"
    }
    fn availability(&self) -> Availability {
        Availability::Unsupported(self.0.into())
    }
    fn create(&self, _want: ExtendMode) -> Result<Box<dyn VirtualScreen>, CreateError> {
        Err(CreateError {
            state: extend_state::UNSUPPORTED,
            message: self.0.into(),
        })
    }
    fn recover(&self) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(w: u32, h: u32, fps: u32) -> ExtendMode {
        ExtendMode {
            width: w,
            height: h,
            fps,
        }
    }

    /// VDD 默认的列表是 1080P、1440P、4K（刷新率 60/90/120/144/165/240）。
    #[test]
    fn pick_mode_follows_the_list() {
        let sizes = [(1920, 1080), (2560, 1440), (3840, 2160)];
        let rates = [60, 90, 120, 144, 165, 240];
        // 在列表里：原样。
        assert_eq!(
            pick_mode(m(2560, 1440, 60), &sizes, &rates),
            m(2560, 1440, 60)
        );
        assert_eq!(
            pick_mode(m(3840, 2160, 120), &sizes, &rates),
            m(3840, 2160, 120)
        );
        // 720P 不在列表里，又没有更小的：取最小的一档 1080P。
        assert_eq!(
            pick_mode(m(1280, 720, 60), &sizes, &rates),
            m(1920, 1080, 60)
        );
        // 列表里只有 1080P 和 4K，请求 2K：取不超过它的最大一档 1080P。
        assert_eq!(
            pick_mode(m(2560, 1440, 60), &[(1920, 1080), (3840, 2160)], &rates),
            m(1920, 1080, 60)
        );
        // 非标准档（例如平板的 2800×2000）只在列表里没有标准档时才用。
        assert_eq!(
            pick_mode(m(2560, 1440, 60), &[(2800, 2000), (1920, 1080)], &rates),
            m(1920, 1080, 60)
        );
        assert_eq!(
            pick_mode(m(2560, 1440, 60), &[(2800, 2000), (1600, 1000)], &rates),
            m(1600, 1000, 60)
        );
        // 帧率：30 不在列表里、比所有都低：取最低的 60；100 取不超过它的 90。
        assert_eq!(pick_mode(m(1920, 1080, 30), &sizes, &rates).fps, 60);
        assert_eq!(pick_mode(m(1920, 1080, 100), &sizes, &rates).fps, 90);
        // 列表为空：原样（macOS 的虚拟屏可以建任意模式）。
        assert_eq!(pick_mode(m(2560, 1440, 120), &[], &[]), m(2560, 1440, 120));
    }

    #[test]
    fn conf_lines() {
        let w = windows_conf(r"\\.\DISPLAY3");
        assert!(w.contains(&("output_name".into(), r"\\.\DISPLAY3".into())));
        assert!(w.contains(&("dd_configuration_option".into(), "ensure_active".into())));
        // 绝不能让 Sunshine 把虚拟屏设成主屏或关掉别的屏。
        assert!(
            !w.iter()
                .any(|(_, v)| v == "ensure_primary" || v == "ensure_only_display")
        );
        let all = sunshine_conf_for(&w);
        assert!(all.contains(&("stream_audio".into(), "disabled".into())));
        assert!(sane_request(m(1920, 1080, 60)));
        assert!(!sane_request(m(100_000, 1080, 60)));
        assert!(!sane_request(m(1920, 1080, 0)));
    }

    #[test]
    fn guard_removes_on_drop_and_marker_recovery() {
        let dir = std::env::temp_dir().join(format!("vv-extend-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut b = FakeBackend::new(FakeKind::UseMainScreen, Some("1".into()));
        b.marker = Some(dir.join("fake-marker"));
        // 建了屏、没有正常删掉就被丢掉：Drop 里删屏，记号随之删掉。
        {
            let s = ScreenGuard::new(b.create(m(1920, 1080, 60)).unwrap());
            assert!(dir.join("fake-marker").exists());
            assert_eq!(s.sunshine_conf(), vec![("output_name".into(), "1".into())]);
        }
        assert_eq!(b.log.lock().unwrap().removed, 1);
        assert!(!dir.join("fake-marker").exists());
        // 模拟崩溃：建了屏、进程没来得及删（记号和副屏记号都还在）。下次启动时按记号恢复。
        let s = b.create(m(1920, 1080, 60)).unwrap();
        std::mem::forget(s);
        write_marker(&dir, "平板", "测试");
        let msgs = recover_after_crash(&dir, &b);
        assert_eq!(msgs.len(), 2, "{msgs:?}");
        assert!(msgs[0].contains("「平板」"));
        assert_eq!(b.log.lock().unwrap().recovered, 1);
        assert!(!dir.join(ACTIVE_MARKER).exists());
        // 没有要恢复的：什么也不说。
        assert!(recover_after_crash(&dir, &b).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 那两步出错（例如 macOS 上换主屏的子进程失败、找不到本程序）：只记日志，不 panic，屏照常可删。
    #[test]
    fn hook_errors_are_only_logged() {
        struct Failing(Arc<Mutex<Vec<&'static str>>>);
        impl VirtualScreen for Failing {
            fn mode(&self) -> ExtendMode {
                m(1920, 1080, 60)
            }
            fn sunshine_conf(&self) -> Vec<(String, String)> {
                Vec::new()
            }
            fn describe(&self) -> String {
                "会失败的屏".into()
            }
            fn remove(self: Box<Self>) -> Result<(), String> {
                self.0.lock().unwrap().push("removed");
                Ok(())
            }
            fn before_sunshine_start(&mut self) -> Result<(), String> {
                self.0.lock().unwrap().push("before");
                Err("换主屏的子进程失败".into())
            }
            fn after_sunshine_start(&mut self) -> Result<(), String> {
                self.0.lock().unwrap().push("after");
                Err("找不到本程序的位置".into())
            }
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let g = ScreenGuard::new(Box::new(Failing(calls.clone())));
        let h = g.hooks();
        h.before_sunshine_start();
        h.after_sunshine_start();
        assert_eq!(g.mode(), m(1920, 1080, 60));
        g.remove().unwrap();
        assert_eq!(*calls.lock().unwrap(), vec!["before", "after", "removed"]);
    }

    /// 重启画面服务前后的两步经 `ScreenHooks` 传到虚拟屏，按调用顺序记下；删屏后再调什么都不做。
    #[test]
    fn hooks_reach_the_screen_and_stop_after_removal() {
        let mut b = FakeBackend::new(FakeKind::UseMainScreen, None);
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n2 = n.clone();
        b.probe = Some(Arc::new(move || {
            n2.load(std::sync::atomic::Ordering::SeqCst)
        }));
        let g = ScreenGuard::new(b.create(m(1920, 1080, 60)).unwrap());
        let h = g.hooks();
        h.before_sunshine_start();
        n.store(1, std::sync::atomic::Ordering::SeqCst);
        h.after_sunshine_start();
        g.remove().unwrap();
        h.before_sunshine_start();
        h.after_sunshine_start();
        assert_eq!(
            b.log.lock().unwrap().calls,
            vec![("before", 0), ("after", 1), ("removed", 1)]
        );
    }
}
