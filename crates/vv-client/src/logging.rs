//! 日志：沿用 tracing，写到 `数据目录/logs/vvremote.log`。
//!
//! 与桌面版（`vv-desktop` 的 `main.rs`）的做法相同：超过 [`MAX_LOG_BYTES`] 时把它改名为 `vvremote.log.old`
//! （只留一个旧文件）。桌面版只在启动时检查大小；移动端的进程可能一直不退出，所以写的过程中也检查。
//! 过滤规则可用环境变量 `VV_LOG` 覆盖，默认 `info`。
//!
//! 以后在安卓上再加一个输出到 logcat 的层：[`init_file_logging_with`] 接受额外的层。
//!
//! 日志里不许出现配对码和 PIN：本 crate 从不记录它们（[`crate::Command`] 的 `Debug` 也会隐去）。

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, Registry};

/// 日志文件名。
pub const LOG_FILE: &str = "vvremote.log";
/// 单个日志文件的大小上限（字节）。
pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// 超过上限就轮转的日志文件。
struct RotatingFile {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    limit: u64,
}

impl RotatingFile {
    fn open(path: PathBuf, limit: u64) -> std::io::Result<Self> {
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > limit) {
            let _ = std::fs::rename(&path, old_path(&path));
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = file.metadata().map_or(0, |m| m.len());
        Ok(Self {
            path,
            file: Some(file),
            written,
            limit,
        })
    }

    fn rotate(&mut self) {
        self.file = None;
        let _ = std::fs::rename(&self.path, old_path(&self.path));
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .ok();
        self.written = 0;
    }
}

fn old_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".old");
    PathBuf::from(s)
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.written + buf.len() as u64 > self.limit && self.written > 0 {
            self.rotate();
        }
        match &mut self.file {
            Some(f) => {
                let n = f.write(buf)?;
                self.written += n as u64;
                Ok(n)
            }
            // 重新打开失败（例如存储满了）：丢掉这条日志，不影响程序。
            None => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.file {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

static INIT: OnceLock<PathBuf> = OnceLock::new();

/// 初始化日志，写到 `data_dir/logs/vvremote.log`；返回日志文件的路径。
///
/// 只有第一次调用生效（之后再调用返回第一次的路径）。如果进程里已经有别的全局日志订阅者，
/// 这里不会替换它（返回的路径照常，但日志不会写进去）。
pub fn init_file_logging(data_dir: &Path) -> Result<PathBuf, String> {
    init_file_logging_with(data_dir, None)
}

/// 同 [`init_file_logging`]，另外加一个输出层（例如安卓上的 logcat）。
pub fn init_file_logging_with(
    data_dir: &Path,
    extra: Option<Box<dyn Layer<Registry> + Send + Sync>>,
) -> Result<PathBuf, String> {
    if let Some(p) = INIT.get() {
        return Ok(p.clone());
    }
    let dir = data_dir.join("logs");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("无法创建日志目录 {}：{e}", dir.display()))?;
    let path = dir.join(LOG_FILE);
    let file = RotatingFile::open(path.clone(), MAX_LOG_BYTES)
        .map_err(|e| format!("无法打开日志文件 {}：{e}", path.display()))?;
    if INIT.set(path.clone()).is_err() {
        // 另一个线程抢先初始化了。
        return Ok(INIT.get().cloned().unwrap_or(path));
    }
    let filter = EnvFilter::try_from_env("VV_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .with_filter(filter);
    let _ = tracing_subscriber::registry()
        .with(extra)
        .with(file_layer)
        .try_init();
    tracing::info!(
        "vv-client {} 日志开始（{}）",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS
    );
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_when_full() {
        let dir = std::env::temp_dir().join(format!("vv-client-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.log");
        let mut f = RotatingFile::open(p.clone(), 100).unwrap();
        for _ in 0..30 {
            f.write_all(b"0123456789\n").unwrap();
        }
        f.flush().unwrap();
        assert!(std::fs::metadata(&p).unwrap().len() <= 100);
        assert!(std::fs::metadata(old_path(&p)).unwrap().len() <= 100);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
