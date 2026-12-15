//! 和操作系统打交道的几件小事：默认接收文件夹、磁盘剩余空间、给收到的文件加“来自网络”的标记。

use std::path::{Path, PathBuf};

/// 默认的接收文件夹：系统“下载”文件夹下的 `vv远程`。
///
/// Windows 上“下载”文件夹可能被用户挪到别的盘，用系统的 `SHGetKnownFolderPath(FOLDERID_Downloads)` 取；
/// 取不到时（以及其它系统上）用用户文件夹下的 `Downloads`。
pub fn default_receive_dir() -> PathBuf {
    downloads_dir().join("vv远程")
}

fn home_dir() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(not(windows))]
fn downloads_dir() -> PathBuf {
    home_dir().join("Downloads")
}

#[cfg(windows)]
fn downloads_dir() -> PathBuf {
    win::known_downloads().unwrap_or_else(|| home_dir().join("Downloads"))
}

/// `path` 所在磁盘上当前用户还能用的字节数；查不到时为 `None`（这时不检查，照常接收）。
pub fn free_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: c 是以 NUL 结尾的路径，st 是可写的结构体。
        let r = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
        if r != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    }
    #[cfg(windows)]
    {
        win::free_space(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// 给收到的文件加上“来自网络”的标记，系统对其中的可执行文件会照常提醒（不打开、不执行它）：
/// macOS 上是扩展属性 `com.apple.quarantine`，Windows 上是 `Zone.Identifier` 数据流（ZoneId=3，互联网）。
/// 失败只返回原因（例如文件系统不支持），不影响文件本身。
pub fn mark_from_network(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let value = quarantine_value(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        );
        let name = c"com.apple.quarantine";
        // SAFETY: 参数都是有效的 C 字符串和缓冲区。
        let r = unsafe {
            libc::setxattr(
                c.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        if r == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().to_string())
        }
    }
    #[cfg(windows)]
    {
        let mut ads = path.as_os_str().to_owned();
        ads.push(":Zone.Identifier");
        std::fs::write(PathBuf::from(ads), ZONE_IDENTIFIER).map_err(|e| e.to_string())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = path;
        Ok(())
    }
}

/// macOS 隔离属性的值：`标志;时间（十六进制秒）;程序名;`。标志 0x0083 与浏览器下载的文件相同
/// （表示来自网络、需要用户确认才能打开）。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn quarantine_value(unix_secs: u64) -> String {
    format!("0083;{unix_secs:08x};vv远程;")
}

/// Windows“来自网络”标记的内容（与浏览器写的相同格式）。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const ZONE_IDENTIFIER: &str = "[ZoneTransfer]\r\nZoneId=3\r\n";

#[cfg(windows)]
mod win {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    #[repr(C)]
    struct Guid {
        d1: u32,
        d2: u16,
        d3: u16,
        d4: [u8; 8],
    }

    /// FOLDERID_Downloads {374DE290-123F-4565-9164-39C4925E467B}
    const FOLDERID_DOWNLOADS: Guid = Guid {
        d1: 0x374D_E290,
        d2: 0x123F,
        d3: 0x4565,
        d4: [0x91, 0x64, 0x39, 0xC4, 0x92, 0x5E, 0x46, 0x7B],
    };

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            id: *const Guid,
            flags: u32,
            token: *mut std::ffi::c_void,
            path: *mut *mut u16,
        ) -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(p: *mut std::ffi::c_void);
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            avail_to_caller: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }

    pub fn known_downloads() -> Option<PathBuf> {
        let mut p: *mut u16 = std::ptr::null_mut();
        // SAFETY: 按文档调用；成功时返回的字符串用 CoTaskMemFree 释放（失败时也要释放）。
        let hr =
            unsafe { SHGetKnownFolderPath(&FOLDERID_DOWNLOADS, 0, std::ptr::null_mut(), &mut p) };
        let out = if hr >= 0 && !p.is_null() {
            let mut n = 0usize;
            // SAFETY: p 指向以 0 结尾的宽字符串。
            unsafe {
                while *p.add(n) != 0 {
                    n += 1;
                }
                Some(PathBuf::from(OsString::from_wide(
                    std::slice::from_raw_parts(p, n),
                )))
            }
        } else {
            None
        };
        if !p.is_null() {
            // SAFETY: 由 SHGetKnownFolderPath 分配。
            unsafe { CoTaskMemFree(p.cast()) };
        }
        out.filter(|p| p.is_absolute())
    }

    pub fn free_space(path: &Path) -> Option<u64> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut avail = 0u64;
        // SAFETY: wide 以 0 结尾；不需要的输出参数传空指针。
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut avail,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(avail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_formats() {
        let d = default_receive_dir();
        assert!(d.is_absolute());
        assert!(d.ends_with("vv远程"));
        assert!(free_space(&std::env::temp_dir()).is_some_and(|n| n > 0));
        assert_eq!(quarantine_value(0x6512_a3c1), "0083;6512a3c1;vv远程;");
        assert!(ZONE_IDENTIFIER.contains("ZoneId=3"));
    }

    /// macOS 上真的给文件加上了隔离属性（用系统自带的 xattr 命令读回来）。
    #[cfg(target_os = "macos")]
    #[test]
    fn quarantine_attribute_is_set() {
        let p = std::env::temp_dir().join(format!("vv-q-{:016x}.sh", rand::random::<u64>()));
        std::fs::write(&p, b"#!/bin/sh\necho hi\n").unwrap();
        mark_from_network(&p).unwrap();
        let out = std::process::Command::new("/usr/bin/xattr")
            .arg("-p")
            .arg("com.apple.quarantine")
            .arg(&p)
            .output()
            .unwrap();
        let _ = std::fs::remove_file(&p);
        let v = String::from_utf8_lossy(&out.stdout);
        assert!(v.starts_with("0083;"), "{v}");
        assert!(v.contains("vv远程"), "{v}");
    }
}
