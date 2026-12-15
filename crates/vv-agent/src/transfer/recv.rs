//! 接收方：对方在传文件连接上开的每条流是一个文件，按 [`vv_proto::transfer`] 的步骤收下来。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use iroh::endpoint::{RecvStream, SendStream};
use tokio::sync::{mpsc, watch};
use vv_proto::session::{from_hex, to_hex};
use vv_proto::transfer::{
    MAX_FILE_SIZE, MAX_NAME_BYTES, STREAM_FILE, XFER_VERSION, XferMsg, refuse, stream_code,
};

use super::name::{finalize, sanitize_file_name};
use super::partial::{self, Ident, PartState, ResumePlan};
use super::send::stream_error;
use super::{
    Direction, Inner, Item, MAX_INCOMING_PER_PEER, Outcome, RateMeter, TransferEvent, TransferId,
    TransferInfo, TransferState, chunk_size, human_bytes, sys,
};
use crate::pairing::{read_msg, write_msg};

/// 接收方至少留出这么多磁盘空间。
const SPACE_MARGIN: u64 = 64 * 1024 * 1024;
/// 多久把写好的数据刷到磁盘、记一次位置。
const SYNC_EVERY: Duration = Duration::from_secs(3);
/// 多久告诉发送方一次进度。
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// 等发送方核对、开始最多多久（发送方续传前要把已有的部分读一遍算校验）。
const START_TIMEOUT: Duration = Duration::from_secs(300);

/// 处理对方开的一条流。
pub(crate) async fn serve_stream(
    inner: Arc<Inner>,
    peer: String,
    _link_epoch: u64,
    mut send: SendStream,
    mut recv: RecvStream,
) {
    let mut tag = [0u8; 1];
    match tokio::time::timeout(Duration::from_secs(10), recv.read_exact(&mut tag)).await {
        Ok(Ok(_)) if tag[0] == STREAM_FILE => {}
        _ => {
            let _ = send.reset(stream_code::FAILED.into());
            return;
        }
    }
    let offer = match tokio::time::timeout(
        Duration::from_secs(15),
        read_msg::<_, XferMsg>(&mut recv),
    )
    .await
    {
        Ok(Ok(Some(m))) => m,
        _ => {
            let _ = send.reset(stream_code::FAILED.into());
            return;
        }
    };
    let XferMsg::Offer {
        version,
        name,
        size,
        mtime_ms,
    } = offer
    else {
        let _ = send.reset(stream_code::FAILED.into());
        return;
    };
    let peer_name = inner.peer_name(&peer);
    let refuse_with = |reason: &'static str, message: Option<String>| XferMsg::Refuse {
        reason: reason.into(),
        message,
    };
    if version != XFER_VERSION {
        let _ = write_msg(&mut send, &refuse_with(refuse::VERSION, None)).await;
        let _ = send.finish();
        return;
    }
    let raw: String = name.chars().take(MAX_NAME_BYTES).collect();
    let name = sanitize_file_name(&raw);
    let settings = inner.settings();
    if !settings.allow_receive {
        tracing::info!("[文件] 「{peer_name}」想发来「{name}」，本机关闭了“允许接收文件”，已拒绝");
        let _ = write_msg(&mut send, &refuse_with(refuse::DISABLED, None)).await;
        let _ = send.finish();
        return;
    }
    if size > MAX_FILE_SIZE {
        let _ = write_msg(
            &mut send,
            &refuse_with(refuse::BAD, Some("文件大得不合理".into())),
        )
        .await;
        let _ = send.finish();
        return;
    }
    let ident = Ident {
        peer: peer.clone(),
        name: name.clone(),
        size,
        mtime_ms,
    };
    let key = format!("{peer}/{}", ident.tag());
    // 同一个文件的上一个接收任务（例如连接刚断、还在收尾）结束之后再开始。
    let lock = inner.part_lock(&key);
    let _guard = match tokio::time::timeout(Duration::from_secs(30), lock.lock()).await {
        Ok(g) => g,
        Err(_) => {
            let _ = write_msg(&mut send, &refuse_with(refuse::BUSY, None)).await;
            let _ = send.finish();
            return;
        }
    };

    // 列表里的一项：同一个文件之前没收完的，接着用原来那一项。
    let busy;
    let id = {
        let mut st = inner.state.lock().expect("锁中毒");
        busy = st
            .items
            .iter()
            .filter(|i| {
                i.info.direction == Direction::Receive
                    && i.info.peer_id == peer
                    && matches!(
                        i.info.state,
                        TransferState::Checking | TransferState::Running
                    )
            })
            .count()
            >= MAX_INCOMING_PER_PEER;
        let (cancel, _) = watch::channel(false);
        let existing = st.items.iter_mut().find(|i| {
            i.key.as_deref() == Some(key.as_str())
                && !matches!(
                    i.info.state,
                    TransferState::Done | TransferState::Checking | TransferState::Running
                )
        });
        match existing {
            Some(it) if !busy => {
                it.info.state = TransferState::Checking;
                it.waiting_since = None;
                it.meter.reset();
                it.cancel = cancel;
                it.info.peer_name = peer_name.clone();
                it.info.id
            }
            _ if busy => 0,
            _ => {
                let relayed = st
                    .peers
                    .get(&peer)
                    .and_then(|p| p.link.as_ref())
                    .is_some_and(|l| l.relayed);
                st.next_id += 1;
                let id = st.next_id;
                st.items.push(Item {
                    info: TransferInfo {
                        id,
                        direction: Direction::Receive,
                        peer_id: peer.clone(),
                        peer_name: peer_name.clone(),
                        name: name.clone(),
                        path: None,
                        size,
                        done: 0,
                        speed: 0.0,
                        eta: None,
                        state: TransferState::Checking,
                        resumed_from: 0,
                        relayed,
                    },
                    meter: RateMeter::default(),
                    cancel,
                    key: Some(key.clone()),
                    waiting_since: None,
                });
                id
            }
        }
    };
    if busy {
        let _ = write_msg(&mut send, &refuse_with(refuse::BUSY, None)).await;
        let _ = send.finish();
        return;
    }
    inner.emit(TransferEvent::ReceiveStarted {
        id,
        peer_name: peer_name.clone(),
        name: name.clone(),
        size,
    });
    inner.emit(TransferEvent::Updated);
    let outcome = receive(
        &inner,
        id,
        &ident,
        &settings.receive_dir,
        &mut send,
        &mut recv,
    )
    .await;
    match outcome {
        Outcome::Retry(why) => {
            tracing::info!("[文件] 接收「{name}」中断：{why}；已收到的部分保留，对方再发时接着收");
            inner.set_state(
                id,
                TransferState::Waiting("连接断开了，等对方接着发…".into()),
            );
        }
        o => {
            if let Outcome::Failed(why) = &o {
                tracing::warn!("[文件] 接收「{name}」失败：{why}");
            }
            if let Outcome::Cancelled { by_peer } = &o {
                tracing::info!(
                    "[文件] 「{name}」的接收被{}取消了，已收到的部分保留",
                    if *by_peer { "对方" } else { "本机" }
                );
            }
            inner.finish(id, o);
        }
    }
}

/// 收一个文件（`Offer` 之后的步骤）。
async fn receive(
    inner: &Arc<Inner>,
    id: TransferId,
    ident: &Ident,
    dir: &Path,
    send: &mut SendStream,
    recv: &mut RecvStream,
) -> Outcome {
    let Some(mut cancel) = inner.cancel_rx(id) else {
        return Outcome::Cancelled { by_peer: false };
    };
    let name = ident.name.clone();
    let size = ident.size;
    let refuse_and = |reason: &'static str, message: String| {
        (
            XferMsg::Refuse {
                reason: reason.into(),
                message: Some(message.clone()),
            },
            message,
        )
    };

    // 准备临时文件：能续传的读一遍已有部分算校验。
    let prep = {
        let dir = dir.to_path_buf();
        let ident = ident.clone();
        tokio::task::spawn_blocking(move || prepare(&dir, &ident))
    };
    let prep = tokio::select! {
        r = prep => r,
        _ = cancelled(&mut cancel) => {
            let _ = send.reset(stream_code::CANCELLED.into());
            return Outcome::Cancelled { by_peer: false };
        }
    };
    let mut prep = match prep {
        Ok(Ok(p)) => p,
        Ok(Err(PrepError::NoSpace { need, free })) => {
            let (m, text) = refuse_and(
                refuse::NO_SPACE,
                format!("需要 {}，只剩 {}", human_bytes(need), human_bytes(free)),
            );
            let _ = write_msg(send, &m).await;
            let _ = send.finish();
            return Outcome::Failed(format!("磁盘空间不够（{text}）"));
        }
        Ok(Err(PrepError::Io(e))) => {
            let (m, _) = refuse_and(refuse::IO, e.clone());
            let _ = write_msg(send, &m).await;
            let _ = send.finish();
            return Outcome::Failed(format!("没法保存到接收文件夹（{e}）"));
        }
        Err(e) => return Outcome::Failed(format!("出了意外（{e}）")),
    };
    let offset = prep.offset;
    let ready = XferMsg::Ready {
        offset,
        prefix: prep.prefix.map(|d| to_hex(&d)),
    };
    if let Err(e) = write_msg(send, &ready).await {
        return Outcome::Retry(e.to_string());
    }

    // 发送方核对后告诉从哪里开始。
    let start = tokio::select! {
        r = tokio::time::timeout(START_TIMEOUT, read_msg::<_, XferMsg>(recv)) => Some(r),
        _ = cancelled(&mut cancel) => None,
    };
    let Some(start) = start else {
        let _ = recv.stop(stream_code::CANCELLED.into());
        let _ = send.reset(stream_code::CANCELLED.into());
        return Outcome::Cancelled { by_peer: false };
    };
    let start = match start {
        Err(_) => return Outcome::Retry("对方迟迟没有开始".into()),
        Ok(Err(e)) => return stream_error(e),
        Ok(Ok(None)) => return Outcome::Retry("对方关闭了传输通道".into()),
        Ok(Ok(Some(XferMsg::Start { offset: s }))) if s == offset || s == 0 => s,
        Ok(Ok(Some(_))) => {
            let _ = send.reset(stream_code::FAILED.into());
            return Outcome::Failed("对方的请求看不懂，双方版本可能不一致".into());
        }
    };
    if start == 0 && offset > 0 {
        tracing::info!(
            "[文件] 「{name}」已收到的 {} 和对方的文件不一致，从头接收",
            human_bytes(offset)
        );
        let mut p = prep;
        let r = tokio::task::spawn_blocking(move || {
            p.file.set_len(0)?;
            p.file.seek(SeekFrom::Start(0))?;
            p.hasher = blake3::Hasher::new();
            partial::save_state(&p.state, &PartState::new(&p.ident, 0))?;
            Ok::<_, std::io::Error>(p)
        })
        .await;
        prep = match r {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => {
                let _ = send.reset(stream_code::FAILED.into());
                return Outcome::Failed(format!("写入文件失败：{e}"));
            }
            Err(e) => return Outcome::Failed(format!("出了意外（{e}）")),
        };
    } else if offset > 0 {
        tracing::info!(
            "[文件] 「{name}」接着上次收：已有 {}，核对一致",
            human_bytes(offset)
        );
    }
    inner.with_item(id, |it| {
        it.info.done = start;
        it.info.resumed_from = start;
    });
    inner.set_state(id, TransferState::Running);
    tracing::info!(
        "[文件] 开始接收「{name}」（{}）{}",
        human_bytes(size),
        if start > 0 {
            format!("，从 {} 处接着收", human_bytes(start))
        } else {
            String::new()
        }
    );
    let t0 = Instant::now();

    // 收数据：网络 → 写文件的线程。
    let (tmp, state_path) = (prep.tmp.clone(), prep.state.clone());
    let (data_tx, data_rx) = mpsc::channel::<Bytes>(8);
    let writer = tokio::task::spawn_blocking(move || write_file(prep, start, data_rx));
    let mut left = size - start;
    let mut got = start;
    let mut last_progress = Instant::now();
    let net = async {
        while left > 0 {
            let want = (left as usize).min(chunk_size());
            match recv.read_chunk(want).await {
                Ok(Some(b)) => {
                    left -= b.len() as u64;
                    got += b.len() as u64;
                    if data_tx.send(b).await.is_err() {
                        return Err(Outcome::Failed("写入文件失败".into()));
                    }
                    inner.progress(id, got);
                    if last_progress.elapsed() >= PROGRESS_EVERY {
                        last_progress = Instant::now();
                        write_msg(send, &XferMsg::Progress { received: got })
                            .await
                            .map_err(|e| Outcome::Retry(e.to_string()))?;
                    }
                }
                Ok(None) => return Err(Outcome::Retry("对方提前结束了".into())),
                Err(e) => return Err(stream_error(std::io::Error::from(e))),
            }
        }
        Ok(())
    };
    let r = tokio::select! {
        r = net => r,
        _ = cancelled(&mut cancel) => Err(Outcome::Cancelled { by_peer: false }),
    };
    if matches!(r, Err(Outcome::Cancelled { by_peer: false })) {
        let _ = recv.stop(stream_code::CANCELLED.into());
        let _ = send.reset(stream_code::CANCELLED.into());
    }
    drop(data_tx);
    let written = writer.await;
    let (hasher, file_err) = match written {
        Ok(w) => (w.hasher, w.error),
        Err(e) => return Outcome::Failed(format!("出了意外（{e}）")),
    };
    if let Some(e) = file_err {
        let _ = recv.stop(stream_code::FAILED.into());
        let _ = send.reset(stream_code::FAILED.into());
        return Outcome::Failed(format!("写入文件失败：{e}"));
    }
    if let Err(o) = r {
        return o;
    }

    // 核对整个文件。
    let done = tokio::select! {
        r = tokio::time::timeout(Duration::from_secs(60), read_msg::<_, XferMsg>(recv)) => r,
        _ = cancelled(&mut cancel) => {
            let _ = send.reset(stream_code::CANCELLED.into());
            return Outcome::Cancelled { by_peer: false };
        }
    };
    let their = match done {
        Ok(Ok(Some(XferMsg::Done { hash }))) => from_hex(&hash),
        Ok(Err(e)) => return stream_error(e),
        Err(_) => return Outcome::Retry("对方迟迟没有发校验值".into()),
        _ => return Outcome::Retry("对方提前结束了".into()),
    };
    let mine = *hasher.finalize().as_bytes();
    if their.as_deref() != Some(&mine[..]) {
        partial::remove(&tmp, &state_path);
        tracing::warn!("[文件] 「{name}」整个文件的校验没通过，已删除收到的内容");
        let _ = write_msg(send, &XferMsg::Corrupt).await;
        let _ = send.finish();
        return Outcome::Failed("文件校验没通过，已删掉收到的内容，请让对方重新发送".into());
    }
    let saved = {
        let (tmp, state_path) = (tmp.clone(), state_path.clone());
        let dir = dir.to_path_buf();
        let name = name.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<PathBuf> {
            let p = finalize(&tmp, &dir, &name)?;
            let _ = std::fs::remove_file(&state_path);
            if let Err(e) = sys::mark_from_network(&p) {
                tracing::info!("[文件] 没能给「{}」加上“来自网络”的标记：{e}", p.display());
            }
            Ok(p)
        })
        .await
    };
    let path = match saved {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            let _ = send.reset(stream_code::FAILED.into());
            return Outcome::Failed(format!("保存文件失败：{e}"));
        }
        Err(e) => return Outcome::Failed(format!("出了意外（{e}）")),
    };
    let final_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _ = write_msg(
        send,
        &XferMsg::Saved {
            name: final_name.clone(),
        },
    )
    .await;
    let _ = send.finish();
    let secs = t0.elapsed().as_secs_f64().max(1e-3);
    tracing::info!(
        "[文件] 收好了「{final_name}」（{}），校验一致；本次收了 {}，用时 {secs:.1} 秒，平均 {:.1} MB/s",
        human_bytes(size),
        human_bytes(size - start),
        (size - start) as f64 / secs / 1e6
    );
    inner.with_item(id, |it| {
        it.info.name = final_name;
        it.info.path = Some(path);
        it.key = None;
    });
    Outcome::Done
}

async fn cancelled(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// 打开临时文件（`fresh` 时新建或清空）。Unix 上不跟随符号链接：接收文件夹里即使有人放了同名的链接，
/// 也不会写到别处去。
fn open_part(path: &Path, fresh: bool) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(true);
    if fresh {
        o.create(true).truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW);
    }
    o.open(path)
}

/// 准备好的临时文件。
struct Prepared {
    ident: Ident,
    tmp: PathBuf,
    state: PathBuf,
    file: File,
    hasher: blake3::Hasher,
    offset: u64,
    prefix: Option<[u8; 32]>,
}

enum PrepError {
    NoSpace { need: u64, free: u64 },
    Io(String),
}

/// 在专用线程里：建好接收文件夹，决定从哪里开始，检查磁盘空间，打开（或新建）临时文件；
/// 续传时把已有的部分读一遍算校验。
fn prepare(dir: &Path, ident: &Ident) -> Result<Prepared, PrepError> {
    let io = |e: std::io::Error| PrepError::Io(e.to_string());
    std::fs::create_dir_all(dir).map_err(io)?;
    let (tmp, state) = ident.paths(dir);
    let plan = partial::plan_for(dir, ident);
    let offset = match plan {
        ResumePlan::Resume { offset } => offset,
        ResumePlan::Fresh { why } => {
            if let Some(w) = why {
                tracing::info!("[文件] 「{}」不能接着上次收（{w}），从头接收", ident.name);
            }
            0
        }
    };
    let need = ident.size - offset;
    if let Some(free) = sys::free_space(dir)
        && free < need.saturating_add(SPACE_MARGIN)
    {
        return Err(PrepError::NoSpace { need, free });
    }
    if offset == 0 {
        partial::remove(&tmp, &state);
        let file = open_part(&tmp, true).map_err(io)?;
        partial::save_state(&state, &PartState::new(ident, 0)).map_err(io)?;
        return Ok(Prepared {
            ident: ident.clone(),
            tmp,
            state,
            file,
            hasher: blake3::Hasher::new(),
            offset: 0,
            prefix: None,
        });
    }
    let mut file = open_part(&tmp, false).map_err(io)?;
    // 记录之后多写的部分不算数。
    file.set_len(offset).map_err(io)?;
    file.seek(SeekFrom::Start(0)).map_err(io)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; chunk_size()];
    let mut left = offset;
    while left > 0 {
        let want = (left as usize).min(buf.len());
        let n = file.read(&mut buf[..want]).map_err(io)?;
        if n == 0 {
            return Err(PrepError::Io("临时文件变短了".into()));
        }
        h.update(&buf[..n]);
        left -= n as u64;
    }
    let prefix = *h.clone().finalize().as_bytes();
    Ok(Prepared {
        ident: ident.clone(),
        tmp,
        state,
        file,
        hasher: h,
        offset,
        prefix: Some(prefix),
    })
}

struct Written {
    hasher: blake3::Hasher,
    error: Option<String>,
}

/// 在专用线程里写文件、算哈希；定期刷到磁盘并在状态文件里记下已经写好的位置。
fn write_file(mut p: Prepared, start: u64, mut rx: mpsc::Receiver<Bytes>) -> Written {
    let mut pos = start;
    let mut last_sync = Instant::now();
    let mut error = None;
    if let Err(e) = p.file.seek(SeekFrom::Start(start)) {
        error = Some(e.to_string());
    }
    while error.is_none() {
        let Some(b) = rx.blocking_recv() else { break };
        if let Err(e) = p.file.write_all(&b) {
            error = Some(e.to_string());
            break;
        }
        p.hasher.update(&b);
        pos += b.len() as u64;
        if last_sync.elapsed() >= SYNC_EVERY {
            last_sync = Instant::now();
            if p.file.sync_data().is_ok() {
                let _ = partial::save_state(&p.state, &PartState::new(&p.ident, pos));
            }
        }
    }
    // 结束（收完、断开、取消、出错）：把已经写好的刷到磁盘，记下位置，下次从这里接着收。
    if p.file.sync_data().is_ok() {
        let _ = partial::save_state(&p.state, &PartState::new(&p.ident, pos));
    }
    drop(p.file);
    Written {
        hasher: p.hasher,
        error,
    }
}
