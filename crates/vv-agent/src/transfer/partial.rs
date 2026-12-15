//! 接收方的临时文件和状态文件：先写到接收文件夹里带 `.vvpart` 后缀的临时文件，旁边一个小的状态文件
//! （`.vvpart.json`）记着“这是谁发来的哪个文件、已经确认写好了多少字节”。传完、校验通过才改成正式文件名。
//!
//! 同一个发送方、同样的文件名、大小、修改时间就是“同一个文件”，对应同一对临时文件；再次发送时从
//! 状态文件里记的位置继续（之后还要和发送方核对这一段的内容，见 [`vv_proto::transfer`]）。

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 临时文件的后缀。
pub const PART_SUFFIX: &str = ".vvpart";
/// 状态文件的后缀（接在临时文件名后面）。
pub const STATE_SUFFIX: &str = ".json";
/// 状态文件格式版本。
const STATE_VERSION: u32 = 1;
/// 多久没动的临时文件会在启动时清掉。
pub const STALE_AFTER: Duration = Duration::from_secs(7 * 24 * 3600);

/// 认出“同一个文件”的依据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    /// 发送方身份。
    pub peer: String,
    /// 清理过的文件名。
    pub name: String,
    pub size: u64,
    pub mtime_ms: u64,
}

impl Ident {
    /// 8 个十六进制字符的短指纹，放进临时文件名里区分同名的不同文件。
    pub fn tag(&self) -> String {
        let mut h = blake3::Hasher::new();
        h.update(self.peer.as_bytes());
        h.update(&[0]);
        h.update(self.name.as_bytes());
        h.update(&[0]);
        h.update(&self.size.to_le_bytes());
        h.update(&self.mtime_ms.to_le_bytes());
        vv_proto::session::to_hex(&h.finalize().as_bytes()[..4])
    }

    /// 临时文件和状态文件的路径：`<名字>.<指纹>.vvpart` 和 `<名字>.<指纹>.vvpart.json`。
    pub fn paths(&self, dir: &Path) -> (PathBuf, PathBuf) {
        let base = format!("{}.{}{PART_SUFFIX}", self.name, self.tag());
        let tmp = dir.join(&base);
        let state = dir.join(format!("{base}{STATE_SUFFIX}"));
        (tmp, state)
    }
}

/// 状态文件的内容。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PartState {
    pub v: u32,
    pub peer: String,
    pub name: String,
    pub size: u64,
    pub mtime_ms: u64,
    /// 已经写进临时文件并刷到磁盘的字节数（从文件开头算）。
    pub confirmed: u64,
    /// 最后一次更新的时间（Unix 秒）。
    pub updated: u64,
}

impl PartState {
    pub fn new(id: &Ident, confirmed: u64) -> Self {
        Self {
            v: STATE_VERSION,
            peer: id.peer.clone(),
            name: id.name.clone(),
            size: id.size,
            mtime_ms: id.mtime_ms,
            confirmed,
            updated: unix_now(),
        }
    }

    fn matches(&self, id: &Ident) -> bool {
        self.v == STATE_VERSION
            && self.peer == id.peer
            && self.name == id.name
            && self.size == id.size
            && self.mtime_ms == id.mtime_ms
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 从哪里开始接收。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumePlan {
    /// 从头开始（没有可用的临时文件）。`why` 是给日志看的原因（全新的文件时为 `None`）。
    Fresh { why: Option<&'static str> },
    /// 已有前 `offset` 字节，从这里继续（还要和发送方核对这一段）。
    Resume { offset: u64 },
}

/// 判断能不能续传（纯逻辑，便于测试）。`state` 是状态文件的内容（没有时为 `None`），
/// `tmp_len` 是临时文件的长度（没有时为 `None`）。
pub fn plan_resume(state: Option<&[u8]>, tmp_len: Option<u64>, id: &Ident) -> ResumePlan {
    let Some(raw) = state else {
        return ResumePlan::Fresh { why: None };
    };
    let Ok(st) = serde_json::from_slice::<PartState>(raw) else {
        return ResumePlan::Fresh {
            why: Some("状态文件损坏"),
        };
    };
    if !st.matches(id) {
        return ResumePlan::Fresh {
            why: Some("状态文件对应的不是这个文件"),
        };
    }
    let Some(len) = tmp_len else {
        return ResumePlan::Fresh {
            why: Some("临时文件不见了"),
        };
    };
    if st.confirmed > st.size {
        return ResumePlan::Fresh {
            why: Some("状态文件里的数字不合理"),
        };
    }
    if len < st.confirmed {
        return ResumePlan::Fresh {
            why: Some("临时文件比记录的短"),
        };
    }
    if st.confirmed == 0 {
        return ResumePlan::Fresh { why: None };
    }
    ResumePlan::Resume {
        offset: st.confirmed,
    }
}

/// 读出状态并判断（读不到的当作没有）。
pub fn plan_for(dir: &Path, id: &Ident) -> ResumePlan {
    let (tmp, state) = id.paths(dir);
    let raw = std::fs::read(&state).ok();
    let len = std::fs::metadata(&tmp)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len());
    plan_resume(raw.as_deref(), len, id)
}

/// 写状态文件（先写到旁边的临时名字再改名，写到一半断电也不会留下半个文件）。
pub fn save_state(path: &Path, st: &PartState) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(st).map_err(io::Error::other)?)?;
    std::fs::rename(&tmp, path)
}

/// 删除临时文件和状态文件（不存在的忽略）。
pub fn remove(tmp: &Path, state: &Path) {
    let _ = std::fs::remove_file(tmp);
    let _ = std::fs::remove_file(state);
    let _ = std::fs::remove_file(state.with_extension("json.tmp"));
}

/// 清掉接收文件夹里很久没动的临时文件（启动时、改接收文件夹时调用）。只动 `.vvpart` 和它的状态文件。
pub fn clean_stale(dir: &Path, older_than: Duration) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(PART_SUFFIX) {
            continue;
        }
        let Ok(m) = e.metadata() else { continue };
        if !m.is_file() {
            continue;
        }
        let old = m
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|d| d >= older_than);
        if old {
            let tmp = e.path();
            let state = dir.join(format!("{name}{STATE_SUFFIX}"));
            remove(&tmp, &state);
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> Ident {
        Ident {
            peer: "peer".into(),
            name: "a.bin".into(),
            size: 1000,
            mtime_ms: 42,
        }
    }

    fn state(confirmed: u64) -> Vec<u8> {
        serde_json::to_vec(&PartState::new(&id(), confirmed)).unwrap()
    }

    #[test]
    fn resume_decisions() {
        let i = id();
        assert_eq!(plan_resume(None, None, &i), ResumePlan::Fresh { why: None });
        assert_eq!(
            plan_resume(Some(&state(300)), Some(300), &i),
            ResumePlan::Resume { offset: 300 }
        );
        // 临时文件比记录的长（最后一次记录之后又写了一些）：从记录的位置继续，多出来的会被截掉。
        assert_eq!(
            plan_resume(Some(&state(300)), Some(512), &i),
            ResumePlan::Resume { offset: 300 }
        );
        // 全部收到、只差校验。
        assert_eq!(
            plan_resume(Some(&state(1000)), Some(1000), &i),
            ResumePlan::Resume { offset: 1000 }
        );
        assert_eq!(
            plan_resume(Some(&state(0)), Some(0), &i),
            ResumePlan::Fresh { why: None }
        );
    }

    #[test]
    fn broken_or_mismatched_state_starts_over() {
        let i = id();
        // 状态文件损坏。
        for bad in [&b""[..], b"{", b"null", b"{\"v\":1}", b"\xff\xfe"] {
            assert!(
                matches!(
                    plan_resume(Some(bad), Some(300), &i),
                    ResumePlan::Fresh { why: Some(_) }
                ),
                "{bad:?}"
            );
        }
        // 临时文件不见了、比记录的短。
        assert!(matches!(
            plan_resume(Some(&state(300)), None, &i),
            ResumePlan::Fresh { why: Some(_) }
        ));
        assert!(matches!(
            plan_resume(Some(&state(300)), Some(299), &i),
            ResumePlan::Fresh { why: Some(_) }
        ));
        // 记录超过文件大小。
        assert!(matches!(
            plan_resume(Some(&state(1001)), Some(2000), &i),
            ResumePlan::Fresh { why: Some(_) }
        ));
        // 不是同一个文件（大小、修改时间、名字、发送方任一不同）。
        for other in [
            Ident { size: 999, ..id() },
            Ident {
                mtime_ms: 43,
                ..id()
            },
            Ident {
                name: "b.bin".into(),
                ..id()
            },
            Ident {
                peer: "别人".into(),
                ..id()
            },
        ] {
            assert!(matches!(
                plan_resume(Some(&state(300)), Some(300), &other),
                ResumePlan::Fresh { why: Some(_) }
            ));
            assert_ne!(other.tag(), i.tag());
        }
    }

    #[test]
    fn paths_stay_in_dir_and_stale_files_are_cleaned() {
        let dir = std::env::temp_dir().join(format!("vv-part-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let (tmp, st) = id().paths(&dir);
        assert_eq!(tmp.parent(), Some(dir.as_path()));
        assert_eq!(st.parent(), Some(dir.as_path()));
        assert!(tmp.to_string_lossy().ends_with(".vvpart"));
        std::fs::write(&tmp, b"x").unwrap();
        save_state(&st, &PartState::new(&id(), 1)).unwrap();
        assert_eq!(plan_for(&dir, &id()), ResumePlan::Resume { offset: 1 });
        std::fs::write(dir.join("别的文件.txt"), b"keep").unwrap();
        // 还很新：不清。
        assert_eq!(clean_stale(&dir, STALE_AFTER), 0);
        // 当作“很久没动”：只清临时文件和它的状态文件。
        assert_eq!(clean_stale(&dir, Duration::ZERO), 1);
        assert!(!tmp.exists() && !st.exists());
        assert!(dir.join("别的文件.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
