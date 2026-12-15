//! vv-server 命令行入口。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;

/// vv远程 会合服务器：把 9 位设备码映射到被控端的 iroh 地址，提供地址反射（打洞用）和可选的 UDP 中转。
#[derive(Debug, Parser)]
#[command(name = "vv-server", version)]
struct Cli {
    /// HTTP 监听地址
    #[arg(long, default_value = "0.0.0.0:7843")]
    bind: SocketAddr,
    /// 地址反射端点的 UDP 监听地址（默认与 HTTP 同端口号）
    #[arg(long, default_value = "0.0.0.0:7843")]
    reflect_bind: SocketAddr,
    /// 关闭地址反射（不推荐：没有它，NAT 后面的设备基本无法直连）
    #[arg(long)]
    no_reflect: bool,
    /// 第二个地址反射端点的 UDP 端口（IP 与 --reflect-bind 相同），代理用它判断 NAT 是否为对称型。
    /// 不填时：开了中转就取中转端口段的最后一个端口（中转改用其余端口，防火墙不用另外放行）；没开中转就不开启
    #[arg(long, value_name = "PORT")]
    reflect_alt_port: Option<u16>,
    /// 不开启第二个地址反射端点
    #[arg(long)]
    no_reflect_alt: bool,
    /// 被控端多少秒不刷新就视为离线
    #[arg(long, default_value_t = 60)]
    ttl_secs: u64,
    /// 每个 IP（IPv6 按 /64）在时间窗口内允许的查询失败次数
    #[arg(long, default_value_t = 20)]
    fail_limit: usize,
    /// 查询失败计数的时间窗口（秒）
    #[arg(long, default_value_t = 600)]
    fail_window_secs: u64,
    /// 每次查询失败后的额外延迟（毫秒）
    #[arg(long, default_value_t = 500)]
    fail_delay_ms: u64,
    /// 签发令牌用的密钥文件（不存在会自动生成）；保持不变，服务器重启后被控端才能保留设备码
    #[arg(long)]
    secret_file: Option<PathBuf>,
    /// 每个设备码每分钟最多转交多少个打洞请求
    #[arg(long, default_value_t = 6)]
    punch_limit: usize,
    /// 访问密钥（也可用环境变量 VV_ACCESS_KEY）。设置后，注册、查询和中转分配都要求代理提供相同的密钥
    #[arg(long, env = "VV_ACCESS_KEY", hide_env_values = true)]
    access_key: Option<String>,
    /// 开启 UDP 中转并指定端口范围，例如 7900-7999（每个会话占 2 个端口，防火墙需放行这段 UDP）；不填则不开启中转
    #[arg(long, value_parser = vv_server::relay::parse_port_range)]
    relay_ports: Option<std::ops::RangeInclusive<u16>>,
    /// 中转会话上限（默认 端口数 ÷ 2）
    #[arg(long)]
    relay_max_sessions: Option<usize>,
    /// 每个中转会话、每个方向的带宽上限（Mbps），超出的包直接丢弃；默认不限
    #[arg(long)]
    relay_max_mbps: Option<f64>,
    /// 中转会话空闲多少秒后结束并归还端口
    #[arg(long, default_value_t = 30)]
    relay_idle_secs: u64,
    /// 测试用：中转按这个百分比随机丢包（两个方向都丢），模拟丢包严重的线路；默认 0
    #[arg(long, default_value_t = 0.0)]
    relay_test_loss: f64,
    /// 仅供测试：中转按瞬时速率丢包（Mbps，每个会话、每个方向）。突发额度只有约 10 毫秒的量，
    /// 一次涌出很多包时尾巴被丢、均匀发送时不丢，用来在本机复现“成批突发就丢包”的线路；默认不用
    #[arg(long, value_name = "Mbps")]
    relay_test_burst_mbps: Option<f64>,
    /// 仅供测试：模拟“带宽有限、有排队缓冲”的线路（例如家用宽带上行）：中转按这个速率（Mbps，每个会话、
    /// 每个方向）排队转发，排队超过 --relay-test-queue-ms 的新包丢弃；默认不用
    #[arg(long, value_name = "Mbps")]
    relay_test_queue_mbps: Option<f64>,
    /// 与 --relay-test-queue-mbps 一起用：最长排队时间（毫秒）
    #[arg(long, default_value_t = 100)]
    relay_test_queue_ms: u64,
    /// 仅供测试：中转给每个包额外加这么多毫秒的时延（两个方向都加，模拟远距离线路）；默认 0
    #[arg(long, default_value_t = 0)]
    relay_test_latency_ms: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "vv_server=info".into()),
        )
        .init();
    let cli = Cli::parse();
    let secret_file = cli.secret_file.clone().unwrap_or_else(|| {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".vv")
            .join("server.secret")
    });
    let secret = vv_server::load_or_create_secret(&secret_file)?;
    let (relay_ports, alt_port) = vv_server::plan_reflect_alt(
        cli.relay_ports.clone(),
        cli.reflect_alt_port,
        !cli.no_reflect && !cli.no_reflect_alt,
    )?;
    let relay = relay_ports.map(|ports| {
        let mut r = vv_server::RelayConfig::new(ports, cli.bind.ip());
        if let Some(n) = cli.relay_max_sessions {
            r.max_sessions = n.max(1);
        }
        r.max_mbps = cli.relay_max_mbps.filter(|m| *m > 0.0);
        r.idle_timeout = Duration::from_secs(cli.relay_idle_secs.max(1));
        r.test_loss = (cli.relay_test_loss / 100.0).clamp(0.0, 1.0);
        r.test_burst_mbps = cli.relay_test_burst_mbps.filter(|m| *m > 0.0);
        r.test_queue = cli
            .relay_test_queue_mbps
            .filter(|m| *m > 0.0)
            .map(|m| (m, Duration::from_millis(cli.relay_test_queue_ms.max(1))));
        r.test_latency = Duration::from_millis(cli.relay_test_latency_ms);
        r
    });
    let cfg = vv_server::ServerConfig {
        http_bind: cli.bind,
        reflect_bind: (!cli.no_reflect).then_some(cli.reflect_bind),
        ttl: Duration::from_secs(cli.ttl_secs),
        fail_limit: cli.fail_limit,
        fail_window: Duration::from_secs(cli.fail_window_secs),
        fail_delay: Duration::from_millis(cli.fail_delay_ms),
        secret,
        punch_limit: cli.punch_limit,
        access_key: cli.access_key.clone().filter(|k| !k.is_empty()),
        relay: relay.clone(),
        ..Default::default()
    };
    let has_key = cfg.access_key.is_some();
    let extra = vv_server::ExtraConfig {
        reflect_alt_bind: alt_port.map(|p| SocketAddr::new(cli.reflect_bind.ip(), p)),
        ..Default::default()
    };
    let server = vv_server::start_ext(cfg, extra).await?;
    println!("vv-server 已启动");
    println!("  HTTP 接口：      {}（TCP）", server.http_addr);
    match server.reflect_addr {
        Some(a) => println!("  地址反射端点：  {a}（UDP，防火墙需放行）"),
        None => println!("  地址反射：      已关闭"),
    }
    match server.reflect_alt_addr {
        Some(a) => println!("  第二反射端点：  {a}（UDP，用于判断 NAT 类型，防火墙需放行）"),
        None if server.reflect_addr.is_some() => {
            println!("  第二反射端点：  未开启（代理无法判断 NAT 类型）")
        }
        None => {}
    }
    match &relay {
        Some(r) => println!(
            "  UDP 中转：      端口 {}-{}（UDP，防火墙需放行），最多 {} 个会话，带宽上限 {}",
            r.ports.start(),
            r.ports.end(),
            r.max_sessions,
            r.max_mbps
                .map_or("不限".to_string(), |m| format!("每方向 {m} Mbps"))
        ),
        None => println!("  UDP 中转：      未开启（加 --relay-ports 7900-7999 开启）"),
    }
    if let Some(r) = &relay {
        if r.test_loss > 0.0 {
            println!("  测试用随机丢包：{:.1}%", r.test_loss * 100.0);
        }
        if let Some(m) = r.test_burst_mbps {
            println!(
                "  测试用瞬时限速：每方向 {m} Mbps（突发额度约 10 毫秒的量，成批涌来的包会被丢）"
            );
        }
        if !r.test_latency.is_zero() {
            println!(
                "  测试用额外时延：每个包 {} 毫秒",
                r.test_latency.as_millis()
            );
        }
        if let Some((m, d)) = r.test_queue {
            println!(
                "  测试用排队线路：每方向 {m} Mbps，最长排队 {} 毫秒",
                d.as_millis()
            );
        }
    }
    println!(
        "  访问密钥：      {}",
        if has_key {
            "已设置"
        } else {
            "未设置（任何人都能使用本服务器）"
        }
    );
    println!("  令牌密钥文件：  {}", secret_file.display());
    println!("按 Ctrl+C 退出。");
    tokio::signal::ctrl_c().await?;
    println!("正在退出…");
    server.shutdown().await;
    Ok(())
}
