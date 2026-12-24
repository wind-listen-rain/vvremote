//! Windows 的副屏后端：用户自己装好的 Virtual Display Driver（VDD）。
//!
//! **这一整段只在 Mac 上交叉编译过，没有在 Windows 上运行过。** 所以写得很保守：
//! - 每一步都检查返回值；管道操作有超时；
//! - 只改虚拟屏自己的那条显示路径（打开它、摆到主屏右边、结束时再断开），**任何时候都不改物理屏的设置**
//!   （不改分辨率、不改主屏、不关别的屏）；
//! - 改显示配置时不写进系统的配置数据库（不带 `SDC_SAVE_TO_DATABASE`），万一出了岔子，重启电脑就回到原样；
//! - 中途任何一步失败都按相反的顺序撤销已经做过的改动，并给出中文原因；
//! - 改动前在数据目录里写记号（[`Undo`]），程序崩溃后下次启动按记号撤销。
//!
//! 驱动的命令和回复格式见 [`crate::core::vdd`]（那里的纯函数在 Mac 上有单元测试）。

#![allow(clippy::upper_case_acronyms)]

use std::ffi::c_void;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use vv_agent::ExtendMode;
use windows_sys::Win32::Storage::FileSystem::{SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT};

use crate::core::extend::{
    Availability, CreateError, DisplayBackend, VDD_HELP, VirtualScreen, pick_mode, windows_conf,
};
use crate::core::vdd::{self, ActivePath, Area, TargetState, Undo};

type Handle = *mut c_void;

// ------------------------------------------------------------------------------------------
// 系统接口（user32 的显示配置、kernel32 的管道）。结构体的布局按 Windows SDK 的 wingdi.h，
// 大小用编译期断言核对（交叉编译时会检查）。

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct LUID {
    low: u32,
    high: i32,
}

impl LUID {
    fn key(self) -> u64 {
        ((self.high as u32 as u64) << 32) | self.low as u64
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct PathSourceInfo {
    adapter: LUID,
    id: u32,
    mode_idx: u32,
    status: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct Rational {
    num: u32,
    den: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct PathTargetInfo {
    adapter: LUID,
    id: u32,
    mode_idx: u32,
    tech: u32,
    rotation: u32,
    scaling: u32,
    refresh: Rational,
    scanline: u32,
    available: i32,
    status: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct PathInfo {
    src: PathSourceInfo,
    tgt: PathTargetInfo,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct ModeInfo {
    info_type: u32,
    id: u32,
    adapter: LUID,
    /// 联合体（目标模式 48 字节 / 源模式 20 字节 / 桌面图像 40 字节），按 8 字节对齐。
    data: [u64; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DeviceInfoHeader {
    kind: u32,
    size: u32,
    adapter: LUID,
    id: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TargetDeviceName {
    header: DeviceInfoHeader,
    flags: u32,
    tech: u32,
    edid_mfg: u16,
    edid_product: u16,
    connector: u32,
    friendly: [u16; 64],
    path: [u16; 128],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SourceDeviceName {
    header: DeviceInfoHeader,
    gdi: [u16; 32],
}

const _: () = assert!(std::mem::size_of::<PathInfo>() == 72);
const _: () = assert!(std::mem::size_of::<ModeInfo>() == 64);
const _: () = assert!(std::mem::size_of::<TargetDeviceName>() == 420);
const _: () = assert!(std::mem::size_of::<SourceDeviceName>() == 84);

const QDC_ALL_PATHS: u32 = 0x1;
const QDC_ONLY_ACTIVE_PATHS: u32 = 0x2;
const SDC_USE_SUPPLIED_DISPLAY_CONFIG: u32 = 0x20;
const SDC_VALIDATE: u32 = 0x40;
const SDC_APPLY: u32 = 0x80;
const SDC_ALLOW_CHANGES: u32 = 0x400;
const PATH_ACTIVE: u32 = 0x1;
const MODE_IDX_INVALID: u32 = 0xFFFF_FFFF;
const MODE_TYPE_SOURCE: u32 = 1;
const GET_SOURCE_NAME: u32 = 1;
const GET_TARGET_NAME: u32 = 2;
const ERROR_SUCCESS: i32 = 0;
const ERROR_INSUFFICIENT_BUFFER: i32 = 122;

#[link(name = "user32")]
unsafe extern "system" {
    fn GetDisplayConfigBufferSizes(flags: u32, n_paths: *mut u32, n_modes: *mut u32) -> i32;
    fn QueryDisplayConfig(
        flags: u32,
        n_paths: *mut u32,
        paths: *mut PathInfo,
        n_modes: *mut u32,
        modes: *mut ModeInfo,
        topology: *mut u32,
    ) -> i32;
    fn SetDisplayConfig(
        n_paths: u32,
        paths: *const PathInfo,
        n_modes: u32,
        modes: *const ModeInfo,
        flags: u32,
    ) -> i32;
    fn DisplayConfigGetDeviceInfo(header: *mut DeviceInfoHeader) -> i32;
}

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const OPEN_EXISTING: u32 = 3;
const ERROR_BROKEN_PIPE: i32 = 109;
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PIPE_BUSY: i32 = 231;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *mut c_void,
        disposition: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    fn WriteFile(
        file: Handle,
        buf: *const u8,
        len: u32,
        written: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn ReadFile(
        file: Handle,
        buf: *mut u8,
        len: u32,
        read: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn PeekNamedPipe(
        pipe: Handle,
        buf: *mut u8,
        len: u32,
        read: *mut u32,
        avail: *mut u32,
        left: *mut u32,
    ) -> i32;
    fn WaitNamedPipeW(name: *const u16, timeout: u32) -> i32;
    fn CloseHandle(h: Handle) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

// ------------------------------------------------------------------------------------------
// 驱动的管道

/// 发一条命令，读回复直到驱动断开或超时（`wait` 为读回复最多等多久）。管道不存在时返回 `Err(None)`
/// （驱动没装或没在运行），别的错误返回 `Err(Some(说明))`。
fn pipe_command(cmd: &str, wait: Duration) -> Result<String, Option<String>> {
    let bytes = vdd::encode_command(cmd).ok_or_else(|| Some("命令太长".to_string()))?;
    let name = wide(vdd::PIPE_NAME);
    let invalid = usize::MAX as Handle;
    let mut tries = 0;
    // 完整安装时本进程是 SYSTEM，而没装驱动的电脑上谁都可以先建一个同名管道等着：只许对方识别我们是谁，
    // 不许冒用我们的身份（不写这两项时系统默认允许冒用）。驱动只读命令，用不着冒用。
    let flags = SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
    let h = loop {
        // SAFETY: 名字以 0 结尾；其余参数是常量或空指针。
        let h = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                flags,
                std::ptr::null_mut(),
            )
        };
        if h != invalid && !h.is_null() {
            break h;
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(ERROR_FILE_NOT_FOUND) => return Err(None),
            // 驱动一次只服务一个连接，正忙时等它空出来（最多 2 秒，试 3 次）。
            Some(ERROR_PIPE_BUSY) if tries < 3 => {
                tries += 1;
                // SAFETY: 同上。
                unsafe { WaitNamedPipeW(name.as_ptr(), 2000) };
            }
            _ => return Err(Some(format!("打不开驱动的管道：{e}"))),
        }
    };
    struct Close(Handle);
    impl Drop for Close {
        fn drop(&mut self) {
            // SAFETY: 句柄是上面打开的，只关一次。
            unsafe { CloseHandle(self.0) };
        }
    }
    let _close = Close(h);
    let mut written = 0u32;
    // SAFETY: 缓冲区在调用期间有效，长度不超过 240 字节。
    let ok = unsafe {
        WriteFile(
            h,
            bytes.as_ptr(),
            bytes.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || written as usize != bytes.len() {
        return Err(Some(format!(
            "向驱动发命令失败：{}",
            std::io::Error::last_os_error()
        )));
    }
    // 读回复：先用 PeekNamedPipe 看有没有数据（不阻塞），有才读；驱动处理完就断开（ERROR_BROKEN_PIPE）。
    let t0 = Instant::now();
    let mut out = Vec::new();
    let mut buf = vec![0u8; 4096];
    loop {
        let mut avail = 0u32;
        // SAFETY: 只取可读字节数。
        let ok = unsafe {
            PeekNamedPipe(
                h,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut avail,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_BROKEN_PIPE) {
                break;
            }
            return Err(Some(format!("读驱动的回复失败：{e}")));
        }
        if avail > 0 {
            let mut got = 0u32;
            let n = (avail as usize).min(buf.len()) as u32;
            // SAFETY: 有 avail 个字节可读，读的长度不超过缓冲区。
            let ok = unsafe { ReadFile(h, buf.as_mut_ptr(), n, &mut got, std::ptr::null_mut()) };
            if ok == 0 {
                let e = std::io::Error::last_os_error();
                // 消息模式的管道里一条消息比缓冲区长时会报 ERROR_MORE_DATA（234），已读到的照样要。
                if e.raw_os_error() != Some(234) {
                    if e.raw_os_error() == Some(ERROR_BROKEN_PIPE) {
                        break;
                    }
                    return Err(Some(format!("读驱动的回复失败：{e}")));
                }
            }
            out.extend_from_slice(&buf[..got as usize]);
            if out.len() > 256 * 1024 {
                break;
            }
            continue;
        }
        if t0.elapsed() >= wait {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(vdd::decode_reply(&out))
}

/// 驱动在不在、能不能用（`PING` 回不回 `PONG`）。
fn driver_alive() -> Result<(), String> {
    match pipe_command("PING", Duration::from_secs(2)) {
        Ok(r) if vdd::is_pong(&r) => Ok(()),
        Ok(r) => Err(format!(
            "虚拟显示器驱动的管道在，但没有正常回答（{}）。请更新到新版本的 Virtual Display Driver。",
            if r.is_empty() {
                "没有回复"
            } else {
                "回复不对"
            }
        )),
        Err(None) => Err(VDD_HELP.into()),
        Err(Some(e)) => Err(format!("连不上虚拟显示器驱动：{e}")),
    }
}

/// 驱动的设置文件（读不到时为 `None`）。
fn settings_path() -> PathBuf {
    let dir = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
        .open_subkey(vdd::REG_KEY)
        .and_then(|k| k.get_value::<String, _>(vdd::REG_VALUE))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| vdd::DEFAULT_DIR.to_string());
    PathBuf::from(dir).join(vdd::SETTINGS_FILE)
}

fn read_settings() -> Option<vdd::Settings> {
    let b = std::fs::read(settings_path()).ok()?;
    Some(vdd::parse_settings(&vdd::decode_settings_file(&b)))
}

// ------------------------------------------------------------------------------------------
// 显示配置

/// 一次查询的结果。
#[derive(Clone, Default)]
struct Config {
    paths: Vec<PathInfo>,
    modes: Vec<ModeInfo>,
}

fn query(flags: u32) -> Result<Config, String> {
    for _ in 0..5 {
        let (mut np, mut nm) = (0u32, 0u32);
        // SAFETY: 只取数量。
        let r = unsafe { GetDisplayConfigBufferSizes(flags, &mut np, &mut nm) };
        if r != ERROR_SUCCESS {
            return Err(format!("读显示配置失败（错误码 {r}）"));
        }
        let mut paths = vec![PathInfo::default(); np as usize];
        let mut modes = vec![ModeInfo::default(); nm as usize];
        // SAFETY: 缓冲区长度与传入的数量一致；不用拓扑编号（只有 QDC_DATABASE_CURRENT 才要）。
        let r = unsafe {
            QueryDisplayConfig(
                flags,
                &mut np,
                paths.as_mut_ptr(),
                &mut nm,
                modes.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        if r == ERROR_INSUFFICIENT_BUFFER {
            // 两次调用之间配置变了：再来一次。
            continue;
        }
        if r != ERROR_SUCCESS {
            return Err(format!("读显示配置失败（错误码 {r}）"));
        }
        paths.truncate(np as usize);
        modes.truncate(nm as usize);
        return Ok(Config { paths, modes });
    }
    Err("显示配置一直在变，读不下来".into())
}

fn apply(c: &Config, extra: u32) -> Result<(), String> {
    if c.paths.is_empty() {
        return Err("内部错误：要设置的显示路径为空".into());
    }
    let flags = SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | extra;
    // SAFETY: 数组在调用期间有效。
    let r = unsafe {
        SetDisplayConfig(
            c.paths.len() as u32,
            c.paths.as_ptr(),
            c.modes.len() as u32,
            c.modes.as_ptr(),
            flags,
        )
    };
    if r == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("系统拒绝了这个显示配置（错误码 {r}）"))
    }
}

/// 先校验再应用（不写进系统的配置数据库）。
fn validate_and_apply(c: &Config) -> Result<(), String> {
    apply(c, SDC_VALIDATE)?;
    apply(c, SDC_APPLY)
}

/// 一块显示器（目标）。
#[derive(Clone, Debug)]
struct Target {
    adapter: LUID,
    id: u32,
    path: String,
    friendly: String,
    vdd: bool,
}

fn target_name(adapter: LUID, id: u32) -> Option<TargetDeviceName> {
    let mut n = TargetDeviceName {
        header: DeviceInfoHeader {
            kind: GET_TARGET_NAME,
            size: std::mem::size_of::<TargetDeviceName>() as u32,
            adapter,
            id,
        },
        flags: 0,
        tech: 0,
        edid_mfg: 0,
        edid_product: 0,
        connector: 0,
        friendly: [0; 64],
        path: [0; 128],
    };
    // SAFETY: 结构体以头部开头、大小写在头部里。
    let r = unsafe { DisplayConfigGetDeviceInfo(&mut n.header) };
    (r == ERROR_SUCCESS).then_some(n)
}

fn source_gdi_name(adapter: LUID, id: u32) -> Option<String> {
    let mut n = SourceDeviceName {
        header: DeviceInfoHeader {
            kind: GET_SOURCE_NAME,
            size: std::mem::size_of::<SourceDeviceName>() as u32,
            adapter,
            id,
        },
        gdi: [0; 32],
    };
    // SAFETY: 同上。
    let r = unsafe { DisplayConfigGetDeviceInfo(&mut n.header) };
    (r == ERROR_SUCCESS)
        .then(|| from_wide(&n.gdi))
        .filter(|s| !s.is_empty())
}

/// 全部可用的显示器（去重），标出哪些是 VDD 的虚拟屏。
fn targets(all: &Config) -> Vec<Target> {
    let mut v: Vec<Target> = Vec::new();
    for p in &all.paths {
        if p.tgt.available == 0 {
            continue;
        }
        let (a, id) = (p.tgt.adapter, p.tgt.id);
        if v.iter().any(|t| t.adapter == a && t.id == id) {
            continue;
        }
        let Some(n) = target_name(a, id) else {
            continue;
        };
        let path = from_wide(&n.path);
        let friendly = from_wide(&n.friendly);
        let vdd = vdd::is_vdd_target(&path, &friendly, n.edid_mfg, n.edid_product);
        v.push(Target {
            adapter: a,
            id,
            path,
            friendly,
            vdd,
        });
    }
    v
}

fn active_paths(c: &Config) -> Vec<ActivePath> {
    c.paths
        .iter()
        .filter(|p| p.flags & PATH_ACTIVE != 0)
        .map(|p| ActivePath {
            source: (p.src.adapter.key(), p.src.id),
            target: (p.tgt.adapter.key(), p.tgt.id),
        })
        .collect()
}

fn mode_bytes(m: &ModeInfo) -> [u8; 48] {
    let mut b = [0u8; 48];
    for (i, w) in m.data.iter().enumerate() {
        b[i * 8..i * 8 + 8].copy_from_slice(&w.to_ne_bytes());
    }
    b
}

fn set_mode_bytes(m: &mut ModeInfo, b: &[u8; 48]) {
    for i in 0..6 {
        let mut w = [0u8; 8];
        w.copy_from_slice(&b[i * 8..i * 8 + 8]);
        m.data[i] = u64::from_ne_bytes(w);
    }
}

/// 源模式的位置和大小（`DISPLAYCONFIG_SOURCE_MODE`：width、height、pixelFormat、position.x、position.y）。
fn source_area(m: &ModeInfo) -> Option<Area> {
    if m.info_type != MODE_TYPE_SOURCE {
        return None;
    }
    let b = mode_bytes(m);
    let u = |o: usize| u32::from_ne_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    Some(Area {
        w: u(0),
        h: u(4),
        x: u(12) as i32,
        y: u(16) as i32,
    })
}

fn set_source_position(m: &mut ModeInfo, x: i32, y: i32) {
    let mut b = mode_bytes(m);
    b[12..16].copy_from_slice(&x.to_ne_bytes());
    b[16..20].copy_from_slice(&y.to_ne_bytes());
    set_mode_bytes(m, &b);
}

/// 活动配置里虚拟屏那条路径的序号。
fn vdd_path_index(c: &Config, t: &Target) -> Option<usize> {
    c.paths
        .iter()
        .position(|p| p.flags & PATH_ACTIVE != 0 && p.tgt.adapter == t.adapter && p.tgt.id == t.id)
}

/// 去掉 `drop` 指定的路径，整理模式表。
fn without_paths(c: &Config, drop: impl Fn(&PathInfo) -> bool) -> Config {
    let paths: Vec<PathInfo> = c.paths.iter().copied().filter(|p| !drop(p)).collect();
    let refs: Vec<u32> = paths
        .iter()
        .flat_map(|p| [p.src.mode_idx, p.tgt.mode_idx])
        .collect();
    let map = vdd::compact_modes(&refs, c.modes.len());
    let modes: Vec<ModeInfo> = c
        .modes
        .iter()
        .enumerate()
        .filter(|(i, _)| map[*i].is_some())
        .map(|(_, m)| *m)
        .collect();
    let remap = |i: u32| -> u32 {
        map.get(i as usize)
            .copied()
            .flatten()
            .unwrap_or(MODE_IDX_INVALID)
    };
    let paths = paths
        .into_iter()
        .map(|mut p| {
            p.src.mode_idx = remap(p.src.mode_idx);
            p.tgt.mode_idx = remap(p.tgt.mode_idx);
            p
        })
        .collect();
    Config { paths, modes }
}

/// 把虚拟屏单独打开成扩展屏（原来断开或与别的屏复制时）。只往活动配置里加（或替换）虚拟屏这一条路径，
/// 其它路径原样保留。
fn activate_extended(t: &Target) -> Result<(), String> {
    let active = query(QDC_ONLY_ACTIVE_PATHS)?;
    let all = query(QDC_ALL_PATHS)?;
    let base = without_paths(&active, |p| p.tgt.adapter == t.adapter && p.tgt.id == t.id);
    let used: Vec<(u64, u32)> = base
        .paths
        .iter()
        .map(|p| (p.src.adapter.key(), p.src.id))
        .collect();
    // 这个目标能接的源（全部路径里列出来的组合），找一个没被占用的。
    let candidates: Vec<&PathInfo> = all
        .paths
        .iter()
        .filter(|p| p.tgt.adapter == t.adapter && p.tgt.id == t.id)
        .collect();
    let ids: Vec<u32> = candidates.iter().map(|p| p.src.id).collect();
    let adapter = candidates
        .first()
        .map(|p| p.src.adapter)
        .ok_or("系统没有列出这块虚拟屏可以用的显示源")?;
    let free = vdd::free_source(&used, adapter.key(), &ids)
        .ok_or("这块虚拟屏所在的显卡没有空闲的显示源")?;
    let mut p = **candidates
        .iter()
        .find(|p| p.src.id == free && p.src.adapter == adapter)
        .ok_or("内部错误：找不到选中的显示源")?;
    p.flags |= PATH_ACTIVE;
    p.src.mode_idx = MODE_IDX_INVALID;
    p.tgt.mode_idx = MODE_IDX_INVALID;
    let mut next = base;
    next.paths.push(p);
    validate_and_apply(&next)
}

/// 把虚拟屏摆到其它屏的右边（顶边与主屏对齐）。只改虚拟屏这个源的位置。
fn place_right(t: &Target) -> Result<(), String> {
    let mut c = query(QDC_ONLY_ACTIVE_PATHS)?;
    let i = vdd_path_index(&c, t).ok_or("虚拟屏没有打开")?;
    let src = c.paths[i].src;
    let mi = src.mode_idx as usize;
    if mi >= c.modes.len() {
        return Err("虚拟屏的显示模式读不到".into());
    }
    let others: Vec<Area> = c
        .paths
        .iter()
        .enumerate()
        .filter(|(j, p)| *j != i && !(p.src.adapter == src.adapter && p.src.id == src.id))
        .filter_map(|(_, p)| c.modes.get(p.src.mode_idx as usize).and_then(source_area))
        .collect();
    let (x, y) = vdd::right_of(&others);
    let cur = source_area(&c.modes[mi]).ok_or("虚拟屏的显示模式不是源模式")?;
    if (cur.x, cur.y) == (x, y) {
        return Ok(());
    }
    set_source_position(&mut c.modes[mi], x, y);
    validate_and_apply(&c)
}

/// 断开虚拟屏（按设备路径认，目标编号可能变了）。虚拟屏本来就没打开时什么也不做。
fn deactivate_by_path(device_path: &str) -> Result<(), String> {
    let active = query(QDC_ONLY_ACTIVE_PATHS)?;
    let all = query(QDC_ALL_PATHS)?;
    let Some(t) = targets(&all)
        .into_iter()
        .find(|t| t.path.eq_ignore_ascii_case(device_path))
    else {
        return Ok(());
    };
    if vdd_path_index(&active, &t).is_none() {
        return Ok(());
    }
    let next = without_paths(&active, |p| p.tgt.adapter == t.adapter && p.tgt.id == t.id);
    if next.paths.is_empty() {
        // 不会把最后一块屏也断开。
        return Err("断开虚拟屏后就没有别的屏了，没有断开".into());
    }
    validate_and_apply(&next)
}

/// 找虚拟屏：最多等 `wait`（驱动刚重新初始化时要一会儿才出现）。
fn find_vdd(wait: Duration) -> Result<Option<Target>, String> {
    let t0 = Instant::now();
    loop {
        let all = query(QDC_ALL_PATHS)?;
        let active = active_paths(&query(QDC_ONLY_ACTIVE_PATHS)?);
        let mut found: Vec<Target> = targets(&all).into_iter().filter(|t| t.vdd).collect();
        // 优先用已经是扩展屏的那块。
        found.sort_by_key(
            |t| match vdd::target_state(&active, (t.adapter.key(), t.id)) {
                TargetState::Extended => 0,
                TargetState::Cloned => 1,
                TargetState::Inactive => 2,
            },
        );
        if let Some(t) = found.into_iter().next() {
            return Ok(Some(t));
        }
        if t0.elapsed() >= wait {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

// ------------------------------------------------------------------------------------------
// 后端

pub struct VddBackend {
    /// 崩溃恢复记号（[`Undo`]）。
    marker: PathBuf,
}

impl VddBackend {
    pub fn new(data_dir: &std::path::Path) -> Self {
        Self {
            marker: data_dir.join("extend-vdd-undo.json"),
        }
    }

    fn save_undo(&self, u: &Undo) {
        if u.is_empty() {
            let _ = std::fs::remove_file(&self.marker);
            return;
        }
        match serde_json::to_string(u) {
            Ok(s) => {
                if let Err(e) = std::fs::write(&self.marker, s) {
                    tracing::warn!("[副屏] 没能写恢复记号 {}：{e}", self.marker.display());
                }
            }
            Err(e) => tracing::warn!("[副屏] 恢复记号序列化失败：{e}"),
        }
    }
}

/// 按记号撤销（删屏时和崩溃恢复时都用）。返回出错的说明（都成功时为空）。
fn undo(u: &Undo) -> Vec<String> {
    let mut errs = Vec::new();
    if let Some(p) = &u.deactivate_path {
        match deactivate_by_path(p) {
            Ok(()) => tracing::info!("[副屏] 已断开虚拟屏（恢复它原来的“断开”状态）"),
            Err(e) => errs.push(format!("断开虚拟屏失败：{e}")),
        }
    }
    if let Some(n) = u.restore_count {
        match pipe_command(&format!("SETDISPLAYCOUNT {n}"), Duration::from_secs(3)) {
            Ok(r) => {
                tracing::info!("[副屏] 已把虚拟显示器驱动的屏数改回 {n}");
                if !r.is_empty() {
                    tracing::debug!("[副屏] 驱动的回复：{r}");
                }
            }
            Err(e) => errs.push(format!(
                "把驱动的屏数改回 {n} 失败：{}",
                e.unwrap_or_else(|| "驱动不在了".into())
            )),
        }
    }
    errs
}

struct VddScreen {
    mode: ExtendMode,
    output_name: String,
    friendly: String,
    undo: Undo,
    marker: PathBuf,
}

impl VirtualScreen for VddScreen {
    fn mode(&self) -> ExtendMode {
        self.mode
    }
    fn sunshine_conf(&self) -> Vec<(String, String)> {
        windows_conf(&self.output_name)
    }
    fn describe(&self) -> String {
        format!(
            "虚拟屏 {}（{}，{}）",
            self.output_name,
            if self.friendly.is_empty() {
                "Virtual Display Driver"
            } else {
                &self.friendly
            },
            self.mode.label()
        )
    }
    fn remove(self: Box<Self>) -> Result<(), String> {
        let errs = undo(&self.undo);
        if errs.is_empty() {
            let _ = std::fs::remove_file(&self.marker);
            Ok(())
        } else {
            // 记号留着，下次启动再试一次。
            Err(errs.join("；"))
        }
    }
}

impl DisplayBackend for VddBackend {
    fn name(&self) -> &'static str {
        "Virtual Display Driver"
    }

    fn availability(&self) -> Availability {
        match driver_alive() {
            Ok(()) => Availability::Ready("Virtual Display Driver".into()),
            Err(m) => Availability::DriverMissing(m),
        }
    }

    fn create(&self, want: ExtendMode) -> Result<Box<dyn VirtualScreen>, CreateError> {
        driver_alive().map_err(CreateError::driver_missing)?;
        let settings = read_settings();
        if settings.is_none() {
            tracing::warn!(
                "[副屏] 读不到虚拟显示器驱动的设置文件 {}，按驱动默认的分辨率列表处理",
                settings_path().display()
            );
        }
        let s = settings.clone().unwrap_or_default();
        let mut u = Undo::default();
        // 出错时撤销已经做过的，并把原因和“已恢复”一起报出去。
        let fail = |u: &Undo, why: String| -> CreateError {
            let errs = undo(u);
            if errs.is_empty() {
                self.save_undo(&Undo::default());
                CreateError::failed(format!("{why}（已恢复原样，普通控制不受影响）"))
            } else {
                // 记号留着，下次启动再试一次。
                self.save_undo(u);
                CreateError::failed(format!("{why}；恢复时也出了问题：{}", errs.join("；")))
            }
        };

        // 1. 确保有一块虚拟屏。
        let mut t = find_vdd(Duration::ZERO).map_err(|e| fail(&u, e))?;
        if t.is_none() {
            match s.count {
                Some(0) | None => {
                    let before = s.count.unwrap_or(0);
                    u.restore_count = Some(before);
                    self.save_undo(&u);
                    tracing::info!("[副屏] 驱动现在没有虚拟屏（屏数 {before}），请它建一块");
                    pipe_command("SETDISPLAYCOUNT 1", Duration::from_secs(3)).map_err(|e| {
                        fail(&u, format!("请驱动建屏失败：{}", e.unwrap_or_default()))
                    })?;
                    t = find_vdd(Duration::from_secs(15)).map_err(|e| fail(&u, e))?;
                    if t.is_none() {
                        return Err(fail(
                            &u,
                            "请驱动建了屏，但 15 秒内系统里没有出现虚拟屏".into(),
                        ));
                    }
                }
                Some(n) => {
                    // 设置里说有屏，系统里却没有：多半是驱动出了问题，不去动它。
                    return Err(CreateError::failed(format!(
                        "虚拟显示器驱动的设置里有 {n} 块屏，但系统里找不到。请在设备管理器里检查这个驱动，或重启电脑后再试。"
                    )));
                }
            }
        }
        let t = t.expect("上面已确认找到");
        tracing::info!(
            "[副屏] 找到虚拟屏：{}（{}）",
            if t.friendly.is_empty() {
                "无名称"
            } else {
                &t.friendly
            },
            t.path
        );

        // 2. 确保是扩展屏（不是断开、不是复制），放在主屏右边。
        let active = query(QDC_ONLY_ACTIVE_PATHS).map_err(|e| fail(&u, e))?;
        let state = vdd::target_state(&active_paths(&active), (t.adapter.key(), t.id));
        match state {
            TargetState::Extended => {
                tracing::info!("[副屏] 虚拟屏已经是扩展屏，按用户现有的摆放使用");
            }
            TargetState::Inactive | TargetState::Cloned => {
                if state == TargetState::Inactive {
                    u.deactivate_path = Some(t.path.clone());
                }
                self.save_undo(&u);
                tracing::info!(
                    "[副屏] 虚拟屏现在{}，改成扩展屏",
                    if state == TargetState::Inactive {
                        "是断开的"
                    } else {
                        "与别的屏是复制关系"
                    }
                );
                if let Err(e) = activate_extended(&t) {
                    // 复制状态被改过一半时，把原来的配置整个放回去。
                    if state == TargetState::Cloned
                        && let Err(e2) = validate_and_apply(&active)
                    {
                        tracing::warn!("[副屏] 恢复原来的显示配置失败：{e2}");
                    }
                    return Err(fail(&u, format!("没能把虚拟屏打开成扩展屏：{e}")));
                }
                std::thread::sleep(Duration::from_millis(500));
                if let Err(e) = place_right(&t) {
                    // 摆不到右边不影响使用，只记下来。
                    tracing::warn!("[副屏] 没能把虚拟屏摆到主屏右边：{e}");
                }
            }
        }
        let after = query(QDC_ONLY_ACTIVE_PATHS).map_err(|e| fail(&u, e))?;
        if vdd::target_state(&active_paths(&after), (t.adapter.key(), t.id))
            != TargetState::Extended
        {
            return Err(fail(&u, "虚拟屏没有变成扩展屏".into()));
        }

        // 3. 取它的显示名（\\.\DISPLAYn），交给 Sunshine。
        let i = vdd_path_index(&after, &t).ok_or_else(|| fail(&u, "虚拟屏没有打开".into()))?;
        let src = after.paths[i].src;
        let name = source_gdi_name(src.adapter, src.id)
            .ok_or_else(|| fail(&u, "读不到虚拟屏的显示名".into()))?;
        let (sizes, rates): (Vec<(u32, u32)>, Vec<u32>) = if s.sizes.is_empty() {
            (vdd::DEFAULT_SIZES.to_vec(), vdd::DEFAULT_RATES.to_vec())
        } else {
            (s.sizes.clone(), s.rates.clone())
        };
        let mode = pick_mode(want, &sizes, &rates);
        if (mode.width, mode.height) != (want.width, want.height) {
            tracing::info!(
                "[副屏] 驱动的分辨率列表里没有 {}×{}，改用 {}×{}（要加分辨率请改驱动的设置文件 {}）",
                want.width,
                want.height,
                mode.width,
                mode.height,
                settings_path().display()
            );
        }
        self.save_undo(&u);
        Ok(Box::new(VddScreen {
            mode,
            output_name: name,
            friendly: t.friendly,
            undo: u,
            marker: self.marker.clone(),
        }))
    }

    fn recover(&self) -> Option<String> {
        let text = std::fs::read_to_string(&self.marker).ok()?;
        let u: Undo = serde_json::from_str(&text).ok()?;
        let errs = undo(&u);
        if errs.is_empty() {
            let _ = std::fs::remove_file(&self.marker);
            Some("上次的副屏没有正常结束，已按记号恢复虚拟显示器的设置".into())
        } else {
            Some(format!(
                "上次的副屏没有正常结束，按记号恢复时出了问题：{}（记号留着，下次再试）",
                errs.join("；")
            ))
        }
    }
}

/// 本机主屏的显示名（测试用后端用）。
pub fn main_output_name() -> Option<String> {
    let c = query(QDC_ONLY_ACTIVE_PATHS).ok()?;
    c.paths.iter().find_map(|p| {
        let a = c.modes.get(p.src.mode_idx as usize).and_then(source_area)?;
        ((a.x, a.y) == (0, 0))
            .then(|| source_gdi_name(p.src.adapter, p.src.id))
            .flatten()
    })
}
