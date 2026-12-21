//! 一键导出日志：把排查问题需要的日志打成一个 zip，用户把这一个文件发给开发者即可。
//!
//! 放在 `<数据目录>/exports/vv远程-日志-<本地时间>.zip`，只保留最近 [`KEEP_EXPORTS`] 个。
//!
//! **只收白名单里的文件**（不是“排除敏感文件”）：
//! - `logs/` 下的日志（文件名以 `.log` 或 `.log.old` 结尾）；
//! - `sunshine/` 下只限 `sunshine.log`、`sunshine-*.log`、`sunshine-console.log`；
//! - `moonlight/` 下的 `Moonlight-*.log`，以及各 `moonlight-*.log` 里 “Redirecting log output to” 指向的
//!   `Moonlight-*.log`（在别处时也收）。
//!
//! 同目录里的密钥、证书、凭据、状态文件（`*.pem`、`*.json`、`sunshine.conf`、`webui-password.txt` 等）一概不碰。
//! 日志正文里万一有密钥类内容（旧版本曾把配对码写进日志），导出时再遮盖一遍，见 [`scrub`]。
//!
//! 单个文件超过 [`MAX_FILE_BYTES`] 时只取末尾；正在被写入的文件以共享方式读，读不了的跳过并在 `说明.txt` 里记一行。

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::settings::{BitrateMode, SETTINGS_FILE, Settings};

/// 导出文件所在的子目录。
pub const EXPORT_DIR: &str = "exports";
/// 导出文件名的前缀（后面接本地时间）。
pub const EXPORT_PREFIX: &str = "vv远程-日志-";
/// 只保留最近几个导出文件。
pub const KEEP_EXPORTS: usize = 5;
/// 单个日志文件最多收这么多（超过时取末尾）。
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// 所有日志加起来最多收这么多（超过时先舍弃最旧的文件）。
pub const MAX_TOTAL_BYTES: u64 = 96 * 1024 * 1024;
/// 压缩包里说明文件的名字。
pub const README_NAME: &str = "说明.txt";

/// 导出的限额（测试里会改小）。
#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
    pub keep: usize,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            max_file_bytes: MAX_FILE_BYTES,
            max_total_bytes: MAX_TOTAL_BYTES,
            keep: KEEP_EXPORTS,
        }
    }
}

/// 一次导出的结果。
#[derive(Debug, Clone)]
pub struct ExportResult {
    /// 生成的 zip。
    pub zip_path: PathBuf,
    /// 收进去的日志文件数（不含说明文件）。
    pub files: usize,
    /// 没收进去的文件和原因（也写在说明文件里）。
    pub skipped: Vec<String>,
}

/// 导出日志（默认限额）。`settings` 为 `None` 时从数据目录里的设置文件读（读不了也照样导出）。
pub fn export(data_dir: &Path, settings: Option<&Settings>) -> Result<ExportResult, String> {
    export_with(data_dir, settings, &ExportOptions::default())
}

/// 导出日志（放在 `<数据目录>/exports`）。
pub fn export_with(
    data_dir: &Path,
    settings: Option<&Settings>,
    opts: &ExportOptions,
) -> Result<ExportResult, String> {
    export_to(data_dir, &data_dir.join(EXPORT_DIR), &[], settings, opts)
}

/// 导出日志，压缩包放在 `out_dir`；`extra` 是另外要收的日志（压缩包里的文件夹名, 路径），
/// 同样只收文件名像日志（`.log`、`.log.old`）的普通文件、同样遮盖。后台被控进程用它把系统服务的日志一起收进去，
/// 放到界面能读的固定位置（见 `core::winsvc::host_service_export_target`）。
pub fn export_to(
    data_dir: &Path,
    out_dir: &Path,
    extra: &[(String, PathBuf)],
    settings: Option<&Settings>,
    opts: &ExportOptions,
) -> Result<ExportResult, String> {
    let now = LocalTime::now();
    let out_dir = out_dir.to_path_buf();
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| format!("无法创建文件夹 {}：{e}", out_dir.display()))?;
    let zip_path = unique_path(&out_dir, &format!("{EXPORT_PREFIX}{}", now.stamp()));
    let part = zip_path.with_extension("zip.part");
    let owned_settings;
    let settings = match settings {
        Some(s) => Some(s),
        None => {
            owned_settings = read_settings_quietly(data_dir);
            owned_settings.as_ref()
        }
    };
    let secrets = Secrets::gather(data_dir, settings);
    let r = write_zip(&part, data_dir, extra, settings, &secrets, opts, &now);
    let (files, skipped) = match r {
        Ok(x) => x,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            return Err(format!("写压缩包失败：{e}"));
        }
    };
    if let Err(e) = std::fs::rename(&part, &zip_path) {
        let _ = std::fs::remove_file(&part);
        return Err(format!("保存压缩包失败：{e}"));
    }
    prune_exports(&out_dir, opts.keep);
    tracing::info!(
        "已导出日志：{}（{files} 个文件，{} 个未收）",
        zip_path.display(),
        skipped.len()
    );
    Ok(ExportResult {
        zip_path,
        files,
        skipped,
    })
}

// ---------------------------------------------------------------- 收集

/// Sunshine 与 Moonlight 的日志文件（种类, 路径），自检和导出共用：
/// Sunshine 每次运行一份（旧的先，当前的 `sunshine.log` 后）、它的控制台输出；
/// `logs/` 下 Moonlight 的输出（`moonlight*`）和它们改写到的日志；便携模式下 `moonlight/Moonlight-*.log`。
///
/// 只列出路径，不检查是否存在、也不去重（调用方处理）。
pub fn child_log_files(data_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let sdir = data_dir.join("sunshine");
    // 旧的运行先（sunshine-<毫秒>.log 按时间排序），当前的 sunshine.log 最后。
    for p in list_dir(&sdir, &|n| {
        n.starts_with("sunshine-") && n.ends_with(".log") && n != "sunshine-console.log"
    }) {
        out.push(("sunshine".to_string(), p));
    }
    out.push(("sunshine".into(), sdir.join("sunshine.log")));
    out.push(("sunshine-console".into(), sdir.join("sunshine-console.log")));
    let ldir = data_dir.join("logs");
    for p in list_dir(&ldir, &|n| n.starts_with("moonlight")) {
        if let Some(r) = redirect_target(&p) {
            out.push(("moonlight".into(), r));
        }
        out.push(("moonlight".into(), p));
    }
    for p in list_dir(&data_dir.join("moonlight"), &|n| {
        n.starts_with("Moonlight-") && n.ends_with(".log")
    }) {
        out.push(("moonlight".into(), p));
    }
    out
}

/// 一个文件夹里名字满足条件的文件，按名字排序。
fn list_dir(dir: &Path, pred: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.file_name().is_some_and(|n| pred(&n.to_string_lossy())))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Moonlight 输出文件开头 “Redirecting log output to …” 指向的文件（只读前 64 KB）。
fn redirect_target(p: &Path) -> Option<PathBuf> {
    let mut buf = Vec::new();
    open_shared(p)
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut buf)
        .ok()?;
    super::moonlight::redirected_log_path(&String::from_utf8_lossy(&buf))
}

/// 压缩包里的一项。
struct Entry {
    /// 压缩包里的名字，例如 `sunshine/sunshine.log`。
    name: String,
    path: PathBuf,
}

/// 白名单：要导出的日志（已去重，只含实际存在的普通文件）。
fn export_entries(data_dir: &Path, extra: &[(String, PathBuf)]) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |dir: &str, p: PathBuf| {
        let Some(name) = p.file_name().map(|n| n.to_string_lossy().to_string()) else {
            return;
        };
        // 不跟随符号链接；只收普通文件。
        if !std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) {
            return;
        }
        if !seen.insert(p.canonicalize().unwrap_or_else(|_| p.clone())) {
            return;
        }
        out.push(Entry {
            name: format!("{dir}/{name}"),
            path: p,
        });
    };
    // 1. logs/ 下全部日志（本程序的、Moonlight 的输出、自检时的 vv-server）。
    for p in list_dir(&data_dir.join("logs"), &|n| is_log_name(n)) {
        add("logs", p);
    }
    // 2. Sunshine 与 Moonlight（与自检共用的清单），再按白名单过滤一遍。
    let mdir = data_dir.join("moonlight");
    for (kind, p) in child_log_files(data_dir) {
        let Some(name) = p.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        match kind.as_str() {
            "sunshine" | "sunshine-console" => {
                let ok = name == "sunshine.log"
                    || name == "sunshine-console.log"
                    || (name.starts_with("sunshine-") && name.ends_with(".log"));
                if ok && p.parent() == Some(data_dir.join("sunshine").as_path()) {
                    add("sunshine", p);
                }
            }
            "moonlight" => {
                if !(name.starts_with("Moonlight-") && name.ends_with(".log")) {
                    // logs/moonlight-*.log 已在第 1 步收过；其它名字的一律不收。
                    continue;
                }
                if p.parent() == Some(mdir.as_path()) {
                    add("moonlight", p);
                } else {
                    add("moonlight-other", p);
                }
            }
            _ => {}
        }
    }
    // 3. 调用方另给的（例如系统服务的日志）：文件名同样要像日志；压缩包里的文件夹名只用字母、数字和连字符。
    for (dir, p) in extra {
        let ok_dir = !dir.is_empty()
            && dir
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        let ok_name = p
            .file_name()
            .is_some_and(|n| is_log_name(&n.to_string_lossy()));
        if ok_dir && ok_name {
            add(dir, p.clone());
        }
    }
    out
}

/// `logs/` 下算作日志的文件名。
fn is_log_name(n: &str) -> bool {
    n.ends_with(".log") || n.ends_with(".log.old")
}

// ---------------------------------------------------------------- 读取

/// 以共享方式打开（Windows 上允许别的进程同时读写、删除；本进程的日志和 Sunshine 的日志都正被写着）。
fn open_shared(p: &Path) -> std::io::Result<File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
        o.share_mode(0x1 | 0x2 | 0x4);
    }
    o.open(p)
}

/// 读一个日志：超过 `max` 时只取末尾 `max` 字节（从下一个整行开始）。返回（内容, 原大小, 是否截断）。
fn read_tail(p: &Path, max: u64) -> std::io::Result<(Vec<u8>, u64, bool)> {
    let mut f = open_shared(p)?;
    let len = f.metadata()?.len();
    let truncated = len > max;
    if truncated {
        f.seek(SeekFrom::Start(len - max))?;
    }
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf)?;
    if truncated && let Some(i) = buf.iter().position(|&b| b == b'\n') {
        buf.drain(..=i);
    }
    Ok((buf, len, truncated))
}

// ---------------------------------------------------------------- 遮盖

/// 导出时要从日志正文里遮盖掉的内容。
#[derive(Debug, Default)]
struct Secrets {
    /// 原样出现就整段遮盖的（访问密钥、Sunshine 网页管理密码）。
    exact: Vec<String>,
}

impl Secrets {
    fn gather(data_dir: &Path, settings: Option<&Settings>) -> Self {
        let mut exact = Vec::new();
        if let Some(s) = settings {
            exact.push(s.access_key.trim().to_string());
        }
        // 内置服务器的访问密钥（只为了遮盖而读）。
        if let Ok(k) = std::fs::read_to_string(
            super::builtin_server::server_dir(data_dir)
                .join(super::builtin_server::ACCESS_KEY_FILE),
        ) {
            exact.push(k.trim().to_string());
        }
        // 只为了遮盖而读，不会把这个文件放进压缩包。
        if let Ok(t) = std::fs::read_to_string(data_dir.join("sunshine").join("webui-password.txt"))
        {
            for l in t.lines() {
                if let Some(p) = l.trim().strip_prefix("密码：") {
                    exact.push(p.trim().to_string());
                }
            }
        }
        // 太短的不当密钥处理（会误伤普通文字）。
        exact.retain(|s| s.chars().count() >= 6);
        exact.sort();
        exact.dedup();
        Self { exact }
    }
}

/// 遮盖日志里的密钥类内容：
/// - 访问密钥、Sunshine 网页管理密码（原样出现时）；
/// - “配对码：123 456”“配对码变为：123456” 后面的数字（旧版本曾把配对码写进日志）；
/// - Moonlight 配对命令里的 `--pin 1234`，Sunshine 设置管理密码命令里的 `--creds 用户名 密码`；
/// - 连接码（里面有访问密钥），见 [`vv_proto::joincode::redact`]。
pub fn scrub(text: &str, exact: &[String]) -> String {
    let mut s = vv_proto::joincode::redact(text);
    for e in exact {
        if !e.is_empty() && s.contains(e.as_str()) {
            s = s.replace(e.as_str(), "******");
        }
    }
    for marker in ["配对码：", "配对码:", "配对码变为：", "配对码为："] {
        s = mask_after(&s, marker, |rest| {
            // 数字和中间的空格，最多 8 个字符。
            rest.char_indices()
                .take_while(|(i, c)| *i < 8 && (c.is_ascii_digit() || *c == ' '))
                .last()
                .map_or(0, |(i, c)| i + c.len_utf8())
        });
    }
    s = mask_after(&s, "--pin ", |rest| {
        rest.find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len())
    });
    // `--creds 用户名 密码`：跳过用户名，遮盖密码。
    s = mask_after(&s, "--creds ", |rest| {
        let line = &rest[..rest.find(['\r', '\n']).unwrap_or(rest.len())];
        let Some(sp) = line.find(' ') else { return 0 };
        let after = &line[sp + 1..];
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        // 只遮盖密码那一段：返回的长度包含用户名，下面的替换函数会保留用户名。
        sp + 1 + end
    });
    s
}

/// 在每个 `marker` 之后，把 `span(剩余文本)` 个字节里的数字和字母换成 `*`（保留空格和用户名，见下）。
fn mask_after(text: &str, marker: &str, span: impl Fn(&str) -> usize) -> String {
    if !text.contains(marker) {
        return text.to_string();
    }
    let creds = marker == "--creds ";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(marker) {
        let (head, tail) = rest.split_at(i + marker.len());
        out.push_str(head);
        let n = span(tail).min(tail.len());
        let (secret, after) = tail.split_at(n);
        if creds {
            // 用户名原样保留，密码换成固定的 ***。
            match secret.split_once(' ') {
                Some((user, pw)) if !pw.is_empty() => {
                    out.push_str(user);
                    out.push_str(" ***");
                }
                _ => out.push_str(secret),
            }
        } else {
            out.extend(secret.chars().map(|c| if c == ' ' { ' ' } else { '*' }));
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------- 写压缩包

fn write_zip(
    part: &Path,
    data_dir: &Path,
    extra: &[(String, PathBuf)],
    settings: Option<&Settings>,
    secrets: &Secrets,
    opts: &ExportOptions,
    now: &LocalTime,
) -> Result<(usize, Vec<String>), String> {
    let f = File::create(part).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(f));
    let fopts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(now.zip_time())
        .large_file(false);
    let entries = export_entries(data_dir, extra);

    // 总量超限时舍弃最旧的文件：按修改时间从新到旧分配额度。
    let mut by_age: Vec<(usize, std::time::SystemTime, u64)> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let m = std::fs::metadata(&e.path).ok();
            (
                i,
                m.as_ref()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH),
                m.map_or(0, |m| m.len()).min(opts.max_file_bytes),
            )
        })
        .collect();
    by_age.sort_by_key(|x| std::cmp::Reverse(x.1));
    let mut budget = opts.max_total_bytes;
    let mut over_budget = HashSet::new();
    for (i, _, size) in by_age {
        if size > budget {
            over_budget.insert(i);
        } else {
            budget -= size;
        }
    }

    let mut listed: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut files = 0;
    for (i, e) in entries.iter().enumerate() {
        if over_budget.contains(&i) {
            skipped.push(format!("{}：所有日志加起来太大，这个较旧的没有收", e.name));
            continue;
        }
        let (bytes, len, truncated) = match read_tail(&e.path, opts.max_file_bytes) {
            Ok(x) => x,
            Err(err) => {
                skipped.push(format!("{}：读不了（{err}）", e.name));
                continue;
            }
        };
        let text = scrub(&String::from_utf8_lossy(&bytes), &secrets.exact);
        let name = if truncated {
            format!(
                "{}（只含末尾 {} MB）",
                e.name,
                opts.max_file_bytes / (1024 * 1024)
            )
        } else {
            e.name.clone()
        };
        // 压缩包里的名字不带“（只含末尾…）”，免得改变扩展名；截断写在说明里。
        zip.start_file(e.name.as_str(), fopts)
            .map_err(|err| format!("{}：{err}", e.name))?;
        zip.write_all(text.as_bytes())
            .map_err(|err| format!("{}：{err}", e.name))?;
        files += 1;
        listed.push(format!("  {name}  原大小 {}", size_text(len)));
    }

    let readme = readme_text(data_dir, settings, now, &listed, &skipped);
    zip.start_file(README_NAME, fopts)
        .map_err(|e| e.to_string())?;
    // 带 BOM：Windows 记事本旧版本据此识别为 UTF-8。
    zip.write_all("\u{feff}".as_bytes())
        .and_then(|()| zip.write_all(readme.replace('\n', "\r\n").as_bytes()))
        .map_err(|e| e.to_string())?;
    let w = zip.finish().map_err(|e| e.to_string())?;
    let f = w.into_inner().map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    Ok((files, skipped))
}

fn size_text(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / 1024.0 / 1024.0)
    } else {
        format!("{} KB", n.div_ceil(1024))
    }
}

fn yes(b: bool) -> &'static str {
    if b { "是" } else { "否" }
}

/// `说明.txt` 的内容。
fn readme_text(
    data_dir: &Path,
    settings: Option<&Settings>,
    now: &LocalTime,
    listed: &[String],
    skipped: &[String],
) -> String {
    let mut t = String::new();
    t.push_str("这个压缩包里有你的设备码、网络地址和电脑名，只发给你信任的人。\n");
    t.push_str("（里面没有密码、密钥、证书和配对码。）\n\n");
    t.push_str("==== vv远程 日志 ====\n");
    t.push_str(&format!("导出时间：{}\n", now.display()));
    t.push_str(&format!("程序版本：{}\n", env!("CARGO_PKG_VERSION")));
    t.push_str(&format!(
        "操作系统：{}\n",
        crate::platform::os_description()
    ));
    let gpus = crate::platform::gpu_names();
    t.push_str(&format!(
        "显卡：{}\n",
        if gpus.is_empty() {
            "（没有读到）".to_string()
        } else {
            gpus.join("；")
        }
    ));
    t.push_str(&format!("数据目录：{}\n", data_dir.display()));
    t.push_str("\n==== 当前设置（只列与排查有关的项） ====\n");
    match settings {
        None => t.push_str("（读不到设置文件）\n"),
        Some(s) => {
            let st = &s.stream;
            let bitrate = match st.bitrate {
                BitrateMode::Auto { max_mbps } => format!("自动（最高 {max_mbps} Mbps）"),
                BitrateMode::Fixed { mbps } => format!("固定 {mbps} Mbps"),
            };
            let lines = [
                ("服务器地址", s.servers().join("、")),
                (
                    "把这台电脑当服务器",
                    if s.builtin_server.enabled {
                        format!(
                            "是（端口 {}，中转从 {} 起；对外地址{}）",
                            s.builtin_server.port,
                            s.builtin_server.relay_start,
                            if s.builtin_server.public_address.trim().is_empty() {
                                "未填写"
                            } else {
                                "已填写"
                            }
                        )
                    } else {
                        "否".into()
                    },
                ),
                (
                    "访问密钥",
                    if s.access_key.trim().is_empty() {
                        "未填写".into()
                    } else {
                        "已填写（内容不导出）".into()
                    },
                ),
                (
                    "本机名称",
                    if s.device_name.trim().is_empty() {
                        format!("（用计算机名）{}", crate::platform::computer_name())
                    } else {
                        s.device_name.clone()
                    },
                ),
                ("允许控制本机（启动时恢复）", yes(s.host_enabled).into()),
                ("开机自启", yes(s.autostart).into()),
                ("自动启动时最小化", yes(s.start_minimized).into()),
                ("分辨率", st.resolution.label().into()),
                ("帧率", format!("{} 帧/秒", st.fps)),
                ("码率", bitrate),
                ("显示方式", st.display_mode.label().into()),
                ("线路变差时自动降低画质", yes(s.auto_lower_quality).into()),
                (
                    "记住的编码器",
                    s.encoder_memory.as_ref().map_or("无".into(), |m| {
                        format!(
                            "{}（当时的显卡：{}；记于 Unix 时间 {}）",
                            m.encoder,
                            m.adapters.join("；"),
                            m.saved_at
                        )
                    }),
                ),
                (
                    "Sunshine 位置",
                    if s.sunshine_path.trim().is_empty() {
                        "默认".into()
                    } else {
                        s.sunshine_path.clone()
                    },
                ),
                (
                    "Moonlight 位置",
                    if s.moonlight_path.trim().is_empty() {
                        "默认".into()
                    } else {
                        s.moonlight_path.clone()
                    },
                ),
                ("记住的远程电脑", format!("{} 台", s.remembered.len())),
            ];
            for (k, v) in lines {
                t.push_str(&format!("{k}：{v}\n"));
            }
        }
    }
    t.push_str("\n==== 最近一次网络诊断 ====\n");
    match super::network::read_latest(data_dir) {
        Some(n) => {
            t.push_str(&n);
            t.push('\n');
        }
        None => t.push_str(
            "（还没有做过：打开“允许控制本机”、连接一次远程电脑或在设置里点“测试连接”后才有）\n",
        ),
    }
    t.push_str(&format!(
        "\n==== 收进来的日志（{} 个） ====\n",
        listed.len()
    ));
    if listed.is_empty() {
        t.push_str("  （没有找到日志）\n");
    }
    for l in listed {
        t.push_str(l);
        t.push('\n');
    }
    if !skipped.is_empty() {
        t.push_str(&format!(
            "\n==== 没有收进来的（{} 个） ====\n",
            skipped.len()
        ));
        for l in skipped {
            t.push_str(&format!("  {l}\n"));
        }
    }
    t.push_str("\n说明：日志里的配对码、访问密钥和密码已经遮盖；超过上限的日志只保留了末尾部分（上面标了“只含末尾”）。\n");
    t
}

/// 不改动任何文件地读设置（损坏时 `SettingsStore::load` 会把它改名，这里不能有这种副作用）。
fn read_settings_quietly(data_dir: &Path) -> Option<Settings> {
    let t = std::fs::read_to_string(data_dir.join(SETTINGS_FILE)).ok()?;
    serde_json::from_str(&t).ok()
}

/// `dir/stem.zip`；同一秒里导出了两次时加序号。
fn unique_path(dir: &Path, stem: &str) -> PathBuf {
    let p = dir.join(format!("{stem}.zip"));
    if !p.exists() {
        return p;
    }
    (2..)
        .map(|n| dir.join(format!("{stem}-{n}.zip")))
        .find(|p| !p.exists())
        .unwrap_or(p)
}

/// 只留最近 `keep` 个导出文件（按文件名里的时间排序），也清掉中途失败留下的临时文件。
fn prune_exports(dir: &Path, keep: usize) {
    let all = list_dir(dir, &|n| n.starts_with(EXPORT_PREFIX));
    let mut zips: Vec<PathBuf> = Vec::new();
    for p in all {
        let n = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if n.ends_with(".zip") {
            zips.push(p);
        } else if n.ends_with(".zip.part") {
            let _ = std::fs::remove_file(&p);
        }
    }
    zips.sort_by_key(|p| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH)
    });
    while zips.len() > keep.max(1) {
        let _ = std::fs::remove_file(zips.remove(0));
    }
}

// ---------------------------------------------------------------- 本地时间

/// 本地时间（只用于文件名和说明）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    /// 相对协调世界时的偏移（秒）。
    pub offset_secs: i64,
}

impl LocalTime {
    pub fn now() -> Self {
        let utc = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()) as i64;
        Self::from_unix(utc, crate::platform::local_utc_offset_secs())
    }

    /// 由 Unix 秒和时区偏移算出（公历换算用 Howard Hinnant 的 civil_from_days）。
    pub fn from_unix(utc_secs: i64, offset_secs: i64) -> Self {
        let t = utc_secs + offset_secs;
        let days = t.div_euclid(86_400);
        let rem = t.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        Self {
            year: y,
            month: m as u32,
            day: d as u32,
            hour: (rem / 3600) as u32,
            minute: (rem % 3600 / 60) as u32,
            second: (rem % 60) as u32,
            offset_secs,
        }
    }

    /// 文件名里的写法：`20261204-153012`。
    pub fn stamp(&self) -> String {
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// 说明里的写法：`2026-12-04 15:30:12（本机时间，UTC+8）`。
    pub fn display(&self) -> String {
        let o = self.offset_secs;
        let sign = if o < 0 { '-' } else { '+' };
        let (h, m) = (o.abs() / 3600, o.abs() % 3600 / 60);
        let tz = if m == 0 {
            format!("UTC{sign}{h}")
        } else {
            format!("UTC{sign}{h}:{m:02}")
        };
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}（本机时间，{tz}）",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    fn zip_time(&self) -> zip::DateTime {
        zip::DateTime::from_date_and_time(
            self.year.clamp(1980, 2107) as u16,
            self.month as u8,
            self.day as u8,
            self.hour as u8,
            self.minute as u8,
            self.second as u8,
        )
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_time_conversion() {
        // 2026-12-04 07:30:12 UTC = 北京时间 15:30:12。
        let t = LocalTime::from_unix(1_796_369_412, 8 * 3600);
        assert_eq!(t.stamp(), "20261204-153012");
        assert_eq!(t.display(), "2026-12-04 15:30:12（本机时间，UTC+8）");
        let t = LocalTime::from_unix(0, -5 * 3600 - 1800);
        assert_eq!(t.stamp(), "19691231-183000");
        assert!(t.display().ends_with("UTC-5:30）"));
    }

    /// 另给的日志（系统服务的）：只收文件名像日志的普通文件，压缩包里的文件夹名只能是简单的英文名。
    #[test]
    fn extra_entries_are_filtered() {
        let d = std::env::temp_dir().join(format!("vv-extra-{}", rand::random::<u32>()));
        std::fs::create_dir_all(d.join("data")).unwrap();
        std::fs::create_dir_all(d.join("logs")).unwrap();
        std::fs::write(d.join("logs/service.log"), "ok").unwrap();
        std::fs::write(d.join("logs/service.log.old"), "old").unwrap();
        std::fs::write(d.join("logs/secret.key"), "no").unwrap();
        let extra = vec![
            ("service".to_string(), d.join("logs/service.log.old")),
            ("service".to_string(), d.join("logs/service.log")),
            ("service".to_string(), d.join("logs/secret.key")),
            ("../x".to_string(), d.join("logs/service.log")),
            ("service".to_string(), d.join("logs/missing.log")),
        ];
        let names: Vec<String> = export_entries(&d.join("data"), &extra)
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(
            names,
            vec!["service/service.log.old", "service/service.log"]
        );
        let r = export_to(
            &d.join("data"),
            &d.join("exports"),
            &extra,
            None,
            &ExportOptions::default(),
        )
        .unwrap();
        assert_eq!(r.zip_path.parent().unwrap(), d.join("exports"));
        assert_eq!(r.files, 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn scrubbing() {
        let exact = vec!["k8Jq2v-family".to_string(), "Pw9xYzAbCdEf".to_string()];
        let s = scrub(
            "[本机] 已允许控制本机。设备码：286 913 457  配对码：482 913\n\
             [本机] 配对码变为：123456\n\
             启动子进程：/x/Moonlight pair 127.0.0.2 --pin 0427\n\
             运行：/x/sunshine /d/sunshine.conf --creds vvremote Pw9xYzAbCdEf\n\
             服务器密钥 k8Jq2v-family 不对\n",
            &exact,
        );
        assert!(s.contains("设备码：286 913 457"), "{s}");
        assert!(s.contains("配对码：*** ***\n"), "{s}");
        assert!(s.contains("配对码变为：******\n"), "{s}");
        assert!(s.contains("--pin ****\n"), "{s}");
        // 连接码（里面有访问密钥）。
        let code = vv_proto::joincode::encode(&vv_proto::joincode::JoinCode {
            servers: vec!["http://192.168.1.23:7843".into()],
            access_key: Some("0123456789abcdef0123456789abcdef".into()),
            name: None,
        })
        .unwrap();
        let t = scrub(&format!("用户粘贴：{code}\n"), &[]);
        assert!(!t.contains(&code[3..]), "{t}");
        assert!(t.contains("连接码已隐藏"), "{t}");
        assert!(s.contains("--creds vvremote ***\n"), "{s}");
        assert!(
            !s.contains("k8Jq2v-family") && !s.contains("Pw9xYzAbCdEf"),
            "{s}"
        );
        assert!(!s.contains("482") && !s.contains("123456") && !s.contains("0427"));
        // 没有可遮盖的内容时原样返回。
        assert_eq!(scrub("普通的一行 12345\n", &exact), "普通的一行 12345\n");
    }
}
