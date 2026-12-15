//! 移动端记住的串流结果（每台电脑最近几次），选码率时参考（规则见 [`crate::quality::History`]）。
//!
//! 桌面版把它记在设置文件 `vvremote.json` 里；移动端没有那个设置文件，单独存在数据目录的
//! [`HISTORY_FILE`] 里，条数和时限与桌面版相同（[`OUTCOMES_KEEP`]、[`OUTCOMES_MAX_AGE`]）。

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::stream::{LinkOutcome, OUTCOMES_KEEP, OUTCOMES_MAX_AGE};

/// 文件名。
pub(crate) const HISTORY_FILE: &str = "link_history.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct FileData {
    #[serde(default)]
    version: u32,
    /// 设备码 → 最近的串流结果（旧的在前）。
    #[serde(default)]
    hosts: BTreeMap<String, Vec<LinkOutcome>>,
}

/// 读写 [`HISTORY_FILE`]。读写失败只写日志，不影响连接。
#[derive(Debug, Clone)]
pub(crate) struct HistoryStore {
    path: PathBuf,
}

impl HistoryStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(HISTORY_FILE),
        }
    }

    fn load(&self) -> FileData {
        match std::fs::read_to_string(&self.path) {
            Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
                tracing::warn!("串流记录文件格式不对（{e}），忽略");
                FileData::default()
            }),
            Err(_) => FileData::default(),
        }
    }

    /// 一台电脑记住的结果。
    pub fn outcomes(&self, device_code: &str) -> Vec<LinkOutcome> {
        self.load().hosts.remove(device_code).unwrap_or_default()
    }

    /// 记下一次结果：只留 [`OUTCOMES_KEEP`] 条、[`OUTCOMES_MAX_AGE`] 秒以内的（与桌面版的规则相同）。
    pub fn record(&self, device_code: &str, o: LinkOutcome) {
        let mut d = self.load();
        d.version = 1;
        let v = d.hosts.entry(device_code.to_string()).or_default();
        v.retain(|x| o.at.saturating_sub(x.at) <= OUTCOMES_MAX_AGE);
        v.push(o);
        let n = v.len();
        if n > OUTCOMES_KEEP {
            v.drain(..n - OUTCOMES_KEEP);
        }
        let r = serde_json::to_vec_pretty(&d)
            .map_err(std::io::Error::other)
            .and_then(|data| write_atomic(&self.path, &data));
        if let Err(e) = r {
            tracing::warn!("保存串流记录到 {} 失败：{e}", self.path.display());
        }
    }
}

/// 先写临时文件再改名。
fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp{}",
        path.file_name().map_or("f".into(), |n| n.to_string_lossy()),
        std::process::id()
    ));
    let res = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// 当前 Unix 时间（秒）。
pub(crate) fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::OutcomeKind;

    #[test]
    fn keeps_recent_eight() {
        let dir = std::env::temp_dir().join(format!("vv-client-hist-{}", std::process::id()));
        let s = HistoryStore::new(&dir);
        assert!(s.outcomes("123456789").is_empty());
        for i in 0..10u64 {
            s.record(
                "123456789",
                LinkOutcome {
                    kind: OutcomeKind::Clean,
                    bitrate_kbps: 2000,
                    wire_kbps: 2400,
                    secs: 90,
                    at: 1_700_000_000 + i,
                    relay: Some(false),
                    paced: Some(true),
                },
            );
        }
        let v = s.outcomes("123456789");
        assert_eq!(v.len(), OUTCOMES_KEEP);
        assert_eq!(v[0].at, 1_700_000_002);
        assert!(s.outcomes("987654321").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
