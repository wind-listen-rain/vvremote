//! 发送方：在传文件连接上开一条流，按 [`vv_proto::transfer`] 的步骤把一个文件发过去。

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, UNIX_EPOCH};

use bytes::Bytes;
use iroh::endpoint::{ReadError, WriteError};
use tokio::sync::{mpsc, oneshot, watch};
use vv_proto::session::{from_hex, to_hex};
use vv_proto::transfer::{STREAM_FILE, XFER_VERSION, XferMsg, refuse, stream_code};

use super::{Inner, Link, Outcome, TransferId, TransferState, chunk_size, human_bytes};
use crate::pairing::{read_msg, write_msg};

/// 等接收方回 `Ready` 最多多久（接收方续传前要把已有的部分读一遍算校验，几个 GB 要十几秒）。
const READY_TIMEOUT: Duration = Duration::from_secs(300);
/// 数据都交给 QUIC 之后等接收方说“保存好了”：最多多久没有任何进展。
///
/// 那时本机的发送缓冲区里可能还有几十 MB 没送到，慢线路上要好几分钟，所以只要对方确认的位置还在前进就继续等。
pub(super) const SAVED_TIMEOUT: Duration = Duration::from_secs(120);

/// 文件的修改时间（Unix 毫秒）；取不到时为 0。
pub(crate) fn mtime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64)
}

/// 算文件前 `len` 字节的 BLAKE3，返回继续用的哈希器和这一段的哈希。读到的不够 `len` 时出错。
pub(crate) fn hash_prefix(path: &Path, len: u64) -> std::io::Result<(blake3::Hasher, [u8; 32])> {
    let mut f = std::fs::File::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut left = len;
    let mut buf = vec![0u8; chunk_size()];
    while left > 0 {
        let want = (left as usize).min(buf.len());
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "文件比预期的短",
            ));
        }
        h.update(&buf[..n]);
        left -= n as u64;
    }
    let digest = *h.clone().finalize().as_bytes();
    Ok((h, digest))
}

fn io_err(e: impl std::fmt::Display) -> Outcome {
    Outcome::Retry(e.to_string())
}

/// 发一个文件。
pub(crate) async fn run(inner: &Arc<Inner>, id: TransferId, peer: &str, link: Link) -> Outcome {
    let Some((path, mut cancel)) =
        inner.with_item(id, |it| (it.info.path.clone(), it.cancel.subscribe()))
    else {
        return Outcome::Cancelled { by_peer: false };
    };
    let Some(path) = path else {
        return Outcome::Failed("没有源文件".into());
    };
    if *cancel.borrow() {
        return Outcome::Cancelled { by_peer: false };
    }
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let meta = match std::fs::metadata(&path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Outcome::Failed("这不是一个文件".into()),
        Err(e) => return Outcome::Failed(format!("读不到这个文件了：{e}")),
    };
    let size = meta.len();
    let mtime = mtime_ms(&meta);
    inner.with_item(id, |it| it.info.size = size);
    let peer_name = inner.peer_name(peer);

    // 1. 开流、发 Offer。
    let opened = tokio::select! {
        r = tokio::time::timeout(Duration::from_secs(15), link.conn.open_bi()) => r,
        _ = wait_cancel(&mut cancel) => return Outcome::Cancelled { by_peer: false },
    };
    let (mut send, mut recv) = match opened {
        Ok(Ok(x)) => x,
        Ok(Err(e)) => return io_err(e),
        Err(_) => return Outcome::Retry("打开传输通道超时".into()),
    };
    if let Err(e) = send.write_all(&[STREAM_FILE]).await {
        return io_err(e);
    }
    let offer = XferMsg::Offer {
        version: XFER_VERSION,
        name: fname.clone(),
        size,
        mtime_ms: mtime,
    };
    if let Err(e) = write_msg(&mut send, &offer).await {
        return io_err(e);
    }

    // 2. 等 Ready。
    let reply = tokio::select! {
        r = tokio::time::timeout(READY_TIMEOUT, read_msg::<_, XferMsg>(&mut recv)) => r,
        _ = wait_cancel(&mut cancel) => {
            let _ = send.reset(stream_code::CANCELLED.into());
            return Outcome::Cancelled { by_peer: false };
        }
    };
    let (offset, prefix) = match reply {
        Err(_) => return Outcome::Retry("对方没有回应".into()),
        Ok(Err(e)) => return stream_error(e),
        Ok(Ok(None)) => return Outcome::Retry("对方关闭了传输通道".into()),
        Ok(Ok(Some(XferMsg::Ready { offset, prefix }))) => (offset, prefix),
        Ok(Ok(Some(XferMsg::Refuse { reason, message }))) => {
            tracing::info!(
                "[文件] 「{peer_name}」不收「{fname}」：{reason} {}",
                message.as_deref().unwrap_or("")
            );
            return Outcome::Failed(refuse_text(&reason, message.as_deref()));
        }
        Ok(Ok(Some(other))) => {
            return Outcome::Failed(format!("对方的回应看不懂（{other:?}），双方版本可能不一致"));
        }
    };
    if offset > size {
        let _ = send.reset(stream_code::FAILED.into());
        return Outcome::Failed("对方说已经收到的比文件还大，双方版本可能不一致".into());
    }

    // 3. 续传：核对对方已有的那一段。
    let mut start = 0;
    let mut hasher = blake3::Hasher::new();
    if offset > 0 {
        inner.set_state(id, TransferState::Checking);
        let p = path.clone();
        let job = tokio::task::spawn_blocking(move || hash_prefix(&p, offset));
        let r = tokio::select! {
            r = job => r,
            _ = wait_cancel(&mut cancel) => {
                let _ = send.reset(stream_code::CANCELLED.into());
                return Outcome::Cancelled { by_peer: false };
            }
        };
        match r {
            Ok(Ok((h, digest))) => {
                if prefix.as_deref().and_then(from_hex).as_deref() == Some(&digest[..]) {
                    start = offset;
                    hasher = h;
                    tracing::info!(
                        "[文件] 「{fname}」接着上次传：对方已有 {}，核对一致",
                        human_bytes(offset)
                    );
                } else {
                    tracing::info!(
                        "[文件] 「{fname}」对方已有的 {} 和本机的文件不一致，从头传",
                        human_bytes(offset)
                    );
                }
            }
            Ok(Err(e)) => {
                tracing::info!("[文件] 核对「{fname}」已传的部分时读文件出错（{e}），从头传");
            }
            Err(e) => return Outcome::Failed(format!("出了意外（{e}）")),
        }
    }
    if let Err(e) = write_msg(&mut send, &XferMsg::Start { offset: start }).await {
        return io_err(e);
    }
    inner.with_item(id, |it| {
        it.info.done = start;
        it.info.resumed_from = start;
    });
    inner.set_state(id, TransferState::Running);
    let t0 = Instant::now();
    tracing::info!(
        "[文件] 开始发送「{fname}」（{}）给「{peer_name}」{}",
        human_bytes(size),
        if start > 0 {
            format!("，从 {} 处接着传", human_bytes(start))
        } else {
            String::new()
        }
    );

    // 4. 读文件的线程 → 发数据；同时读对方的进度。
    let (data_tx, mut data_rx) = mpsc::channel::<Bytes>(4);
    let reader = {
        let p = path.clone();
        tokio::task::spawn_blocking(move || read_file(&p, start, size, mtime, hasher, data_tx))
    };
    let (final_tx, mut final_rx) = oneshot::channel::<Result<XferMsg, Outcome>>();
    // 对方确认收到的位置（只记前进）。
    let (acked_tx, mut acked_rx) = watch::channel(start);
    let msgs = {
        let inner = inner.clone();
        tokio::spawn(async move {
            let mut final_tx = Some(final_tx);
            loop {
                match read_msg::<_, XferMsg>(&mut recv).await {
                    Ok(Some(XferMsg::Progress { received })) => {
                        inner.progress(id, received);
                        acked_tx.send_if_modified(|a| {
                            let forward = received > *a;
                            *a = received.max(*a);
                            forward
                        });
                    }
                    Ok(Some(m @ (XferMsg::Saved { .. } | XferMsg::Corrupt))) => {
                        if let Some(t) = final_tx.take() {
                            let _ = t.send(Ok(m));
                        }
                        return;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        if let Some(t) = final_tx.take() {
                            let _ = t.send(Err(Outcome::Retry("对方关闭了传输通道".into())));
                        }
                        return;
                    }
                    Err(e) => {
                        if let Some(t) = final_tx.take() {
                            let _ = t.send(Err(stream_error(e)));
                        }
                        return;
                    }
                }
            }
        })
    };
    let _abort_msgs = AbortOnDrop(msgs.abort_handle());

    let pumped = async {
        while let Some(chunk) = data_rx.recv().await {
            send.write_chunk(chunk).await?;
        }
        Ok::<(), WriteError>(())
    };
    enum Pumped {
        Sent(Result<(), WriteError>),
        Cancelled,
        PeerEnded(Outcome),
    }
    let r = tokio::select! {
        r = pumped => Pumped::Sent(r),
        _ = wait_cancel(&mut cancel) => Pumped::Cancelled,
        f = &mut final_rx => Pumped::PeerEnded(match f {
            // 数据还没发完对方就结束了。
            Ok(Ok(XferMsg::Corrupt)) => Outcome::Failed("对方说校验没通过".into()),
            Ok(Err(o)) => o,
            _ => Outcome::Retry("对方提前结束了".into()),
        }),
    };
    match r {
        Pumped::Sent(Ok(())) => {}
        Pumped::Sent(Err(e)) => return write_error(e),
        Pumped::Cancelled => {
            let _ = send.reset(stream_code::CANCELLED.into());
            return Outcome::Cancelled { by_peer: false };
        }
        Pumped::PeerEnded(o) => {
            let _ = send.reset(stream_code::FAILED.into());
            return o;
        }
    }
    let digest = match reader.await {
        Ok(Ok(d)) => d,
        Ok(Err(e)) => {
            let _ = send.reset(stream_code::FAILED.into());
            return Outcome::Failed(e);
        }
        Err(e) => {
            let _ = send.reset(stream_code::FAILED.into());
            return Outcome::Failed(format!("出了意外（{e}）"));
        }
    };
    if let Err(e) = write_msg(
        &mut send,
        &XferMsg::Done {
            hash: to_hex(&digest),
        },
    )
    .await
    {
        return io_err(e);
    }
    let _ = send.finish();

    // 5. 等对方核对、保存。
    let quiet = Duration::from_millis(inner.saved_timeout_ms.load(Ordering::Relaxed));
    let waited = async {
        loop {
            tokio::select! {
                r = &mut final_rx => return Some(r),
                _ = tokio::time::sleep(quiet) => return None,
                // 有进展：重新计时。发送端没了说明最后的结果已经在 final_rx 里了。
                _ = moved(&mut acked_rx) => {}
            }
        }
    };
    let fin = tokio::select! {
        r = waited => r,
        _ = wait_cancel(&mut cancel) => {
            let _ = send.reset(stream_code::CANCELLED.into());
            return Outcome::Cancelled { by_peer: false };
        }
    };
    match fin {
        Some(Ok(Ok(XferMsg::Saved { name }))) => {
            let secs = t0.elapsed().as_secs_f64().max(1e-3);
            tracing::info!(
                "[文件] 「{fname}」已发给「{peer_name}」，对方保存为「{}」；本次传了 {}，用时 {secs:.1} 秒，平均 {:.1} MB/s",
                vv_proto::session::sanitize_name(&name),
                human_bytes(size - start),
                (size - start) as f64 / secs / 1e6
            );
            Outcome::Done
        }
        Some(Ok(Ok(XferMsg::Corrupt))) => {
            tracing::warn!("[文件] 「{fname}」对方校验没通过，已删除");
            Outcome::Failed("对方收到的文件校验没通过，已删掉，请重试".into())
        }
        Some(Ok(Ok(_))) => Outcome::Retry("对方的回应看不懂".into()),
        Some(Ok(Err(o))) => o,
        Some(Err(_)) => Outcome::Retry("对方提前结束了".into()),
        None => Outcome::Retry("等对方保存文件超时".into()),
    }
}

/// 对方确认的位置前进了（发送端被丢弃时永远等着）。
async fn moved(rx: &mut watch::Receiver<u64>) {
    if rx.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// 取消信号到来（发送端被丢弃时永远等着）。
async fn wait_cancel(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 在专用线程里读文件、算哈希，把数据块交给发送任务。返回整个文件的 BLAKE3。
fn read_file(
    path: &PathBuf,
    start: u64,
    size: u64,
    mtime: u64,
    mut hasher: blake3::Hasher,
    tx: mpsc::Sender<Bytes>,
) -> Result<[u8; 32], String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("读不到这个文件了：{e}"))?;
    f.seek(SeekFrom::Start(start))
        .map_err(|e| format!("读文件出错：{e}"))?;
    let mut left = size - start;
    while left > 0 {
        let want = (left as usize).min(chunk_size());
        let mut buf = vec![0u8; want];
        let mut got = 0;
        while got < want {
            let n = f
                .read(&mut buf[got..])
                .map_err(|e| format!("读文件出错：{e}"))?;
            if n == 0 {
                return Err("发送过程中文件变短了（被修改了），请重新发送".into());
            }
            got += n;
        }
        hasher.update(&buf);
        left -= want as u64;
        if tx.blocking_send(Bytes::from(buf)).is_err() {
            return Err("发送已中止".into());
        }
    }
    // 发送期间文件被改过：内容可能前后不一致，不能当作同一个文件交给对方。
    match std::fs::metadata(path) {
        Ok(m) if m.len() == size && mtime_ms(&m) == mtime => {}
        _ => return Err("发送过程中文件被修改了，请重新发送".into()),
    }
    Ok(*hasher.finalize().as_bytes())
}

fn refuse_text(reason: &str, message: Option<&str>) -> String {
    let base = match reason {
        refuse::DISABLED => "对方关闭了“允许接收文件”",
        refuse::NO_SPACE => "对方的磁盘空间不够",
        refuse::IO => "对方没法保存文件",
        refuse::VERSION => "对方的 vv远程 版本不同，不能互传文件",
        refuse::BUSY => "对方同时在收的文件太多，请稍后再试",
        _ => "对方不收这个文件",
    };
    match message {
        Some(m) if !m.trim().is_empty() => {
            let m: String = m.chars().filter(|c| !c.is_control()).take(200).collect();
            format!("{base}（{m}）")
        }
        _ => base.to_string(),
    }
}

fn write_error(e: WriteError) -> Outcome {
    match e {
        WriteError::Stopped(code) if u64::from(code) == u64::from(stream_code::CANCELLED) => {
            Outcome::Cancelled { by_peer: true }
        }
        WriteError::Stopped(_) => Outcome::Failed("对方中止了接收（原因见对方的日志）".into()),
        e => Outcome::Retry(e.to_string()),
    }
}

/// 读流出错：对方取消的、对方出错的、连接断的分开。
pub(crate) fn stream_error(e: std::io::Error) -> Outcome {
    let code = e
        .get_ref()
        .and_then(|i| i.downcast_ref::<ReadError>())
        .and_then(|r| match r {
            ReadError::Reset(c) => Some(u64::from(*c)),
            _ => None,
        });
    match code {
        Some(c) if c == u64::from(stream_code::CANCELLED) => Outcome::Cancelled { by_peer: true },
        Some(_) => Outcome::Failed("对方中止了传输（原因见对方的日志）".into()),
        None => Outcome::Retry(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_hash_matches_whole_hash_and_detects_short_file() {
        let p = std::env::temp_dir().join(format!("vv-hp-{:016x}", rand::random::<u64>()));
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
        std::fs::write(&p, &data).unwrap();
        let (mut h, d) = hash_prefix(&p, 1_000_000).unwrap();
        assert_eq!(&d, blake3::hash(&data[..1_000_000]).as_bytes());
        h.update(&data[1_000_000..]);
        assert_eq!(h.finalize(), blake3::hash(&data));
        assert!(hash_prefix(&p, 3_000_001).is_err());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn refusal_and_error_texts() {
        assert_eq!(
            refuse_text(refuse::NO_SPACE, Some("需要 3 GB，只剩 1 GB")),
            "对方的磁盘空间不够（需要 3 GB，只剩 1 GB）"
        );
        assert_eq!(refuse_text("将来的原因", None), "对方不收这个文件");
        let reset = |c: u32| std::io::Error::from(ReadError::Reset(c.into()));
        assert!(matches!(
            stream_error(reset(stream_code::CANCELLED)),
            Outcome::Cancelled { by_peer: true }
        ));
        assert!(matches!(
            stream_error(reset(stream_code::FAILED)),
            Outcome::Failed(_)
        ));
        assert!(matches!(
            stream_error(std::io::Error::other("断了")),
            Outcome::Retry(_)
        ));
    }
}
