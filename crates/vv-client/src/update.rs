//! 新版本提醒：版本清单（`docs/latest.json`）的解析、版本号比较、“要不要提醒”的判断，以及清单地址等常量。
//! 电脑版（vv-desktop，用 Rust 去取清单）和安卓版（Java 用 `HttpsURLConnection` 去取，再经 JNI 交给这里判断）共用。
//!
//! 这里全是纯函数，不联网、不读写文件，任何输入都不会 panic。
//!
//! 安全上的约定：
//! - 程序只“提醒”，**不自动下载、不自动安装**（安装包没有代码签名，自动安装不安全）。
//! - 下载页是写死在程序里的 [`DOWNLOAD_PAGE`]，**绝不使用清单里给的任何网址**。清单的托管方被攻破时，
//!   最多只能让程序提示“有新版本”并打开官方的固定页面。
//! - 清单里的说明文字当纯文本处理：去掉控制字符和改变文字方向的字符，最多 [`NOTES_MAX_CHARS`] 个字。
//!
//! 清单格式（`schema` 1）：
//!
//! ```json
//! {
//!   "schema": 1,
//!   "latest": {
//!     "windows": { "version": "0.3.1", "notes": "……" },
//!     "macos":   { "version": "0.3.2", "notes": "……" },
//!     "android": { "version": "0.3.2", "notes": "……" }
//!   },
//!   "min_supported": "0.3.0"
//! }
//! ```
//!
//! 解析规则：不认识的字段忽略；`schema` 比 1 大但需要的字段还在就照常用，缺了就当“没有信息”；
//! `notes` 可省略；`min_supported` 可省略，当前版本低于它时措辞加重。

use std::cmp::Ordering;
use std::fmt;

use serde::Serialize;
use serde_json::Value;

/// 版本清单的下载地址，按顺序试，第一个成功的为准；全失败就安静地算了。
///
/// **仓库名还没最终定（现在暂写 `wind-listen-rain/vvremote`），以后改名时这里和 [`DOWNLOAD_PAGE`]
/// 要一起改**（`docs/index.html` 里也有同样的仓库地址）。第一个是 GitHub Pages（从仓库的 `docs/` 发布），
/// 后两个是 jsDelivr 的镜像（国内有时打不开 GitHub）。
pub const MANIFEST_URLS: [&str; 3] = [
    "https://wind-listen-rain.github.io/vvremote/latest.json",
    "https://cdn.jsdelivr.net/gh/wind-listen-rain/vvremote@main/docs/latest.json",
    "https://fastly.jsdelivr.net/gh/wind-listen-rain/vvremote@main/docs/latest.json",
];

/// 下载页（固定地址；“去下载”只打开它）。仓库改名时与 [`MANIFEST_URLS`] 一起改。
pub const DOWNLOAD_PAGE: &str = "https://github.com/wind-listen-rain/vvremote/releases/latest";

/// 自动检查的间隔（秒）：24 小时。
pub const CHECK_INTERVAL_SECS: u64 = 24 * 3600;

/// 每个地址最多等多久（秒）。
pub const FETCH_TIMEOUT_SECS: u64 = 8;

/// 清单最大多少字节（超过就当这个地址不可用）。
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;

/// 说明文字最多多少个字（字符数，不是字节数）。
pub const NOTES_MAX_CHARS: usize = 300;

/// 本程序认识的清单格式版本。
pub const SCHEMA: u64 = 1;

/// 版本号最多几段（`1.2.3.4` 是 4 段），再多就当解析不了。
const MAX_PARTS: usize = 6;

/// 版本号的文字最长多少个字节（防止拿超长字符串来比较）。
const MAX_VERSION_LEN: usize = 64;

// ---------------------------------------------------------------- 平台

/// 清单里的平台。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    Windows,
    Macos,
    Android,
}

impl Platform {
    /// 清单里用的名字。
    pub fn key(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Macos => "macos",
            Self::Android => "android",
        }
    }

    /// 从清单里的名字转过来（不认识的返回 `None`）。
    pub fn from_key(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "windows" => Some(Self::Windows),
            "macos" => Some(Self::Macos),
            "android" => Some(Self::Android),
            _ => None,
        }
    }

    /// 本程序编译出来的平台（Linux 等没有发布包的平台为 `None`）。
    pub fn current() -> Option<Self> {
        if cfg!(target_os = "android") {
            Some(Self::Android)
        } else if cfg!(windows) {
            Some(Self::Windows)
        } else if cfg!(target_os = "macos") {
            Some(Self::Macos)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------- 版本号

/// 解析出来的版本号：点分的数字（`0.3.2`），可带预发布后缀（`0.4.0-beta.1`）。
///
/// 比较规则：按段比数字，段数不同时缺的段当 0（`1.2` 等于 `1.2.0`）；数字相同时带后缀的算比不带的旧
/// （`0.4.0-beta` < `0.4.0`）；两个都带后缀时按后缀文字比。`+` 之后的构建信息忽略。
#[derive(Debug, Clone)]
pub struct Version {
    parts: Vec<u64>,
    pre: Option<String>,
}

impl Version {
    /// 解析版本号；容忍前后空白和前面的 `v`/`V`。解析不了时返回 `None`（绝不 panic）。
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.is_empty() || s.len() > MAX_VERSION_LEN {
            return None;
        }
        let s = s
            .strip_prefix('v')
            .or_else(|| s.strip_prefix('V'))
            .unwrap_or(s);
        // 构建信息（`+` 之后）不参与比较。
        let s = s.split_once('+').map_or(s, |(a, _)| a);
        let (num, pre) = match s.split_once('-') {
            Some((a, b)) => (a, Some(b)),
            None => (s, None),
        };
        let mut parts = Vec::new();
        for p in num.split('.') {
            // 每段 1 到 9 位数字（不会溢出），不允许符号、空格、空段。
            if p.is_empty() || p.len() > 9 || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            parts.push(p.parse::<u64>().ok()?);
            if parts.len() > MAX_PARTS {
                return None;
            }
        }
        let pre = match pre {
            None => None,
            Some(p) => {
                if p.is_empty()
                    || !p
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
                {
                    return None;
                }
                Some(p.to_ascii_lowercase())
            }
        };
        Some(Self { parts, pre })
    }

    /// 是不是预发布版（带 `-beta` 之类的后缀）。
    pub fn is_prerelease(&self) -> bool {
        self.pre.is_some()
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, p) in self.parts.iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            write!(f, "{p}")?;
        }
        if let Some(p) = &self.pre {
            write!(f, "-{p}")?;
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let n = self.parts.len().max(other.parts.len());
        for i in 0..n {
            let a = self.parts.get(i).copied().unwrap_or(0);
            let b = other.parts.get(i).copied().unwrap_or(0);
            match a.cmp(&b) {
                Ordering::Equal => {}
                o => return o,
            }
        }
        match (&self.pre, &other.pre) {
            (None, None) => Ordering::Equal,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(a), Some(b)) => a.cmp(b),
        }
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Version {}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// ---------------------------------------------------------------- 清单

/// 清单里某个平台的最新版本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// 说明文字（已清理：纯文本、没有控制字符、最多 [`NOTES_MAX_CHARS`] 个字；没有时为空）。
    pub notes: String,
}

/// 解析好的清单（只留本程序用得上的部分）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub schema: u64,
    /// 各平台的最新版本（只含解析成功的平台）。
    pub latest: Vec<(Platform, Release)>,
    /// 最低支持版本（低于它时措辞加重）；没有或写得不对时为 `None`。
    pub min_supported: Option<Version>,
}

impl Manifest {
    /// 解析清单文字。格式整体不对（不是 JSON、太大、没有 `latest`）时返回 `None`；
    /// 单个平台写得不对时只是没有那个平台。
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_MANIFEST_BYTES {
            return None;
        }
        let text = text.trim_start_matches('\u{feff}');
        let v: Value = serde_json::from_str(text).ok()?;
        let obj = v.as_object()?;
        // `schema` 缺了当 1；写成别的类型当格式不对。
        let schema = match obj.get("schema") {
            None => SCHEMA,
            Some(s) => s.as_u64()?,
        };
        if schema == 0 {
            return None;
        }
        let latest_obj = obj.get("latest")?.as_object()?;
        let mut latest = Vec::new();
        for (k, e) in latest_obj {
            let Some(p) = Platform::from_key(k) else {
                continue;
            };
            let Some(e) = e.as_object() else {
                continue;
            };
            let Some(version) = e
                .get("version")
                .and_then(Value::as_str)
                .and_then(Version::parse)
            else {
                continue;
            };
            let notes = e
                .get("notes")
                .and_then(Value::as_str)
                .map(clean_notes)
                .unwrap_or_default();
            if latest.iter().any(|(q, _)| *q == p) {
                continue; // 同一个平台写了两次（大小写不同）：用第一个
            }
            latest.push((p, Release { version, notes }));
        }
        let min_supported = obj
            .get("min_supported")
            .and_then(Value::as_str)
            .and_then(Version::parse);
        Some(Self {
            schema,
            latest,
            min_supported,
        })
    }

    /// 某个平台的最新版本。
    pub fn release(&self, p: Platform) -> Option<&Release> {
        self.latest.iter().find(|(q, _)| *q == p).map(|(_, r)| r)
    }
}

/// 清理说明文字：换行、制表符变成空格，别的控制字符和改变文字方向的字符去掉，连续空白合成一个，
/// 最多 [`NOTES_MAX_CHARS`] 个字（超出的截断并加“…”）。
pub fn clean_notes(s: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut last_space = true; // 去掉开头的空白
    for c in s.chars() {
        let c = if c.is_whitespace() { ' ' } else { c };
        if c.is_control() || is_bidi_or_invisible(c) {
            continue;
        }
        if c == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        if count == NOTES_MAX_CHARS {
            // 已满：去掉末尾空白后加省略号
            let t = out.trim_end().len();
            out.truncate(t);
            out.push('…');
            return out;
        }
        out.push(c);
        count += 1;
    }
    out.trim_end().to_string()
}

/// 改变文字方向的字符和零宽字符（可以用来把文字伪装成别的样子）。
fn is_bidi_or_invisible(c: char) -> bool {
    matches!(c,
        '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{061c}')
}

// ---------------------------------------------------------------- 判断

/// “要不要提醒”的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// 没有新版本（`latest` 是清单里这个平台的最新版本；当前版本比它还新时也是这个）。
    UpToDate { latest: Version },
    /// 有新版本，要提醒。
    Available {
        version: Version,
        notes: String,
        /// 当前版本低于清单的最低支持版本（措辞加重）。
        below_min: bool,
    },
    /// 用户对这个版本选了“不再提醒”（当前版本不低于最低支持版本时才会这样）。
    Ignored { version: Version },
    /// 没有信息：清单格式不对、没有这个平台、版本号解析不了等。`reason` 只写日志，不给用户看。
    NoInfo { reason: String },
}

impl Verdict {
    /// 要不要在界面上提醒。
    pub fn should_notify(&self) -> bool {
        matches!(self, Self::Available { .. })
    }
}

/// 判断要不要提醒。
///
/// - `manifest`：清单文字（原样交进来）；
/// - `current`：本程序的版本（例如 `env!("CARGO_PKG_VERSION")`）；
/// - `ignored`：用户选了“这个版本不再提醒”的那个版本（没有时为 `None`；“现在检查”时也传 `None`）。
///
/// 规则：清单里的版本比当前新才提醒；它正好是用户忽略的那个版本时不提醒——除非当前版本已经低于
/// 最低支持版本（这时总是提醒，免得用户一直用着连不上新设备的旧版本）。
pub fn decide(manifest: &str, platform: Platform, current: &str, ignored: Option<&str>) -> Verdict {
    let Some(m) = Manifest::parse(manifest) else {
        return Verdict::NoInfo {
            reason: "清单格式不对".into(),
        };
    };
    decide_parsed(&m, platform, current, ignored)
}

/// 同 [`decide`]，用已经解析好的清单。
pub fn decide_parsed(
    m: &Manifest,
    platform: Platform,
    current: &str,
    ignored: Option<&str>,
) -> Verdict {
    let Some(cur) = Version::parse(current) else {
        return Verdict::NoInfo {
            reason: format!("当前版本号解析不了：{}", truncate(current, 40)),
        };
    };
    let Some(r) = m.release(platform) else {
        return Verdict::NoInfo {
            reason: format!("清单里没有 {} 的版本", platform.key()),
        };
    };
    if r.version <= cur {
        return Verdict::UpToDate {
            latest: r.version.clone(),
        };
    }
    let below_min = m.min_supported.as_ref().is_some_and(|min| cur < *min);
    if !below_min
        && ignored
            .and_then(Version::parse)
            .is_some_and(|i| i == r.version)
    {
        return Verdict::Ignored {
            version: r.version.clone(),
        };
    }
    Verdict::Available {
        version: r.version.clone(),
        notes: r.notes.clone(),
        below_min,
    }
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// 给用户看的提醒标题，例如“有新版本 0.4.0（当前 0.3.2）”。
pub fn headline(version: &Version, current: &str) -> String {
    let cur = Version::parse(current).map_or_else(|| current.trim().to_string(), |v| v.to_string());
    format!("有新版本 {version}（当前 {cur}）")
}

/// 给用户看的一行说明（提醒卡片里标题下面那行）。
pub fn explain(notes: &str, below_min: bool) -> String {
    let base = if below_min {
        "这个版本太旧，可能连不上新版本的设备，建议尽快更新。"
    } else {
        "到下载页下载新的安装包，装在原来的位置即可，设置和配对关系都会保留。"
    };
    if notes.is_empty() {
        base.to_string()
    } else {
        format!("{notes}\n{base}")
    }
}

// ---------------------------------------------------------------- 给安卓的 JSON

/// 给安卓：清单地址、下载页和取清单时的限制（`nativeUpdateSources` 返回的 JSON）。
pub fn sources_json() -> String {
    serde_json::json!({
        "sources": MANIFEST_URLS,
        "download_page": DOWNLOAD_PAGE,
        "check_interval_secs": CHECK_INTERVAL_SECS,
        "timeout_secs": FETCH_TIMEOUT_SECS,
        "max_bytes": MAX_MANIFEST_BYTES,
    })
    .to_string()
}

/// `decide_json` 的结果。
#[derive(Debug, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
enum DecideOut {
    /// 有新版本：`title`、`message` 是现成的中文。
    Available {
        version: String,
        current: String,
        notes: String,
        below_min: bool,
        title: String,
        message: String,
        download_page: &'static str,
    },
    UpToDate {
        latest: String,
        current: String,
    },
    Ignored {
        version: String,
    },
    NoInfo {
        reason: String,
    },
}

/// 给安卓：判断要不要提醒（`nativeCheckUpdate` 用）。
///
/// 输入 `{"manifest":"清单原文","platform":"android","current":"0.3.2","ignored":"0.4.0"或null}`
/// （`platform` 可省略，默认 `android`）；输出见 `crates/vv-android/JAVA接口说明.md` 第 11 节。
/// 输入不对时返回 `no_info`，绝不 panic。
pub fn decide_json(request: &str) -> String {
    let out = (|| {
        let v: Value = serde_json::from_str(request).ok()?;
        let manifest = v.get("manifest")?.as_str()?;
        let platform = match v.get("platform").and_then(Value::as_str) {
            None => Platform::Android,
            Some(p) => Platform::from_key(p)?,
        };
        let current = v.get("current")?.as_str()?.to_string();
        let ignored = v.get("ignored").and_then(Value::as_str);
        Some(match decide(manifest, platform, &current, ignored) {
            Verdict::Available {
                version,
                notes,
                below_min,
            } => DecideOut::Available {
                title: headline(&version, &current),
                message: explain(&notes, below_min),
                version: version.to_string(),
                current: current.trim().to_string(),
                notes,
                below_min,
                download_page: DOWNLOAD_PAGE,
            },
            Verdict::UpToDate { latest } => DecideOut::UpToDate {
                latest: latest.to_string(),
                current: current.trim().to_string(),
            },
            Verdict::Ignored { version } => DecideOut::Ignored {
                version: version.to_string(),
            },
            Verdict::NoInfo { reason } => DecideOut::NoInfo { reason },
        })
    })()
    .unwrap_or(DecideOut::NoInfo {
        reason: "请求格式不对".into(),
    });
    serde_json::to_string(&out)
        .unwrap_or_else(|_| r#"{"result":"no_info","reason":"内部错误"}"#.into())
}

// ---------------------------------------------------------------- 测试

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap_or_else(|| panic!("解析不了 {s}"))
    }

    const SAMPLE: &str = r#"{
        "schema": 1,
        "latest": {
            "windows": { "version": "0.3.1", "notes": "Windows 版" },
            "macos":   { "version": "0.3.2", "notes": "Mac 版" },
            "android": { "version": "0.4.0", "notes": "平板版\n第二行" }
        },
        "min_supported": "0.3.0"
    }"#;

    #[test]
    fn version_parsing() {
        assert_eq!(v("0.3.2").to_string(), "0.3.2");
        assert_eq!(v(" v0.3.2 ").to_string(), "0.3.2");
        assert_eq!(v("V1.0").to_string(), "1.0");
        assert_eq!(v("0.4.0-Beta.1").to_string(), "0.4.0-beta.1");
        assert_eq!(v("0.4.0+build.7").to_string(), "0.4.0");
        assert_eq!(v("7").to_string(), "7");
        for bad in [
            "",
            " ",
            "v",
            "abc",
            "0..1",
            ".1",
            "1.",
            "1.2.x",
            "-1.0",
            "1.0-",
            "1.0-测试",
            "１.２",
            "1.2.3.4.5.6.7",
            "1234567890.0",
            "1.0 beta",
            "1,0",
            "vv1.0",
            "+1",
        ] {
            assert!(Version::parse(bad).is_none(), "{bad:?} 不该能解析");
        }
        assert!(Version::parse(&"1.".repeat(100)).is_none());
        assert!(Version::parse(&"9".repeat(10_000)).is_none());
        assert!(v("1.2.3.4.5.6").to_string() == "1.2.3.4.5.6");
    }

    #[test]
    fn version_ordering() {
        assert!(v("0.3.2") > v("0.3.1"));
        assert!(v("0.10.0") > v("0.9.9"));
        assert!(v("1.0") == v("1.0.0"));
        assert!(v("1.0.1") > v("1.0"));
        assert!(v("v0.4.0") == v("0.4.0"));
        assert!(v("0.4.0-beta") < v("0.4.0"));
        assert!(v("0.4.0-beta") > v("0.3.9"));
        assert!(v("0.4.0-alpha") < v("0.4.0-beta"));
        assert!(v("0.4.0-rc.1") > v("0.4.0-beta.2"));
        assert!(v("0.4.0+abc") == v("0.4.0"));
        assert!(v("0.4.0-beta").is_prerelease());
    }

    #[test]
    fn decide_basic() {
        assert_eq!(
            decide(SAMPLE, Platform::Android, "0.3.2", None),
            Verdict::Available {
                version: v("0.4.0"),
                notes: "平板版 第二行".into(),
                below_min: false
            }
        );
        assert_eq!(
            decide(SAMPLE, Platform::Macos, "0.3.2", None),
            Verdict::UpToDate { latest: v("0.3.2") }
        );
        // 当前版本比清单还新（开发版）：不提醒
        assert_eq!(
            decide(SAMPLE, Platform::Windows, "0.3.2", None),
            Verdict::UpToDate { latest: v("0.3.1") }
        );
        // 当前是同号的预发布版：提醒正式版
        assert!(decide(SAMPLE, Platform::Macos, "0.3.2-beta", None).should_notify());
        // 忽略了这个版本
        assert_eq!(
            decide(SAMPLE, Platform::Android, "0.3.2", Some("v0.4.0")),
            Verdict::Ignored {
                version: v("0.4.0")
            }
        );
        // 忽略的是更早的版本：仍然提醒
        assert!(decide(SAMPLE, Platform::Android, "0.3.2", Some("0.3.9")).should_notify());
        // 忽略值是乱写的：当没忽略
        assert!(decide(SAMPLE, Platform::Android, "0.3.2", Some("乱码")).should_notify());
    }

    #[test]
    fn below_min_supported() {
        let r = decide(SAMPLE, Platform::Android, "0.2.0", Some("0.4.0"));
        assert_eq!(
            r,
            Verdict::Available {
                version: v("0.4.0"),
                notes: "平板版 第二行".into(),
                below_min: true
            },
            "低于最低支持版本时，忽略也要提醒"
        );
        assert!(explain("", true).contains("太旧"));
        assert!(!explain("", false).contains("太旧"));
        // min_supported 写坏了：当没有
        let m = SAMPLE.replace("\"0.3.0\"", "\"坏的\"");
        assert!(matches!(
            decide(&m, Platform::Android, "0.2.0", None),
            Verdict::Available {
                below_min: false,
                ..
            }
        ));
        // 省略 min_supported
        let m = r#"{"schema":1,"latest":{"android":{"version":"0.4.0"}}}"#;
        assert_eq!(
            decide(m, Platform::Android, "0.1.0", None),
            Verdict::Available {
                version: v("0.4.0"),
                notes: String::new(),
                below_min: false
            }
        );
    }

    #[test]
    fn missing_or_bad_fields_give_no_info() {
        let cases = [
            "",
            "   ",
            "null",
            "[]",
            "\"string\"",
            "{",
            "{}",
            r#"{"schema":1}"#,
            r#"{"schema":"1","latest":{"android":{"version":"0.4.0"}}}"#,
            r#"{"schema":0,"latest":{"android":{"version":"0.4.0"}}}"#,
            r#"{"schema":-1,"latest":{"android":{"version":"0.4.0"}}}"#,
            r#"{"schema":1,"latest":[]}"#,
            "<html><body>登录</body></html>",
            "\u{0}\u{1}\u{2}乱码\u{fffd}",
        ];
        for c in cases {
            assert!(
                matches!(
                    decide(c, Platform::Android, "0.3.2", None),
                    Verdict::NoInfo { .. }
                ),
                "{c:?}"
            );
        }
        // 平台缺了、版本缺了、版本写坏了、类型不对
        for c in [
            r#"{"schema":1,"latest":{"windows":{"version":"9.0"}}}"#,
            r#"{"schema":1,"latest":{"android":{"notes":"x"}}}"#,
            r#"{"schema":1,"latest":{"android":{"version":"新版"}}}"#,
            r#"{"schema":1,"latest":{"android":{"version":4}}}"#,
            r#"{"schema":1,"latest":{"android":"0.4.0"}}"#,
        ] {
            assert!(
                matches!(
                    decide(c, Platform::Android, "0.3.2", None),
                    Verdict::NoInfo { .. }
                ),
                "{c}"
            );
        }
        // 当前版本号解析不了
        assert!(matches!(
            decide(SAMPLE, Platform::Android, "dev", None),
            Verdict::NoInfo { .. }
        ));
    }

    #[test]
    fn higher_schema_and_unknown_fields() {
        // schema 更高、多了不认识的字段，需要的字段还在：照常用
        let m = r#"{"schema":7,"future":{"x":1},"latest":{"android":{"version":"0.5.0","notes":"n","url":"https://evil.example/x.apk","sha256":"00"},"ios":{"version":"1.0"}},"min_supported":"0.3.0"}"#;
        assert!(decide(m, Platform::Android, "0.3.2", None).should_notify());
        // 缺了 schema：当 1
        let m = r#"{"latest":{"android":{"version":"0.5.0"}}}"#;
        assert!(decide(m, Platform::Android, "0.3.2", None).should_notify());
        // schema 更高但需要的字段没了：没有信息
        let m = r#"{"schema":2,"releases":[{"platform":"android","version":"0.5.0"}]}"#;
        assert!(matches!(
            decide(m, Platform::Android, "0.3.2", None),
            Verdict::NoInfo { .. }
        ));
        // 前面带 BOM
        let m = "\u{feff}{\"latest\":{\"android\":{\"version\":\"0.5.0\"}}}";
        assert!(decide(m, Platform::Android, "0.3.2", None).should_notify());
    }

    #[test]
    fn oversized_manifest_is_rejected() {
        let pad = " ".repeat(MAX_MANIFEST_BYTES);
        let m = format!("{SAMPLE}{pad}");
        assert!(matches!(
            decide(&m, Platform::Android, "0.3.2", None),
            Verdict::NoInfo { .. }
        ));
        // 深层嵌套不会栈溢出（serde_json 有深度限制）
        let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
        assert!(matches!(
            decide(
                &deep[..MAX_MANIFEST_BYTES.min(deep.len())],
                Platform::Android,
                "0.3.2",
                None
            ),
            Verdict::NoInfo { .. }
        ));
    }

    #[test]
    fn notes_are_cleaned_and_limited() {
        assert_eq!(clean_notes("  a\r\n\tb  \u{7}c\u{202e}d "), "a b cd");
        assert_eq!(clean_notes("\u{200b}零宽\u{2066}隔离"), "零宽隔离");
        let long = "字".repeat(1000);
        let c = clean_notes(&long);
        assert_eq!(c.chars().count(), NOTES_MAX_CHARS + 1);
        assert!(c.ends_with('…'));
        let exact = "字".repeat(NOTES_MAX_CHARS);
        assert_eq!(clean_notes(&exact), exact);
        // 清单里超长的说明被截断
        let m = format!(
            r#"{{"latest":{{"android":{{"version":"1.0","notes":"{}"}}}}}}"#,
            "x".repeat(5000)
        );
        match decide(&m, Platform::Android, "0.3.2", None) {
            Verdict::Available { notes, .. } => {
                assert!(notes.chars().count() <= NOTES_MAX_CHARS + 1)
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn headline_text() {
        assert_eq!(
            headline(&v("0.4.0"), "0.3.2"),
            "有新版本 0.4.0（当前 0.3.2）"
        );
    }

    #[test]
    fn json_for_android() {
        let s: Value = serde_json::from_str(&sources_json()).unwrap();
        assert_eq!(s["sources"].as_array().unwrap().len(), MANIFEST_URLS.len());
        assert_eq!(s["download_page"], DOWNLOAD_PAGE);
        assert_eq!(s["timeout_secs"], 8);
        assert_eq!(s["max_bytes"], 65536);

        let req = serde_json::json!({"manifest": SAMPLE, "current": "0.3.2", "ignored": null});
        let o: Value = serde_json::from_str(&decide_json(&req.to_string())).unwrap();
        assert_eq!(o["result"], "available");
        assert_eq!(o["version"], "0.4.0");
        assert_eq!(o["below_min"], false);
        assert_eq!(o["title"], "有新版本 0.4.0（当前 0.3.2）");
        assert_eq!(o["download_page"], DOWNLOAD_PAGE);

        for bad in [
            "",
            "{}",
            "null",
            "{\"manifest\":1}",
            "{\"manifest\":\"{}\"}",
        ] {
            let o: Value = serde_json::from_str(&decide_json(bad)).unwrap();
            assert_eq!(o["result"], "no_info", "{bad}");
        }
    }

    /// 仓库里的 `docs/latest.json`（会被 GitHub Pages 发布出去）必须能解析，且三个平台都在。
    #[test]
    fn repository_manifest_is_valid() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/latest.json");
        let text = std::fs::read_to_string(path).expect("读不到 docs/latest.json");
        let m = Manifest::parse(&text).expect("docs/latest.json 格式不对");
        assert_eq!(m.schema, SCHEMA);
        for p in [Platform::Windows, Platform::Macos, Platform::Android] {
            let r = m
                .release(p)
                .unwrap_or_else(|| panic!("docs/latest.json 里没有 {}", p.key()));
            assert!(!r.version.is_prerelease(), "{} 写的是预发布版", p.key());
            assert!(!r.notes.is_empty(), "{} 没有说明", p.key());
        }
        // 清单里的版本不应比源码里的版本号还新（发版时先改代码再改清单）
        let ws = Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
        for (p, r) in &m.latest {
            assert!(
                r.version <= ws,
                "{} 的版本 {} 比源码版本 {ws} 还新",
                p.key(),
                r.version
            );
        }
        if let Some(min) = &m.min_supported {
            for (p, r) in &m.latest {
                assert!(*min <= r.version, "{} 的最新版本低于最低支持版本", p.key());
            }
        }
    }
}
