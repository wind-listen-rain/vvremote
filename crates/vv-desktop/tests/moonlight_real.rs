//! 手动运行的回归测试：用真的 Moonlight 反复执行 `list`（与 `Moonlight::is_paired` 相同的方式），
//! 统计有多少次是在它打印结论后被我们结束的、有多少次它自己退出或异常结束。默认跳过。
//!
//! ```sh
//! VV_REAL_ML_DIR=<已与 Sunshine 配对的 Moonlight 便携目录> VV_REAL_ML_ADDR=<地址:端口> VV_REAL_ML_RUNS=100 \
//!   cargo test -p vv-desktop --test moonlight_real -- --ignored --nocapture
//! ```
//! 跑完后看 `~/Library/Logs/DiagnosticReports/` 里有没有新的 Moonlight 崩溃报告（macOS）。

use std::path::PathBuf;
use std::time::Duration;

use vv_desktop::core::child::{Answer, ProcessSpec, run_until_answer};
use vv_desktop::core::moonlight::list_verdict;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "需要真的 Moonlight 和已配对的 Sunshine，手动运行"]
async fn real_moonlight_list_is_killed_after_verdict() {
    let (Some(dir), Some(addr)) = (
        std::env::var_os("VV_REAL_ML_DIR"),
        std::env::var("VV_REAL_ML_ADDR").ok(),
    ) else {
        eprintln!("没有设置 VV_REAL_ML_DIR / VV_REAL_ML_ADDR，跳过");
        return;
    };
    let runs: u32 = std::env::var("VV_REAL_ML_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let program = std::env::var_os("VV_MOONLIGHT")
        .map(PathBuf::from)
        .unwrap_or_else(vv_desktop::platform::default_moonlight_path);
    let spec = ProcessSpec::new(program)
        .cwd(PathBuf::from(dir))
        .args(["list", addr.as_str()]);
    let (mut killed, mut raced, mut exited_ok, mut abnormal, mut other) = (0, 0, 0, 0, 0);
    for i in 0..runs {
        match run_until_answer(&spec, Duration::from_secs(20), list_verdict).await {
            Ok(Answer::Decided {
                value: true,
                killed: true,
            }) => killed += 1,
            Ok(Answer::Decided { value: true, .. }) => raced += 1,
            Ok(Answer::Exited(Some(0), _)) => exited_ok += 1,
            Ok(Answer::Exited(None, out)) => {
                abnormal += 1;
                eprintln!("第 {} 次：被信号结束：{}", i + 1, out.trim());
            }
            r => {
                other += 1;
                eprintln!("第 {} 次：{r:?}", i + 1);
            }
        }
    }
    eprintln!(
        "list ×{runs}：打印结论后被结束 {killed}，抢先自己退出 {raced}，没读到结论但正常退出 {exited_ok}，异常结束 {abnormal}，其它 {other}"
    );
    assert_eq!(abnormal, 0, "有 Moonlight 异常结束");
    assert_eq!(other, 0);
}
