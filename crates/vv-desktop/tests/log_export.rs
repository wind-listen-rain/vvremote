//! “导出日志”的测试：造一个临时数据目录，放上该收和不该收的文件，导出后把压缩包读回来核对。

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use vv_desktop::core::log_export::{self, ExportOptions, MAX_FILE_BYTES, README_NAME};
use vv_desktop::core::settings::{Settings, SettingsStore};

const ACCESS_KEY: &str = "k8Jq2v-family-secret";
const WEBUI_PASSWORD: &str = "Zx7pQw2mRt9vLk3nHs5bYc8d";
const PAIRING: &str = "482913";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p =
            std::env::temp_dir().join(format!("vv-export-{tag}-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn put(path: &Path, data: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

/// 读回压缩包：名字 → 内容。
fn read_zip(p: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut z = zip::ZipArchive::new(std::fs::File::open(p).unwrap()).unwrap();
    let mut out = BTreeMap::new();
    for i in 0..z.len() {
        let mut f = z.by_index(i).unwrap();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        out.insert(f.name().unwrap().to_string(), buf);
    }
    out
}

/// 各条目本地文件头里的（名字, 通用标志位）。
fn local_header_flags(p: &Path) -> Vec<(String, u16)> {
    let b = std::fs::read(p).unwrap();
    let mut v = Vec::new();
    let mut i = 0;
    while i + 30 <= b.len() {
        if b[i..i + 4] == [0x50, 0x4b, 0x03, 0x04] {
            let flags = u16::from_le_bytes([b[i + 6], b[i + 7]]);
            let n = u16::from_le_bytes([b[i + 26], b[i + 27]]) as usize;
            let name = String::from_utf8_lossy(&b[i + 30..i + 30 + n]).to_string();
            v.push((name, flags));
            i += 30 + n;
        } else {
            i += 1;
        }
    }
    v
}

#[test]
fn export_collects_only_whitelisted_logs_and_hides_secrets() {
    let d = TempDir::new("data");
    let data = &d.0;
    let elsewhere = TempDir::new("elsewhere");

    // 设置（含访问密钥）和各种不该收的文件。
    SettingsStore::new(data)
        .save(&Settings {
            server: "http://203.0.113.45:7843".into(),
            access_key: ACCESS_KEY.into(),
            device_name: "书房电脑".into(),
            setup_done: true,
            ..Default::default()
        })
        .unwrap();
    put(
        &data.join("host-state.json"),
        format!(r#"{{"code":"286913457","pairing_code":"{PAIRING}"}}"#),
    );
    put(&data.join("server.secret"), "s3cr3t");
    put(&data.join("identity.key"), "PRIVATE KEY");
    put(&data.join("trusted.json"), "[]");
    let s = data.join("sunshine");
    put(&s.join("sunshine.conf"), "port = 47989\n");
    put(
        &s.join("sunshine_credentials.json"),
        r#"{"username":"vvremote"}"#,
    );
    put(&s.join("sunshine_state.json"), "{}");
    put(&s.join("apps.json"), "{}");
    put(&s.join("cakey.pem"), "-----BEGIN PRIVATE KEY-----");
    put(&s.join("cacert.pem"), "-----BEGIN CERTIFICATE-----");
    put(
        &s.join("webui-password.txt"),
        format!("Sunshine 网页管理\n用户名：vvremote\n密码：{WEBUI_PASSWORD}\n"),
    );
    put(&s.join("sunshine.pid"), "4040");
    put(&s.join("other.log"), "不在白名单里");
    let m = data.join("moonlight");
    put(&m.join("portable.dat"), "");
    put(
        &m.join("moonlight-stream.com").join("Moonlight.ini"),
        "[General]\n",
    );
    put(&data.join("logs").join("notes.txt"), "不是日志");

    // 该收的日志。
    put(
        &data.join("logs").join("vvremote.log"),
        format!(
            "[本机] 已允许控制本机。设备码：286 913 457  配对码：482 913\n\
             启动子进程：/x/Moonlight pair 127.0.0.2 --pin 0427\n\
             运行：/x/sunshine /d/sunshine.conf --creds vvremote {WEBUI_PASSWORD}\n\
             服务器访问密钥 {ACCESS_KEY} 被拒绝\n\
             [本机] 配对码变为：{PAIRING}\n"
        ),
    );
    put(&data.join("logs").join("vvremote.log.old"), "旧的日志\n");
    put(&data.join("logs").join("连接记录.log"), "中文名的日志\n");
    let other_moon = elsewhere.0.join("Moonlight-99.log");
    put(&other_moon, "Moonlight 改写到别处的日志\n");
    put(&elsewhere.0.join("Moonlight-secret.json"), "{}");
    put(
        &data.join("logs").join("moonlight-stream-1-0.log"),
        format!("Redirecting log output to {}\n", other_moon.display()),
    );
    put(&s.join("sunshine-1796302614540.log"), "上一次运行\n");
    put(&s.join("sunshine-console.log"), "控制台输出\n");
    put(&m.join("Moonlight-1796284450.log"), "Moonlight 详细日志\n");
    // 超过上限的大日志：末尾有个标记。
    let mut big = Vec::with_capacity(MAX_FILE_BYTES as usize + 1024 * 1024);
    let line = b"[2026-12-03 18:38:05.000]: Info: some sunshine line that is long enough\n";
    while big.len() < MAX_FILE_BYTES as usize + 1024 * 1024 {
        big.extend_from_slice(line);
    }
    big.extend_from_slice(b"THE-END-MARKER\n");
    put(&s.join("sunshine.log"), &big);

    // 符号链接指向凭据：不能被当成日志收进去。
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        s.join("sunshine_credentials.json"),
        data.join("logs").join("link.log"),
    )
    .unwrap();

    // 以前的导出：6 个，导出后只留最近 5 个（含这次）。
    let ex = data.join("exports");
    for i in 0..6 {
        let p = ex.join(format!("vv远程-日志-2026010{i}-000000.zip"));
        put(&p, b"old");
        let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + i);
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }
    put(&ex.join("keep-me.txt"), "用户自己放的");

    // 最近一次网络诊断（桌面程序运行时记下的）。
    put(
        &data.join(vv_desktop::core::network::LATEST_FILE),
        "时间：2026-12-04 15:00:00（允许控制本机时诊断）\n结论：这个网络不容易直连（对称型 NAT），对方也在 NAT 后面时会走中转\n",
    );

    let r = log_export::export(data, None).expect("导出");
    assert!(r.zip_path.starts_with(&ex));
    let fname = r
        .zip_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert!(
        fname.starts_with("vv远程-日志-") && fname.ends_with(".zip"),
        "{fname}"
    );
    assert!(r.skipped.is_empty(), "{:?}", r.skipped);

    let z = read_zip(&r.zip_path);
    let names: Vec<&str> = z.keys().map(String::as_str).collect();
    let mut expected = vec![
        "logs/vvremote.log",
        "logs/vvremote.log.old",
        "logs/连接记录.log",
        "logs/moonlight-stream-1-0.log",
        "sunshine/sunshine-1796302614540.log",
        "sunshine/sunshine.log",
        "sunshine/sunshine-console.log",
        "moonlight/Moonlight-1796284450.log",
        "moonlight-other/Moonlight-99.log",
        README_NAME,
    ];
    expected.sort();
    assert_eq!(names, expected);
    assert_eq!(r.files, expected.len() - 1);

    // 不该有的一个都没有（再按内容核对一遍）。
    for (name, body) in &z {
        let t = String::from_utf8_lossy(body);
        for bad in [
            ACCESS_KEY,
            WEBUI_PASSWORD,
            "BEGIN PRIVATE KEY",
            "BEGIN CERTIFICATE",
            "s3cr3t",
            "PRIVATE KEY",
            r#""username""#,
            "482 913",
            PAIRING,
            "--pin 0427",
        ] {
            assert!(
                !t.contains(bad),
                "{name} 里出现了 {bad}：\n{}",
                &t[..t.len().min(2000)]
            );
        }
    }
    let own = String::from_utf8_lossy(&z["logs/vvremote.log"]).to_string();
    assert!(own.contains("设备码：286 913 457"), "{own}");
    assert!(own.contains("配对码：*** ***"), "{own}");
    assert!(own.contains("--pin ****"), "{own}");
    assert!(own.contains("--creds vvremote ***"), "{own}");

    // 大文件只取末尾，不超过上限，并从整行开始。
    let b = &z["sunshine/sunshine.log"];
    assert!(b.len() as u64 <= MAX_FILE_BYTES, "{}", b.len());
    assert!(b.len() as u64 > MAX_FILE_BYTES - 200, "{}", b.len());
    assert!(b.ends_with(b"THE-END-MARKER\n"));
    assert!(b.starts_with(b"[2026-12-03"));

    // 说明文件：开头是隐私提醒；列出了文件、注明了截断；不含密钥。
    let readme = String::from_utf8_lossy(&z[README_NAME]).to_string();
    let first = readme
        .trim_start_matches('\u{feff}')
        .lines()
        .next()
        .unwrap();
    assert_eq!(
        first,
        "这个压缩包里有你的设备码、网络地址和电脑名，只发给你信任的人。"
    );
    assert!(readme.contains("程序版本："), "{readme}");
    assert!(readme.contains("操作系统："), "{readme}");
    assert!(readme.contains("显卡："), "{readme}");
    assert!(readme.contains("导出时间："), "{readme}");
    assert!(
        readme.contains("访问密钥：已填写（内容不导出）"),
        "{readme}"
    );
    assert!(readme.contains("分辨率：1080P"), "{readme}");
    assert!(
        readme.contains("sunshine/sunshine.log（只含末尾 8 MB）"),
        "{readme}"
    );
    assert!(readme.contains("==== 最近一次网络诊断 ===="), "{readme}");
    assert!(readme.contains("结论：这个网络不容易直连"), "{readme}");
    assert!(!readme.contains(ACCESS_KEY));

    // 中文名的条目带 UTF-8 标志位，Windows 资源管理器和 macOS 都能正确显示。
    let flags = local_header_flags(&r.zip_path);
    for (name, f) in &flags {
        if !name.is_ascii() {
            assert!(f & 0x800 != 0, "{name} 没有 UTF-8 标志位");
        }
    }
    assert!(flags.iter().any(|(n, _)| n == README_NAME));

    // 旧的导出只留最近 5 个（含这次），别的文件不动。
    let left: Vec<String> = std::fs::read_dir(&ex)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    let zips = left.iter().filter(|n| n.ends_with(".zip")).count();
    assert_eq!(zips, 5, "{left:?}");
    assert!(left.contains(&fname), "{left:?}");
    assert!(left.contains(&"keep-me.txt".to_string()), "{left:?}");
    assert!(!left.contains(&"vv远程-日志-20260100-000000.zip".to_string()));
    assert!(!left.iter().any(|n| n.ends_with(".part")), "{left:?}");
}

#[test]
fn export_works_on_empty_data_dir_and_respects_total_limit() {
    let d = TempDir::new("empty");
    // 空目录也能导出（只有说明文件）。
    let r = log_export::export(&d.0, None).unwrap();
    let z = read_zip(&r.zip_path);
    assert_eq!(z.keys().collect::<Vec<_>>(), vec![README_NAME]);
    let readme = String::from_utf8_lossy(&z[README_NAME]).to_string();
    assert!(readme.contains("读不到设置文件"), "{readme}");
    assert!(readme.contains("没有找到日志"), "{readme}");
    assert!(readme.contains("还没有做过"), "{readme}");

    // 总量超限：舍弃最旧的，并在说明里写明。
    let logs = d.0.join("logs");
    put(&logs.join("a-old.log"), vec![b'a'; 3000]);
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    std::fs::File::options()
        .write(true)
        .open(logs.join("a-old.log"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    put(&logs.join("b-new.log"), vec![b'b'; 3000]);
    let opts = ExportOptions {
        max_file_bytes: 4000,
        max_total_bytes: 5000,
        keep: 5,
    };
    let r = log_export::export_with(&d.0, None, &opts).unwrap();
    let z = read_zip(&r.zip_path);
    assert!(z.contains_key("logs/b-new.log"));
    assert!(!z.contains_key("logs/a-old.log"));
    assert_eq!(r.skipped.len(), 1, "{:?}", r.skipped);
    let readme = String::from_utf8_lossy(&z[README_NAME]).to_string();
    assert!(
        readme.contains("logs/a-old.log：所有日志加起来太大"),
        "{readme}"
    );
}
