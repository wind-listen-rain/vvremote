//! 新版本提醒（电脑版）：去取版本清单、记住检查结果、按时自动检查。
//!
//! 判断规则（清单格式、版本号比较、要不要提醒）在共用的 [`vv_client::update`] 里，这里只负责联网和存状态：
//!
//! - 按顺序试 [`vv_client::update::MANIFEST_URLS`] 里的地址，第一个成功的为准；全失败就安静地算了
//!   （自动检查时只写一行日志）。每个地址最多等 8 秒，响应最多 64 KB，只跟随到 https 的重定向，
//!   不带 cookie，User-Agent 是 `vvremote/<版本>`，除此之外不发送任何信息。
//! - 只提醒、不下载：“去下载”只用系统浏览器打开写死的 [`vv_client::update::DOWNLOAD_PAGE`]。
//! - 检查结果存在数据目录下单独的 `update-state.json`（不放进设置文件）。
//! - 只有图形界面会自动检查（启动约 30 秒后一次，之后每 24 小时一次）；无界面模式、自检、截图模式都不会。
//! - 测试用：环境变量 `VV_UPDATE_SOURCES`（逗号分隔的地址）替换内置的地址；只有主机是 127.0.0.1 / localhost
//!   时才允许 http。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use vv_client::update::{self, Platform, Verdict, Version};

use super::app::Inner;
use super::settings::{now_unix, write_private};
use super::state::{UpdateBanner, UpdateCheck};

/// 状态文件名（在数据目录里）。
pub const STATE_FILE: &str = "update-state.json";

/// 环境变量（测试用）：逗号分隔的清单地址，替换内置列表。
pub const ENV_SOURCES: &str = "VV_UPDATE_SOURCES";

/// 图形界面启动后多久做第一次自动检查。
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(30);

/// 上次自动检查失败时，过多久再试（成功时是 24 小时）。
const RETRY_AFTER_FAILURE_SECS: u64 = 6 * 3600;

/// 自动检查的循环多久醒一次（看看设置有没有被关掉、是不是到时间了）。
const TICK: Duration = Duration::from_secs(10 * 60);

/// 本程序的版本。
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

// ---------------------------------------------------------------- 状态文件

/// `update-state.json` 的内容。字段都有默认值，文件坏了就当没有。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateState {
    /// 上次检查的时间（Unix 秒，成功失败都算）。
    pub last_check: u64,
    /// 上次检查是否成功取到了清单。
    pub last_check_ok: bool,
    /// 上次看到的本平台最新版本（没有时为空）。
    pub latest: String,
    /// 那个版本的说明（已清理过的纯文本）。
    pub notes: String,
    /// 上次看到的最低支持版本（没有时为空）。
    pub min_supported: String,
    /// 用户选了“这个版本不再提醒”的版本（没有时为空）。
    pub ignored: String,
}

impl UpdateState {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(STATE_FILE)
    }

    pub fn load(data_dir: &Path) -> Self {
        std::fs::read_to_string(Self::path(data_dir))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, data_dir: &Path) {
        let _ = std::fs::create_dir_all(data_dir);
        match serde_json::to_vec_pretty(self) {
            Ok(d) => {
                if let Err(e) = write_private(&Self::path(data_dir), &d) {
                    tracing::warn!("[更新] 保存检查结果失败：{e}");
                }
            }
            Err(e) => tracing::warn!("[更新] 保存检查结果失败：{e}"),
        }
    }

    /// 按记住的结果，现在要不要显示“有新版本”（启动时用，不联网）。程序已经升级过时自然不显示。
    pub fn banner(&self, current: &str) -> Option<UpdateBanner> {
        let latest = Version::parse(&self.latest)?;
        let cur = Version::parse(current)?;
        if latest <= cur {
            return None;
        }
        let below_min = Version::parse(&self.min_supported).is_some_and(|m| cur < m);
        if !below_min && Version::parse(&self.ignored).is_some_and(|i| i == latest) {
            return None;
        }
        Some(UpdateBanner::new(&latest, &self.notes, below_min, current))
    }

    /// 自动检查是不是到时间了。
    pub fn due(&self, now: u64) -> bool {
        let wait = if self.last_check_ok {
            update::CHECK_INTERVAL_SECS
        } else {
            RETRY_AFTER_FAILURE_SECS
        };
        // 时间往回调过（last_check 在将来）时也当到时间了。
        self.last_check == 0 || now < self.last_check || now - self.last_check >= wait
    }
}

impl UpdateBanner {
    pub fn new(version: &Version, notes: &str, below_min: bool, current: &str) -> Self {
        Self {
            version: version.to_string(),
            title: update::headline(version, current),
            message: update::explain(notes, below_min),
            below_min,
        }
    }
}

// ---------------------------------------------------------------- 地址

/// 清单地址：默认是内置的三个；设了 `VV_UPDATE_SOURCES` 时用它（不合规的地址丢掉）。
/// 第二个返回值表示是不是用了环境变量。
pub fn sources() -> (Vec<String>, bool) {
    match std::env::var(ENV_SOURCES) {
        Ok(v) if !v.trim().is_empty() => {
            let list = parse_sources(&v);
            if list.is_empty() {
                tracing::warn!("[更新] {ENV_SOURCES} 里没有可用的地址，改用内置地址");
                (builtin_sources(), false)
            } else {
                (list, true)
            }
        }
        _ => (builtin_sources(), false),
    }
}

fn builtin_sources() -> Vec<String> {
    update::MANIFEST_URLS
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// 解析 `VV_UPDATE_SOURCES`：逗号分隔，只留 https 的、以及主机是 127.0.0.1 / localhost 的 http 地址。
pub fn parse_sources(v: &str) -> Vec<String> {
    v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|s| match reqwest::Url::parse(s) {
            Ok(u) if allowed_url(&u, true) => true,
            _ => {
                tracing::warn!("[更新] 忽略不合规的清单地址：{s}");
                false
            }
        })
        .map(str::to_string)
        .collect()
}

/// 允许访问的地址：https；或者（只在测试覆盖时）主机是本机回环的 http。
fn allowed_url(u: &reqwest::Url, allow_loopback_http: bool) -> bool {
    match u.scheme() {
        "https" => u.host_str().is_some(),
        "http" => allow_loopback_http && is_loopback_host(u),
        _ => false,
    }
}

fn is_loopback_host(u: &reqwest::Url) -> bool {
    let Some(h) = u.host_str() else {
        return false;
    };
    let h = h.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

// ---------------------------------------------------------------- 联网

/// 一次检查的结果。
#[derive(Debug, Clone)]
pub struct Fetched {
    /// 用的是哪个地址。
    pub source: String,
    pub verdict: Verdict,
    pub manifest: update::Manifest,
}

/// 按顺序去取清单，第一个能用的为准。全失败时返回每个地址的失败原因。
pub async fn fetch(
    sources: &[String],
    allow_loopback_http: bool,
) -> Result<(String, update::Manifest), Vec<(String, String)>> {
    let client = match client(allow_loopback_http) {
        Ok(c) => c,
        Err(e) => return Err(vec![("（所有地址）".into(), e)]),
    };
    let mut errors = Vec::new();
    for s in sources {
        match fetch_one(&client, s, allow_loopback_http).await {
            Ok(m) => return Ok((s.clone(), m)),
            Err(e) => errors.push((s.clone(), e)),
        }
    }
    Err(errors)
}

fn client(allow_loopback_http: bool) -> Result<reqwest::Client, String> {
    // iroh 让 reqwest 以 rustls-no-provider 方式编译，构建客户端前必须装好默认加密后端（重复安装返回 Err，忽略）。
    let _ = rustls::crypto::ring::default_provider().install_default();
    let policy = reqwest::redirect::Policy::custom(move |a| {
        if a.previous().len() >= 5 {
            a.error("重定向次数太多")
        } else if allowed_url(a.url(), allow_loopback_http) {
            a.follow()
        } else {
            a.error("被重定向到了不是 https 的地址")
        }
    });
    reqwest::Client::builder()
        .user_agent(format!("vvremote/{}", current_version()))
        .redirect(policy)
        .timeout(Duration::from_secs(update::FETCH_TIMEOUT_SECS))
        .connect_timeout(Duration::from_secs(update::FETCH_TIMEOUT_SECS))
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败：{e}"))
}

async fn fetch_one(
    client: &reqwest::Client,
    url: &str,
    allow_loopback_http: bool,
) -> Result<update::Manifest, String> {
    let u = reqwest::Url::parse(url).map_err(|e| format!("地址不对：{e}"))?;
    if !allowed_url(&u, allow_loopback_http) {
        return Err("只允许 https 地址".into());
    }
    let limit = update::MAX_MANIFEST_BYTES;
    // 整个请求（含读完响应）最多 8 秒。
    let body = tokio::time::timeout(Duration::from_secs(update::FETCH_TIMEOUT_SECS), async {
        let mut r = client.get(u).send().await.map_err(|e| describe_error(&e))?;
        if !r.status().is_success() {
            return Err(format!("服务器回复 {}", r.status()));
        }
        if r.content_length().is_some_and(|n| n > limit as u64) {
            return Err(format!("文件太大（超过 {} KB）", limit / 1024));
        }
        let mut body = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(|e| describe_error(&e))? {
            if body.len() + chunk.len() > limit {
                return Err(format!("文件太大（超过 {} KB）", limit / 1024));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    })
    .await
    .map_err(|_| format!("{} 秒内没有取到", update::FETCH_TIMEOUT_SECS))??;
    let text = String::from_utf8(body).map_err(|_| "内容不是文字（不是 UTF-8）".to_string())?;
    update::Manifest::parse(&text).ok_or_else(|| "内容不是 vv远程 的版本清单".to_string())
}

fn describe_error(e: &reqwest::Error) -> String {
    // reqwest 的错误链里有具体原因（DNS、证书、连接被拒等），一并写出来。
    let mut s = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(c) = src {
        s.push('：');
        s.push_str(&c.to_string());
        src = c.source();
    }
    if e.is_timeout() {
        s = format!("超时（{s}）");
    }
    s
}

/// 本平台：只有 Windows 和 macOS 有发布包；别的系统（开发时的 Linux）按 Windows 查，只为了能测试。
pub fn platform() -> Platform {
    Platform::current()
        .filter(|p| *p != Platform::Android)
        .unwrap_or(Platform::Windows)
}

/// 检查一次（不读写状态文件）：`ignored` 为 `None` 时不考虑“不再提醒”。
pub async fn check(ignored: Option<&str>) -> Result<Fetched, Vec<(String, String)>> {
    let (list, overridden) = sources();
    let (source, manifest) = fetch(&list, overridden).await?;
    let verdict = update::decide_parsed(&manifest, platform(), current_version(), ignored);
    Ok(Fetched {
        source,
        verdict,
        manifest,
    })
}

// ---------------------------------------------------------------- 与核心的接线

/// 图形界面启动时：按记住的结果先显示提醒（不联网），并在后台开始自动检查。
pub(crate) fn start_auto(inner: &Arc<Inner>) {
    let st = UpdateState::load(&inner.cfg.data_dir);
    let banner = st.banner(current_version());
    if banner.is_some() {
        inner.update(|s| s.update.banner = banner);
    }
    let me = inner.clone();
    let h = inner.rt.spawn(async move {
        tokio::time::sleep(FIRST_CHECK_DELAY).await;
        loop {
            let on = me.settings().auto_check_update;
            if on && UpdateState::load(&me.cfg.data_dir).due(now_unix()) {
                run_check(&me, false).await;
            }
            tokio::time::sleep(TICK).await;
        }
    });
    inner.track(h);
}

/// 检查一次并记下结果。`manual` 为真时是用户点了“现在检查”：结果显示在设置里；
/// 就算这个版本被选过“不再提醒”也照实说“有新版本”，并取消对它的“不再提醒”（主界面的提示条重新出现）。
pub(crate) async fn run_check(inner: &Arc<Inner>, manual: bool) {
    if manual {
        inner.update(|s| s.update.check = Some(UpdateCheck::Checking));
    }
    let dir = inner.cfg.data_dir.clone();
    let mut st = UpdateState::load(&dir);
    let ignored = (!st.ignored.is_empty()).then(|| st.ignored.clone());
    let r = check(ignored.as_deref()).await;
    st.last_check = now_unix();
    match r {
        Ok(f) => {
            st.last_check_ok = true;
            let rel = f.manifest.release(platform());
            st.latest = rel.map(|r| r.version.to_string()).unwrap_or_default();
            st.notes = rel.map(|r| r.notes.clone()).unwrap_or_default();
            st.min_supported = f
                .manifest
                .min_supported
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default();
            if manual && matches!(f.verdict, Verdict::Ignored { .. }) {
                // 用户主动检查又看到了这个版本：取消“不再提醒”，主界面的提示重新出现。
                tracing::info!("[更新] 用户主动检查到被设为不再提醒的版本，取消不再提醒");
                st.ignored.clear();
            }
            st.save(&dir);
            tracing::info!(
                "[更新] 检查完成（{}）：当前 {}，{}",
                f.source,
                current_version(),
                describe_verdict(&f.verdict)
            );
            let banner = st.banner(current_version());
            let line = match &f.verdict {
                Verdict::Available { version, .. } | Verdict::Ignored { version } => {
                    UpdateCheck::Available(version.to_string())
                }
                Verdict::UpToDate { .. } => UpdateCheck::UpToDate(current_version().to_string()),
                Verdict::NoInfo { .. } => UpdateCheck::NoInfo,
            };
            inner.update(|s| {
                // 用户这次运行里关掉过同一个版本的提示时不再弹出。
                let closed = s.update.closed_version.clone();
                s.update.banner = banner.filter(|b| closed.as_deref() != Some(b.version.as_str()));
                if manual {
                    s.update.check = Some(line);
                }
            });
        }
        Err(errs) => {
            st.last_check_ok = false;
            st.save(&dir);
            let detail: Vec<String> = errs.iter().map(|(u, e)| format!("{u}：{e}")).collect();
            tracing::info!("[更新] 没能检查新版本（{}）", detail.join("；"));
            if manual {
                inner.update(|s| s.update.check = Some(UpdateCheck::Failed));
            }
        }
    }
}

/// 日志里的一句话。
pub fn describe_verdict(v: &Verdict) -> String {
    match v {
        Verdict::UpToDate { latest } => format!("已是最新（清单里是 {latest}）"),
        Verdict::Available {
            version, below_min, ..
        } => format!(
            "有新版本 {version}{}",
            if *below_min {
                "，当前版本低于最低支持版本"
            } else {
                ""
            }
        ),
        Verdict::Ignored { version } => format!("有新版本 {version}（用户选了不再提醒）"),
        Verdict::NoInfo { reason } => format!("没有信息（{reason}）"),
    }
}

/// “这个版本不再提醒”。
pub(crate) fn ignore_version(inner: &Arc<Inner>, version: &str) {
    let dir = &inner.cfg.data_dir;
    let mut st = UpdateState::load(dir);
    st.ignored = version.to_string();
    st.save(dir);
    tracing::info!("[更新] 用户选了版本 {version} 不再提醒");
    inner.update(|s| s.update.banner = None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_override_rules() {
        let l = parse_sources(
            " http://127.0.0.1:8000/a.json, https://example.com/x.json ,http://localhost:1/y,\
             http://example.com/z, ftp://127.0.0.1/q, http://[::1]:9/w, 乱写, http://127.0.0.2/v",
        );
        assert_eq!(
            l,
            vec![
                "http://127.0.0.1:8000/a.json",
                "https://example.com/x.json",
                "http://localhost:1/y",
                "http://[::1]:9/w",
                "http://127.0.0.2/v",
            ]
        );
        let u = reqwest::Url::parse("http://127.0.0.1/").unwrap();
        assert!(!allowed_url(&u, false), "内置地址时不允许 http");
        for s in update::MANIFEST_URLS {
            assert!(allowed_url(&reqwest::Url::parse(s).unwrap(), false));
        }
        assert!(allowed_url(
            &reqwest::Url::parse(update::DOWNLOAD_PAGE).unwrap(),
            false
        ));
    }

    #[test]
    fn state_banner_and_due() {
        let mut st = UpdateState {
            latest: "0.9.0".into(),
            notes: "说明".into(),
            ..Default::default()
        };
        let b = st.banner("0.3.2").unwrap();
        assert_eq!(b.version, "0.9.0");
        assert_eq!(b.title, "有新版本 0.9.0（当前 0.3.2）");
        assert!(!b.below_min);
        assert!(st.banner("0.9.0").is_none(), "升级之后不再提醒");
        assert!(st.banner("1.0.0").is_none());
        st.ignored = "0.9.0".into();
        assert!(st.banner("0.3.2").is_none());
        st.min_supported = "0.5.0".into();
        assert!(st.banner("0.3.2").unwrap().below_min, "太旧时忽略也提醒");
        st.latest = "坏的".into();
        assert!(st.banner("0.3.2").is_none());

        let mut st = UpdateState::default();
        assert!(st.due(1000));
        st.last_check = 1000;
        st.last_check_ok = true;
        assert!(!st.due(1000 + 3600));
        assert!(st.due(1000 + update::CHECK_INTERVAL_SECS));
        st.last_check_ok = false;
        assert!(st.due(1000 + RETRY_AFTER_FAILURE_SECS));
        assert!(st.due(10), "时钟往回调过");
    }

    #[test]
    fn state_file_round_trip_and_garbage() {
        let dir = std::env::temp_dir().join(format!("vv-update-{:x}", rand::random::<u64>()));
        assert_eq!(UpdateState::load(&dir), UpdateState::default());
        let st = UpdateState {
            last_check: 5,
            last_check_ok: true,
            latest: "1.0.0".into(),
            ignored: "0.9.0".into(),
            ..Default::default()
        };
        st.save(&dir);
        assert_eq!(UpdateState::load(&dir), st);
        std::fs::write(UpdateState::path(&dir), b"\x00garbage").unwrap();
        assert_eq!(UpdateState::load(&dir), UpdateState::default());
        // 旧版本写的（少字段）、新版本写的（多字段）都能读
        std::fs::write(UpdateState::path(&dir), br#"{"latest":"1.2.0","future":1}"#).unwrap();
        assert_eq!(UpdateState::load(&dir).latest, "1.2.0");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
