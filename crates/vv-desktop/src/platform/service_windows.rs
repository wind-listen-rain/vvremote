//! Windows 系统服务（“完整安装”）：服务本体、安装和卸载、目录权限、注册表、身份判断、管道所有者核对。
//! 在 Mac 上交叉编译；2026-12-21 在一台真 Windows 11 上走过五步：安装服务、界面连接和控制、
//! 权限确认框和锁屏、重启后不登录就能连、卸载后重装设备码不变。会话切换等少见的情形没有专门试过。
//!
//! 与系统无关的部分（名字、SDDL、命令行、退避、判断）在 `core::winsvc`，那里有单元测试。
//!
//! 系统函数一律用 `windows-sys`（0.61，依赖树里本来就有，只是多开了几个特性）：它的声明是从微软的元数据
//! 自动生成的，比手写声明少一类“参数类型或个数写错”的风险。每个调用的返回值判断、句柄和内存的释放
//! 都写在调用旁边的注释里。
//!
//! 服务本体的结构照着官方 Sunshine 的服务启动器（`tools/sunshinesvc.cpp`，GPL-3.0，LizardByte/SunshineStream）
//! 移植：复制自己的 LocalSystem 令牌、改到当前控制台会话、建一个“关闭句柄即结束进程”的作业对象、
//! 用 `CreateProcessAsUserW` 在 `winsta0\default` 上启动子进程，等“停止 / 子进程退出 / 控制台会话变了”。
//! 不同之处：子进程是本程序自己的 `host-service`；停止时经命名管道请它正常退出（而不是附着控制台发 Ctrl+C）；
//! 子进程意外退出时按退避时间重新拉起；写自己的日志。

#![allow(clippy::upper_case_acronyms)]

use std::ffi::{OsStr, OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_CALL_NOT_IMPLEMENTED,
    ERROR_FAILED_SERVICE_CONTROLLER_CONNECT, ERROR_SERVICE_ALREADY_RUNNING,
    ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS, ERROR_SERVICE_MARKED_FOR_DELETE,
    ERROR_SERVICE_NOT_ACTIVE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree, NO_ERROR,
    WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, DuplicateTokenEx, GetSecurityDescriptorDacl,
    GetSecurityDescriptorOwner, GetTokenInformation, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_DUPLICATE, TOKEN_ELEVATION,
    TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenPrimary, TokenSessionId, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, DELETE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, OPEN_EXISTING, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
    RegisterServiceCtrlHandlerExW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_CONNECT,
    SC_MANAGER_CREATE_SERVICE, SERVICE_ACCEPT_PRESHUTDOWN, SERVICE_ACCEPT_SESSIONCHANGE,
    SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
    SERVICE_CONFIG_PRESHUTDOWN_INFO, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_PRESHUTDOWN,
    SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW,
    SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONS_FLAG, SERVICE_FAILURE_ACTIONSW,
    SERVICE_PRESHUTDOWN_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateEventW, CreateProcessAsUserW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    OpenProcessToken, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, STARTF_USESHOWWINDOW,
    STARTUPINFOEXW, SetEvent, UpdateProcThreadAttribute, WaitForMultipleObjects,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_ProgramData, FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};

use super::ServiceInstallInfo;
use crate::core::winsvc::{self, ServiceLayout, ServiceRegistry};

/// `WTS_CONSOLE_CONNECT`（winuser.h）：有会话接到了控制台。值是 1；windows-sys 把它放在
/// `UI_WindowsAndMessaging` 特性里，为一个常量不值得开那么大的特性。
const WTS_CONSOLE_CONNECT: u32 = 0x1;

// ---------------------------------------------------------------------------------------------
// 小工具：字符串、句柄、系统分配的内存

/// 以 0 结尾的 UTF-16。
fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// 以 0 结尾的 UTF-16 指针转成字符串（指针为空时是空字符串）。
///
/// # Safety
/// `p` 为空，或者指向以 0 结尾的 UTF-16。
unsafe fn from_wide_ptr(p: *const u16) -> OsString {
    if p.is_null() {
        return OsString::new();
    }
    let mut n = 0;
    // SAFETY: 调用方保证以 0 结尾。
    unsafe {
        while *p.add(n) != 0 {
            n += 1;
        }
        OsString::from_wide(std::slice::from_raw_parts(p, n))
    }
}

fn last_error() -> u32 {
    // SAFETY: 没有参数。
    unsafe { GetLastError() }
}

fn os_err(code: u32) -> std::io::Error {
    std::io::Error::from_raw_os_error(code as i32)
}

/// 内核对象句柄，丢掉时关闭（空句柄和 INVALID_HANDLE_VALUE 不关）。
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn valid(&self) -> bool {
        !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.valid() {
            // SAFETY: 句柄由本结构独占，只关一次。
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// 服务控制管理器的句柄，丢掉时关闭。
struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 句柄由本结构独占，只关一次。
            unsafe {
                CloseServiceHandle(self.0);
            }
        }
    }
}

/// 系统用 LocalAlloc 分配、要用 LocalFree 释放的内存（安全描述符、SID 字符串）。
struct LocalMem(*mut c_void);

impl Drop for LocalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 由系统函数分配（文档要求用 LocalFree 释放），只释放一次。
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

/// 由 SDDL 转成的自相对安全描述符。
struct SecDesc(LocalMem);

impl SecDesc {
    fn from_sddl(sddl: &str) -> Result<Self, String> {
        let w = wide(sddl);
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: w 以 0 结尾；sd 是有效的输出位置；成功时 sd 由系统分配，交给 LocalMem 释放。
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return Err(format!(
                "访问控制描述写错了（{sddl}）：{}",
                os_err(last_error())
            ));
        }
        Ok(Self(LocalMem(sd)))
    }

    fn ptr(&self) -> PSECURITY_DESCRIPTOR {
        self.0.0
    }

    /// 里面的所有者和 DACL（指针指向描述符内部，跟着描述符一起释放）。
    fn owner_and_dacl(&self) -> Result<(PSID, *mut windows_sys::Win32::Security::ACL), String> {
        let mut owner: PSID = std::ptr::null_mut();
        let mut defaulted = 0;
        let mut present = 0;
        let mut dacl = std::ptr::null_mut();
        // SAFETY: 描述符有效；输出位置都有效。
        unsafe {
            if GetSecurityDescriptorOwner(self.ptr(), &mut owner, &mut defaulted) == 0 {
                return Err(format!("读不出所有者：{}", os_err(last_error())));
            }
            if GetSecurityDescriptorDacl(self.ptr(), &mut present, &mut dacl, &mut defaulted) == 0 {
                return Err(format!("读不出访问控制列表：{}", os_err(last_error())));
            }
        }
        if present == 0 || dacl.is_null() || owner.is_null() {
            return Err("访问控制描述里缺少所有者或访问控制列表".into());
        }
        Ok((owner, dacl))
    }
}

/// SID 转成字符串（`S-1-5-…`）。
///
/// # Safety
/// `sid` 是有效的 SID。
unsafe fn sid_string(sid: PSID) -> Option<String> {
    let mut s: *mut u16 = std::ptr::null_mut();
    // SAFETY: sid 有效；成功时 s 由系统分配，交给 LocalMem 释放。
    unsafe {
        if ConvertSidToStringSidW(sid, &mut s) == 0 || s.is_null() {
            return None;
        }
        let _free = LocalMem(s.cast());
        Some(from_wide_ptr(s).to_string_lossy().into_owned())
    }
}

// ---------------------------------------------------------------------------------------------
// 本进程的身份

/// 本进程令牌的用户 SID（字符串形式）。
pub fn current_user_sid() -> Result<String, String> {
    let mut tok: HANDLE = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess 是伪句柄（不用关）；令牌句柄交给 OwnedHandle。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) } == 0 {
        return Err(format!("读不了本进程的令牌：{}", os_err(last_error())));
    }
    let tok = OwnedHandle(tok);
    let mut need = 0u32;
    // SAFETY: 第一次只问大小（预期失败，返回 ERROR_INSUFFICIENT_BUFFER）。
    unsafe {
        GetTokenInformation(tok.0, TokenUser, std::ptr::null_mut(), 0, &mut need);
    }
    if (need as usize) < std::mem::size_of::<TOKEN_USER>() || need > 4096 {
        return Err("读不了本进程的用户".into());
    }
    // 按 8 字节对齐的缓冲区（TOKEN_USER 里有指针）。
    let mut buf = vec![0u64; (need as usize).div_ceil(8)];
    // SAFETY: 缓冲区足够大、对齐；成功后里面的 SID 指针指向缓冲区内部，缓冲区在用完之前一直有效。
    unsafe {
        if GetTokenInformation(
            tok.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            (buf.len() * 8) as u32,
            &mut need,
        ) == 0
        {
            return Err(format!("读不了本进程的用户：{}", os_err(last_error())));
        }
        let tu = &*(buf.as_ptr() as *const TOKEN_USER);
        sid_string(tu.User.Sid).ok_or_else(|| "读不了本进程的用户".to_string())
    }
}

/// 本进程是不是 LocalSystem。
pub fn running_as_system() -> bool {
    current_user_sid().is_ok_and(|s| s == winsvc::SID_SYSTEM)
}

/// 本进程是不是已提升（以管理员身份运行）。
pub fn is_elevated() -> bool {
    let mut tok: HANDLE = std::ptr::null_mut();
    // SAFETY: 同上。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) } == 0 {
        return false;
    }
    let tok = OwnedHandle(tok);
    let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    // SAFETY: 缓冲区就是 e，大小与结构体一致。
    let ok = unsafe {
        GetTokenInformation(
            tok.0,
            TokenElevation,
            (&mut e as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    ok != 0 && e.TokenIsElevated != 0
}

// ---------------------------------------------------------------------------------------------
// 位置

/// 系统的已知文件夹（不看环境变量）。
fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    let mut p: *mut u16 = std::ptr::null_mut();
    // SAFETY: id 有效；不管成功与否，文档都要求用 CoTaskMemFree 释放 p（为空时释放是空操作）。
    unsafe {
        let hr = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT as u32, std::ptr::null_mut(), &mut p);
        let out = (hr >= 0 && !p.is_null()).then(|| PathBuf::from(from_wide_ptr(p)));
        CoTaskMemFree(p as *const c_void);
        out.filter(|p| p.is_absolute())
    }
}

/// `%ProgramData%\vvremote` 的布局。
pub fn layout() -> Option<ServiceLayout> {
    known_folder(&FOLDERID_ProgramData).map(|pd| ServiceLayout::under(&pd))
}

/// 后台进程（服务拉起的）用的数据目录。
pub fn service_data_dir() -> Option<PathBuf> {
    layout().map(|l| l.data())
}

// ---------------------------------------------------------------------------------------------
// 注册表

fn read_registry() -> ServiceRegistry {
    use winreg::RegKey;
    use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_WOW64_64KEY};
    let Ok(k) = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(winsvc::REG_KEY, KEY_QUERY_VALUE | KEY_WOW64_64KEY)
    else {
        return ServiceRegistry::default();
    };
    let get = |n: &str| k.get_value::<String, _>(n).ok();
    ServiceRegistry {
        mode: get(winsvc::REG_MODE),
        owner_sid: get(winsvc::REG_OWNER_SID),
        install_dir: get(winsvc::REG_INSTALL_DIR),
        data_dir: get(winsvc::REG_DATA_DIR),
        pipe_name: get(winsvc::REG_PIPE_NAME),
    }
}

/// 见 `platform::installed_service_mode`。
pub fn installed_service_mode() -> Option<ServiceInstallInfo> {
    let reg = read_registry();
    let exe = std::env::current_exe().ok()?;
    let pipe = winsvc::service_pipe_for(&reg, &exe.to_string_lossy())?;
    Some(ServiceInstallInfo {
        pipe,
        exports_dir: layout().map(|l| l.exports()),
    })
}

/// 后台进程（以 SYSTEM 身份运行时）给通道用的访问控制：从注册表读 owner，按 `winsvc::pipe_sddl` 生成。
/// 注册表里没有合法的 owner 时报错（不退而求其次放宽权限）。
pub fn host_service_pipe_sddl() -> Result<String, String> {
    match read_registry().owner_sid {
        Some(s) if winsvc::valid_owner_sid(s.trim()) => Ok(winsvc::pipe_sddl(s.trim())),
        Some(_) => Err("注册表里登记的管理账号格式不对，请重新安装 vv远程（完整安装）".into()),
        None => Err(
            "注册表里没有登记管理它的账号（不是完整安装？），请重新安装 vv远程（完整安装）".into(),
        ),
    }
}

// ---------------------------------------------------------------------------------------------
// 管道所有者（界面防冒充）

/// 句柄所指的内核对象（这里是命名管道）的所有者 SID。
///
/// # Safety
/// `h` 是有效的、有 READ_CONTROL 权限的句柄，在调用期间不会被关闭。
pub unsafe fn handle_owner_sid(h: HANDLE) -> Result<String, String> {
    let mut owner: PSID = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: h 有效；owner 指向 sd 内部；sd 由系统分配，交给 LocalMem 释放。
    unsafe {
        let r = GetSecurityInfo(
            h,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        );
        let _free = LocalMem(sd);
        if r != NO_ERROR {
            return Err(format!("读不了通道的所有者：{}", os_err(r)));
        }
        if owner.is_null() {
            return Err("通道没有所有者".into());
        }
        sid_string(owner).ok_or_else(|| "读不了通道的所有者".to_string())
    }
}

// ---------------------------------------------------------------------------------------------
// 目录和权限

/// 建好（或核对）一个目录并设成 `sddl` 描述的所有者和受保护的访问控制列表。
///
/// - 不存在时直接带着这份安全描述符建（建出来那一刻就是这个权限）；
/// - 已经存在时：以“不跟随链接”的方式打开，必须是真正的目录（不是链接、不是联接点），所有者必须是
///   SYSTEM 或 Administrators（否则说明是别人事先建好的，拒绝）；然后重设所有者和访问控制列表。
fn secure_dir(path: &Path, sddl: &str) -> Result<(), String> {
    let sd = SecDesc::from_sddl(sddl)?;
    let (owner, dacl) = sd.owner_and_dacl()?;
    let wpath = wide(path);
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.ptr(),
        bInheritHandle: 0,
    };
    // SAFETY: 路径以 0 结尾；sa 和它指向的描述符在调用期间有效。
    let created = unsafe { CreateDirectoryW(wpath.as_ptr(), &sa) } != 0;
    if !created {
        let e = last_error();
        if e != ERROR_ALREADY_EXISTS {
            return Err(format!("建不了 {}：{}", path.display(), os_err(e)));
        }
    }
    // SAFETY: 路径以 0 结尾；FILE_FLAG_BACKUP_SEMANTICS 才能打开目录，FILE_FLAG_OPEN_REPARSE_POINT 不跟随链接；
    // 句柄交给 OwnedHandle。
    let h = OwnedHandle(unsafe {
        CreateFileW(
            wpath.as_ptr(),
            FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC | WRITE_OWNER,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    });
    if !h.valid() {
        return Err(format!(
            "打不开 {}：{}",
            path.display(),
            os_err(last_error())
        ));
    }
    // SAFETY: 全零是 BY_HANDLE_FILE_INFORMATION 的合法值；句柄有效。
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(h.0, &mut info) } == 0 {
        return Err(format!(
            "读不了 {} 的属性：{}",
            path.display(),
            os_err(last_error())
        ));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
    {
        return Err(format!(
            "{} 不是一个普通的文件夹（可能是链接），为了安全不使用它。请检查后删掉它再安装。",
            path.display()
        ));
    }
    if !created {
        let cur = handle_owner_sid_file(h.0)?;
        if !winsvc::trusted_pipe_owner(&cur) {
            return Err(format!(
                "{} 已经存在，而且不是管理员建的（所有者 {cur}），为了安全不使用它。请检查后删掉它再安装。",
                path.display()
            ));
        }
    }
    // SAFETY: 句柄有 WRITE_DAC、WRITE_OWNER；owner、dacl 指向 sd 内部，sd 在调用期间有效。
    // 文件对象上设 DACL 时系统会把可继承的项传给已有的子项（这里的子项都是我们自己或 SYSTEM 建的）。
    let r = unsafe {
        SetSecurityInfo(
            h.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            owner,
            std::ptr::null_mut(),
            dacl,
            std::ptr::null(),
        )
    };
    if r != NO_ERROR {
        return Err(format!("设不了 {} 的权限：{}", path.display(), os_err(r)));
    }
    Ok(())
}

/// 文件或目录句柄的所有者（`SE_FILE_OBJECT`）。
fn handle_owner_sid_file(h: HANDLE) -> Result<String, String> {
    let mut owner: PSID = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: 同 handle_owner_sid。
    unsafe {
        let r = GetSecurityInfo(
            h,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        );
        let _free = LocalMem(sd);
        if r != NO_ERROR || owner.is_null() {
            return Err(format!("读不了所有者：{}", os_err(r)));
        }
        sid_string(owner).ok_or_else(|| "读不了所有者".to_string())
    }
}

// ---------------------------------------------------------------------------------------------
// 服务控制管理器

fn open_scm(access: u32) -> Result<ScHandle, String> {
    // SAFETY: 本机、默认数据库。
    let h = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), access) };
    if h.is_null() {
        let e = last_error();
        return Err(if e == ERROR_ACCESS_DENIED {
            "没有权限管理系统服务，请以管理员身份运行".to_string()
        } else {
            format!("打不开服务管理器：{}", os_err(e))
        });
    }
    Ok(ScHandle(h))
}

/// 打开本程序的服务；不存在时为 `Ok(None)`。
fn open_service(scm: &ScHandle, access: u32) -> Result<Option<ScHandle>, String> {
    let name = wide(winsvc::SERVICE_NAME);
    // SAFETY: scm 有效；名字以 0 结尾。
    let h = unsafe { OpenServiceW(scm.0, name.as_ptr(), access) };
    if h.is_null() {
        let e = last_error();
        return if e == ERROR_SERVICE_DOES_NOT_EXIST {
            Ok(None)
        } else if e == ERROR_ACCESS_DENIED {
            Err("没有权限操作 vv远程 后台服务，请以管理员身份运行".into())
        } else {
            Err(format!("打不开 vv远程 后台服务：{}", os_err(e)))
        };
    }
    Ok(Some(ScHandle(h)))
}

fn query_state(svc: &ScHandle) -> Result<u32, String> {
    // SAFETY: 全零是 SERVICE_STATUS 的合法值；句柄有 SERVICE_QUERY_STATUS。
    let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { QueryServiceStatus(svc.0, &mut st) } == 0 {
        return Err(format!("查不了服务的状态：{}", os_err(last_error())));
    }
    Ok(st.dwCurrentState)
}

fn wait_state(svc: &ScHandle, want: u32, max: Duration) -> Result<bool, String> {
    let deadline = Instant::now() + max;
    loop {
        if query_state(svc)? == want {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn state_text(s: u32) -> &'static str {
    match s {
        SERVICE_STOPPED => "已停止",
        SERVICE_START_PENDING => "正在启动",
        SERVICE_STOP_PENDING => "正在停止",
        SERVICE_RUNNING => "正在运行",
        _ => "其它状态",
    }
}

/// 停止服务并等它停稳（最多 `max`）。服务不存在或本来就停着时直接成功。
fn stop_service(scm: &ScHandle, max: Duration) -> Result<(), String> {
    let Some(svc) = open_service(scm, SERVICE_STOP | SERVICE_QUERY_STATUS)? else {
        return Ok(());
    };
    match query_state(&svc)? {
        SERVICE_STOPPED => return Ok(()),
        // 正在启动时不接受停止：先等它运行起来（最多 30 秒）。
        SERVICE_START_PENDING => {
            let _ = wait_state(&svc, SERVICE_RUNNING, Duration::from_secs(30));
        }
        _ => {}
    }
    // SAFETY: 全零是 SERVICE_STATUS 的合法值；句柄有 SERVICE_STOP。
    let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) } == 0 {
        let e = last_error();
        if e != ERROR_SERVICE_NOT_ACTIVE {
            // 正在启动或正在停止时可能不接受（ERROR_SERVICE_CANNOT_ACCEPT_CTRL）：下面照样等它停下。
            eprintln!("请服务停止时系统说：{}", os_err(e));
        }
    }
    if wait_state(&svc, SERVICE_STOPPED, max)? {
        Ok(())
    } else {
        Err(format!("vv远程 后台服务在 {} 秒内没有停下", max.as_secs()))
    }
}

// ---------------------------------------------------------------------------------------------
// 命令：service-install、service-uninstall、service-status、service-stop、service-start

/// `service-install --owner-sid <SID>`：要管理员权限。见 `docs/技术说明.md` 的“Windows 系统服务”一节。
pub fn install(owner_sid: &str) -> Result<(), String> {
    let owner = owner_sid.trim();
    if !winsvc::valid_owner_sid(owner) {
        return Err(format!(
            "--owner-sid 不是一个用户账号的标识（{owner}）。应当形如 S-1-5-21-…"
        ));
    }
    if !is_elevated() {
        return Err("要以管理员身份运行".into());
    }
    let exe = std::env::current_exe().map_err(|e| format!("找不到本程序的位置：{e}"))?;
    let exe = std::path::absolute(&exe).unwrap_or(exe);
    let exe_dir = exe
        .parent()
        .ok_or("找不到本程序所在的文件夹")?
        .to_path_buf();
    let pf = known_folder(&FOLDERID_ProgramFiles).ok_or("找不到 Program Files 文件夹")?;
    winsvc::install_dir_allowed(&exe_dir.to_string_lossy(), &pf.to_string_lossy())?;
    let l = layout().ok_or("找不到 ProgramData 文件夹")?;

    // 1. 目录和权限（先上层后下层：上层设好之后普通用户就不能在里面放东西了）。
    secure_dir(&l.root, &winsvc::root_dir_sddl(owner))?;
    secure_dir(&l.data(), &winsvc::data_dir_sddl())?;
    secure_dir(&l.received(), &winsvc::received_dir_sddl(owner))?;
    secure_dir(&l.logs(), &winsvc::owner_read_dir_sddl(owner))?;
    secure_dir(&l.exports(), &winsvc::owner_read_dir_sddl(owner))?;
    println!("已准备好数据目录 {}", l.root.display());

    // 2. 注册表（HKLM 下的键只有管理员能写，普通用户能读）。
    {
        use winreg::RegKey;
        use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY, KEY_WRITE};
        let (k, _) = RegKey::predef(HKEY_LOCAL_MACHINE)
            .create_subkey_with_flags(winsvc::REG_KEY, KEY_WRITE | KEY_WOW64_64KEY)
            .map_err(|e| format!("写不了注册表：{e}"))?;
        let set = |n: &str, v: &str| {
            k.set_value(n, &v.to_string())
                .map_err(|e| format!("写不了注册表 {n}：{e}"))
        };
        set(winsvc::REG_MODE, winsvc::MODE_SERVICE)?;
        set(winsvc::REG_OWNER_SID, owner)?;
        set(winsvc::REG_INSTALL_DIR, &exe_dir.to_string_lossy())?;
        set(winsvc::REG_DATA_DIR, &l.data().to_string_lossy())?;
        set(
            winsvc::REG_PIPE_NAME,
            crate::core::host_ipc::DEFAULT_PIPE_NAME,
        )?;
    }
    println!("已写入注册表 HKLM\\{}", winsvc::REG_KEY);

    // 3. 服务。
    let scm = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    let name = wide(winsvc::SERVICE_NAME);
    let display = wide(winsvc::SERVICE_DISPLAY_NAME);
    let bin = wide(winsvc::service_binary_path(&exe));
    let local_system = wide("LocalSystem");
    // 文档：账号是 LocalSystem 时密码给空字符串（ChangeServiceConfigW 里给空指针表示“不改密码”，
    // 原来的服务若被人改成了别的账号，换回 LocalSystem 时可能因此出错）。
    let empty_password = wide("");
    // SAFETY: 字符串都以 0 结尾；账号为空表示 LocalSystem；没有依赖、没有密码。
    let h = unsafe {
        CreateServiceW(
            scm.0,
            name.as_ptr(),
            display.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            bin.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    let svc = if h.is_null() {
        let e = last_error();
        if e == ERROR_SERVICE_MARKED_FOR_DELETE {
            return Err("旧的 vv远程 后台服务正在删除中，请重新启动电脑后再安装".into());
        }
        if e != ERROR_SERVICE_EXISTS {
            return Err(format!("建不了系统服务：{}", os_err(e)));
        }
        // 已经有了：更新配置。
        let svc =
            open_service(&scm, SERVICE_ALL_ACCESS)?.ok_or("系统说服务已存在，却又打不开它")?;
        // SAFETY: 同上；不改的项传 SERVICE_NO_CHANGE 或空指针。
        let ok = unsafe {
            ChangeServiceConfigW(
                svc.0,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                bin.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                local_system.as_ptr(),
                empty_password.as_ptr(),
                display.as_ptr(),
            )
        };
        if ok == 0 {
            let e = last_error();
            if e == ERROR_SERVICE_MARKED_FOR_DELETE {
                return Err("旧的 vv远程 后台服务正在删除中，请重新启动电脑后再安装".into());
            }
            return Err(format!("更新不了系统服务的设置：{}", os_err(e)));
        }
        println!("已更新系统服务 {}", winsvc::SERVICE_NAME);
        svc
    } else {
        println!("已建立系统服务 {}", winsvc::SERVICE_NAME);
        ScHandle(h)
    };
    configure_service(&svc)?;

    // 4. 启动并等它运行起来。
    // SAFETY: 句柄有 SERVICE_START；没有参数。
    if unsafe { StartServiceW(svc.0, 0, std::ptr::null()) } == 0 {
        let e = last_error();
        if e != ERROR_SERVICE_ALREADY_RUNNING {
            return Err(format!("启动不了系统服务：{}", os_err(e)));
        }
    }
    if !wait_state(&svc, SERVICE_RUNNING, Duration::from_secs(30))? {
        return Err(
            "系统服务在 30 秒内没有运行起来，请看 ProgramData\\vvremote\\logs\\service.log".into(),
        );
    }
    println!("系统服务已经在运行");
    Ok(())
}

/// 说明、失败后自动重启、关机前收尾的时间。
fn configure_service(svc: &ScHandle) -> Result<(), String> {
    let mut desc = wide(winsvc::SERVICE_DESCRIPTION);
    let d = SERVICE_DESCRIPTIONW {
        lpDescription: desc.as_mut_ptr(),
    };
    // SAFETY: 结构体和字符串在调用期间有效。
    if unsafe {
        ChangeServiceConfig2W(
            svc.0,
            SERVICE_CONFIG_DESCRIPTION,
            (&d as *const SERVICE_DESCRIPTIONW).cast(),
        )
    } == 0
    {
        return Err(format!("设不了服务说明：{}", os_err(last_error())));
    }
    // 失败后 5 秒、10 秒、30 秒重新启动；一天没再失败就从头算。
    let mut actions = [
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 10_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 30_000,
        },
    ];
    let fa = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 24 * 3600,
        lpRebootMsg: std::ptr::null_mut(),
        lpCommand: std::ptr::null_mut(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: 同上（设置“重启”动作要求句柄有 SERVICE_START，SERVICE_ALL_ACCESS 包含）。
    if unsafe {
        ChangeServiceConfig2W(
            svc.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            (&fa as *const SERVICE_FAILURE_ACTIONSW).cast(),
        )
    } == 0
    {
        return Err(format!("设不了失败后自动重启：{}", os_err(last_error())));
    }
    // 服务自己报告“已停止”且退出码不是 0 时也按失败处理。
    let flag = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: 1,
    };
    // SAFETY: 同上。
    if unsafe {
        ChangeServiceConfig2W(
            svc.0,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            (&flag as *const SERVICE_FAILURE_ACTIONS_FLAG).cast(),
        )
    } == 0
    {
        return Err(format!("设不了失败处理方式：{}", os_err(last_error())));
    }
    let pre = SERVICE_PRESHUTDOWN_INFO {
        dwPreshutdownTimeout: winsvc::PRESHUTDOWN_TIMEOUT.as_millis() as u32,
    };
    // SAFETY: 同上。
    if unsafe {
        ChangeServiceConfig2W(
            svc.0,
            SERVICE_CONFIG_PRESHUTDOWN_INFO,
            (&pre as *const SERVICE_PRESHUTDOWN_INFO).cast(),
        )
    } == 0
    {
        // 不影响使用，只记一句。
        eprintln!("设不了关机前的收尾时间：{}", os_err(last_error()));
    }
    Ok(())
}

/// `service-uninstall [--purge]`：要管理员权限。
pub fn uninstall(purge: bool) -> Result<(), String> {
    if !is_elevated() {
        return Err("要以管理员身份运行".into());
    }
    let scm = open_scm(SC_MANAGER_CONNECT)?;
    stop_service(&scm, Duration::from_secs(40))?;
    if let Some(svc) = open_service(&scm, DELETE | SERVICE_QUERY_STATUS)? {
        // SAFETY: 句柄有 DELETE 权限。
        if unsafe { DeleteService(svc.0) } == 0 {
            let e = last_error();
            if e != ERROR_SERVICE_MARKED_FOR_DELETE {
                return Err(format!("删不掉系统服务：{}", os_err(e)));
            }
        }
        println!("已删除系统服务 {}", winsvc::SERVICE_NAME);
    } else {
        println!("系统服务本来就不存在");
    }
    {
        use winreg::RegKey;
        use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_ALL_ACCESS, KEY_WOW64_64KEY};
        match RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags("SOFTWARE", KEY_ALL_ACCESS | KEY_WOW64_64KEY)
            .and_then(|sw| sw.delete_subkey_all("vvremote"))
        {
            Ok(()) => println!("已删除注册表项 HKLM\\{}", winsvc::REG_KEY),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("删不掉注册表项：{e}")),
        }
    }
    if purge {
        let l = layout().ok_or("找不到 ProgramData 文件夹")?;
        // 只删我们自己的那个文件夹（名字核对一遍）；标准库的 remove_dir_all 不跟随链接和联接点。
        if l.root
            .file_name()
            .is_some_and(|n| n == winsvc::PROGRAMDATA_SUBDIR)
            && l.root.exists()
        {
            std::fs::remove_dir_all(&l.root)
                .map_err(|e| format!("删不掉 {}：{e}", l.root.display()))?;
            println!("已删除 {}（设备身份和收到的文件）", l.root.display());
        }
    } else if let Some(l) = layout() {
        println!("保留了 {}（设备身份和收到的文件）", l.root.display());
    }
    Ok(())
}

/// `service-stop`：停止服务并等它停稳（覆盖安装前用）。要管理员权限。
pub fn stop() -> Result<(), String> {
    let scm = open_scm(SC_MANAGER_CONNECT)?;
    stop_service(&scm, Duration::from_secs(40))?;
    println!("系统服务已停止");
    Ok(())
}

/// `service-start`：启动服务并等它运行起来。要管理员权限。
pub fn start() -> Result<(), String> {
    let scm = open_scm(SC_MANAGER_CONNECT)?;
    let svc = open_service(&scm, SERVICE_START | SERVICE_QUERY_STATUS)?
        .ok_or("还没有安装 vv远程 后台服务")?;
    // SAFETY: 句柄有 SERVICE_START。
    if unsafe { StartServiceW(svc.0, 0, std::ptr::null()) } == 0 {
        let e = last_error();
        if e != ERROR_SERVICE_ALREADY_RUNNING {
            return Err(format!("启动不了系统服务：{}", os_err(e)));
        }
    }
    if !wait_state(&svc, SERVICE_RUNNING, Duration::from_secs(30))? {
        return Err("系统服务在 30 秒内没有运行起来".into());
    }
    println!("系统服务已经在运行");
    Ok(())
}

/// `service-status`：不需要管理员权限。
pub fn status() -> i32 {
    match open_scm(SC_MANAGER_CONNECT) {
        Ok(scm) => match open_service(&scm, SERVICE_QUERY_STATUS) {
            Ok(Some(svc)) => match query_state(&svc) {
                Ok(s) => println!("系统服务：已安装，{}", state_text(s)),
                Err(e) => println!("系统服务：已安装，{e}"),
            },
            Ok(None) => println!("系统服务：没有安装"),
            Err(e) => println!("系统服务：{e}"),
        },
        Err(e) => println!("系统服务：{e}"),
    }
    let reg = read_registry();
    let show = |n: &str, v: &Option<String>| {
        println!("注册表 {n}：{}", v.as_deref().unwrap_or("（没有）"));
    };
    show(winsvc::REG_MODE, &reg.mode);
    show(winsvc::REG_OWNER_SID, &reg.owner_sid);
    show(winsvc::REG_INSTALL_DIR, &reg.install_dir);
    show(winsvc::REG_DATA_DIR, &reg.data_dir);
    show(winsvc::REG_PIPE_NAME, &reg.pipe_name);
    match current_user_sid() {
        Ok(me) => {
            let owner = reg.owner_sid.as_deref().map(str::trim);
            println!(
                "当前账号：{me}（{}）",
                match owner {
                    Some(o) if o == me => "就是管理它的账号",
                    Some(_) => "不是管理它的账号，不能操作“允许控制本机”",
                    None => "没有登记管理账号",
                }
            );
        }
        Err(e) => println!("当前账号：{e}"),
    }
    match installed_service_mode() {
        Some(i) => println!("本程序会以后台服务方式运行（通道 {}）", i.pipe),
        None => {
            println!("本程序不会以后台服务方式运行（不是完整安装，或本程序不在登记的安装目录里）")
        }
    }
    0
}

// ---------------------------------------------------------------------------------------------
// 服务本体

/// 服务运行期间的全局状态（服务控制处理函数在另一个线程里被系统调用）。
struct SvcState {
    /// SERVICE_STATUS_HANDLE（不用关闭）。
    status_handle: usize,
    /// 手动复位的“要停止”事件。
    stop_event: usize,
    /// 自动复位的“控制台会话变了”事件。
    session_event: usize,
    /// 报告状态时串行化（处理函数和主线程都会报告）。
    status: Mutex<SERVICE_STATUS>,
    checkpoint: AtomicU32,
    log: PathBuf,
}

// SAFETY: 句柄按整数保存，只用来调用线程安全的系统函数（SetEvent、SetServiceStatus 由 Mutex 串行化）。
unsafe impl Sync for SvcState {}
unsafe impl Send for SvcState {}

static SVC: OnceLock<SvcState> = OnceLock::new();

/// 安装、卸载等命令失败时也记一行到 service.log：安装程序“显示细节”里看到的是这些命令的输出，
/// 可它按系统的本地编码读，中文可能变成乱码，日志文件里的是完好的 UTF-8。
pub fn log_command_error(command: &str, err: &str) {
    slog(&format!("{command} 失败：{err}"));
}

fn slog(msg: &str) {
    let path = SVC
        .get()
        .map(|s| s.log.clone())
        .or_else(|| layout().map(|l| l.service_log()));
    if let Some(p) = path {
        winsvc::append_log_line(&p, winsvc::SERVICE_LOG_MAX, msg);
    }
}

/// 向服务控制管理器报告状态。“正在…”的状态每次报告都把检查点加一（表示还在推进）。
fn report(state: u32, exit_code: u32, wait_hint: Duration) {
    let Some(s) = SVC.get() else {
        return;
    };
    let mut st = s.status.lock().unwrap_or_else(|e| e.into_inner());
    st.dwServiceType = SERVICE_WIN32_OWN_PROCESS;
    st.dwCurrentState = state;
    st.dwWin32ExitCode = exit_code;
    st.dwServiceSpecificExitCode = 0;
    st.dwWaitHint = wait_hint.as_millis() as u32;
    st.dwControlsAccepted = if state == SERVICE_RUNNING {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_PRESHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
    } else {
        // 正在启动、正在停止、已停止时不接受控制（STOP_PENDING 时再收到 STOP 也没有意义）。
        0
    };
    st.dwCheckPoint = if state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING {
        s.checkpoint.fetch_add(1, Ordering::SeqCst) + 1
    } else {
        0
    };
    // SAFETY: 句柄由 RegisterServiceCtrlHandlerExW 给出，在服务运行期间有效；结构体在调用期间有效。
    unsafe {
        SetServiceStatus(s.status_handle as SERVICE_STATUS_HANDLE, &*st);
    }
}

fn stop_requested(wait_ms: u32) -> bool {
    match SVC.get() {
        // SAFETY: 事件句柄在服务运行期间一直有效。
        Some(s) => unsafe { WaitForSingleObject(s.stop_event as HANDLE, wait_ms) == WAIT_OBJECT_0 },
        None => true,
    }
}

/// 服务控制处理函数（系统在调度线程里调用，要很快返回）。
unsafe extern "system" fn handler(
    control: u32,
    event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    let Some(s) = SVC.get() else {
        return ERROR_CALL_NOT_IMPLEMENTED;
    };
    match control {
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        SERVICE_CONTROL_SESSIONCHANGE => {
            // 有新的会话接到了控制台（用户登录、切换用户、远程桌面断开后回到本地）：主循环核对后决定是否重新拉起。
            if event_type == WTS_CONSOLE_CONNECT {
                // SAFETY: 事件句柄有效。
                unsafe {
                    SetEvent(s.session_event as HANDLE);
                }
            }
            NO_ERROR
        }
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_PRESHUTDOWN => {
            report(SERVICE_STOP_PENDING, NO_ERROR, winsvc::STOP_WAIT_HINT);
            // SAFETY: 事件句柄有效。
            unsafe {
                SetEvent(s.stop_event as HANDLE);
            }
            NO_ERROR
        }
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

/// `--headless service`：交给服务控制管理器。不是由它启动的（例如在命令行里直接运行）时报错返回。
pub fn run_dispatcher() -> i32 {
    let mut name = wide(winsvc::SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: std::ptr::null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: 表以全空的一项结尾；名字在整个调用期间有效（服务停止后才返回）。
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        let e = last_error();
        if e == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT {
            eprintln!(
                "这个命令只能由 Windows 的服务管理器启动（服务名 {}）",
                winsvc::SERVICE_NAME
            );
        } else {
            eprintln!("连不上服务管理器：{}", os_err(e));
        }
        return 1;
    }
    0
}

/// 服务的主函数（系统在新线程里调用）。返回前必须报告“已停止”。
unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
    let name = wide(winsvc::SERVICE_NAME);
    // SAFETY: 名字以 0 结尾；处理函数是 'static。
    let h =
        unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(handler), std::ptr::null()) };
    if h.is_null() {
        // 没有句柄就没法报告状态，只能记日志后返回（服务管理器会当作启动失败）。
        slog(&format!(
            "注册服务控制处理函数失败：{}",
            os_err(last_error())
        ));
        return;
    }
    // SAFETY: 参数都合法；失败时返回空句柄。手动复位 / 自动复位、初始无信号、无名字。
    let stop = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    let session = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    let log = layout()
        .map(|l| l.service_log())
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData\vvremote\logs\service.log"));
    if let Some(d) = log.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = SVC.set(SvcState {
        status_handle: h as usize,
        stop_event: stop as usize,
        session_event: session as usize,
        // SAFETY: 全零是 SERVICE_STATUS 的合法值。
        status: Mutex::new(unsafe { std::mem::zeroed() }),
        checkpoint: AtomicU32::new(0),
        log,
    });
    report(SERVICE_START_PENDING, NO_ERROR, Duration::from_secs(10));
    if stop.is_null() || session.is_null() {
        let e = last_error();
        slog(&format!("建不了事件：{}", os_err(e)));
        report(SERVICE_STOPPED, if e == 0 { 1 } else { e }, Duration::ZERO);
        // 事件句柄随进程结束释放（这里已经要退出了）。
        return;
    }
    slog(&format!(
        "服务启动（vvremote {}，进程 {}）",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    ));
    report(SERVICE_RUNNING, NO_ERROR, Duration::ZERO);
    let code = match supervise() {
        Ok(()) => NO_ERROR,
        Err(e) => {
            slog(&format!("服务出错停止：{e}"));
            1
        }
    };
    slog("服务已停止");
    report(SERVICE_STOPPED, code, Duration::ZERO);
    // 两个事件句柄不关：服务停止后进程马上结束，处理函数在那之前仍可能用到它们。
}

/// 一个正在运行的后台进程（关闭作业对象句柄时系统结束作业里的所有进程，见 JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE）。
struct Child {
    process: OwnedHandle,
    _thread: OwnedHandle,
    job: OwnedHandle,
    pid: u32,
    session: u32,
    started: Instant,
}

/// 主循环：在当前控制台会话里拉起后台进程，看着它，直到要停止。
fn supervise() -> Result<(), String> {
    let s = SVC.get().ok_or("服务状态没有初始化")?;
    let exe = std::env::current_exe().map_err(|e| format!("找不到本程序的位置：{e}"))?;
    let data_dir = service_data_dir().ok_or("找不到 ProgramData 文件夹")?;
    if !data_dir.is_dir() {
        return Err(format!(
            "数据目录 {} 不存在（安装没有完成？请重新安装）",
            data_dir.display()
        ));
    }
    let mut backoff = winsvc::Backoff::new();
    loop {
        if stop_requested(0) {
            return Ok(());
        }
        // SAFETY: 没有参数。
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if session == u32::MAX {
            // 还没有控制台会话（例如刚开机），过一会儿再看。
            if stop_requested(3_000) {
                return Ok(());
            }
            continue;
        }
        let child = match spawn_child(&exe, &data_dir, session) {
            Ok(c) => c,
            Err(e) => {
                let d = backoff.after_spawn_failure();
                slog(&format!(
                    "没能在会话 {session} 里启动后台进程：{e}；{} 秒后再试",
                    d.as_secs()
                ));
                if stop_requested(d.as_millis() as u32) {
                    return Ok(());
                }
                continue;
            }
        };
        slog(&format!(
            "已在会话 {} 里启动后台进程（进程 {}）",
            child.session, child.pid
        ));
        let handles = [
            s.stop_event as HANDLE,
            child.process.0,
            s.session_event as HANDLE,
        ];
        loop {
            // SAFETY: 三个句柄都有效（进程句柄由 child 持有到本循环结束）。
            let w = unsafe { WaitForMultipleObjects(3, handles.as_ptr(), 0, INFINITE) };
            if w == WAIT_OBJECT_0 {
                slog("收到停止请求，请后台进程正常退出");
                end_child(&child, true);
                return Ok(());
            } else if w == WAIT_OBJECT_0 + 1 {
                let mut code = 0u32;
                // SAFETY: 进程句柄有效。
                unsafe {
                    GetExitCodeProcess(child.process.0, &mut code);
                }
                let d = backoff.after_exit(child.started.elapsed());
                slog(&format!(
                    "后台进程自己退出了（退出码 {code}，运行了 {} 秒）；{} 秒后重新启动",
                    child.started.elapsed().as_secs(),
                    d.as_secs()
                ));
                drop(child);
                if stop_requested(d.as_millis() as u32) {
                    return Ok(());
                }
                break;
            } else if w == WAIT_OBJECT_0 + 2 {
                // SAFETY: 没有参数。
                let now = unsafe { WTSGetActiveConsoleSessionId() };
                if now == child.session {
                    continue;
                }
                slog(&format!(
                    "控制台会话从 {} 变成了 {now}，在新会话里重新启动后台进程",
                    child.session
                ));
                end_child(&child, false);
                break;
            } else {
                let e = if w == WAIT_FAILED { last_error() } else { w };
                end_child(&child, true);
                return Err(format!("等待时出错：{}", os_err(e)));
            }
        }
    }
}

/// 在 `session` 里以 SYSTEM 身份启动 `<exe> --data-dir <数据目录> --headless host-service`，放进一个新的作业对象。
fn spawn_child(exe: &Path, data_dir: &Path, session: u32) -> Result<Child, String> {
    // 1. 复制本进程的 LocalSystem 令牌，改成目标会话。
    let mut cur: HANDLE = std::ptr::null_mut();
    // SAFETY: 伪句柄；输出交给 OwnedHandle。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE, &mut cur) } == 0 {
        return Err(format!("打不开本进程的令牌：{}", os_err(last_error())));
    }
    let cur = OwnedHandle(cur);
    let mut tok: HANDLE = std::ptr::null_mut();
    // SAFETY: cur 有 TOKEN_DUPLICATE；输出交给 OwnedHandle。
    if unsafe {
        DuplicateTokenEx(
            cur.0,
            TOKEN_ALL_ACCESS,
            std::ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut tok,
        )
    } == 0
    {
        return Err(format!("复制不了令牌：{}", os_err(last_error())));
    }
    let tok = OwnedHandle(tok);
    drop(cur);
    // SAFETY: 值是一个 u32，长度 4（改会话号要 SeTcbPrivilege，LocalSystem 默认有并已启用）。
    if unsafe {
        SetTokenInformation(
            tok.0,
            TokenSessionId,
            (&session as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    } == 0
    {
        return Err(format!("改不了令牌的会话：{}", os_err(last_error())));
    }

    // 2. 作业对象：关掉最后一个句柄（本服务退出、崩溃）时结束里面的所有进程（后台进程和它启动的 Sunshine）。
    // 作业对象不能跨会话复用，所以每次都新建（与 Sunshine 的做法相同）。
    // SAFETY: 无名、默认安全属性；句柄交给 OwnedHandle。
    let job = OwnedHandle(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) });
    if !job.valid() {
        return Err(format!("建不了作业对象：{}", os_err(last_error())));
    }
    // SAFETY: 全零是该结构体的合法值。
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: 结构体和大小匹配。
    if unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } == 0
    {
        return Err(format!("设不了作业对象：{}", os_err(last_error())));
    }

    // 3. 属性列表：创建时就放进作业对象（PROC_THREAD_ATTRIBUTE_JOB_LIST，Windows 10 起支持）。
    let mut size = 0usize;
    // SAFETY: 第一次只问大小（预期返回 FALSE、ERROR_INSUFFICIENT_BUFFER）。
    unsafe {
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
    }
    if size == 0 {
        return Err(format!("属性列表的大小不对：{}", os_err(last_error())));
    }
    let mut attr_buf = vec![0u64; size.div_ceil(8)];
    let attrs = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    // SAFETY: 缓冲区至少 size 字节、8 字节对齐。
    if unsafe { InitializeProcThreadAttributeList(attrs, 1, 0, &mut size) } == 0 {
        return Err(format!("建不了属性列表：{}", os_err(last_error())));
    }
    /// 丢掉时删除属性列表（DeleteProcThreadAttributeList），之后缓冲区才释放。
    struct AttrList(LPPROC_THREAD_ATTRIBUTE_LIST);
    impl Drop for AttrList {
        fn drop(&mut self) {
            // SAFETY: 已成功初始化，只删一次。
            unsafe { DeleteProcThreadAttributeList(self.0) }
        }
    }
    let attr_guard = AttrList(attrs);
    let job_value: HANDLE = job.0;
    // SAFETY: job_value 在 CreateProcessAsUserW 之后才离开作用域（属性列表引用它的地址）。
    if unsafe {
        UpdateProcThreadAttribute(
            attrs,
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            (&job_value as *const HANDLE).cast(),
            std::mem::size_of::<HANDLE>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    } == 0
    {
        return Err(format!("设不了属性列表：{}", os_err(last_error())));
    }

    // 4. 启动。命令行缓冲区必须可写、以 0 结尾（CreateProcessW 系列可能原地改它）。
    let app = wide(exe);
    let mut cmdline = wide(winsvc::child_command_line(exe, data_dir));
    let mut desktop = wide(r"winsta0\default");
    let cwd = exe.parent().map(wide);
    // SAFETY: 全零是 STARTUPINFOEXW 的合法值。
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.lpDesktop = desktop.as_mut_ptr();
    si.StartupInfo.dwFlags = STARTF_USESHOWWINDOW;
    si.StartupInfo.wShowWindow = 0; // SW_HIDE
    si.lpAttributeList = attrs;
    // SAFETY: 全零是 PROCESS_INFORMATION 的合法值。
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: 令牌是主令牌、有 TOKEN_ALL_ACCESS；字符串都以 0 结尾；命令行可写；不继承任何句柄；
    // 环境块为空表示沿用本服务（SYSTEM）的环境；成功后两个句柄交给 Child。
    let ok = unsafe {
        CreateProcessAsUserW(
            tok.0,
            app.as_ptr(),
            cmdline.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
            std::ptr::null(),
            cwd.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        )
    };
    let err = last_error();
    drop(attr_guard);
    drop(attr_buf);
    let _ = job_value;
    if ok == 0 {
        return Err(format!("启动不了后台进程：{}", os_err(err)));
    }
    Ok(Child {
        process: OwnedHandle(pi.hProcess),
        _thread: OwnedHandle(pi.hThread),
        job,
        pid: pi.dwProcessId,
        session,
        started: Instant::now(),
    })
}

/// 结束后台进程：先经通道请它正常退出，最多等 `CHILD_GRACE`，还没退出就结束整个作业对象。
/// `stopping` 时（服务在停止）等待期间不断向服务管理器报告“正在停止”。
fn end_child(child: &Child, stopping: bool) {
    let asked = ask_child_to_exit();
    if !asked {
        slog("没能经通道请后台进程退出（它可能还没准备好或已经卡住）");
    }
    let deadline = Instant::now()
        + if asked {
            winsvc::CHILD_GRACE
        } else {
            Duration::from_secs(2)
        };
    loop {
        // SAFETY: 进程句柄有效。
        let w = unsafe { WaitForSingleObject(child.process.0, 1_000) };
        if w == WAIT_OBJECT_0 {
            slog(&format!("后台进程（进程 {}）已正常退出", child.pid));
            return;
        }
        if stopping {
            report(SERVICE_STOP_PENDING, NO_ERROR, winsvc::STOP_WAIT_HINT);
        }
        if w != WAIT_TIMEOUT || Instant::now() >= deadline {
            break;
        }
    }
    slog(&format!(
        "后台进程（进程 {}）没有按时退出，强制结束它和它启动的程序",
        child.pid
    ));
    // SAFETY: 作业对象句柄有效。
    unsafe {
        TerminateJobObject(child.job.0, 1);
        WaitForSingleObject(child.process.0, 5_000);
    }
}

/// 经命名管道给后台进程发 `shutdown`（最多 8 秒）。服务是 SYSTEM，通道的访问控制允许它连接。
fn ask_child_to_exit() -> bool {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return false;
    };
    let addr = crate::core::host_ipc::IpcAddr::parse(crate::core::host_ipc::DEFAULT_PIPE_NAME);
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(8), async {
            let mut c = crate::core::host_ipc::Conn::open(&addr).await?;
            c.call(crate::core::host_ipc::Command::Shutdown, |_| {})
                .await
                .map(|_| ())
        })
        .await
        .map_err(|_| "超时".to_string())
        .and_then(|r| r)
        .is_ok()
    })
}
