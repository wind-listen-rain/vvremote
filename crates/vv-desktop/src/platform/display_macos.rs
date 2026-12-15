//! macOS 的副屏后端：私有接口 `CGVirtualDisplay`（CoreGraphics 里的四个类，开源项目 DeskPad 等也这样用）。
//!
//! 要点（2026-12-15 调研时在一台没接显示器的 Mac 上用一个小程序实测过，见 `docs/技术说明.md`“副屏”一节）：
//! - 不需要任何权限和 entitlement，临时签名的程序就能建；建屏约 20 毫秒，设模式约 160 毫秒；
//! - 虚拟屏只在持有那个对象的进程存活期间存在：对象释放或进程退出，屏就没了（正好当兜底，不需要崩溃恢复）；
//! - **显示器编号会变**（加一块虚拟屏再删掉后，原来那块屏的编号变了），所以 `output_name` 每次都重新取；
//! - 在没接显示器的 Mac 上，一建虚拟屏系统原来那块占位屏就被替掉，删掉后才回来。
//!
//! 建屏的代码 2026-12-15 在开发机上实际运行过（用户同意后）：单独建、删，以及一次到安卓模拟器的真实副屏串流。
//! 开发机是远程连着用的无头 Mac，建屏会替掉它原来的屏、可能打断远程连接，所以自动化测试里不建屏
//! （只测列显示器、算位置）；要建屏得显式运行
//! `vvremote --headless virtual-display-test --confirm-create-virtual-display`（见 [`manual_test`]）。
//!
//! ## 画面服务启动的那一刻让虚拟屏临时当主屏（[`VirtualScreen::before_sunshine_start`]）
//!
//! 这依赖 Sunshine 的一个内部行为，不是公开的配置：Sunshine v2026.914 用的输入库 libvirtualhid
//! （`src/platform/macos/macos_backend.cpp`）在 `MacosInputState` 构造时记下 `display {CGMainDisplayID()}`，
//! 此后所有鼠标动作（绝对、相对、点击）都按 `CGDisplayBounds(那块屏)` 换算并夹在这块屏的范围内，没有配置项；
//! 这个对象在 Sunshine 启动时创建（`main.cpp` 里 `input::init()` 在开始监听 `nvhttp::start` 之前）。
//! 所以被控的 Mac 自己还有别的显示器时，平板在副屏上点一下，鼠标会落在 Mac 的主屏上。
//!
//! 对策（2026-12-15 实验证实）：Sunshine 启动时让虚拟屏是主屏，它开始监听（即输入已初始化）后再把主屏换回原来那块。
//! 它记的是显示器编号、范围是每次实时取的，换回去以后点击仍然落在虚拟屏上（实测三个点误差 1 点以内）。
//! 换主屏的办法：一次显示配置里把所有在线显示器的原点都减去目标屏的原点（目标屏到 (0,0)，相对位置不变），
//! 实验里换主屏前后显示器编号不变。
//!
//! - 上游改了这个行为（例如改成按采集的屏换算，或在别的时刻取主屏）：这两步就白做，最坏退回“点击落在主屏上”，不会更糟。
//! - 已知代价：那一两秒里 Mac 的菜单栏和程序坞可能跳到虚拟屏上再跳回；接了真显示器的 Mac 上还没试过
//!   （可用 `virtual-display-test --as-main-seconds N` 观察）。
//! - 只有虚拟屏一块屏、或它本来就是主屏时什么都不做。
//! - **换主屏交给子进程**（`vvremote --headless display-set-main --id N`，见 [`set_main_command`]）：
//!   2026-12-15 真机实测，一个进程自己用显示配置换过主屏（换过去再换回来）之后，这个进程里的
//!   `CGGetOnlineDisplayList` 就不再反映显示器的增减（自己做的配置仍能看到），结果删屏时报“释放后 3 秒还能看到它”、
//!   同一进程里第二次建屏报“3 秒内没有出现”；在查询前跑 CFRunLoop、Begin 加 Cancel 都无效。
//!   由另一个进程换（换过去、换回来都是），建屏的进程之后照常能看到增减。所以被控端进程里只做只读查询，
//!   不再为换主屏调用 `apply_origins`（`arrange` 只摆虚拟屏自己的位置、不换主屏，没有这个问题，仍在进程内做）。

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::time::{Duration, Instant};

use objc2::encode::{Encode, Encoding};
use objc2::msg_send;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2_foundation::{NSArray, NSString};
use vv_agent::ExtendMode;

use crate::core::extend::{Availability, CreateError, DisplayBackend, VirtualScreen};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

// SAFETY: 与 CoreGraphics 的 CGSize（两个 CGFloat，64 位系统上是 double）布局相同。
unsafe impl Encode for CGSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

type CGDirectDisplayID = u32;
type CGDisplayConfigRef = *mut c_void;
type CGDisplayModeRef = *mut c_void;
type CFArrayRef = *const c_void;
/// `kCGConfigureForSession`：只在这次登录期间有效。
const CONFIGURE_FOR_SESSION: u32 = 1;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetOnlineDisplayList(max: u32, ids: *mut CGDirectDisplayID, count: *mut u32) -> i32;
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGDisplayBounds(id: CGDirectDisplayID) -> CGRect;
    fn CGDisplayMirrorsDisplay(id: CGDirectDisplayID) -> CGDirectDisplayID;
    fn CGBeginDisplayConfiguration(cfg: *mut CGDisplayConfigRef) -> i32;
    fn CGConfigureDisplayOrigin(
        cfg: CGDisplayConfigRef,
        id: CGDirectDisplayID,
        x: i32,
        y: i32,
    ) -> i32;
    fn CGConfigureDisplayMirrorOfDisplay(
        cfg: CGDisplayConfigRef,
        id: CGDirectDisplayID,
        master: CGDirectDisplayID,
    ) -> i32;
    fn CGCompleteDisplayConfiguration(cfg: CGDisplayConfigRef, option: u32) -> i32;
    fn CGCancelDisplayConfiguration(cfg: CGDisplayConfigRef) -> i32;
    fn CGDisplayCopyAllDisplayModes(id: CGDirectDisplayID, options: *const c_void) -> CFArrayRef;
    fn CGDisplayModeGetWidth(mode: CGDisplayModeRef) -> usize;
    fn CGDisplayModeGetHeight(mode: CGDisplayModeRef) -> usize;
    fn CGConfigureDisplayWithDisplayMode(
        cfg: CGDisplayConfigRef,
        id: CGDirectDisplayID,
        mode: CGDisplayModeRef,
        options: *const c_void,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(a: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(a: CFArrayRef, i: isize) -> *const c_void;
    fn CFRelease(p: *const c_void);
}

unsafe extern "C" {
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut AnyObject;
}

/// 副屏用的序列号。
const SERIAL_EXTEND: u32 = 1;
/// 手动测试建的屏用的序列号。
const SERIAL_MANUAL_TEST: u32 = 2;

/// 一块在线的显示器。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Display {
    pub id: u32,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub main: bool,
    /// 在复制哪块屏（0 为没有复制）。
    pub mirror_of: u32,
}

/// 现在在线的显示器（不建屏，只读）。
pub fn list_displays() -> Vec<Display> {
    let mut ids = [0u32; 32];
    let mut n = 0u32;
    // SAFETY: 缓冲区长度与传入的上限一致。
    let r = unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) };
    if r != 0 {
        return Vec::new();
    }
    // SAFETY: 只读查询。
    let main = unsafe { CGMainDisplayID() };
    ids[..(n as usize).min(ids.len())]
        .iter()
        .map(|&id| {
            // SAFETY: 同上。
            let (b, m) = unsafe { (CGDisplayBounds(id), CGDisplayMirrorsDisplay(id)) };
            Display {
                id,
                x: b.origin.x,
                y: b.origin.y,
                w: b.size.width,
                h: b.size.height,
                main: id == main,
                mirror_of: m,
            }
        })
        .collect()
}

/// 主屏的编号（测试用后端把它当作“副屏”交给 Sunshine）。
pub fn main_output_name() -> Option<String> {
    // SAFETY: 只读查询。
    let id = unsafe { CGMainDisplayID() };
    (id != 0).then(|| id.to_string())
}

/// 新屏应放的位置：其它屏最右边的那条边，顶边与主屏对齐。
pub fn right_of(others: &[Display]) -> (i32, i32) {
    let x = others
        .iter()
        .map(|d| (d.x + d.w).round() as i32)
        .max()
        .unwrap_or(0);
    let y = others
        .iter()
        .find(|d| d.main)
        .map(|d| d.y.round() as i32)
        .unwrap_or(0);
    (x, y)
}

/// 让 `target` 当主屏时各块屏的新原点：所有屏的原点都减去 `target` 的原点（`target` 到 (0,0)，相对位置不变）。
/// 在复制别的屏的屏（`mirror_of != 0`）跟着被复制的屏走，不单独设。`target` 不在列表里时返回 `None`。
pub fn origins_with_main(displays: &[Display], target: u32) -> Option<Vec<(u32, i32, i32)>> {
    let t = displays.iter().find(|d| d.id == target)?;
    let (tx, ty) = (t.x.round() as i32, t.y.round() as i32);
    Some(
        displays
            .iter()
            .filter(|d| d.mirror_of == 0)
            .map(|d| (d.id, d.x.round() as i32 - tx, d.y.round() as i32 - ty))
            .collect(),
    )
}

/// 各块屏现在的原点（不含在复制别的屏的屏）。
fn origins_of(displays: &[Display]) -> Vec<(u32, i32, i32)> {
    displays
        .iter()
        .filter(|d| d.mirror_of == 0)
        .map(|d| (d.id, d.x.round() as i32, d.y.round() as i32))
        .collect()
}

/// 一次显示配置里设好各块屏的原点。
fn apply_origins(origins: &[(u32, i32, i32)]) -> Result<(), String> {
    // SAFETY: 标准的“开始—配置—完成”流程，失败时取消。
    unsafe {
        let mut cfg: CGDisplayConfigRef = std::ptr::null_mut();
        if CGBeginDisplayConfiguration(&mut cfg) != 0 || cfg.is_null() {
            return Err("开始改显示器配置失败".into());
        }
        for &(id, x, y) in origins {
            let r = CGConfigureDisplayOrigin(cfg, id, x, y);
            if r != 0 {
                CGCancelDisplayConfiguration(cfg);
                return Err(format!("设显示器 {id} 的位置失败（错误码 {r}）"));
            }
        }
        let r = CGCompleteDisplayConfiguration(cfg, CONFIGURE_FOR_SESSION);
        if r != 0 {
            return Err(format!("应用显示器配置失败（错误码 {r}）"));
        }
    }
    Ok(())
}

/// 等主屏变成 `id`（最多 `limit`）。
fn wait_main(id: u32, limit: Duration) -> bool {
    let t0 = Instant::now();
    loop {
        // SAFETY: 只读查询。
        if unsafe { CGMainDisplayID() } == id {
            return true;
        }
        if t0.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 一行说明各块屏的编号、位置、谁是主屏（日志用）。
fn layout_line(displays: &[Display]) -> String {
    displays
        .iter()
        .map(|d| {
            format!(
                "{}@({},{}){}",
                d.id,
                d.x.round() as i32,
                d.y.round() as i32,
                if d.main { "主" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("，")
}

/// 临时换主屏之前的样子。
#[derive(Debug, Clone)]
struct SavedLayout {
    /// 原来的主屏。
    main: u32,
    /// 原来各块屏的原点。
    origins: Vec<(u32, i32, i32)>,
}

/// 建好的虚拟屏：持有 `CGVirtualDisplay` 对象，释放它屏就没了。
struct MacScreen {
    display: Option<Retained<AnyObject>>,
    id: u32,
    mode: ExtendMode,
    /// 正处在（或可能处在）“临时当主屏”的状态（见本文件开头的说明）：换之前的样子。
    saved: Option<SavedLayout>,
}

impl MacScreen {
    /// 让虚拟屏临时当主屏（已经是、或只有它一块屏时什么都不做）。
    /// 本进程只做只读查询，真正的换主屏交给子进程（见本文件开头的说明）。
    fn make_main(&mut self) -> Result<(), String> {
        let all = list_displays();
        if all.len() <= 1 {
            return Ok(());
        }
        let Some(main) = all.iter().find(|d| d.main).map(|d| d.id) else {
            return Err("找不到现在的主屏".into());
        };
        if main == self.id {
            return Ok(());
        }
        if !all.iter().any(|d| d.id == self.id) {
            return Err("在线显示器里找不到虚拟屏".into());
        }
        // 先记下来（上次没换回去时保留最早的那份）：子进程就算失败或超时也可能已经换了，之后照样换回去。
        if self.saved.is_none() {
            self.saved = Some(SavedLayout {
                main,
                origins: origins_of(&all),
            });
        }
        let r = set_main_via_child(self.id)?;
        tracing::info!(
            "[副屏] 画面服务启动前让虚拟屏临时当主屏（由子进程换）：{} → {}",
            layout_line(&r.before),
            layout_line(&r.after)
        );
        Ok(())
    }

    /// 把主屏换回原来那块（没换过时什么都不做）。同样交给子进程。
    fn restore_main(&mut self) -> Result<(), String> {
        let Some(saved) = self.saved.take() else {
            return Ok(());
        };
        let all = list_displays();
        if !all.iter().any(|d| d.id == saved.main) {
            return Err(format!(
                "原来的主屏（编号 {}）已经不在了，没有换回去；现在：{}",
                saved.main,
                layout_line(&all)
            ));
        }
        let r = match set_main_via_child(saved.main) {
            Ok(r) => r,
            Err(e) => {
                // 留着，删屏时再试一次。
                self.saved = Some(saved);
                return Err(e);
            }
        };
        let changed = origin_changes(&saved.origins, &r.after);
        if !changed.is_empty() {
            tracing::warn!(
                "[副屏] 主屏换回去后，有的显示器位置和换之前不一样：{}",
                changed.join("；")
            );
        }
        tracing::info!(
            "[副屏] 画面服务已启动，主屏换回原来那块（由子进程换）：{} → {}",
            layout_line(&r.before),
            layout_line(&r.after)
        );
        Ok(())
    }
}

/// 与换之前比，哪些屏的原点变了（`now` 里已经没有的屏不算）。
fn origin_changes(saved: &[(u32, i32, i32)], now: &[Display]) -> Vec<String> {
    saved
        .iter()
        .filter_map(|&(id, x, y)| {
            let d = now.iter().find(|d| d.id == id)?;
            let (cx, cy) = (d.x.round() as i32, d.y.round() as i32);
            ((cx, cy) != (x, y)).then(|| format!("{id}：原来 ({x},{y})，现在 ({cx},{cy})"))
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// 换主屏的子进程

/// 子进程最多跑多久（换主屏本身约 1 秒以内）。
const SET_MAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// 子进程换主屏的结果：换之前和换之后的布局。
#[derive(Debug, Clone, PartialEq)]
pub struct SetMainReport {
    pub before: Vec<Display>,
    pub after: Vec<Display>,
}

fn displays_json(ds: &[Display]) -> serde_json::Value {
    serde_json::Value::Array(
        ds.iter()
            .map(|d| {
                serde_json::json!({
                    "id": d.id, "x": d.x, "y": d.y, "w": d.w, "h": d.h,
                    "main": d.main, "mirror_of": d.mirror_of,
                })
            })
            .collect(),
    )
}

fn displays_from_json(v: &serde_json::Value) -> Option<Vec<Display>> {
    v.as_array()?
        .iter()
        .map(|d| {
            Some(Display {
                id: d["id"].as_u64()? as u32,
                x: d["x"].as_f64()?,
                y: d["y"].as_f64()?,
                w: d["w"].as_f64()?,
                h: d["h"].as_f64()?,
                main: d["main"].as_bool()?,
                mirror_of: d["mirror_of"].as_u64()? as u32,
            })
        })
        .collect()
}

impl SetMainReport {
    /// 子进程打印的一行（JSON）。
    pub fn to_line(&self) -> String {
        serde_json::json!({
            "before": displays_json(&self.before),
            "after": displays_json(&self.after),
        })
        .to_string()
    }

    /// 从子进程的标准输出里找那一行。
    pub fn parse(out: &str) -> Option<Self> {
        out.lines().rev().find_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l.trim()).ok()?;
            Some(Self {
                before: displays_from_json(&v["before"])?,
                after: displays_from_json(&v["after"])?,
            })
        })
    }
}

/// 在**本进程**里让 `id` 当主屏（`display-set-main` 子命令用；被控端进程里不要调用，见本文件开头的说明）。
/// 已经是主屏时什么都不做。失败时返回原因和（能拿到的）布局。
pub fn set_main_here(id: u32) -> Result<SetMainReport, (String, Option<SetMainReport>)> {
    let before = list_displays();
    if before.iter().any(|d| d.id == id && d.main) {
        return Ok(SetMainReport {
            after: before.clone(),
            before,
        });
    }
    let target = origins_with_main(&before, id)
        .ok_or_else(|| (format!("在线显示器里没有编号 {id}"), None))?;
    apply_origins(&target).map_err(|e| (e, None))?;
    let ok = wait_main(id, Duration::from_secs(1));
    let report = SetMainReport {
        before,
        after: list_displays(),
    };
    if ok {
        Ok(report)
    } else {
        Err((
            format!("改了显示器位置，但 1 秒内主屏没有变成编号 {id}"),
            Some(report),
        ))
    }
}

/// `vvremote --headless display-set-main --id N` 的全部工作：成功时把布局打印成一行 JSON、返回 0；
/// 失败时原因写到标准错误、返回 1（能拿到布局时照样打印）。不碰数据目录、不写日志文件、不拿单实例锁。
pub fn set_main_command(id: u32) -> i32 {
    match set_main_here(id) {
        Ok(r) => {
            println!("{}", r.to_line());
            0
        }
        Err((e, r)) => {
            if let Some(r) = r {
                println!("{}", r.to_line());
            }
            eprintln!("{e}");
            1
        }
    }
}

/// 子进程的参数（`main.rs` 里的子命令要与之对应；那里有解析测试）。
pub fn set_main_args(id: u32) -> Vec<String> {
    vec![
        "--headless".into(),
        "display-set-main".into(),
        "--id".into(),
        id.to_string(),
    ]
}

/// 由本程序的另一个进程让 `id` 当主屏。
fn set_main_via_child(id: u32) -> Result<SetMainReport, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("找不到本程序的位置，没法换主屏：{e}"))?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(set_main_args(id));
    let out = run_with_timeout(cmd, SET_MAIN_TIMEOUT)?;
    SetMainReport::parse(&out)
        .ok_or_else(|| format!("换主屏的子进程没有给出布局（输出：{}）", out.trim()))
}

/// 运行一个短命的子进程：标准输入接空，标准输出和标准错误收下来（输出很少，不会把管道写满）；
/// 超过 `limit` 就杀掉当失败。成功（退出码 0）时返回标准输出，否则返回原因（含标准错误）。
pub fn run_with_timeout(mut cmd: std::process::Command, limit: Duration) -> Result<String, String> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("没能启动换主屏的子进程：{e}"))?;
    let t0 = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if t0.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "换主屏的子进程 {} 秒内没有结束，已结束它",
                    limit.as_secs_f64()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("等换主屏的子进程时出错：{e}"));
            }
        }
    };
    let mut out = String::new();
    let mut err = String::new();
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_string(&mut out);
    }
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    if status.success() {
        Ok(out)
    } else {
        Err(format!("换主屏的子进程失败（{status}）：{}", err.trim()))
    }
}

// SAFETY: 只持有对象的引用计数，释放（release）可以在任何线程做；不在别的线程调用它的方法。
unsafe impl Send for MacScreen {}

impl VirtualScreen for MacScreen {
    fn mode(&self) -> ExtendMode {
        self.mode
    }
    fn sunshine_conf(&self) -> Vec<(String, String)> {
        vec![("output_name".into(), self.id.to_string())]
    }
    fn describe(&self) -> String {
        format!("虚拟屏（显示器编号 {}，{}）", self.id, self.mode.label())
    }
    fn remove(mut self: Box<Self>) -> Result<(), String> {
        let id = self.id;
        // 还处在“临时当主屏”的状态：先换回去，免得删屏后系统自己挑一块当主屏、位置乱掉。
        if self.saved.is_some()
            && let Err(e) = self.restore_main()
        {
            tracing::warn!("[副屏] 删屏前没能把主屏换回去：{e}");
        }
        drop(self.display.take());
        // 等它从在线列表里消失（最多 3 秒），消失前 Sunshine 可能还在采集它。
        let t0 = Instant::now();
        while list_displays().iter().any(|d| d.id == id) {
            if t0.elapsed() > Duration::from_secs(3) {
                return Err(format!("释放虚拟屏后 3 秒，系统里还能看到它（编号 {id}）"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }
    fn before_sunshine_start(&mut self) -> Result<(), String> {
        self.make_main()
    }
    fn after_sunshine_start(&mut self) -> Result<(), String> {
        self.restore_main()
    }
}

fn class(name: &std::ffi::CStr) -> Result<&'static AnyClass, String> {
    AnyClass::get(name).ok_or_else(|| {
        format!(
            "这个版本的 macOS 没有 {}（苹果可能改了这个私有接口）",
            name.to_string_lossy()
        )
    })
}

/// 四个类都在吗。
fn classes_present() -> Result<(), String> {
    for c in [
        c"CGVirtualDisplay",
        c"CGVirtualDisplayDescriptor",
        c"CGVirtualDisplayMode",
        c"CGVirtualDisplaySettings",
    ] {
        class(c)?;
    }
    Ok(())
}

/// 要给虚拟屏的模式：请求的那一档，加上比它小的标准档（让系统和 Sunshine 有得选）。
fn modes_for(want: ExtendMode) -> Vec<(usize, usize, f64)> {
    let mut v = vec![(want.width as usize, want.height as usize, want.fps as f64)];
    for (w, h) in crate::core::extend::STANDARD_SIZES.iter().rev() {
        if *w < want.width && *h < want.height {
            v.push((*w as usize, *h as usize, want.fps as f64));
        }
    }
    v
}

/// 建一块虚拟屏（**会改变这台 Mac 的显示器**）。
/// `serial` 是虚拟屏自报的序列号：同厂商、型号、序列号的屏已经在时系统会拒绝再建一块（实测）。
fn create_screen(want: ExtendMode, serial: u32) -> Result<MacScreen, String> {
    classes_present()?;
    let before: Vec<u32> = list_displays().iter().map(|d| d.id).collect();
    // SAFETY: 下面都是按 DeskPad 的头文件（CGVirtualDisplayPrivate.h）调用的方法和参数类型；
    // 对象由 Retained 管理引用计数。
    let display: Retained<AnyObject> = unsafe {
        let desc: Option<Retained<AnyObject>> =
            msg_send![class(c"CGVirtualDisplayDescriptor")?, new];
        let desc = desc.ok_or("建虚拟屏的描述对象失败")?;
        let queue = dispatch_get_global_queue(0, 0);
        let _: () = msg_send![&*desc, setQueue: queue];
        let name = NSString::from_str("vv远程 副屏");
        let _: () = msg_send![&*desc, setName: &*name];
        let _: () = msg_send![&*desc, setMaxPixelsWide: want.width.max(1280)];
        let _: () = msg_send![&*desc, setMaxPixelsHigh: want.height.max(720)];
        // 物理尺寸只影响系统算的像素密度：按约 110 PPI 给。
        let mm = CGSize {
            width: want.width as f64 / 110.0 * 25.4,
            height: want.height as f64 / 110.0 * 25.4,
        };
        let _: () = msg_send![&*desc, setSizeInMillimeters: mm];
        let _: () = msg_send![&*desc, setVendorID: 0x7676u32];
        let _: () = msg_send![&*desc, setProductID: 0x0001u32];
        let _: () = msg_send![&*desc, setSerialNum: serial];
        let a: Allocated<AnyObject> = msg_send![class(c"CGVirtualDisplay")?, alloc];
        let d: Option<Retained<AnyObject>> = msg_send![a, initWithDescriptor: &*desc];
        d.ok_or("系统拒绝建虚拟屏")?
    };
    // SAFETY: 同上。
    let id: u32 = unsafe { msg_send![&*display, displayID] };
    if id == 0 {
        return Err("虚拟屏建好了但拿不到显示器编号".into());
    }
    // SAFETY: 同上。
    let ok: Bool = unsafe {
        let mut modes: Vec<Retained<AnyObject>> = Vec::new();
        for (w, h, r) in modes_for(want) {
            let a: Allocated<AnyObject> = msg_send![class(c"CGVirtualDisplayMode")?, alloc];
            let m: Option<Retained<AnyObject>> =
                msg_send![a, initWithWidth: w, height: h, refreshRate: r];
            modes.push(m.ok_or("建显示模式对象失败")?);
        }
        let arr = NSArray::from_retained_slice(&modes);
        let s: Option<Retained<AnyObject>> = msg_send![class(c"CGVirtualDisplaySettings")?, new];
        let s = s.ok_or("建显示设置对象失败")?;
        let _: () = msg_send![&*s, setHiDPI: 0u32];
        let _: () = msg_send![&*s, setModes: &*arr];
        msg_send![&*display, applySettings: &*s]
    };
    if !ok.as_bool() {
        return Err("系统不接受虚拟屏的显示模式".into());
    }
    // 等它出现在在线列表里。
    let t0 = Instant::now();
    while !list_displays().iter().any(|d| d.id == id) {
        if t0.elapsed() > Duration::from_secs(3) {
            return Err(format!("建了虚拟屏（编号 {id}），但 3 秒内系统里没有出现"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !before.is_empty() {
        tracing::info!("[副屏] 建屏前的显示器：{before:?}；虚拟屏编号 {id}");
    }
    let mut screen = MacScreen {
        display: Some(display),
        id,
        mode: want,
        saved: None,
    };
    if let Err(e) = arrange(id, want) {
        // 摆不好不影响采集，只记下来。
        tracing::warn!("[副屏] 没能把虚拟屏摆成主屏右边的扩展屏：{e}");
    }
    // 系统不一定用我们排第一的那一档（实测：没接显示器的 Mac 上它沿用了原来占位屏的 1920×1080），
    // 上面已经明确要了一次；这里按实际的尺寸上报，免得两端显示的和真实的对不上。
    let t0 = Instant::now();
    while let Some(me) = list_displays().into_iter().find(|d| d.id == id) {
        let (w, h) = (me.w.round() as u32, me.h.round() as u32);
        if (w, h) == (want.width, want.height) {
            break;
        }
        if t0.elapsed() > Duration::from_secs(1) {
            tracing::warn!(
                "[副屏] 要的是 {}×{}，系统给虚拟屏用的是 {w}×{h}，按实际的上报",
                want.width,
                want.height
            );
            screen.mode.width = w;
            screen.mode.height = h;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if list_displays().len() == 1 {
        tracing::info!(
            "[副屏] 这台 Mac 现在只有虚拟屏这一块屏（没接显示器时，系统原来的占位屏会被它替掉）：对方看到的是整个桌面，不是扩展出来的一块"
        );
    }
    Ok(screen)
}

/// 在虚拟屏的可选模式里找 `w`×`h` 的那一档。返回的模式由 `modes` 这个数组持有，数组释放前有效。
///
/// # Safety
/// `modes` 必须是 `CGDisplayCopyAllDisplayModes` 返回的、还没释放的数组。
unsafe fn find_mode(modes: CFArrayRef, w: u32, h: u32) -> Option<CGDisplayModeRef> {
    // SAFETY: 调用方保证数组有效；下标在范围内。
    unsafe {
        (0..CFArrayGetCount(modes))
            .map(|i| CFArrayGetValueAtIndex(modes, i) as CGDisplayModeRef)
            .find(|&m| {
                !m.is_null()
                    && CGDisplayModeGetWidth(m) == w as usize
                    && CGDisplayModeGetHeight(m) == h as usize
            })
    }
}

/// 确保虚拟屏用的是要的那一档分辨率、不是复制别的屏，并放在其它屏的右边（只改虚拟屏自己）。
fn arrange(id: u32, want: ExtendMode) -> Result<(), String> {
    let all = list_displays();
    let me = all.iter().find(|d| d.id == id).ok_or("找不到虚拟屏")?;
    let others: Vec<Display> = all.iter().copied().filter(|d| d.id != id).collect();
    let (x, y) = right_of(&others);
    let size_ok = (me.w.round() as u32, me.h.round() as u32) == (want.width, want.height);
    if size_ok && me.mirror_of == 0 && (me.x.round() as i32, me.y.round() as i32) == (x, y) {
        return Ok(());
    }
    // SAFETY: 标准的“开始—配置—完成”流程，失败时取消；模式数组在流程结束后释放。
    unsafe {
        let modes: CFArrayRef = if size_ok {
            std::ptr::null()
        } else {
            CGDisplayCopyAllDisplayModes(id, std::ptr::null())
        };
        let mode = if modes.is_null() {
            None
        } else {
            find_mode(modes, want.width, want.height)
        };
        let release = || {
            if !modes.is_null() {
                CFRelease(modes);
            }
        };
        let mut cfg: CGDisplayConfigRef = std::ptr::null_mut();
        if CGBeginDisplayConfiguration(&mut cfg) != 0 || cfg.is_null() {
            release();
            return Err("开始改显示器配置失败".into());
        }
        let mut r = 0;
        if me.mirror_of != 0 {
            r = CGConfigureDisplayMirrorOfDisplay(cfg, id, 0);
        }
        if r == 0
            && let Some(m) = mode
        {
            r = CGConfigureDisplayWithDisplayMode(cfg, id, m, std::ptr::null());
        }
        if r == 0 {
            r = CGConfigureDisplayOrigin(cfg, id, x, y);
        }
        if r != 0 {
            CGCancelDisplayConfiguration(cfg);
            release();
            return Err(format!("改显示器配置失败（错误码 {r}）"));
        }
        let r = CGCompleteDisplayConfiguration(cfg, CONFIGURE_FOR_SESSION);
        release();
        if r != 0 {
            return Err(format!("应用显示器配置失败（错误码 {r}）"));
        }
    }
    Ok(())
}

/// macOS 后端。
pub struct MacBackend;

impl DisplayBackend for MacBackend {
    fn name(&self) -> &'static str {
        "macOS 虚拟屏（CGVirtualDisplay）"
    }
    fn availability(&self) -> Availability {
        match classes_present() {
            Ok(()) => Availability::Ready("macOS 虚拟屏".into()),
            Err(e) => Availability::Unsupported(e),
        }
    }
    fn create(&self, want: ExtendMode) -> Result<Box<dyn VirtualScreen>, CreateError> {
        create_screen(want, SERIAL_EXTEND)
            .map(|s| Box::new(s) as Box<dyn VirtualScreen>)
            .map_err(|e| CreateError::failed(format!("{e}（没有改动任何显示器）")))
    }
    fn recover(&self) -> Option<String> {
        // 进程退出时虚拟屏就没了，没有要恢复的。
        None
    }
}

/// 手动测试：真的建一块虚拟屏、保持 `secs` 秒、再删掉，前后打印显示器列表。
/// `as_main_secs` 有值时，建屏后先让虚拟屏临时当主屏这么多秒再换回去（副屏时画面服务启动前后的那两步），
/// 前后各打印一次，用来在接了真显示器的 Mac 上观察副作用（菜单栏、程序坞、窗口位置）。
/// **会改变这台 Mac 的显示器**（无头的 Mac 上会替掉原来的占位屏，可能打断远程连接），只在明确同意后运行。
pub fn manual_test(want: ExtendMode, secs: u64, as_main_secs: Option<u64>) -> Result<(), String> {
    let show = |tag: &str| {
        println!("{tag}：");
        for d in list_displays() {
            println!(
                "  编号 {}：{}×{} 位于 ({}, {}){}{}",
                d.id,
                d.w,
                d.h,
                d.x,
                d.y,
                if d.main { "，主屏" } else { "" },
                if d.mirror_of != 0 {
                    format!("，复制 {}", d.mirror_of)
                } else {
                    String::new()
                }
            );
        }
    };
    show("建屏前");
    let t0 = Instant::now();
    // 用另一个序列号，这样手动测试建的屏在的时候，副屏照样能建（用来模拟“接了显示器的 Mac”）。
    // 环境变量 VV_VDISPLAY_TEST_SERIAL 可以再换一个序列号：同时开两个手动测试（一个当“真显示器”，一个试“临时当主屏”）时用。
    let serial = std::env::var("VV_VDISPLAY_TEST_SERIAL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(SERIAL_MANUAL_TEST);
    let s = create_screen(want, serial)?;
    println!(
        "已建虚拟屏，编号 {}，用时 {} 毫秒；Sunshine 的 output_name 应为 {}",
        s.id,
        t0.elapsed().as_millis(),
        s.id
    );
    show("建屏后");
    let mut s = s;
    if let Some(n) = as_main_secs {
        if list_displays().len() <= 1 {
            println!("这台 Mac 现在只有虚拟屏这一块屏（它本来就是主屏），跳过“临时当主屏”");
        } else {
            let t0 = Instant::now();
            let r = s.make_main();
            println!(
                "让虚拟屏临时当主屏：{}，用时 {} 毫秒",
                match &r {
                    Ok(()) => "成功".to_string(),
                    Err(e) => format!("失败（{e}）"),
                },
                t0.elapsed().as_millis()
            );
            show("临时当主屏时");
            std::thread::sleep(Duration::from_secs(n));
            let t0 = Instant::now();
            let r = s.restore_main();
            println!(
                "把主屏换回去：{}，用时 {} 毫秒",
                match &r {
                    Ok(()) => "成功".to_string(),
                    Err(e) => format!("失败（{e}）"),
                },
                t0.elapsed().as_millis()
            );
            show("换回之后");
        }
    }
    std::thread::sleep(Duration::from_secs(secs));
    Box::new(s).remove()?;
    show("删屏后");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只读：能列出显示器、四个类在不在都能回答（不建屏）。
    #[test]
    fn read_only_queries() {
        let _ = list_displays();
        let _ = classes_present();
        let _ = main_output_name();
    }

    #[test]
    fn placement_and_modes() {
        let d = |id, x, y, w, h, main| Display {
            id,
            x,
            y,
            w,
            h,
            main,
            mirror_of: 0,
        };
        assert_eq!(
            right_of(&[
                d(1, 0.0, 0.0, 1920.0, 1080.0, true),
                d(2, -1440.0, 0.0, 1440.0, 900.0, false)
            ]),
            (1920, 0)
        );
        assert_eq!(right_of(&[]), (0, 0));
        let m = modes_for(ExtendMode {
            width: 2560,
            height: 1440,
            fps: 60,
        });
        assert_eq!(m[0], (2560, 1440, 60.0));
        assert!(m.contains(&(1920, 1080, 60.0)) && m.contains(&(1280, 720, 60.0)));
        assert!(!m.contains(&(3840, 2160, 60.0)));
    }

    /// 子进程打印的一行能原样解析回来；前面混了别的输出也能找到。
    #[test]
    fn set_main_report_round_trip() {
        let d = |id, x, main| Display {
            id,
            x,
            y: 0.0,
            w: 1920.0,
            h: 1080.0,
            main,
            mirror_of: 0,
        };
        let r = SetMainReport {
            before: vec![d(1, 0.0, true), d(9, 1920.0, false)],
            after: vec![d(1, -1920.0, false), d(9, 0.0, true)],
        };
        let out = format!("别的输出\n{}\n", r.to_line());
        assert_eq!(SetMainReport::parse(&out), Some(r.clone()));
        assert_eq!(SetMainReport::parse("没有 JSON"), None);
        assert_eq!(SetMainReport::parse("{\"before\":[]}"), None);
        // 核对换回去后的位置：一样的不报，变了的报，已经不在的不算。
        assert!(origin_changes(&[(1, -1920, 0), (9, 0, 0)], &r.after).is_empty());
        let c = origin_changes(&[(1, 0, 0), (5, 3, 3)], &r.after);
        assert_eq!(c.len(), 1, "{c:?}");
        assert!(c[0].starts_with("1："));
    }

    /// 子进程：成功时拿到标准输出；退出码非 0、程序不存在、超时都当失败（超时的会被杀掉）。
    #[test]
    fn child_runner_outcomes() {
        let sh = |script: &str| {
            let mut c = std::process::Command::new("/bin/sh");
            c.args(["-c", script]);
            c
        };
        let ok = run_with_timeout(sh("echo hello"), Duration::from_secs(5)).unwrap();
        assert_eq!(ok.trim(), "hello");
        let e = run_with_timeout(sh("echo 坏了 >&2; exit 3"), Duration::from_secs(5)).unwrap_err();
        assert!(e.contains("坏了"), "{e}");
        let e = run_with_timeout(
            std::process::Command::new("/nonexistent/vvremote"),
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(e.contains("没能启动"), "{e}");
        let t0 = Instant::now();
        let e = run_with_timeout(sh("sleep 30"), Duration::from_millis(300)).unwrap_err();
        assert!(e.contains("没有结束"), "{e}");
        assert!(t0.elapsed() < Duration::from_secs(5));
        // 标准输入接的是空：读标准输入的子进程不会卡住。
        let ok = run_with_timeout(sh("cat; echo done"), Duration::from_secs(5)).unwrap();
        assert_eq!(ok.trim(), "done");
    }

    /// 换主屏：所有屏一起平移，目标屏到 (0,0)，相对位置不变；复制别的屏的屏不单独设；换回去回到原样。
    #[test]
    fn origins_for_switching_main() {
        let d = |id, x, y, w, h, main, mirror_of| Display {
            id,
            x,
            y,
            w,
            h,
            main,
            mirror_of,
        };
        // 主屏 1 在 (0,0)，左边一块 2，虚拟屏 9 在主屏右边，另有一块复制主屏的 3。
        let before = [
            d(1, 0.0, 0.0, 1920.0, 1080.0, true, 0),
            d(2, -1440.0, 100.0, 1440.0, 900.0, false, 0),
            d(9, 1920.0, 0.0, 2560.0, 1440.0, false, 0),
            d(3, 0.0, 0.0, 1920.0, 1080.0, false, 1),
        ];
        let as_main = origins_with_main(&before, 9).unwrap();
        assert_eq!(as_main, vec![(1, -1920, 0), (2, -3360, 100), (9, 0, 0)]);
        // 换完之后的样子（系统把复制屏跟着主屏走），再让 1 当主屏：回到原样。
        let after = [
            d(1, -1920.0, 0.0, 1920.0, 1080.0, false, 0),
            d(2, -3360.0, 100.0, 1440.0, 900.0, false, 0),
            d(9, 0.0, 0.0, 2560.0, 1440.0, true, 0),
            d(3, -1920.0, 0.0, 1920.0, 1080.0, false, 1),
        ];
        assert_eq!(origins_with_main(&after, 1).unwrap(), origins_of(&before));
        // 虚拟屏在上方、坐标带小数：取整后平移。
        let odd = [
            d(1, 0.0, 0.0, 1920.0, 1080.0, true, 0),
            d(9, 200.4, -1440.0, 2560.0, 1440.0, false, 0),
        ];
        assert_eq!(
            origins_with_main(&odd, 9).unwrap(),
            vec![(1, -200, 1440), (9, 0, 0)]
        );
        // 目标不在列表里。
        assert_eq!(origins_with_main(&before, 42), None);
        // 已经是主屏：什么都不变。
        assert_eq!(origins_with_main(&before, 1).unwrap(), origins_of(&before));
    }
}
