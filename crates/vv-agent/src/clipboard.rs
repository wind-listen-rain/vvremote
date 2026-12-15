//! 剪贴板文字互通：会话进行中，一端复制的文字自动出现在另一端的剪贴板里（只传纯文字）。
//!
//! - 本机剪贴板怎么读写由应用提供（[`ClipboardAccess`]，测试里用假的）；这里只管什么时候读、发给谁、
//!   收到后要不要写。
//! - 只在至少有一个对方连着（控制通道建立、对方声明了 `clipboard_text`）时工作；最后一个对方断开后立即停止。
//! - 先看系统的“变更计数”（便宜，不读内容），计数变了才读一次内容；从不定时读内容。
//! - 防回声：收到对方的文字写进本机剪贴板后，记下写完时的计数，不把它当成“本机新复制的”再发回去；
//!   两端内容相同时不重复发送、不重复写入。
//! - 一台被控端同时连着几台主控端时：本机的变化发给所有开着同步的对方；任一对方发来的写进本机，不转给别的对方
//!   （写入后计数的变化被认作自己的写入，所以不会再发出去）。
//! - 开关：本机关掉时既不发也不收；对方关掉（`ClipboardMode { enabled: false }`）时不向它发。
//!   对方说开着之前一律当作关着。
//! - 大小上限 [`CLIPBOARD_MAX_BYTES`]；**剪贴板内容不写进日志**，只记长度。
//! - 读写剪贴板可能卡住（被别的程序占着，或系统弹出询问），所以全部在一个专用线程里做，不占界面线程和网络任务。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self as smpsc, RecvTimeoutError};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

pub use vv_proto::session::CLIPBOARD_MAX_BYTES;
use vv_proto::session::{CLIPBOARD_CHUNK_BYTES, CLIPBOARD_MAX_PARTS};

/// 一次读剪贴板的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipRead {
    /// 纯文字（可能为空）。
    Text(String),
    /// 剪贴板里不是文字（图片、文件等）或是空的。
    NotText,
    /// 密码管理器等标记为“不要被别的程序记录”的内容（macOS 的 `org.nspasteboard.ConcealedType`、
    /// Windows 的 `ExcludeClipboardContentFromMonitorProcessing` 等）：不同步。
    Concealed,
    /// 系统不允许本程序读取剪贴板（例如 macOS 的“粘贴”权限设成了拒绝）。
    Denied,
}

/// 本机剪贴板。三个方法都可能阻塞（几毫秒到更久），只会在专用线程里调用。
pub trait ClipboardAccess: Send + Sync + 'static {
    /// 系统的剪贴板变更计数（Windows 的 `GetClipboardSequenceNumber`、macOS 的 `changeCount`）。
    /// 只读计数、不读内容。不支持时返回 `None`：这时不监视本机的变化（只接收对方的文字）。
    fn change_count(&self) -> Option<u64>;
    /// 读剪贴板里的文字。读不到（例如被别的程序占着）时返回 `Err(原因)`，会稍后重试一两次。
    /// 返回的错误说明里不能带剪贴板内容。
    fn read_text(&self) -> Result<ClipRead, String>;
    /// 把文字放进剪贴板（替换原来的内容）。失败时返回 `Err(原因)`，会稍后重试一两次。
    fn write_text(&self, text: &str) -> Result<(), String>;
}

/// 读写失败时最多再试几次、隔多久。
const RETRIES: u32 = 2;
const RETRY_DELAY: Duration = Duration::from_millis(60);
/// 默认多久看一次变更计数。
pub const DEFAULT_POLL: Duration = Duration::from_millis(400);

/// 把剪贴板文字发给一个对方（控制通道实现它；测试里可以用假的）。
pub(crate) trait PeerSink: Send + Sync {
    /// 告诉对方本端是否开着同步。
    fn send_mode(&self, enabled: bool);
    /// 发一段文字（调用方已检查过大小）。
    fn send_text(&self, text: &str);
}

/// 文字的指纹（判断两端内容是否相同；不保存内容本身）。
type Digest = [u8; 32];

fn digest(text: &str) -> Digest {
    *blake3::hash(text.as_bytes()).as_bytes()
}

/// 本机复制了文字之后怎么办。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalOutcome {
    /// 发给对方。
    Send,
    /// 和两端已经一致的内容相同（例如刚由对方写进来的）：不发。
    Same,
    /// 空文字：不发。
    Empty,
    /// 太大（字节数）：不发。
    TooLarge(usize),
}

/// 收到对方的文字之后怎么办。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteOutcome {
    /// 写进本机剪贴板。
    Write,
    /// 本机已经是这段文字：不写。
    Same,
    Empty,
    TooLarge(usize),
}

/// 防回声、去重、大小上限的判断（纯逻辑，不碰真的剪贴板）。
#[derive(Debug, Default)]
pub(crate) struct SyncCore {
    /// 上次看到（或自己写入后）的变更计数。
    marker: Option<u64>,
    /// 确知两端剪贴板相同的那段文字的指纹。
    synced: Option<Digest>,
}

impl SyncCore {
    /// 开始（或重新开始）一次会话：记下当前计数作为起点，不读内容，之前复制的不发。
    pub fn baseline(&mut self, marker: Option<u64>) {
        self.marker = marker;
        self.synced = None;
    }

    /// 看到一个计数。返回 `true` 表示变了（本机有新内容，可能是别的程序写的）。
    pub fn observe(&mut self, marker: u64) -> bool {
        if self.marker == Some(marker) {
            return false;
        }
        self.marker = Some(marker);
        true
    }

    /// 计数变了但没有读内容（例如同步关着）：之后不能再假设两端相同。
    pub fn forget(&mut self) {
        self.synced = None;
    }

    /// 本机复制了文字。
    pub fn local_text(&mut self, text: &str) -> LocalOutcome {
        if text.is_empty() {
            self.synced = None;
            return LocalOutcome::Empty;
        }
        if text.len() > CLIPBOARD_MAX_BYTES {
            self.synced = None;
            return LocalOutcome::TooLarge(text.len());
        }
        let d = digest(text);
        if self.synced == Some(d) {
            return LocalOutcome::Same;
        }
        self.synced = Some(d);
        LocalOutcome::Send
    }

    /// 收到对方的文字。
    pub fn remote_text(&self, text: &str) -> RemoteOutcome {
        if text.is_empty() {
            return RemoteOutcome::Empty;
        }
        if text.len() > CLIPBOARD_MAX_BYTES {
            return RemoteOutcome::TooLarge(text.len());
        }
        if self.synced == Some(digest(text)) {
            return RemoteOutcome::Same;
        }
        RemoteOutcome::Write
    }

    /// 已把对方的文字写进本机剪贴板；`marker` 是写完时的计数（这次变化是自己造成的，不算本机新复制的）。
    pub fn wrote(&mut self, text: &str, marker: Option<u64>) {
        self.synced = Some(digest(text));
        if marker.is_some() {
            self.marker = marker;
        }
    }
}

/// 一段文字在 JSON 里转义之后占多少字节（与 serde_json 的转义规则一致）。
fn escaped_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\u{08}' | '\u{0c}' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// 把文字切成几段，每段转义后不超过 [`CLIPBOARD_CHUNK_BYTES`]（只在字符边界切）。空文字切成一段空的。
pub(crate) fn split_chunks(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut size = 0;
    for (i, c) in text.char_indices() {
        let n = escaped_len(c);
        if size + n > CLIPBOARD_CHUNK_BYTES {
            out.push(&text[start..i]);
            start = i;
            size = 0;
        }
        size += n;
    }
    out.push(&text[start..]);
    out
}

/// 把对方分段发来的文字拼起来。
#[derive(Debug, Default)]
pub(crate) struct Assembler {
    /// （编号, 共几段, 下一段的序号, 已拼好的文字）。
    cur: Option<(u64, u32, u32, String)>,
}

impl Assembler {
    /// 收到一段。拼完返回 `Some(Ok(文字))`；出错（缺段、太大、段数不对）返回 `Some(Err(原因))`，丢掉这段文字；
    /// 还没拼完返回 `None`。
    pub fn push(
        &mut self,
        id: u64,
        part: u32,
        parts: u32,
        text: String,
    ) -> Option<Result<String, String>> {
        if parts == 0 || parts > CLIPBOARD_MAX_PARTS || part >= parts {
            self.cur = None;
            return Some(Err(format!("段数不对（第 {part} 段，共 {parts} 段）")));
        }
        if part == 0 {
            self.cur = Some((id, parts, 0, String::new()));
        }
        let Some((cid, cparts, next, buf)) = self.cur.as_mut() else {
            return Some(Err("缺了开头的一段".into()));
        };
        if *cid != id || *cparts != parts || *next != part {
            self.cur = None;
            return Some(Err("中间缺了一段".into()));
        }
        if buf.len() + text.len() > CLIPBOARD_MAX_BYTES {
            self.cur = None;
            return Some(Err("超过 1 MB".into()));
        }
        buf.push_str(&text);
        *next += 1;
        if *next == parts {
            let (_, _, _, s) = self.cur.take().expect("上面刚取到");
            return Some(Ok(s));
        }
        None
    }
}

struct Peer {
    name: String,
    sink: Arc<dyn PeerSink>,
    /// 对方说过开着同步。
    wants: bool,
}

enum Cmd {
    /// 对方有变化（连上、断开）：重新看一下要不要开始/停止监视。
    Wake,
    /// 对方发来一段文字，写进本机剪贴板。
    Write { text: String, from: String },
}

struct Inner {
    access: Arc<dyn ClipboardAccess>,
    enabled: AtomicBool,
    peers: Mutex<BTreeMap<u64, Peer>>,
    next_peer: AtomicU64,
    /// 专用线程的指令通道（第一个对方连上时才启动线程）。
    tx: Mutex<Option<smpsc::Sender<Cmd>>>,
    poll: Duration,
}

/// 剪贴板文字同步。克隆开销很小；一个程序通常只建一个，被控端和主控端共用。
///
/// 交给 [`crate::HostConfig::clipboard`] / [`crate::ControllerConfig::clipboard`] 之后，对方连上时
/// 自动开始、断开时自动停止。
#[derive(Clone)]
pub struct ClipboardSync {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for ClipboardSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardSync")
            .field("enabled", &self.enabled())
            .field("peers", &self.inner.peers.lock().expect("锁中毒").len())
            .finish()
    }
}

impl ClipboardSync {
    /// `enabled` 是本机的开关（之后可以用 [`ClipboardSync::set_enabled`] 改）。
    pub fn new(access: Arc<dyn ClipboardAccess>, enabled: bool) -> Self {
        Self::with_poll(access, enabled, DEFAULT_POLL)
    }

    /// 同上，指定多久看一次变更计数（测试用更短的间隔）。
    pub fn with_poll(access: Arc<dyn ClipboardAccess>, enabled: bool, poll: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                access,
                enabled: AtomicBool::new(enabled),
                peers: Mutex::new(BTreeMap::new()),
                next_peer: AtomicU64::new(1),
                tx: Mutex::new(None),
                poll,
            }),
        }
    }

    /// 本机是否开着同步。
    pub fn enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::SeqCst)
    }

    /// 打开或关闭本机的同步（立即告诉已连着的对方）。
    pub fn set_enabled(&self, on: bool) {
        if self.inner.enabled.swap(on, Ordering::SeqCst) == on {
            return;
        }
        let sinks: Vec<Arc<dyn PeerSink>> = self
            .inner
            .peers
            .lock()
            .expect("锁中毒")
            .values()
            .map(|p| p.sink.clone())
            .collect();
        if !sinks.is_empty() {
            tracing::info!(
                "[剪贴板] 本机{}了剪贴板同步，已告诉对方",
                if on { "打开" } else { "关闭" }
            );
        }
        for s in sinks {
            s.send_mode(on);
        }
        self.cmd(Cmd::Wake);
    }

    /// 正连着、并且开着同步的对方有几个（测试和界面用）。
    pub fn active_peers(&self) -> usize {
        self.inner
            .peers
            .lock()
            .expect("锁中毒")
            .values()
            .filter(|p| p.wants)
            .count()
    }

    /// 一个对方连上了（控制通道已建立，对方声明了剪贴板功能）。返回编号，断开时交给 [`Self::remove_peer`]。
    pub(crate) fn add_peer(&self, name: &str, sink: Arc<dyn PeerSink>) -> u64 {
        let key = self.inner.next_peer.fetch_add(1, Ordering::Relaxed);
        sink.send_mode(self.enabled());
        self.inner.peers.lock().expect("锁中毒").insert(
            key,
            Peer {
                name: name.to_string(),
                sink,
                wants: false,
            },
        );
        self.cmd(Cmd::Wake);
        key
    }

    /// 一个对方断开了。
    pub(crate) fn remove_peer(&self, key: u64) {
        let gone = self.inner.peers.lock().expect("锁中毒").remove(&key);
        if gone.is_some() {
            self.cmd(Cmd::Wake);
        }
    }

    /// 对方告诉了它的开关。
    pub(crate) fn set_peer_mode(&self, key: u64, wants: bool) {
        let mut peers = self.inner.peers.lock().expect("锁中毒");
        if let Some(p) = peers.get_mut(&key)
            && p.wants != wants
        {
            p.wants = wants;
            tracing::info!(
                "[剪贴板] 「{}」{}剪贴板同步",
                p.name,
                if wants { "开着" } else { "关掉了" }
            );
        }
    }

    /// 对方发来一段（已拼好的）文字。本机关着同步时丢掉。
    pub(crate) fn on_remote_text(&self, key: u64, text: String) {
        let from = match self.inner.peers.lock().expect("锁中毒").get(&key) {
            Some(p) => p.name.clone(),
            None => return,
        };
        if !self.enabled() {
            tracing::debug!(
                "[剪贴板] 本机关着同步，丢掉「{from}」发来的文字（{} 字节）",
                text.len()
            );
            return;
        }
        self.cmd(Cmd::Write { text, from });
    }

    /// 发指令给专用线程（没有就先启动它）。
    fn cmd(&self, c: Cmd) {
        let mut tx = self.inner.tx.lock().expect("锁中毒");
        if tx.is_none() {
            let (t, rx) = smpsc::channel();
            let weak = Arc::downgrade(&self.inner);
            let spawned = std::thread::Builder::new()
                .name("vv-clipboard".into())
                .spawn(move || worker(weak, rx));
            if let Err(e) = spawned {
                tracing::warn!("[剪贴板] 无法启动剪贴板线程：{e}，这次不同步");
                return;
            }
            *tx = Some(t);
        }
        if let Some(t) = tx.as_ref() {
            let _ = t.send(c);
        }
    }
}

impl Inner {
    fn has_peers(&self) -> bool {
        !self.peers.lock().expect("锁中毒").is_empty()
    }

    /// 开着同步的对方（名字、发送端）。
    fn wanting(&self) -> Vec<(String, Arc<dyn PeerSink>)> {
        self.peers
            .lock()
            .expect("锁中毒")
            .values()
            .filter(|p| p.wants)
            .map(|p| (p.name.clone(), p.sink.clone()))
            .collect()
    }
}

/// 失败时稍等再试几次。
fn with_retries<T>(mut f: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    let mut last = String::new();
    for i in 0..=RETRIES {
        if i > 0 {
            std::thread::sleep(RETRY_DELAY);
        }
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// 专用线程：有对方连着时每隔 `poll` 看一次变更计数，计数变了才读内容；处理对方发来的文字。
/// `Inner` 没了（所有 [`ClipboardSync`] 都丢掉了）时退出。
fn worker(weak: Weak<Inner>, rx: smpsc::Receiver<Cmd>) {
    let mut core = SyncCore::default();
    let mut active = false;
    // 这次会话里是否已经说过“系统不允许读取”（只说一次）。
    let mut denied_said = false;
    loop {
        let r = if active {
            let poll = match weak.upgrade() {
                Some(i) => i.poll,
                None => return,
            };
            rx.recv_timeout(poll)
        } else {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        let Some(inner) = weak.upgrade() else { return };
        let tick = match r {
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => true,
            Ok(Cmd::Wake) => false,
            Ok(Cmd::Write { text, from }) => {
                apply_remote(&inner, &mut core, &text, &from);
                false
            }
        };
        let now = inner.has_peers();
        if now && !active {
            core.baseline(inner.access.change_count());
            denied_said = false;
            tracing::info!(
                "[剪贴板] 对方已连上，开始同步剪贴板文字（本机{}）",
                if inner.enabled.load(Ordering::SeqCst) {
                    "开着同步"
                } else {
                    "关着同步"
                }
            );
        } else if !now && active {
            core.baseline(None);
            tracing::info!("[剪贴板] 对方都已断开，停止同步剪贴板");
        }
        active = now;
        if active && tick {
            check_local(&inner, &mut core, &mut denied_said);
        }
    }
}

/// 看本机剪贴板有没有新复制的文字，有就发给开着同步的对方。
fn check_local(inner: &Inner, core: &mut SyncCore, denied_said: &mut bool) {
    let Some(marker) = inner.access.change_count() else {
        return;
    };
    if !core.observe(marker) {
        return;
    }
    let peers = inner.wanting();
    if !inner.enabled.load(Ordering::SeqCst) || peers.is_empty() {
        // 不同步时不读内容（少读一次，也就少一次系统询问）。
        core.forget();
        return;
    }
    let read = match with_retries(|| inner.access.read_text()) {
        Ok(r) => r,
        Err(e) => {
            core.forget();
            tracing::info!("[剪贴板] 读取本机剪贴板失败（{e}），这次放弃");
            return;
        }
    };
    let text = match read {
        ClipRead::Text(t) => t,
        ClipRead::NotText => {
            core.forget();
            return;
        }
        ClipRead::Concealed => {
            core.forget();
            tracing::info!(
                "[剪贴板] 本机复制的内容被标记为保密（例如密码管理器里的密码），没有同步"
            );
            return;
        }
        ClipRead::Denied => {
            core.forget();
            if !*denied_said {
                *denied_said = true;
                tracing::info!(
                    "[剪贴板] 系统不允许 vv远程 读取剪贴板，本机复制的文字不会发给对方（对方复制的照样能粘贴到本机）"
                );
            }
            return;
        }
    };
    match core.local_text(&text) {
        LocalOutcome::Send => {
            let names: Vec<String> = peers.iter().map(|(n, _)| format!("「{n}」")).collect();
            for (_, s) in &peers {
                s.send_text(&text);
            }
            tracing::info!(
                "[剪贴板] 本机复制的文字（{} 字节）已发给{}",
                text.len(),
                names.join("")
            );
        }
        LocalOutcome::TooLarge(n) => tracing::info!(
            "[剪贴板] 本机复制的文字有 {n} 字节，超过上限 {} 字节，没有同步",
            CLIPBOARD_MAX_BYTES
        ),
        LocalOutcome::Same | LocalOutcome::Empty => {}
    }
}

/// 把对方发来的文字写进本机剪贴板。
fn apply_remote(inner: &Inner, core: &mut SyncCore, text: &str, from: &str) {
    if !inner.enabled.load(Ordering::SeqCst) {
        return;
    }
    match core.remote_text(text) {
        RemoteOutcome::Write => match with_retries(|| inner.access.write_text(text)) {
            Ok(()) => {
                core.wrote(text, inner.access.change_count());
                tracing::info!(
                    "[剪贴板] 已把「{from}」复制的文字（{} 字节）放进本机剪贴板",
                    text.len()
                );
            }
            Err(e) => {
                core.forget();
                tracing::info!(
                    "[剪贴板] 没能把「{from}」复制的文字放进本机剪贴板（{e}），这次放弃"
                );
            }
        },
        RemoteOutcome::TooLarge(n) => {
            tracing::info!("[剪贴板] 「{from}」发来的文字有 {n} 字节，超过上限，没有写入")
        }
        RemoteOutcome::Same | RemoteOutcome::Empty => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_dedupes_and_prevents_echo() {
        let mut c = SyncCore::default();
        c.baseline(Some(10));
        // 计数没变：不处理。
        assert!(!c.observe(10));
        // 本机复制了 A：发。
        assert!(c.observe(11));
        assert_eq!(c.local_text("A"), LocalOutcome::Send);
        // 对方把同样的 A 发回来（例如对方那边又复制了一次同样的内容）：不写。
        assert_eq!(c.remote_text("A"), RemoteOutcome::Same);
        // 对方发来 B：写，写完计数变成 12，被认作自己的写入。
        assert_eq!(c.remote_text("B"), RemoteOutcome::Write);
        c.wrote("B", Some(12));
        assert!(!c.observe(12), "自己写入造成的计数变化不算本机新复制的");
        // 万一计数没对上（别的程序在中间又写了一次），读到的仍是 B：内容相同，不发回去。
        assert!(c.observe(13));
        assert_eq!(c.local_text("B"), LocalOutcome::Same);
        // 本机复制了图片（不是文字）：之后对方再发 B 也要写（本机已经不是 B 了）。
        assert!(c.observe(14));
        c.forget();
        assert_eq!(c.remote_text("B"), RemoteOutcome::Write);
        // 空文字、太大的不发不写。
        assert_eq!(c.local_text(""), LocalOutcome::Empty);
        let big = "x".repeat(CLIPBOARD_MAX_BYTES + 1);
        assert_eq!(
            c.local_text(&big),
            LocalOutcome::TooLarge(CLIPBOARD_MAX_BYTES + 1)
        );
        assert_eq!(
            c.remote_text(&big),
            RemoteOutcome::TooLarge(CLIPBOARD_MAX_BYTES + 1)
        );
        let edge = "x".repeat(CLIPBOARD_MAX_BYTES);
        assert_eq!(c.local_text(&edge), LocalOutcome::Send);
        // 重新开始一次会话：之前的“两端一致”作废。
        c.baseline(Some(100));
        assert_eq!(c.remote_text(&edge), RemoteOutcome::Write);
    }

    #[test]
    fn chunks_fit_and_reassemble() {
        let samples = [
            String::new(),
            "a".into(),
            "中文".repeat(10_000),
            "\u{1}".repeat(5000),
            "\"\\\n".repeat(9000),
            "😀a\u{2}".repeat(40_000),
        ];
        for s in &samples {
            let parts = split_chunks(s);
            assert_eq!(parts.concat(), *s);
            for p in &parts {
                let json = serde_json::to_string(p).unwrap();
                assert!(json.len() - 2 <= CLIPBOARD_CHUNK_BYTES, "{}", json.len());
            }
            let n = parts.len() as u32;
            let mut a = Assembler::default();
            let mut got = None;
            for (i, p) in parts.iter().enumerate() {
                let r = a.push(9, i as u32, n, p.to_string());
                if i + 1 < parts.len() {
                    assert!(r.is_none());
                } else {
                    got = r;
                }
            }
            assert_eq!(got, Some(Ok(s.clone())));
        }
        // 1 MB 的“最坏”文字也不超过段数上限。
        let worst = "\u{1}".repeat(CLIPBOARD_MAX_BYTES);
        assert!(split_chunks(&worst).len() <= CLIPBOARD_MAX_PARTS as usize);
    }

    #[test]
    fn assembler_rejects_bad_sequences() {
        let mut a = Assembler::default();
        assert!(
            matches!(a.push(1, 1, 3, "x".into()), Some(Err(_))),
            "没有开头"
        );
        assert!(a.push(1, 0, 3, "a".into()).is_none());
        assert!(
            matches!(a.push(1, 2, 3, "c".into()), Some(Err(_))),
            "跳过了一段"
        );
        // 出错后要从头开始。
        assert!(matches!(a.push(1, 1, 3, "b".into()), Some(Err(_))));
        // 新的一段文字开头会替换没拼完的。
        assert!(a.push(1, 0, 2, "a".into()).is_none());
        assert!(a.push(2, 0, 2, "x".into()).is_none());
        assert_eq!(a.push(2, 1, 2, "y".into()), Some(Ok("xy".into())));
        assert!(matches!(a.push(3, 0, 0, String::new()), Some(Err(_))));
        assert!(matches!(
            a.push(3, 0, CLIPBOARD_MAX_PARTS + 1, String::new()),
            Some(Err(_))
        ));
        // 拼起来超过上限。
        let half = "x".repeat(CLIPBOARD_MAX_BYTES / 2 + 1);
        assert!(a.push(4, 0, 2, half.clone()).is_none());
        assert!(matches!(a.push(4, 1, 2, half), Some(Err(_))));
    }

    // ---------------------------------------------------------------- 用假剪贴板测整个同步流程

    /// 假剪贴板：记下读写和看计数的次数，可以模拟“被占用”“保密内容”“系统不允许读取”。
    #[derive(Default)]
    pub(crate) struct Fake {
        st: Mutex<FakeState>,
    }

    #[derive(Default)]
    struct FakeState {
        count: u64,
        text: Option<String>,
        concealed: bool,
        denied: bool,
        /// 接下来这么多次读取失败（被别的程序占着）。
        busy_reads: u32,
        counts: u32,
        reads: u32,
        writes: u32,
    }

    impl Fake {
        fn user_copy(&self, t: Option<&str>) {
            let mut s = self.st.lock().unwrap();
            s.count += 1;
            s.text = t.map(str::to_string);
        }
        fn with(&self, f: impl FnOnce(&mut FakeState)) {
            f(&mut self.st.lock().unwrap())
        }
        fn text(&self) -> Option<String> {
            self.st.lock().unwrap().text.clone()
        }
        fn reads(&self) -> u32 {
            self.st.lock().unwrap().reads
        }
        fn writes(&self) -> u32 {
            self.st.lock().unwrap().writes
        }
        fn counts(&self) -> u32 {
            self.st.lock().unwrap().counts
        }
    }

    impl ClipboardAccess for Fake {
        fn change_count(&self) -> Option<u64> {
            let mut s = self.st.lock().unwrap();
            s.counts += 1;
            Some(s.count)
        }
        fn read_text(&self) -> Result<ClipRead, String> {
            let mut s = self.st.lock().unwrap();
            s.reads += 1;
            if s.busy_reads > 0 {
                s.busy_reads -= 1;
                return Err("被占用".into());
            }
            if s.denied {
                return Ok(ClipRead::Denied);
            }
            if s.concealed {
                return Ok(ClipRead::Concealed);
            }
            Ok(match &s.text {
                Some(t) => ClipRead::Text(t.clone()),
                None => ClipRead::NotText,
            })
        }
        fn write_text(&self, text: &str) -> Result<(), String> {
            let mut s = self.st.lock().unwrap();
            s.writes += 1;
            s.count += 1;
            s.text = Some(text.to_string());
            Ok(())
        }
    }

    /// 假的对方：记下收到的开关和文字。
    #[derive(Default)]
    struct Rec {
        modes: Mutex<Vec<bool>>,
        texts: Mutex<Vec<String>>,
    }

    impl PeerSink for Rec {
        fn send_mode(&self, enabled: bool) {
            self.modes.lock().unwrap().push(enabled);
        }
        fn send_text(&self, text: &str) {
            self.texts.lock().unwrap().push(text.to_string());
        }
    }

    impl Rec {
        fn texts(&self) -> Vec<String> {
            self.texts.lock().unwrap().clone()
        }
    }

    const POLL: Duration = Duration::from_millis(15);

    fn wait(what: &str, f: impl Fn() -> bool) {
        let t = std::time::Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(5), "等待“{what}”超时");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// 等专用线程把前面的事做完（多看几次计数）。
    fn settle(fake: &Fake) {
        let n = fake.counts();
        wait("剪贴板线程再看几次计数", || {
            fake.counts() >= n + 3
        });
    }

    fn setup(enabled: bool) -> (Arc<Fake>, ClipboardSync) {
        let fake = Arc::new(Fake::default());
        fake.user_copy(Some("连上之前复制的"));
        let sync = ClipboardSync::with_poll(fake.clone(), enabled, POLL);
        (fake, sync)
    }

    #[test]
    fn local_copies_go_to_peers_that_want_them() {
        let (fake, sync) = setup(true);
        let a = Arc::new(Rec::default());
        let b = Arc::new(Rec::default());
        let ka = sync.add_peer("甲", a.clone());
        let kb = sync.add_peer("乙", b.clone());
        // 连上时立即告诉对方本机开着。
        assert_eq!(*a.modes.lock().unwrap(), vec![true]);
        sync.set_peer_mode(ka, true);
        settle(&fake);
        // 连上之前复制的不发；计数没变时不读内容。
        assert_eq!(fake.reads(), 0);
        assert!(a.texts().is_empty());
        fake.user_copy(Some("第一段"));
        wait("甲收到", || a.texts() == ["第一段"]);
        settle(&fake);
        assert_eq!(fake.reads(), 1, "计数变一次只读一次");
        assert!(b.texts().is_empty(), "乙没说开着，不发给它");
        // 乙也开着了：两台都发。
        sync.set_peer_mode(kb, true);
        fake.user_copy(Some("第二段"));
        wait("两台都收到", || {
            a.texts().len() == 2 && b.texts() == ["第二段"]
        });
        // 同样的内容再复制一次：不重复发。
        fake.user_copy(Some("第二段"));
        settle(&fake);
        assert_eq!(a.texts().len(), 2);
        // 复制了图片（不是文字）、空文字：不发。
        fake.user_copy(None);
        fake.user_copy(Some(""));
        settle(&fake);
        assert_eq!(a.texts().len(), 2);
        // 乙关掉了同步：只发给甲。
        sync.set_peer_mode(kb, false);
        fake.user_copy(Some("第三段"));
        wait("甲收到第三段", || a.texts().len() == 3);
        settle(&fake);
        assert_eq!(b.texts(), ["第二段"]);
        assert_eq!(sync.active_peers(), 1);
    }

    #[test]
    fn remote_text_is_written_without_echo_or_forwarding() {
        let (fake, sync) = setup(true);
        let a = Arc::new(Rec::default());
        let b = Arc::new(Rec::default());
        let ka = sync.add_peer("甲", a.clone());
        let kb = sync.add_peer("乙", b.clone());
        sync.set_peer_mode(ka, true);
        sync.set_peer_mode(kb, true);
        sync.on_remote_text(ka, "甲复制的".into());
        wait("写进本机", || {
            fake.text().as_deref() == Some("甲复制的")
        });
        settle(&fake);
        settle(&fake);
        assert!(a.texts().is_empty(), "不发回给甲");
        assert!(b.texts().is_empty(), "也不转给乙");
        assert_eq!(fake.reads(), 0, "自己写入造成的变化不用读");
        // 乙发来一样的内容：本机已经是它了，不再写。
        sync.on_remote_text(kb, "甲复制的".into());
        settle(&fake);
        assert_eq!(fake.writes(), 1);
        // 本机用户又复制了同样的文字（计数变了、内容没变）：两端已经一样，不发。
        fake.user_copy(Some("甲复制的"));
        settle(&fake);
        assert!(a.texts().is_empty() && b.texts().is_empty());
        // 已经断开的对方发来的（编号不认识）：不写。
        sync.remove_peer(kb);
        sync.on_remote_text(kb, "乙断开后".into());
        settle(&fake);
        assert_eq!(fake.writes(), 1);
    }

    #[test]
    fn switched_off_means_neither_send_nor_receive() {
        let (fake, sync) = setup(false);
        let a = Arc::new(Rec::default());
        let ka = sync.add_peer("甲", a.clone());
        assert_eq!(*a.modes.lock().unwrap(), vec![false]);
        sync.set_peer_mode(ka, true);
        fake.user_copy(Some("关着时复制的"));
        sync.on_remote_text(ka, "关着时收到的".into());
        settle(&fake);
        assert!(a.texts().is_empty());
        assert_eq!((fake.reads(), fake.writes()), (0, 0), "关着时不读也不写");
        // 打开：告诉对方；关着期间复制的不补发。
        sync.set_enabled(true);
        assert_eq!(*a.modes.lock().unwrap(), vec![false, true]);
        settle(&fake);
        assert!(a.texts().is_empty());
        fake.user_copy(Some("打开后复制的"));
        wait("甲收到", || a.texts() == ["打开后复制的"]);
        sync.set_enabled(false);
        assert_eq!(*a.modes.lock().unwrap(), vec![false, true, false]);
    }

    #[test]
    fn concealed_denied_large_and_busy_contents() {
        let (fake, sync) = setup(true);
        let a = Arc::new(Rec::default());
        let ka = sync.add_peer("甲", a.clone());
        sync.set_peer_mode(ka, true);
        settle(&fake);
        fake.with(|s| s.concealed = true);
        fake.user_copy(Some("密码"));
        settle(&fake);
        fake.with(|s| {
            s.concealed = false;
            s.denied = true;
        });
        fake.user_copy(Some("不让读"));
        settle(&fake);
        fake.with(|s| s.denied = false);
        fake.user_copy(Some(&"x".repeat(CLIPBOARD_MAX_BYTES + 1)));
        settle(&fake);
        assert!(a.texts().is_empty());
        // 被占用两次，第三次读到：照常发。
        fake.with(|s| s.busy_reads = 2);
        let r0 = fake.reads();
        fake.user_copy(Some("占用后读到"));
        wait("甲收到", || a.texts() == ["占用后读到"]);
        assert_eq!(fake.reads() - r0, 3);
        // 一直被占用：试三次就放弃这一回，不会一直重试。
        fake.with(|s| s.busy_reads = 100);
        let r0 = fake.reads();
        fake.user_copy(Some("读不到"));
        settle(&fake);
        settle(&fake);
        assert_eq!(fake.reads() - r0, 3);
        assert_eq!(a.texts().len(), 1);
    }

    #[test]
    fn stops_watching_when_peers_leave() {
        let (fake, sync) = setup(true);
        let a = Arc::new(Rec::default());
        let ka = sync.add_peer("甲", a.clone());
        sync.set_peer_mode(ka, true);
        settle(&fake);
        sync.remove_peer(ka);
        // 停下来之后不再看计数，更不读内容。
        std::thread::sleep(POLL * 4);
        let n = fake.counts();
        fake.user_copy(Some("断开后复制的"));
        std::thread::sleep(POLL * 10);
        assert_eq!(fake.counts(), n);
        assert_eq!(fake.reads(), 0);
        assert!(a.texts().is_empty());
        // 再连上：重新开始（断开期间复制的不发）。
        let kb = sync.add_peer("乙", a.clone());
        sync.set_peer_mode(kb, true);
        settle(&fake);
        assert!(a.texts().is_empty());
        fake.user_copy(Some("又连上后复制的"));
        wait("收到", || a.texts() == ["又连上后复制的"]);
    }
}
