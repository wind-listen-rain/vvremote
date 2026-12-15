//! 自检（selftest）的流程测试：假的 Sunshine / Moonlight 脚本 + 真的 vv-server 程序（target 目录里的）。
//! 单独一个测试程序：自检会检查“本进程启动过的子进程都已退出”，不能和别的测试共用一个进程。

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use vv_desktop::core::child::direct_spawner;
use vv_desktop::core::sunshine::SupervisorOptions;
use vv_desktop::selftest::{self, SelftestOptions};

fn write_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

const FAKE_SUNSHINE: &str = r#"#!/bin/sh
conf="$1"
dir=$(dirname "$conf")
if [ "$2" = "--creds" ]; then
  printf '{"username":"%s"}' "$3" > "$dir/sunshine_credentials.json"
  exit 0
fi
echo "$$" >> "$dir/fake-starts.txt"
log="$dir/sunshine.log"
echo "[t]: Info: fake sunshine started: $*" >> "$log"
if [ -f "$dir/crash-count" ]; then
  n=$(cat "$dir/crash-count")
  if [ "$n" -gt 0 ]; then
    echo $((n-1)) > "$dir/crash-count"
    echo "[t]: Fatal: fake crash" >> "$log"
    exit 3
  fi
fi
echo "[t]: Info: // Testing for available encoders, this may generate errors. You can safely ignore those errors. //" >> "$log"
echo "[t]: Info: Trying encoder [software]" >> "$log"
echo "[t]: Info: Found H.264 encoder: libx264 [software]" >> "$log"
# 像真的 Sunshine 一样：检测完编码器（可用 listen-delay 文件模拟耗时）才开始监听基准端口。
port=$(sed -n 's/^port = //p' "$conf")
delay=$(cat "$dir/listen-delay" 2>/dev/null || echo 0)
( sleep "$delay"; exec nc -lk 127.0.0.1 "$port" ) >/dev/null 2>&1 &
ncpid=$!
trap 'kill $ncpid 2>/dev/null; exit 0' TERM INT
while IFS= read -r line; do
  echo "$line" >> "$dir/pins.txt"
done
kill $ncpid 2>/dev/null
"#;

const FAKE_MOONLIGHT: &str = r#"#!/bin/sh
d="$(cd "$(dirname "$0")" && pwd)"
cmd="$1"; shift
echo "$cmd $*" >> "$d/calls.txt"
case "$cmd" in
  list)
    [ -f "$d/paired" ] && exit 0
    exit 1 ;;
  pair)
    pin="$3"
    echo $$ > "$d/pair.pid"
    echo "$pin" > "$d/pair-pin"
    while true; do
      if [ -f "@PINS@" ] && grep -qx "$pin" "@PINS@"; then touch "$d/paired"; fi
      sleep 0.1
    done ;;
  stream)
    echo "$*" > "$d/stream-args"
    echo $$ > "$d/stream.pid"
    stats() { printf 'Global video stats\n------------------\nIncoming frame rate from network: 60.00 FPS\nFrames dropped by your network connection: 0.00%%\nAverage network latency: 1 ms (variance: 0 ms)\n'; }
    trap 'stats; exit 0' TERM
    lim=$(cat "$d/stream-seconds" 2>/dev/null || echo 100000)
    n=0
    while [ $n -lt $((lim*10)) ]; do sleep 0.1; n=$((n+1)); done
    stats
    exit 0 ;;
  quit) exit 0 ;;
esac
exit 2
"#;

fn server_bin() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    ["debug", "release"]
        .iter()
        .map(|p| root.join(p).join("vv-server"))
        .find(|p| p.is_file())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn selftest_runs_both_roles_in_one_process() {
    let Some(server) = server_bin() else {
        eprintln!("跳过：没有找到 target/debug/vv-server，请先 cargo build --workspace");
        return;
    };
    let root = std::env::temp_dir().join(format!("vvd-selftest-{:016x}", rand::random::<u64>()));
    let real = root.join("real");
    let run_dir = root.join("run");
    let fakes = root.join("fakes");
    std::fs::create_dir_all(&fakes).unwrap();
    let sunshine = fakes.join("fake-sunshine.sh");
    write_script(&sunshine, FAKE_SUNSHINE);
    let moonlight = fakes.join("moonlight.sh");
    let pins = run_dir.join("sunshine").join("pins.txt");
    write_script(
        &moonlight,
        &FAKE_MOONLIGHT.replace("@PINS@", &pins.display().to_string()),
    );
    let base = rand::random_range(200u16..400) * 100 + 5;
    let report = root.join("report.txt");
    let mut opts = SelftestOptions::new(real.clone(), "test");
    opts.run_dir = run_dir.clone();
    opts.stream_seconds = 2;
    opts.relay_seconds = 2;
    opts.report = Some(report.clone());
    opts.server_bin = Some(server);
    opts.check_running_instance = false;
    opts.keep_data = true;
    opts.real_programs = false;
    opts.customize = Some(Box::new(move |cfg| {
        cfg.default_base_port = base;
        cfg.sunshine_program = Some(sunshine.clone());
        cfg.sunshine_spawner = Some(direct_spawner());
        cfg.supervisor = SupervisorOptions {
            backoff: vec![Duration::from_millis(100)],
            stable_after: Duration::from_secs(60),
            poll: Duration::from_millis(50),
        };
        cfg.moonlight_program = Some(moonlight.clone());
        cfg.pin_delay = Duration::from_millis(100);
        cfg.pair_poll = Duration::from_millis(200);
        cfg.list_timeout = Duration::from_secs(5);
        cfg.stats_interval = Duration::from_millis(300);
    }));
    let r = selftest::run(opts, tokio::runtime::Handle::current()).await;
    let text = std::fs::read_to_string(&report).unwrap();
    assert!(r.passed, "自检没有通过：\n{text}");
    let titles: Vec<&str> = r.steps.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(r.steps.len(), 10, "{titles:?}");
    assert!(r.steps.iter().all(|(_, ok)| *ok));
    assert!(text.contains("总结：全部 10 项通过"), "{text}");
    assert!(text.contains("线路一直是中转"), "{text}");
    // 测速：直连跑满上限；经限速 4 Mbps 的中转测得约 4 Mbps 以下，自动选的码率在限速以下。
    assert!(
        text.contains("[测速] 直连：线路测速：干净速率至少"),
        "{text}"
    );
    assert!(text.contains("[测速] 经中转：线路测速：干净速率"), "{text}");
    assert!(text.contains("总速率 约"), "{text}");
    assert!(
        text.contains("中转限速 4 Mbps（瞬时 12 Mbps），测得约"),
        "{text}"
    );
    assert!(text.contains("开始线路测速"), "{text}");
    assert!(text.contains("PIN 已自动交给 Sunshine"), "{text}");
    assert!(text.contains("收帧 60.00 帧/秒"), "{text}");
    // 报告里不能有明文的设备码、配对码、访问密钥（这次保留了数据目录，从状态文件里取真正的码来核对）。
    let st: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(run_dir.join("host-state.json")).unwrap())
            .unwrap();
    let code = st["code"].as_str().unwrap().to_string();
    let pcode = st["pairing_code"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 9);
    for secret in [
        code.clone(),
        vv_proto::format_code(&code),
        pcode.clone(),
        format!("{} {}", &pcode[..3], &pcode[3..]),
    ] {
        assert!(
            !text.contains(&secret),
            "报告里出现了明文的码 {secret}：\n{text}"
        );
    }
    assert!(!text.contains("--access-key"));
    assert!(text.contains("*********"), "设备码应被遮盖：\n{text}");
    // 计时：表格、摘录和对比都在报告里；完整日志复制到了 logs-<时间> 目录（也已遮盖）。
    assert!(text.contains("完整计时表"), "{text}");
    assert!(text.contains("Sunshine 开始监听端口"), "{text}");
    assert!(text.contains("启动 Moonlight stream"), "{text}");
    assert!(
        text.contains("[计时] 被控端启动（自动选择编码器）"),
        "{text}"
    );
    assert!(text.contains("[对比] 启动 Sunshine 到开始监听"), "{text}");
    assert!(text.contains("Sunshine 日志摘录"), "{text}");
    let logs = std::fs::read_dir(real.join("selftest"))
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("logs-"))
        .expect("应复制完整日志")
        .path();
    let mut n = 0;
    for e in std::fs::read_dir(&logs).unwrap().flatten() {
        let t = std::fs::read_to_string(e.path()).unwrap();
        assert!(!t.contains(&code), "{} 里有明文设备码", e.path().display());
        n += 1;
    }
    assert!(n >= 4, "复制的日志太少：{n}");
    // 加了 --keep-data：自检目录保留。
    assert!(run_dir.exists());
    let _ = std::fs::remove_dir_all(&root);
}
