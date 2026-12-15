//! vv-bench：代替 Sunshine/Moonlight 单独测量隧道。
//!
//! - `sink`：在指定端口上原样回显 UDP 包（放在被控端，代替 Sunshine）；
//! - `send`：按指定码率和包长发送带时间戳的 UDP 包，统计回显的丢包率与往返时延（放在主控端，代替 Moonlight）。
//!
//! 直接打 sink 与经隧道打 sink 的结果之差，就是隧道本身的开销。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use tokio::net::UdpSocket;

const MAGIC: &[u8; 4] = b"VVBN";
const HEADER: usize = 4 + 8 + 8;

/// vv远程 隧道测量工具
#[derive(Debug, Parser)]
#[command(name = "vv-bench", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// 回显端：把收到的 UDP 包原样发回
    Sink {
        /// 监听地址，例如 127.0.0.1:48000
        #[arg(long)]
        bind: SocketAddr,
        /// 统计打印间隔（秒），0 表示不打印
        #[arg(long, default_value_t = 5)]
        report_secs: u64,
    },
    /// 发送端：定码率发包并统计回显
    Send {
        /// 目标地址（直接指向 sink，或指向 vv connect 的本地端口）
        #[arg(long)]
        target: SocketAddr,
        /// 码率，支持 k/M/G 后缀（比特每秒），例如 20M
        #[arg(long, default_value = "20M")]
        rate: String,
        /// UDP 载荷长度（字节）；Sunshine 视频包约 1040（Moonlight 包大小 1024）或 1408（1392）
        #[arg(long, default_value_t = 1040)]
        size: usize,
        /// 持续时间（秒）
        #[arg(long, default_value_t = 10)]
        duration: u64,
        /// 按帧突发发送：每秒多少帧（0 表示均匀发送）。真实视频是每帧一批包
        #[arg(long, default_value_t = 0)]
        fps: u32,
        /// 本地绑定地址
        #[arg(long, default_value = "0.0.0.0:0")]
        bind: SocketAddr,
    },
}

fn parse_rate(s: &str) -> anyhow::Result<f64> {
    let s = s.trim();
    let (num, mul) = match s.chars().last() {
        Some('k' | 'K') => (&s[..s.len() - 1], 1e3),
        Some('m' | 'M') => (&s[..s.len() - 1], 1e6),
        Some('g' | 'G') => (&s[..s.len() - 1], 1e9),
        _ => (s, 1.0),
    };
    let v: f64 = num.parse().with_context(|| format!("码率格式不对：{s}"))?;
    if v <= 0.0 {
        bail!("码率必须大于 0");
    }
    Ok(v * mul)
}

fn bind_udp(addr: SocketAddr) -> anyhow::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_recv_buffer_size(4 * 1024 * 1024);
    let _ = sock.set_send_buffer_size(4 * 1024 * 1024);
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())
        .with_context(|| format!("无法绑定 {addr}"))?;
    Ok(UdpSocket::from_std(sock.into())?)
}

/// 直接对非阻塞套接字发包（不依赖 tokio 的可写状态，见 vv-agent 中同名函数的说明）。
fn send_now(sock: &UdpSocket, buf: &[u8], to: SocketAddr) -> std::io::Result<usize> {
    socket2::SockRef::from(sock).send_to(buf, &to.into())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let r = match cli.cmd {
        Cmd::Sink { bind, report_secs } => sink(bind, report_secs).await,
        Cmd::Send {
            target,
            rate,
            size,
            duration,
            fps,
            bind,
        } => match parse_rate(&rate) {
            Ok(rate) => send(target, rate, size, duration, fps, bind).await,
            Err(e) => Err(e),
        },
    };
    if let Err(e) = r {
        eprintln!("错误：{e:#}");
        std::process::exit(1);
    }
}

async fn sink(bind: SocketAddr, report_secs: u64) -> anyhow::Result<()> {
    let sock = Arc::new(bind_udp(bind)?);
    println!(
        "sink 正在 {} 上回显 UDP，按 Ctrl+C 退出",
        sock.local_addr()?
    );
    let pkts = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    if report_secs > 0 {
        let (pkts, bytes) = (pkts.clone(), bytes.clone());
        tokio::spawn(async move {
            let mut last = (0u64, 0u64);
            let mut iv = tokio::time::interval(Duration::from_secs(report_secs));
            iv.tick().await;
            loop {
                iv.tick().await;
                let now = (pkts.load(Ordering::Relaxed), bytes.load(Ordering::Relaxed));
                if now.0 != last.0 {
                    println!(
                        "[sink] 最近 {report_secs} 秒：{} 包，{:.2} Mbps（累计 {} 包）",
                        now.0 - last.0,
                        (now.1 - last.1) as f64 * 8.0 / report_secs as f64 / 1e6,
                        now.0
                    );
                }
                last = now;
            }
        });
    }
    let mut buf = vec![0u8; 65536];
    loop {
        tokio::select! {
            r = sock.recv_from(&mut buf) => {
                let Ok((n, from)) = r else { continue };
                pkts.fetch_add(1, Ordering::Relaxed);
                bytes.fetch_add(n as u64, Ordering::Relaxed);
                let _ = send_now(&sock, &buf[..n], from);
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    println!("[sink] 共回显 {} 包", pkts.load(Ordering::Relaxed));
    Ok(())
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

async fn send(
    target: SocketAddr,
    rate: f64,
    size: usize,
    duration: u64,
    fps: u32,
    bind: SocketAddr,
) -> anyhow::Result<()> {
    if size < HEADER {
        bail!("包长至少 {HEADER} 字节");
    }
    if size > 65000 {
        bail!("包长太大");
    }
    let bind = if bind.ip().is_unspecified() && target.is_ipv6() {
        SocketAddr::from(([0u16; 8], bind.port()))
    } else {
        bind
    };
    let sock = Arc::new(bind_udp(bind)?);
    let pps = rate / 8.0 / size as f64;
    let total = (pps * duration as f64).round() as u64;
    println!(
        "向 {target} 发送：{:.1} Mbps，包长 {size} 字节，约 {:.0} 包/秒，{duration} 秒，共 {total} 包{}",
        rate / 1e6,
        pps,
        if fps > 0 {
            format!("（按 {fps} 帧/秒突发）")
        } else {
            "（均匀发送）".to_string()
        }
    );

    let start = Instant::now();
    let received: Arc<std::sync::Mutex<(Vec<bool>, Vec<f64>)>> = Arc::new(std::sync::Mutex::new((
        vec![false; total as usize],
        Vec::new(),
    )));
    let stop = Arc::new(AtomicBool::new(false));
    let receiver = {
        let sock = sock.clone();
        let received = received.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while !stop.load(Ordering::Relaxed) {
                let r = tokio::time::timeout(Duration::from_millis(100), sock.recv_from(&mut buf))
                    .await;
                let Ok(Ok((n, _))) = r else { continue };
                if n < HEADER || &buf[..4] != MAGIC {
                    continue;
                }
                let seq = u64::from_be_bytes(buf[4..12].try_into().expect("8 字节"));
                let t = u64::from_be_bytes(buf[12..20].try_into().expect("8 字节"));
                let now = start.elapsed().as_nanos() as u64;
                let mut g = received.lock().expect("锁中毒");
                if let Some(slot) = g.0.get_mut(seq as usize)
                    && !*slot
                {
                    *slot = true;
                    g.1.push(now.saturating_sub(t) as f64 / 1e6);
                }
            }
        })
    };

    let mut pkt = vec![0u8; size];
    pkt[..4].copy_from_slice(MAGIC);
    for (i, b) in pkt[HEADER..].iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    let mut send_errors = 0u64;
    let mut send_one = |seq: u64, pkt: &mut [u8]| {
        pkt[4..12].copy_from_slice(&seq.to_be_bytes());
        let t = start.elapsed().as_nanos() as u64;
        pkt[12..20].copy_from_slice(&t.to_be_bytes());
        if send_now(&sock, pkt, target).is_err() {
            send_errors += 1;
        }
    };
    if fps == 0 {
        let interval = Duration::from_secs_f64(1.0 / pps);
        for seq in 0..total {
            let due = start + interval.mul_f64(seq as f64);
            if Instant::now() < due {
                tokio::time::sleep_until(due.into()).await;
            }
            send_one(seq, &mut pkt);
        }
    } else {
        let frame = Duration::from_secs_f64(1.0 / fps as f64);
        let per_frame = (pps / fps as f64).max(1.0);
        let mut seq = 0u64;
        let mut f = 0u64;
        while seq < total {
            let due = start + frame.mul_f64(f as f64);
            if Instant::now() < due {
                tokio::time::sleep_until(due.into()).await;
            }
            f += 1;
            let target_count = ((f as f64 * per_frame).round() as u64).min(total);
            while seq < target_count {
                send_one(seq, &mut pkt);
                seq += 1;
            }
        }
    }
    let send_time = start.elapsed().as_secs_f64();
    // 等待迟到的回显。
    tokio::time::sleep(Duration::from_secs(2)).await;
    stop.store(true, Ordering::Relaxed);
    let _ = receiver.await;

    let g = received.lock().expect("锁中毒");
    let got = g.1.len() as u64;
    let mut rtts = g.1.clone();
    rtts.sort_by(|a, b| a.partial_cmp(b).expect("没有 NaN"));
    let lost = total - got;
    println!(
        "发送：{total} 包，用时 {send_time:.2} 秒，实际 {:.2} Mbps{}",
        total as f64 * size as f64 * 8.0 / send_time / 1e6,
        if send_errors > 0 {
            format!("，其中 {send_errors} 包本地发送失败")
        } else {
            String::new()
        }
    );
    println!(
        "收到回显：{got} 包，丢失 {lost} 包，丢包率 {:.3}%",
        lost as f64 * 100.0 / total.max(1) as f64
    );
    if rtts.is_empty() {
        println!("往返时延：没有收到任何回显");
    } else {
        let avg = rtts.iter().sum::<f64>() / rtts.len() as f64;
        println!(
            "往返时延（毫秒）：最小 {:.3}  平均 {:.3}  p50 {:.3}  p95 {:.3}  p99 {:.3}  最大 {:.3}",
            rtts[0],
            avg,
            percentile(&rtts, 50.0),
            percentile(&rtts, 95.0),
            percentile(&rtts, 99.0),
            rtts[rtts.len() - 1]
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates() {
        assert_eq!(parse_rate("20M").unwrap(), 20e6);
        assert_eq!(parse_rate("500k").unwrap(), 500e3);
        assert_eq!(parse_rate("1000").unwrap(), 1000.0);
        assert!(parse_rate("abc").is_err());
        assert!(parse_rate("-1M").is_err());
    }
}
