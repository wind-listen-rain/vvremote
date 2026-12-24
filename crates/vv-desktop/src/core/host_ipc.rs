//! 后台服务方式：“允许控制本机”（被控）这一半跑在另一个进程里（`vvremote --headless host-service`），
//! 界面进程经本机通道看它的状态、给它发命令。
//!
//! 将来在 Windows 上，后台进程由系统服务以 SYSTEM 身份拉起、运行在当前控制台会话里（这样锁屏、用户账户
//! 控制确认框、登录界面也能被控制）；通道另一头是普通用户的界面进程。所以本模块按“通道上的输入一律不可信”来写：
//!
//! - 一行一个 JSON（UTF-8，`\n` 结尾），单行最长 [`MAX_LINE`]；超长时回一句错误并断开这一个连接，
//!   不是合法 JSON、不认识的命令都回错误并继续服务。解析绝不 panic（有模糊测试）。
//! - 任何命令都不能让调用方指定“后台进程去读、写、执行的路径”，也不能传入任意的 Sunshine 配置项。
//!   推来的设置只采用被控相关的几个字段（见 `Settings::adopt_pushed`），接收目录固定为 `<数据目录>/received`，
//!   后台进程不提供“主动给对方发文件”的任何入口。导入身份只接受三样内容，按内容校验，由后台进程自己决定写到哪里。
//! - Unix 上通道是 0600 的 Unix 域套接字（另外核对对方进程的用户）；Windows 上是命名管道，默认只允许当前用户
//!   和 SYSTEM；完整安装时后台进程以 SYSTEM 身份运行，用 [`IpcSecurity::Sddl`] 只放行 SYSTEM、Administrators
//!   和安装它的那个账号（见 `core::winsvc::pipe_sddl`），界面连上后先核对管道的所有者（防冒充，见 [`ConnectOptions`]）。
//!
//! 协议（版本 [`PROTOCOL_VERSION`]）：
//!
//! - 连上后服务端先发 `{"type":"hello","protocol":1,"version":"0.4.0","blank_identity":false,"features":["export_logs"]}`，
//!   客户端回 `{"type":"hello","protocol":1,"version":"0.4.0"}`。`features` 是后来加的可选字段（旧的后台进程没有），
//!   列出旧版本没有的命令，界面据此判断能不能用（见 [`FEATURE_EXPORT_LOGS`]）；只加命令、不改已有消息的形状，
//!   所以协议版本不变。任何一方发现协议版本不对，都发一条
//!   `{"type":"error","message":"…"}`（服务端）或给出本地错误（客户端），然后断开。
//! - 服务端 → 客户端：`state`（完整的被控状态快照 [`HostSnapshot`]，刚连上时立刻发一条，之后有变化就发，最多
//!   每 100 毫秒一条）、`reply`（命令的回答）、`toast`（一次性的提示，例如“已移除「某某」”）、`error`。
//! - 客户端 → 服务端：`{"type":"cmd","id":7,"cmd":{"name":"set_host_enabled","on":true}}`，每条都有一个
//!   `{"type":"reply","id":7,"ok":true}` 或 `{"type":"reply","id":7,"ok":false,"error":"能直接显示给用户的中文原因"}`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use super::app::{Core, Inner};
use super::settings::{HostSettings, Settings};
use super::state::{HostPhase, HostServiceView, HostView, ServerPhase, ServerView};

/// 通道协议的版本。改了消息的形状（不是只加可选字段）时加一。
pub const PROTOCOL_VERSION: u32 = 1;

/// 后台进程支持 [`Command::ExportLogs`]（2026-12-16 加的）。
pub const FEATURE_EXPORT_LOGS: &str = "export_logs";

/// 本版本的后台进程支持的可选命令。
pub fn server_features() -> Vec<String> {
    vec![FEATURE_EXPORT_LOGS.to_string()]
}

/// 单行最长多少字节（超过就断开这一个连接）。
pub const MAX_LINE: usize = 1 << 20;

/// 后台进程收别人发到本机的文件的位置（数据目录下的这个文件夹，不可配置）。
pub const RECEIVE_SUBDIR: &str = "received";

/// Windows 上默认的命名管道名。
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\vvremote-host";

/// Unix 上默认的套接字文件名（在后台进程的数据目录里）。
pub const DEFAULT_SOCKET_FILE: &str = "host.sock";

/// 连不上后台进程时界面上被控卡片显示的话。
pub const SERVICE_DOWN: &str = "后台服务没有在运行，“允许控制本机”暂时用不了。程序每隔几秒会自动重新连接；一直这样的话，请重新启动电脑，或重新安装 vv远程。";

/// 完整安装时，当前 Windows 账号不是安装 vv远程 的那个账号：通道拒绝了它。
pub const NOT_OWNER: &str = "这台电脑的“允许控制本机”由安装 vv远程 的那个 Windows 账号管理，当前账号不能查看或更改它。用这台电脑控制别的电脑不受影响。";

/// 完整安装时，连上的命名管道不是后台服务建的（所有者不是 SYSTEM 或 Administrators）。
pub const IMPOSTOR: &str = "本机通道的另一头不是 vv远程 的后台服务（可能有别的程序在冒充），已经断开，没有发送任何内容。请重新启动电脑；一直这样的话，请重新安装 vv远程。";

/// 后台进程是旧版本，没有导出日志的命令。
pub const OLD_SERVICE_NO_EXPORT: &str = "后台服务的版本较旧，不能导出它那边的日志（请把 vv远程 重新安装成同一个版本）。下面只有界面这边的日志。";

/// 后台服务方式下，不能从界面给连着本机的设备发文件时的说明。
pub const REMOTE_NO_SEND: &str = "现在“允许控制本机”由后台服务负责，不能从这里给连着本机的设备发文件（对方可以照常把文件发过来）。";

/// 一次命令最多等多久回答。
const CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// 握手最多等多久。
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// 状态快照最多多久发一次。
const STATE_INTERVAL: Duration = Duration::from_millis(100);

/// 没有界面连着时产生的一次性提示，最多留多久。
const TOAST_KEEP: Duration = Duration::from_secs(600);

/// 完整安装后第一次运行：原来在界面进程里的内置服务器改由后台服务运行，访问密钥是新的。
pub const SERVER_MOVED: &str = "这台电脑当服务器的工作已经交给后台服务。访问密钥换了新的，以前发出去的连接码不能用了：请点右上角的“添加设备”，给其它设备重新发一次连接码。";

/// 通道上传来的文字参数最长多少（对外地址、身份标识等）。
const ARG_TEXT_MAX: usize = 4096;

/// 后台被控进程里是否读“开发用的环境变量覆盖项”（`VV_SUNSHINE_CONF_EXTRA`、`VV_SUNSHINE`、`VV_TEST_KEYMAP_SWAP`）。
///
/// 后台被控进程（`host_service`）的发布版一律不读：它将来以 SYSTEM 身份运行，Sunshine 的配置、要运行哪个
/// 程序只能由程序自己按固定逻辑决定，不能留“从环境变量读额外配置”的口子。调试版（开发和测试）照读。
/// 普通的界面进程、无界面模式不受影响。
pub fn env_overrides_allowed(host_service: bool, debug_build: bool) -> bool {
    !host_service || debug_build
}

// ---------------------------------------------------------------------------------------------
// 地址

/// 通道地址：Unix 上是套接字文件的路径，Windows 上是命名管道名（`\\.\pipe\…`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcAddr(String);

impl IpcAddr {
    /// 默认地址：Unix 上是 `<数据目录>/host.sock`，Windows 上是 [`DEFAULT_PIPE_NAME`]。
    pub fn default_for(data_dir: &Path) -> Self {
        if cfg!(windows) {
            Self(DEFAULT_PIPE_NAME.to_string())
        } else {
            Self(data_dir.join(DEFAULT_SOCKET_FILE).display().to_string())
        }
    }

    /// 命令行里写的地址。Windows 上只写名字时补上 `\\.\pipe\`。
    pub fn parse(s: &str) -> Self {
        let s = s.trim();
        if cfg!(windows) && !s.to_ascii_lowercase().starts_with(r"\\.\pipe\") {
            Self(format!(r"\\.\pipe\{s}"))
        } else {
            Self(s.to_string())
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for IpcAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 谁能连通道（只在 Windows 上有意义；Unix 上套接字总是 0600，另外只接受同一用户或 root 的进程）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum IpcSecurity {
    /// 只允许当前用户和 SYSTEM。
    #[default]
    CurrentUser,
    /// 用这段 SDDL 描述的安全描述符（第二段的 Windows 服务外壳用：后台进程是 SYSTEM，要放行的是交互登录的用户）。
    Sddl(String),
}

// ---------------------------------------------------------------------------------------------
// 协议

/// 状态快照：界面显示被控卡片、内置服务器、设置里被控那几项所需的全部内容。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HostSnapshot {
    pub host: HostView,
    pub builtin: ServerView,
    /// 被控相关的设置（以后台进程为准，界面照抄）。
    pub settings: HostSettings,
    /// 本机名称（设置里没填时是计算机名）。
    pub device_name: String,
    /// 别人发到本机的文件放在哪里（后台进程固定的位置，只用来显示和打开）。
    pub receive_dir: String,
    /// 本机网络是否容易直连的一句话（后台进程判断出来之后才有）。
    pub local_net: Option<String>,
}

impl HostSnapshot {
    fn of(st: &super::state::CoreState, receive_dir: &Path) -> Self {
        Self {
            host: st.host.clone(),
            builtin: st.builtin.clone(),
            settings: st.settings.host_part(),
            device_name: st.device_name.clone(),
            receive_dir: receive_dir.display().to_string(),
            local_net: st.local_net.clone(),
        }
    }
}

/// 服务端 → 客户端。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Hello {
        protocol: u32,
        /// 程序版本。
        version: String,
        /// 后台进程的数据目录里还没有被控身份，而且“允许控制本机”没在运行（可以导入身份）。
        blank_identity: bool,
        /// 支持的可选命令（后来加的字段；旧的后台进程不发，按空的处理）。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
    },
    State {
        state: Box<HostSnapshot>,
    },
    Reply {
        id: u64,
        ok: bool,
        /// 失败时：能直接显示给用户的中文原因。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// 成功时的结果（例如连接码、端口）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<serde_json::Value>,
    },
    /// 一次性的提示（界面显示一会儿就消失）。
    Toast {
        text: String,
    },
    /// 协议层面的错误（版本不对、一行太长）。之后服务端可能断开。
    Error {
        message: String,
    },
}

/// 客户端 → 服务端。
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello { protocol: u32, version: String },
    Cmd { id: u64, cmd: Command },
}

/// 命令。每条都只作用于后台进程里的被控这一半和内置服务器。
///
/// 没有 `Debug`：里面可能有访问密钥、连接码、身份密钥，日志里只写 [`Command::name`]。
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "name", rename_all = "snake_case")]
pub enum Command {
    /// 打开或关闭“允许控制本机”（记住这个选择，后台进程重启后恢复）。
    SetHostEnabled { on: bool },
    /// 换一个配对码。
    RegeneratePairingCode,
    /// 立即恢复接受新设备配对。
    ResumePairing,
    /// 从信任列表移除一台设备（正连着的会被断开）。
    Revoke { peer_id: String },
    /// 结束正在进行的副屏。
    EndExtend,
    /// 打开或关闭“把这台电脑当服务器”。
    SetBuiltinServer { on: bool },
    /// 内置服务器开关开着但没在运行时，再启动一次（界面上的“启动”“重试”）。
    BuiltinStart,
    /// 端口被占时换一组空闲端口（回答里是新的端口）。
    BuiltinUseFreePorts,
    /// 修改对外地址。
    SetPublicAddress { address: String },
    /// 用连接码配置服务器。
    ApplyJoinCode { code: String },
    /// 取“添加设备”里的连接码（回答里是连接码；里面有访问密钥）。
    JoinCode,
    /// 界面保存了设置：后台进程只采用被控相关的字段（见 `Settings::adopt_pushed`）。
    PushSettings { settings: Box<Settings> },
    /// 导入被控身份（`host.key`、`host-state.json`、`trusted-devices.json` 的内容）。只在后台进程还是空白身份、
    /// “允许控制本机”没打开过时接受。
    ImportIdentity {
        host_key: String,
        #[serde(default)]
        host_state: Option<String>,
        #[serde(default)]
        trusted_devices: Option<String>,
    },
    /// 让后台进程正常收尾退出（系统服务停止、换会话时用）。
    Shutdown,
    /// 把后台进程这边的日志（它自己的、Sunshine 的、系统服务的）打成一个压缩包，放到固定的位置
    /// （完整安装时是 `%ProgramData%\vvremote\exports`），回答里是 `{"zip": "<路径>"}`。没有任何参数：
    /// 放在哪里、收哪些文件都由后台进程自己按固定规则决定（白名单和遮盖规则见 `core::log_export`）。
    ExportLogs,
}

impl Command {
    /// 命令名（写日志用，不含参数）。
    pub fn name(&self) -> &'static str {
        match self {
            Self::SetHostEnabled { .. } => "set_host_enabled",
            Self::RegeneratePairingCode => "regenerate_pairing_code",
            Self::ResumePairing => "resume_pairing",
            Self::Revoke { .. } => "revoke",
            Self::EndExtend => "end_extend",
            Self::SetBuiltinServer { .. } => "set_builtin_server",
            Self::BuiltinStart => "builtin_start",
            Self::BuiltinUseFreePorts => "builtin_use_free_ports",
            Self::SetPublicAddress { .. } => "set_public_address",
            Self::ApplyJoinCode { .. } => "apply_join_code",
            Self::JoinCode => "join_code",
            Self::PushSettings { .. } => "push_settings",
            Self::ImportIdentity { .. } => "import_identity",
            Self::Shutdown => "shutdown",
            Self::ExportLogs => "export_logs",
        }
    }
}

/// 把一条消息编成一行（带 `\n`）。
pub fn encode<T: Serialize>(m: &T) -> Vec<u8> {
    let mut v = serde_json::to_vec(m).unwrap_or_else(|_| b"{}".to_vec());
    v.push(b'\n');
    v
}

/// 解析客户端发来的一行。失败时给出（能认出的话）命令编号和一句中文原因。绝不 panic。
pub fn decode_client(line: &[u8]) -> Result<ClientMsg, (Option<u64>, String)> {
    let v: serde_json::Value =
        serde_json::from_slice(line).map_err(|_| (None, "收到的不是合法的 JSON".to_string()))?;
    if !v.is_object() {
        return Err((None, "收到的不是一个 JSON 对象".into()));
    }
    let id = v.get("id").and_then(serde_json::Value::as_u64);
    serde_json::from_value::<ClientMsg>(v).map_err(|_| {
        (
            id,
            "不认识这条命令，或者参数不对（界面和后台服务的版本可能不配套）".into(),
        )
    })
}

/// 解析服务端发来的一行。
pub fn decode_server(line: &[u8]) -> Result<ServerMsg, String> {
    serde_json::from_slice(line).map_err(|_| "后台服务发来的内容看不懂".to_string())
}

/// 握手的第一行：只看 `type` 和 `protocol`（版本不同时消息的其它部分可能变了，不能按本版本解析）。
fn hello_protocol(line: &[u8]) -> Result<u32, String> {
    let v: serde_json::Value =
        serde_json::from_slice(line).map_err(|_| "握手内容不是合法的 JSON".to_string())?;
    if v.get("type").and_then(serde_json::Value::as_str) != Some("hello") {
        return Err("对方没有先打招呼（不是 vv远程 的后台服务？）".into());
    }
    v.get("protocol")
        .and_then(serde_json::Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
        .ok_or_else(|| "握手里没有协议版本".to_string())
}

fn version_mismatch(theirs: u32) -> String {
    format!(
        "界面和后台服务的版本不配套（通道协议 {theirs}，本程序是 {PROTOCOL_VERSION}），请把 vv远程 重新安装成同一个版本"
    )
}

// ---------------------------------------------------------------------------------------------
// 按行读，限制长度

/// 一行读不下来的原因。
#[derive(Debug)]
pub enum LineError {
    /// 超过 [`MAX_LINE`]。
    TooLong,
    Io(std::io::Error),
}

/// 按 `\n` 切行，单行超过 `max` 字节就报 [`LineError::TooLong`]（不会为它分配更多内存）。可以在 `select!` 里用
/// （取消安全：已经读进来的部分留在缓冲里，下次接着读）。
pub struct LineReader<R> {
    r: BufReader<R>,
    buf: Vec<u8>,
    max: usize,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub fn new(r: R, max: usize) -> Self {
        Self {
            r: BufReader::new(r),
            buf: Vec::new(),
            max,
        }
    }

    /// 下一行（不含 `\n`）；对方关闭时为 `None`（最后没有 `\n` 的残行也算一行）。
    pub async fn next_line(&mut self) -> Result<Option<Vec<u8>>, LineError> {
        loop {
            let chunk = self.r.fill_buf().await.map_err(LineError::Io)?;
            if chunk.is_empty() {
                return Ok((!self.buf.is_empty()).then(|| std::mem::take(&mut self.buf)));
            }
            match chunk.iter().position(|b| *b == b'\n') {
                Some(i) => {
                    if self.buf.len() + i > self.max {
                        return Err(LineError::TooLong);
                    }
                    self.buf.extend_from_slice(&chunk[..i]);
                    self.r.consume(i + 1);
                    return Ok(Some(std::mem::take(&mut self.buf)));
                }
                None => {
                    let n = chunk.len();
                    if self.buf.len() + n > self.max {
                        return Err(LineError::TooLong);
                    }
                    self.buf.extend_from_slice(chunk);
                    self.r.consume(n);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 传输

/// 一条通道连接（Unix 域套接字或命名管道）。
pub trait IpcStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> IpcStream for T {}

/// 装箱的连接。
pub type BoxStream = Box<dyn IpcStream>;

/// 监听通道。丢掉时（Unix 上）删掉套接字文件。
pub struct IpcListener {
    imp: imp::Listener,
}

impl IpcListener {
    /// 开始监听。同一个地址已经有后台进程在用时报错。
    pub async fn bind(addr: &IpcAddr, sec: &IpcSecurity) -> Result<Self, String> {
        Ok(Self {
            imp: imp::Listener::bind(addr, sec).await?,
        })
    }

    /// 等下一个客户端。
    pub async fn accept(&mut self) -> Result<BoxStream, String> {
        self.imp.accept().await
    }
}

/// 连通道时的选项。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConnectOptions {
    /// 连上之后、发任何内容之前，核对命名管道的所有者是 SYSTEM 或 Administrators，不是就当作冒充、立刻断开
    /// （错误是 [`IMPOSTOR`]）。只在 Windows 上有意义；界面按注册表判断出完整安装时打开，
    /// 用 `--host-ipc` 手工指定通道（开发、测试）时不打开。
    pub verify_owner: bool,
}

/// 连上通道。当前账号没有权限时错误是 [`NOT_OWNER`]。
pub async fn connect(addr: &IpcAddr) -> Result<BoxStream, String> {
    connect_with(addr, ConnectOptions::default()).await
}

/// 同 [`connect`]，带选项。
pub async fn connect_with(addr: &IpcAddr, opts: ConnectOptions) -> Result<BoxStream, String> {
    imp::connect(addr, opts).await
}

#[cfg(unix)]
mod imp {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::path::PathBuf;

    use tokio::net::{UnixListener, UnixStream};

    use super::{BoxStream, ConnectOptions, IpcAddr, IpcSecurity};

    pub struct Listener {
        l: UnixListener,
        path: PathBuf,
        /// 建好的套接字文件的设备号和节点号：删文件前核对，免得删掉别人后来建的。
        id: (u64, u64),
    }

    impl Listener {
        pub async fn bind(addr: &IpcAddr, _sec: &IpcSecurity) -> Result<Self, String> {
            let path = PathBuf::from(addr.as_str());
            if let Ok(m) = std::fs::symlink_metadata(&path) {
                if !m.file_type().is_socket() {
                    return Err(format!(
                        "{} 已经存在，而且不是通道文件，不敢覆盖",
                        path.display()
                    ));
                }
                if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                    return Err(format!("已经有一个后台服务在用通道 {}", path.display()));
                }
                // 上次没有正常退出留下的。
                let _ = std::fs::remove_file(&path);
            }
            let dir = path
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            std::fs::create_dir_all(&dir).map_err(|e| format!("建不了 {}：{e}", dir.display()))?;
            // 先在同一个文件夹里用随机的名字建好、改成 0600，再改名成正式的名字：正式名字一出现就已经是 0600。
            let tmp = dir.join(format!(".vvh{:08x}", rand::random::<u32>()));
            let l = UnixListener::bind(&tmp)
                .map_err(|e| format!("建不了通道 {}：{e}", path.display()))?;
            let r = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
                .and_then(|()| std::fs::rename(&tmp, &path));
            if let Err(e) = r {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("建不了通道 {}：{e}", path.display()));
            }
            let m = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            Ok(Self {
                l,
                path,
                id: (m.dev(), m.ino()),
            })
        }

        pub async fn accept(&mut self) -> Result<BoxStream, String> {
            // SAFETY: geteuid 没有前置条件，不会失败。
            let me = unsafe { libc::geteuid() };
            loop {
                let (s, _) = self.l.accept().await.map_err(|e| e.to_string())?;
                match s.peer_cred() {
                    Ok(c) if c.uid() == me || c.uid() == 0 => return Ok(Box::new(s)),
                    Ok(c) => tracing::warn!("[通道] 拒绝了用户 {} 的连接（不是本用户）", c.uid()),
                    Err(e) => tracing::warn!("[通道] 查不到对方进程的用户，拒绝连接：{e}"),
                }
            }
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            if let Ok(m) = std::fs::symlink_metadata(&self.path)
                && (m.dev(), m.ino()) == self.id
            {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    /// Unix 上不核对所有者（套接字文件本身是 0600、放在本用户的数据目录里）。
    pub async fn connect(addr: &IpcAddr, _opts: ConnectOptions) -> Result<BoxStream, String> {
        match UnixStream::connect(addr.as_str()).await {
            Ok(s) => Ok(Box::new(s) as BoxStream),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                Err(super::NOT_OWNER.to_string())
            }
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::time::Duration;

    use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};

    use super::{BoxStream, ConnectOptions, IpcAddr, IpcSecurity};

    pub struct Listener {
        name: String,
        next: NamedPipeServer,
        sec: IpcSecurity,
    }

    impl Listener {
        pub async fn bind(addr: &IpcAddr, sec: &IpcSecurity) -> Result<Self, String> {
            let name = addr.as_str().to_string();
            // 第一个实例：名字已经被别的进程占着（另一个后台服务，或者想冒充的程序）时失败。
            let next = create_instance(&name, true, sec)
                .map_err(|e| format!("建不了通道 {name}：{e}（可能已经有一个后台服务在运行）"))?;
            Ok(Self {
                name,
                next,
                sec: sec.clone(),
            })
        }

        pub async fn accept(&mut self) -> Result<BoxStream, String> {
            self.next.connect().await.map_err(|e| e.to_string())?;
            let fresh = create_instance(&self.name, false, &self.sec).map_err(|e| e.to_string())?;
            let cur = std::mem::replace(&mut self.next, fresh);
            Ok(Box::new(cur))
        }
    }

    /// 连上命名管道。不用 tokio 的 `ClientOptions`：它总是要 `GENERIC_WRITE`，里面含
    /// `FILE_APPEND_DATA`（对管道就是“建实例”的权限），完整安装时通道不给普通账号这个权限，会连不上。
    /// 这里只要 `GENERIC_READ | FILE_WRITE_DATA`（`GENERIC_READ` 里有核对所有者要用的 `READ_CONTROL`），
    /// 并带 `SECURITY_IDENTIFICATION`（服务端只能识别、不能冒用本账号的身份）。
    pub async fn connect(addr: &IpcAddr, opts: ConnectOptions) -> Result<BoxStream, String> {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY};
        // 所有实例都忙时稍等再试。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let h = loop {
            let e = match open_client(addr.as_str()) {
                Ok(h) => break h,
                Err(e) => e,
            };
            if e == ERROR_PIPE_BUSY && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            } else if e == ERROR_ACCESS_DENIED {
                return Err(super::NOT_OWNER.to_string());
            } else {
                return Err(std::io::Error::from_raw_os_error(e as i32).to_string());
            }
        };
        if opts.verify_owner {
            // SAFETY: h 是刚打开的管道句柄（要了 GENERIC_READ，含 READ_CONTROL），这期间由 h 持有、不会关闭。
            match unsafe { crate::platform::service_windows::handle_owner_sid(h.0) } {
                Ok(sid) if crate::core::winsvc::trusted_pipe_owner(&sid) => {}
                Ok(sid) => {
                    tracing::warn!(
                        "[通道] 管道 {addr} 的所有者是 {sid}，不是 SYSTEM 或 Administrators，当作冒充，已断开"
                    );
                    return Err(super::IMPOSTOR.to_string());
                }
                Err(e) => {
                    tracing::warn!("[通道] 核对不了管道 {addr} 的所有者（{e}），当作冒充，已断开");
                    return Err(super::IMPOSTOR.to_string());
                }
            }
        }
        let raw = h.into_raw();
        // SAFETY: raw 是刚打开的、以重叠方式打开的管道客户端句柄，所有权交给 tokio（失败时由它关闭）。
        let c = unsafe { NamedPipeClient::from_raw_handle(raw) }.map_err(|e| e.to_string())?;
        Ok(Box::new(c))
    }

    /// 打开的客户端句柄，丢掉时关闭（交给 tokio 之前出错时用）。
    struct ClientHandle(windows_sys::Win32::Foundation::HANDLE);

    // SAFETY: 句柄只是一个数值，可以在线程之间移动（同一时间只有持有者用它）。
    unsafe impl Send for ClientHandle {}

    impl ClientHandle {
        fn into_raw(self) -> windows_sys::Win32::Foundation::HANDLE {
            let h = self.0;
            std::mem::forget(self);
            h
        }
    }

    impl Drop for ClientHandle {
        fn drop(&mut self) {
            // SAFETY: 句柄由本结构独占，只关一次。
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }

    /// `CreateFileW` 打开管道客户端；失败时返回系统错误码。
    fn open_client(name: &str) -> Result<ClientHandle, u32> {
        use windows_sys::Win32::Foundation::{GENERIC_READ, GetLastError, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_WRITE_DATA, OPEN_EXISTING,
            SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        };
        let w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: 名字以 0 结尾；不共享；默认安全属性；重叠方式（tokio 要求）。成功时句柄交给 ClientHandle。
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_READ | FILE_WRITE_DATA,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            // SAFETY: 没有参数。
            return Err(unsafe { GetLastError() });
        }
        Ok(ClientHandle(h))
    }

    /// 建一个管道实例。完整安装时后台进程（SYSTEM）传入 [`IpcSecurity::Sddl`]（`core::winsvc::pipe_sddl`），
    /// 这里按那段 SDDL 建安全描述符；默认的 [`IpcSecurity::CurrentUser`] 只放行
    /// 当前用户和 SYSTEM（不用系统的默认安全描述符：它给 Everyone 读权限，别的用户能读到配对码）。
    /// 一律拒绝网络上来的客户端。
    fn create_instance(
        name: &str,
        first: bool,
        sec: &IpcSecurity,
    ) -> std::io::Result<NamedPipeServer> {
        let sddl = match sec {
            IpcSecurity::Sddl(s) => s.clone(),
            IpcSecurity::CurrentUser => {
                format!("D:P(A;;GA;;;SY)(A;;GA;;;{})", current_user_sid()?)
            }
        };
        let sd = SecurityDescriptor::from_sddl(&sddl)?;
        let mut sa = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: sd.0,
            inherit: 0,
        };
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first).reject_remote_clients(true);
        // SAFETY: sa 和它指向的安全描述符在这次调用期间一直有效（系统建管道时会复制一份）。
        unsafe { opts.create_with_security_attributes_raw(name, &mut sa as *mut _ as *mut c_void) }
    }

    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    // 声明对照 Windows SDK（advapi32、kernel32）：
    // - `BOOL ConvertStringSecurityDescriptorToSecurityDescriptorW(LPCWSTR, DWORD, PSECURITY_DESCRIPTOR*, PULONG)`，
    //   修订号 SDDL_REVISION_1 = 1，结果用 LocalFree 释放。
    // - `BOOL ConvertSidToStringSidW(PSID, LPWSTR*)`，结果用 LocalFree 释放。
    // - `BOOL OpenProcessToken(HANDLE, DWORD, PHANDLE)`，TOKEN_QUERY = 0x0008；
    //   `BOOL GetTokenInformation(HANDLE, TOKEN_INFORMATION_CLASS, LPVOID, DWORD, PDWORD)`，TokenUser = 1，
    //   结果是 TOKEN_USER（开头就是 SID_AND_ATTRIBUTES）。
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            sd: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut c_void, out: *mut *mut u16) -> i32;
        fn OpenProcessToken(
            process: *mut c_void,
            desired_access: u32,
            token: *mut *mut c_void,
        ) -> i32;
        fn GetTokenInformation(
            token: *mut c_void,
            class: i32,
            info: *mut c_void,
            length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    /// 系统分配的安全描述符，丢掉时释放。
    struct SecurityDescriptor(*mut c_void);

    impl SecurityDescriptor {
        fn from_sddl(sddl: &str) -> std::io::Result<Self> {
            let w: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
            let mut sd = std::ptr::null_mut();
            // SAFETY: w 以 0 结尾；sd 是有效的输出位置。
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    w.as_ptr(),
                    1,
                    &mut sd,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self(sd))
        }
    }

    impl Drop for SecurityDescriptor {
        fn drop(&mut self) {
            // SAFETY: 由 ConvertStringSecurityDescriptorToSecurityDescriptorW 分配，只释放一次。
            unsafe {
                LocalFree(self.0);
            }
        }
    }

    /// 当前进程用户的 SID（字符串形式，例如 `S-1-5-21-…`）。
    fn current_user_sid() -> std::io::Result<String> {
        // SAFETY: 标准的“查询本进程令牌”调用序列；缓冲区按系统给的大小分配（按 8 字节对齐），
        // 所有句柄和系统分配的内存都在返回前释放。
        unsafe {
            let mut token = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), 0x0008, &mut token) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut need = 0u32;
            GetTokenInformation(token, 1, std::ptr::null_mut(), 0, &mut need);
            let mut buf = vec![0u64; (need as usize).div_ceil(8).max(4)];
            let ok = GetTokenInformation(
                token,
                1,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut need,
            );
            let err = std::io::Error::last_os_error();
            CloseHandle(token);
            if ok == 0 {
                return Err(err);
            }
            let sa = &*(buf.as_ptr() as *const SidAndAttributes);
            let mut s: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(sa.sid, &mut s) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut n = 0;
            while *s.add(n) != 0 {
                n += 1;
            }
            let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
            LocalFree(s.cast());
            Ok(out)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 客户端的一条连接（界面进程和 host-ctl 共用）

/// 命令成功时的结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReplyBody {
    pub value: Option<serde_json::Value>,
}

/// 连上并握手过的客户端连接。
pub struct Conn {
    rd: LineReader<tokio::io::ReadHalf<BoxStream>>,
    wr: tokio::io::WriteHalf<BoxStream>,
    /// 服务端的招呼。
    pub version: String,
    pub blank_identity: bool,
    /// 后台进程支持的可选命令（见 [`FEATURE_EXPORT_LOGS`]）。
    pub features: Vec<String>,
    next_id: u64,
}

impl Conn {
    /// 连上并握手（双方协议版本要一样）。
    pub async fn open(addr: &IpcAddr) -> Result<Self, String> {
        Self::open_with(addr, ConnectOptions::default()).await
    }

    /// 同 [`Conn::open`]，带连接选项（例如先核对管道的所有者）。
    pub async fn open_with(addr: &IpcAddr, opts: ConnectOptions) -> Result<Self, String> {
        let s = connect_with(addr, opts).await?;
        let (rd, wr) = tokio::io::split(s);
        let mut rd = LineReader::new(rd, MAX_LINE);
        let first = tokio::time::timeout(HELLO_TIMEOUT, rd.next_line())
            .await
            .map_err(|_| "后台服务没有打招呼".to_string())?
            .map_err(|e| format!("读后台服务的招呼时出错：{e:?}"))?
            .ok_or_else(|| "后台服务马上断开了".to_string())?;
        let mut c = Self {
            rd,
            wr,
            version: String::new(),
            blank_identity: false,
            features: Vec::new(),
            next_id: 1,
        };
        let proto = hello_protocol(&first)?;
        if proto != PROTOCOL_VERSION {
            return Err(version_mismatch(proto));
        }
        match decode_server(&first)? {
            ServerMsg::Hello {
                version,
                blank_identity,
                features,
                ..
            } => {
                c.version = version;
                c.blank_identity = blank_identity;
                c.features = features;
            }
            _ => return Err("后台服务没有先打招呼".into()),
        }
        c.send(&ClientMsg::Hello {
            protocol: PROTOCOL_VERSION,
            version: env!("CARGO_PKG_VERSION").into(),
        })
        .await?;
        Ok(c)
    }

    pub async fn send(&mut self, m: &ClientMsg) -> Result<(), String> {
        self.wr
            .write_all(&encode(m))
            .await
            .map_err(|e| format!("后台服务断开了（{e}）"))
    }

    /// 下一条消息；对方关闭时为 `Ok(None)`。看不懂的消息报错（同一协议版本下不该出现）。
    pub async fn recv(&mut self) -> Result<Option<ServerMsg>, String> {
        match self.rd.next_line().await {
            Ok(Some(l)) => decode_server(&l).map(Some),
            Ok(None) => Ok(None),
            Err(LineError::TooLong) => Err("后台服务发来的一行太长".into()),
            Err(LineError::Io(e)) => Err(format!("后台服务断开了（{e}）")),
        }
    }

    /// 发一条命令，等它的回答（最多 15 秒）；期间收到的别的消息交给 `other`。
    pub async fn call(
        &mut self,
        cmd: Command,
        other: impl FnMut(ServerMsg),
    ) -> Result<ReplyBody, String> {
        self.call_timeout(cmd, CALL_TIMEOUT, other).await
    }

    /// 同 [`Conn::call`]，自己定最多等多久。
    pub async fn call_timeout(
        &mut self,
        cmd: Command,
        limit: Duration,
        mut other: impl FnMut(ServerMsg),
    ) -> Result<ReplyBody, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&ClientMsg::Cmd { id, cmd }).await?;
        let wait = async {
            loop {
                match self.recv().await? {
                    None => return Err("后台服务断开了".to_string()),
                    Some(ServerMsg::Reply {
                        id: rid,
                        ok,
                        error,
                        value,
                    }) if rid == id => {
                        return if ok {
                            Ok(ReplyBody { value })
                        } else {
                            Err(error.unwrap_or_else(|| "后台服务没能完成".into()))
                        };
                    }
                    Some(m) => other(m),
                }
            }
        };
        tokio::time::timeout(limit, wait)
            .await
            .map_err(|_| "后台服务没有回答".to_string())?
    }

    /// 等下一条状态快照（期间的别的消息丢掉）。
    pub async fn next_state(&mut self) -> Result<HostSnapshot, String> {
        let wait = async {
            loop {
                match self.recv().await? {
                    None => return Err("后台服务断开了".to_string()),
                    Some(ServerMsg::State { state }) => return Ok(*state),
                    Some(ServerMsg::Error { message }) => return Err(message),
                    Some(_) => {}
                }
            }
        };
        tokio::time::timeout(CALL_TIMEOUT, wait)
            .await
            .map_err(|_| "后台服务没有发来状态".to_string())?
    }
}

// ---------------------------------------------------------------------------------------------
// 服务端（后台被控进程）

struct Shared {
    core: Core,
    receive_dir: PathBuf,
    toasts: broadcast::Sender<String>,
    shutdown: watch::Sender<bool>,
}

/// 正在提供服务的通道。
pub struct IpcService {
    shared: Arc<Shared>,
    shutdown_rx: watch::Receiver<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    conns: Arc<std::sync::Mutex<tokio::task::JoinSet<()>>>,
}

impl IpcService {
    /// 等到有客户端发来 `shutdown`。
    pub async fn shutdown_requested(&mut self) {
        let _ = self.shutdown_rx.wait_for(|v| *v).await;
    }

    /// 停止服务：不再接受新连接（删掉套接字文件），断开所有客户端。不动被控端本身（调用方之后自己收尾）。
    pub async fn stop(self) {
        let IpcService {
            shared,
            tasks,
            conns,
            ..
        } = self;
        for t in &tasks {
            t.abort();
        }
        for t in tasks {
            let _ = t.await;
        }
        let mut set = std::mem::take(&mut *conns.lock().expect("锁中毒"));
        set.abort_all();
        while set.join_next().await.is_some() {}
        drop(shared);
    }
}

/// 后台进程收别人发到本机的文件的固定位置。
pub fn service_receive_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(RECEIVE_SUBDIR)
}

/// 在 `addr` 上为后台进程的 `core` 提供服务（`core` 要是用 `CoreConfig::host_service` 建的）。
pub async fn serve(core: Core, addr: &IpcAddr, sec: &IpcSecurity) -> Result<IpcService, String> {
    let mut listener = IpcListener::bind(addr, sec).await?;
    let (toasts, _) = broadcast::channel(32);
    let (shutdown, shutdown_rx) = watch::channel(false);
    let shared = Arc::new(Shared {
        receive_dir: service_receive_dir(&core.config().data_dir),
        core,
        toasts,
        shutdown,
    });
    let conns = Arc::new(std::sync::Mutex::new(tokio::task::JoinSet::new()));
    let mut tasks = Vec::new();
    // 一次性的提示：被控流程写进状态的提示（例如“已移除「某某」”）转发给所有客户端。
    {
        let shared = shared.clone();
        tasks.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(STATE_INTERVAL);
            // 没有界面连着时的最后一条提示和它产生的时间：等有界面连上来再给它。
            let mut kept: Option<(String, std::time::Instant)> = None;
            loop {
                tick.tick().await;
                if let Some(t) = shared.core.take_toast() {
                    kept = Some((t, std::time::Instant::now()));
                }
                if kept.is_some() && shared.toasts.receiver_count() > 0 {
                    let (t, at) = kept.take().expect("上面检查过");
                    // 太旧的不再说（例如很久以前的“正在接收…”）。
                    if at.elapsed() < TOAST_KEEP {
                        let _ = shared.toasts.send(t);
                    }
                }
            }
        }));
    }
    {
        let shared = shared.clone();
        let conns = conns.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok(s) => {
                        let shared = shared.clone();
                        let mut set = conns.lock().expect("锁中毒");
                        // 顺手收掉已经结束的。
                        while set.try_join_next().is_some() {}
                        set.spawn(async move {
                            if let Err(e) = handle_conn(shared, s).await {
                                tracing::info!("[通道] 一个客户端断开：{e}");
                            }
                        });
                    }
                    Err(e) => {
                        tracing::warn!("[通道] 接受连接失败：{e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }));
    }
    Ok(IpcService {
        shared,
        shutdown_rx,
        tasks,
        conns,
    })
}

/// 后台被控进程启动时：按它自己的设置恢复上次的状态（先“把这台电脑当服务器”，再“允许控制本机”）。
pub fn restore_from_settings(core: &Core) {
    let s = core.settings();
    if s.builtin_server.enabled {
        tracing::info!("[通道] 按上次的设置打开“把这台电脑当服务器”");
        core.start_builtin();
    }
    if s.host_enabled {
        tracing::info!("[通道] 按上次的设置打开“允许控制本机”");
        core.start_host_without_remembering();
    }
}

/// 后台进程这边还是不是空白身份（没有被控身份文件，“允许控制本机”没在运行）。
fn blank_identity(core: &Core) -> bool {
    vv_agent::host_identity_is_blank(&core.config().data_dir)
        && matches!(
            core.state().host.phase,
            HostPhase::Off | HostPhase::Failed(_)
        )
}

/// 丢掉时结束任务（连接的处理被中止时，连带结束它起的写任务和推送任务）。
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn handle_conn(shared: Arc<Shared>, s: BoxStream) -> Result<(), String> {
    let (rd, mut wr) = tokio::io::split(s);
    let mut rd = LineReader::new(rd, MAX_LINE);
    // 写全部经过这个队列（只有一个任务在写）。
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(64);
    let mut writer = AbortOnDrop(tokio::spawn(async move {
        while let Some(b) = out_rx.recv().await {
            if wr.write_all(&b).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    }));
    let send = |m: ServerMsg| {
        let tx = out_tx.clone();
        async move {
            tx.send(encode(&m))
                .await
                .map_err(|_| "写不出去".to_string())
        }
    };
    let result = async {
        send(ServerMsg::Hello {
            protocol: PROTOCOL_VERSION,
            version: env!("CARGO_PKG_VERSION").into(),
            blank_identity: blank_identity(&shared.core),
            features: server_features(),
        })
        .await?;
        // 客户端的招呼。
        let first = match tokio::time::timeout(HELLO_TIMEOUT, rd.next_line()).await {
            Err(_) => return Err("客户端没有打招呼".to_string()),
            Ok(Err(e)) => return Err(format!("读招呼时出错：{e:?}")),
            Ok(Ok(None)) => return Ok(()),
            Ok(Ok(Some(l))) => l,
        };
        match hello_protocol(&first) {
            Ok(PROTOCOL_VERSION) => {}
            Ok(p) => {
                send(ServerMsg::Error {
                    message: version_mismatch(p),
                })
                .await?;
                return Err(format!("客户端的协议版本是 {p}"));
            }
            Err(e) => {
                send(ServerMsg::Error { message: e.clone() }).await?;
                return Err(e);
            }
        }
        // 状态快照：刚连上马上发一条，之后有变化才发，最多每 100 毫秒一条；一次性提示随时转发。
        let pusher = {
            let shared = shared.clone();
            let tx = out_tx.clone();
            let mut toasts = shared.toasts.subscribe();
            AbortOnDrop(tokio::spawn(async move {
                let mut last: Option<HostSnapshot> = None;
                let mut tick = tokio::time::interval(STATE_INTERVAL);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = tick.tick() => {
                            let snap = HostSnapshot::of(&shared.core.state(), &shared.receive_dir);
                            if last.as_ref() != Some(&snap) {
                                let line = encode(&ServerMsg::State { state: Box::new(snap.clone()) });
                                if tx.send(line).await.is_err() {
                                    return;
                                }
                                last = Some(snap);
                            }
                        }
                        t = toasts.recv() => match t {
                            Ok(text) => {
                                if tx.send(encode(&ServerMsg::Toast { text })).await.is_err() {
                                    return;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => return,
                        },
                    }
                }
            }))
        };
        let r = async {
            loop {
                let line = match rd.next_line().await {
                    Ok(Some(l)) => l,
                    Ok(None) => return Ok(()),
                    Err(LineError::TooLong) => {
                        send(ServerMsg::Error {
                            message: format!("一行超过了 {MAX_LINE} 字节，断开这个连接"),
                        })
                        .await?;
                        return Err("客户端发来的一行太长".to_string());
                    }
                    Err(LineError::Io(e)) => return Err(e.to_string()),
                };
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                match decode_client(&line) {
                    Ok(ClientMsg::Hello { .. }) => {}
                    Ok(ClientMsg::Cmd { id, cmd }) => {
                        let name = cmd.name();
                        let shutdown = matches!(cmd, Command::Shutdown);
                        let r = exec(&shared, cmd).await;
                        if let Err(e) = &r {
                            tracing::info!("[通道] 命令 {name} 没有完成：{e}");
                        } else {
                            tracing::debug!("[通道] 命令 {name} 完成");
                        }
                        let (ok, error, value) = match r {
                            Ok(v) => (true, None, v),
                            Err(e) => (false, Some(e), None),
                        };
                        send(ServerMsg::Reply {
                            id,
                            ok,
                            error,
                            value,
                        })
                        .await?;
                        if shutdown {
                            tracing::info!("[通道] 收到 shutdown 命令，后台服务准备退出");
                            let _ = shared.shutdown.send(true);
                        }
                    }
                    Err((Some(id), msg)) => {
                        send(ServerMsg::Reply {
                            id,
                            ok: false,
                            error: Some(msg),
                            value: None,
                        })
                        .await?;
                    }
                    Err((None, msg)) => send(ServerMsg::Error { message: msg }).await?,
                }
            }
        }
        .await;
        drop(pusher);
        r
    }
    .await;
    drop(out_tx);
    let _ = (&mut writer.0).await;
    result
}

fn check_text(s: &str, what: &str) -> Result<(), String> {
    if s.len() > ARG_TEXT_MAX || s.chars().any(char::is_control) {
        Err(format!("{what}不对"))
    } else {
        Ok(())
    }
}

fn require_running(core: &Core) -> Result<(), String> {
    if matches!(core.state().host.phase, HostPhase::Running) {
        Ok(())
    } else {
        Err("“允许控制本机”没有在运行".into())
    }
}

/// 在阻塞线程里对核心做的一件事。
type BlockingJob = Box<dyn FnOnce(&Core) -> Result<Option<serde_json::Value>, String> + Send>;

/// 执行一条命令。可能阻塞的同步操作放在阻塞线程里做。
async fn exec(shared: &Arc<Shared>, cmd: Command) -> Result<Option<serde_json::Value>, String> {
    let core = shared.core.clone();
    let blocking = |f: BlockingJob| {
        let core = core.clone();
        async move {
            tokio::task::spawn_blocking(move || f(&core))
                .await
                .unwrap_or_else(|e| Err(format!("后台服务出了意外（{e}）")))
        }
    };
    match cmd {
        Command::SetHostEnabled { on } => {
            core.set_host_enabled(on);
            Ok(None)
        }
        Command::RegeneratePairingCode => {
            require_running(&core)?;
            core.regenerate_pairing_code();
            Ok(None)
        }
        Command::ResumePairing => {
            require_running(&core)?;
            core.resume_pairing();
            Ok(None)
        }
        Command::Revoke { peer_id } => {
            check_text(&peer_id, "设备标识")?;
            if peer_id.trim().is_empty() {
                return Err("设备标识不对".into());
            }
            core.revoke(&peer_id);
            Ok(None)
        }
        Command::EndExtend => {
            core.end_extend();
            Ok(None)
        }
        Command::SetBuiltinServer { on } => {
            blocking(Box::new(move |c| c.set_builtin_server(on).map(|()| None))).await
        }
        Command::BuiltinStart => {
            if !core.settings().builtin_server.enabled {
                return Err("“把这台电脑当服务器”没有打开".into());
            }
            core.start_builtin();
            Ok(None)
        }
        Command::BuiltinUseFreePorts => {
            blocking(Box::new(|c| {
                c.builtin_use_free_ports()
                    .map(|p| Some(serde_json::Value::from(p)))
            }))
            .await
        }
        Command::SetPublicAddress { address } => {
            check_text(&address, "对外地址")?;
            blocking(Box::new(move |c| {
                c.set_public_address(&address).map(|()| None)
            }))
            .await
        }
        Command::ApplyJoinCode { code } => {
            if code.len() > ARG_TEXT_MAX {
                return Err("连接码太长".into());
            }
            blocking(Box::new(move |c| c.apply_join_code(&code).map(|_| None))).await
        }
        Command::JoinCode => core.join_code().map(|c| Some(serde_json::Value::from(c))),
        Command::PushSettings { settings } => {
            blocking(Box::new(move |c| {
                c.adopt_pushed_settings(&settings).map(|_| None)
            }))
            .await
        }
        Command::ImportIdentity {
            host_key,
            host_state,
            trusted_devices,
        } => {
            let id = vv_agent::HostIdentity {
                host_key,
                host_state,
                trusted_devices,
            };
            blocking(Box::new(move |c| import_identity(c, &id).map(|()| None))).await
        }
        Command::Shutdown => Ok(None),
        Command::ExportLogs => {
            blocking(Box::new(|c| {
                let data_dir = c.config().data_dir.clone();
                let settings = c.settings();
                let (out_dir, extra) = super::winsvc::host_service_export_target(&data_dir);
                super::log_export::export_to(
                    &data_dir,
                    &out_dir,
                    &extra,
                    Some(&settings),
                    &super::log_export::ExportOptions::default(),
                )
                .map(|r| Some(serde_json::json!({ "zip": r.zip_path.display().to_string() })))
            }))
            .await
        }
    }
}

/// 界面这边：核对后台进程导出的压缩包路径。文件名要是导出文件的样子（`vv远程-日志-….zip`）、
/// 是一个普通文件（不是链接）；知道后台进程的导出位置（`expected_dir`，完整安装时）时，还要正好在那里。
/// 通过时返回路径。
pub fn accept_service_export(
    value: &serde_json::Value,
    expected_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let p = value
        .get("zip")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control))
        .map(PathBuf::from)
        .ok_or_else(|| "后台服务的回答里没有压缩包的位置".to_string())?;
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if !name.starts_with(super::log_export::EXPORT_PREFIX) || !name.ends_with(".zip") {
        return Err("后台服务给的文件不像是导出的日志，没有复制".into());
    }
    if p.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("后台服务给的位置不对，没有复制".into());
    }
    if let Some(dir) = expected_dir {
        let same = p.parent().is_some_and(|d| {
            super::winsvc::normalize_windows_path(&d.to_string_lossy())
                == super::winsvc::normalize_windows_path(&dir.to_string_lossy())
        });
        if !same {
            return Err("后台服务给的位置不是固定的导出文件夹，没有复制".into());
        }
    }
    match std::fs::symlink_metadata(&p) {
        Ok(m) if m.is_file() => Ok(p),
        Ok(_) => Err("后台服务给的不是一个普通文件，没有复制".into()),
        Err(e) => Err(format!("读不了后台服务导出的压缩包：{e}")),
    }
}

/// 后台进程：导入被控身份。只在还是空白身份、“允许控制本机”没在运行时接受。内容不进日志。
fn import_identity(core: &Core, id: &vv_agent::HostIdentity) -> Result<(), String> {
    if !matches!(
        core.state().host.phase,
        HostPhase::Off | HostPhase::Failed(_)
    ) {
        return Err("“允许控制本机”已经打开过，不能再导入身份".into());
    }
    vv_agent::import_host_identity(&core.config().data_dir, id)
        .map_err(|e| super::errors::friendly(&e))?;
    core.reload_trusted();
    tracing::info!("[通道] 已导入界面交来的被控身份（设备码、已信任的设备沿用原来的）");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 界面进程这边：一直连着后台进程，把它的状态写进自己的状态，命令经通道转过去

struct Pending {
    cmd: Command,
    reply: oneshot::Sender<Result<ReplyBody, String>>,
}

/// 当前账号没有权限连通道时（完整安装、不是安装它的账号），多久再试一次（不必频繁重试）。
const NOT_OWNER_RETRY: Duration = Duration::from_secs(30);

/// 界面进程里的“后台被控进程”代理。
pub(crate) struct RemoteHost {
    tx: mpsc::UnboundedSender<Pending>,
    stop: watch::Sender<bool>,
    /// 当前连着的后台进程支持的可选命令（没连上时是空的）。
    features: Arc<std::sync::Mutex<Vec<String>>>,
}

impl RemoteHost {
    /// 开始连接（连不上就每隔 `retry` 再试），把收到的状态写进 `inner` 的状态。
    /// `opts` 见 [`ConnectOptions`]（完整安装时核对管道的所有者）。
    pub(crate) fn start(
        inner: &Arc<Inner>,
        addr: IpcAddr,
        retry: Duration,
        opts: ConnectOptions,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let (stop, stop_rx) = watch::channel(false);
        let features = Arc::new(std::sync::Mutex::new(Vec::new()));
        let weak = Arc::downgrade(inner);
        let h = inner.rt.spawn(client_loop(
            weak,
            addr,
            retry,
            opts,
            features.clone(),
            rx,
            stop_rx,
        ));
        inner.track(h);
        Arc::new(Self { tx, stop, features })
    }

    /// 当前连着的后台进程支持不支持某个可选命令。
    pub(crate) fn supports(&self, feature: &str) -> bool {
        self.features
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|f| f == feature)
    }

    /// 发一条命令，等回答。
    pub(crate) async fn request(&self, cmd: Command) -> Result<ReplyBody, String> {
        self.request_timeout(cmd, CALL_TIMEOUT).await
    }

    /// 同 [`RemoteHost::request`]，自己定最多等多久（导出日志这类可能要几十秒的命令）。
    pub(crate) async fn request_timeout(
        &self,
        cmd: Command,
        limit: Duration,
    ) -> Result<ReplyBody, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Pending { cmd, reply })
            .map_err(|_| SERVICE_DOWN.to_string())?;
        tokio::time::timeout(limit + Duration::from_secs(1), rx)
            .await
            .map_err(|_| "后台服务没有回答".to_string())?
            .map_err(|_| SERVICE_DOWN.to_string())?
    }

    /// 同步版本（界面线程用；也可以在运行时里调用，会另起一个线程等）。
    pub(crate) fn request_blocking(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        cmd: Command,
    ) -> Result<ReplyBody, String> {
        let me = self.clone();
        let rt = rt.clone();
        std::thread::spawn(move || rt.block_on(me.request(cmd)))
            .join()
            .unwrap_or_else(|_| Err("出了意外".into()))
    }

    /// 停止连接（界面进程退出时）。后台进程不受影响。
    pub(crate) fn stop(&self) {
        let _ = self.stop.send(true);
    }
}

/// 连不上（或断开）时：被控卡片显示原因，内置服务器显示为没在运行。
fn mark_down(inner: &Inner, why: &str) {
    inner.update(|s| {
        let trusted = std::mem::take(&mut s.host.trusted);
        s.host = HostView {
            phase: HostPhase::Failed(why.to_string()),
            trusted,
            ..Default::default()
        };
        s.builtin = ServerView {
            phase: ServerPhase::Off,
            port: s.builtin.port,
            ..Default::default()
        };
        let hs = s.host_service.get_or_insert_with(HostServiceView::default);
        hs.connected = false;
    });
}

/// 把快照写进界面的状态；`sync_settings` 时也照抄被控相关的设置（有变化才写文件）。
fn apply_snapshot(inner: &Inner, snap: &HostSnapshot, sync_settings: bool) {
    inner.update(|s| {
        s.host = snap.host.clone();
        s.builtin = snap.builtin.clone();
        if snap.local_net.is_some() {
            s.local_net = snap.local_net.clone();
        }
        s.host_service = Some(HostServiceView {
            connected: true,
            receive_dir: Some(PathBuf::from(&snap.receive_dir)),
        });
    });
    if sync_settings
        && inner.read(|s| s.settings.host_part()) != snap.settings
        && let Err(e) = inner.modify_settings(|s| s.apply_host_part(&snap.settings))
    {
        tracing::warn!("{e}");
    }
}

/// 连不上（或断开）的原因 → 被控卡片上显示的话。
fn shown_reason(why: &str) -> String {
    if why.contains("版本不配套") || why == NOT_OWNER || why == IMPOSTOR {
        why.to_string()
    } else {
        SERVICE_DOWN.to_string()
    }
}

async fn client_loop(
    weak: Weak<Inner>,
    addr: IpcAddr,
    retry: Duration,
    opts: ConnectOptions,
    features: Arc<std::sync::Mutex<Vec<String>>>,
    mut rx: mpsc::UnboundedReceiver<Pending>,
    mut stop: watch::Receiver<bool>,
) {
    let mut last_err: Option<String> = None;
    let set_features = |v: Vec<String>| {
        *features.lock().unwrap_or_else(|e| e.into_inner()) = v;
    };
    loop {
        if *stop.borrow() {
            return;
        }
        let why = match Conn::open_with(&addr, opts).await {
            Ok(c) => {
                let Some(inner) = weak.upgrade() else { return };
                tracing::info!("[通道] 已连上后台服务 {addr}（版本 {}）", c.version);
                last_err = None;
                set_features(c.features.clone());
                drop(inner);
                let r = session(&weak, c, &mut rx, &mut stop).await;
                set_features(Vec::new());
                match r {
                    Ok(()) => return,
                    Err(e) => {
                        tracing::info!("[通道] 与后台服务的连接断开：{e}");
                        e
                    }
                }
            }
            Err(e) => e,
        };
        let Some(inner) = weak.upgrade() else { return };
        let shown = shown_reason(&why);
        let retry = if why == NOT_OWNER {
            retry.max(NOT_OWNER_RETRY)
        } else {
            retry
        };
        if last_err.as_deref() != Some(why.as_str()) {
            tracing::info!("[通道] 连不上后台服务 {addr}：{why}");
            last_err = Some(why);
        }
        mark_down(&inner, &shown);
        drop(inner);
        // 等一会儿再试；期间的命令直接回“没在运行”。
        let sleep = tokio::time::sleep(retry);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                p = rx.recv() => match p {
                    Some(p) => { let _ = p.reply.send(Err(shown.clone())); }
                    None => return,
                },
                r = stop.changed() => {
                    if r.is_err() || *stop.borrow() {
                        return;
                    }
                }
            }
        }
    }
}

/// 界面数据目录里的被控身份交给后台进程后，原来的文件改名留作备份（不删）。
fn backup_local_identity(dir: &Path) {
    let stamp = super::settings::now_unix();
    for f in vv_agent::HOST_IDENTITY_FILES {
        let p = dir.join(f);
        if p.exists() {
            let to = dir.join(format!("{f}.moved-to-service-{stamp}.bak"));
            if let Err(e) = std::fs::rename(&p, &to) {
                tracing::warn!("[通道] 没能把 {} 改名留作备份：{e}", p.display());
            }
        }
    }
}

/// 第一次连上一个空白身份的后台进程：把界面自己的被控身份（有的话）交过去；后台进程还没有服务器而界面有时，
/// 把界面的设置推过去（后台只采用被控相关的字段）；交过身份、界面原来开着“允许控制本机”时请后台打开。
///
/// 界面原来开着“把这台电脑当服务器”时，不能把 `http://127.0.0.1:端口` 交过去了事（界面进程不再运行那台服务器，
/// 后台会一直去连一个没人听的地址），而是请后台自己打开内置服务器。后台用自己的端口和新生成的访问密钥
/// （密钥不经通道传），所以要提示用户重新发连接码。
async fn migrate(
    weak: &Weak<Inner>,
    c: &mut Conn,
    first: &HostSnapshot,
    latest: &mut Option<HostSnapshot>,
) -> Result<(), String> {
    let Some(inner) = weak.upgrade() else {
        return Ok(());
    };
    let dir = inner.cfg.data_dir.clone();
    let local = inner.settings();
    drop(inner);
    let mut imported = false;
    // 期间收到的状态快照留下最新的一条（之后照抄设置要用最新的，不能用迁移前那条）。
    let mut keep = |m: ServerMsg| {
        if let ServerMsg::State { state } = m {
            *latest = Some(*state);
        }
    };
    match vv_agent::read_host_identity(&dir) {
        Ok(Some(id)) => {
            let cmd = Command::ImportIdentity {
                host_key: id.host_key,
                host_state: id.host_state,
                trusted_devices: id.trusted_devices,
            };
            match c.call(cmd, &mut keep).await {
                Ok(_) => {
                    backup_local_identity(&dir);
                    tracing::info!(
                        "[通道] 已把本机原来的被控身份交给后台服务（设备码和已信任的设备不变），原文件改名留作备份"
                    );
                    imported = true;
                }
                Err(e) => tracing::warn!("[通道] 后台服务没有接受被控身份：{e}"),
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("[通道] 读不了本机原来的被控身份，不交给后台服务：{e}"),
    }
    let svc_has_server =
        !first.settings.server.trim().is_empty() || first.settings.builtin_server.enabled;
    let move_builtin = !svc_has_server && local.builtin_server.enabled;
    if !svc_has_server && !local.servers().is_empty() {
        let mut push = local.clone();
        if move_builtin {
            push.set_servers(&[]);
            push.access_key.clear();
            push.server_name.clear();
        }
        match c
            .call(
                Command::PushSettings {
                    settings: Box::new(push),
                },
                &mut keep,
            )
            .await
        {
            Ok(_) => tracing::info!("[通道] 后台服务还没有服务器设置，已把本机的设置交过去"),
            Err(e) => tracing::warn!("[通道] 没能把设置交给后台服务：{e}"),
        }
    }
    if move_builtin {
        let r = c
            .call(Command::SetBuiltinServer { on: true }, &mut keep)
            .await;
        let public = local.builtin_server.public_address.trim().to_string();
        if r.is_ok()
            && !public.is_empty()
            && let Err(e) = c
                .call(Command::SetPublicAddress { address: public }, &mut keep)
                .await
        {
            tracing::warn!("[通道] 没能把对外地址交给后台服务：{e}");
        }
        let text = match r {
            Ok(_) => {
                tracing::info!(
                    "[通道] 本机原来当着服务器，已改由后台服务当服务器（访问密钥是新的）"
                );
                SERVER_MOVED.to_string()
            }
            Err(e) => {
                tracing::warn!("[通道] 没能请后台服务打开内置服务器：{e}");
                format!(
                    "没能在后台服务里打开“把这台电脑当服务器”（{e}）。请到“设置 → 服务器”里重新打开一次。"
                )
            }
        };
        if let Some(inner) = weak.upgrade() {
            inner.update(|s| s.toast = Some(text));
        }
    }
    if imported
        && local.host_enabled
        && let Err(e) = c
            .call(Command::SetHostEnabled { on: true }, &mut keep)
            .await
    {
        tracing::warn!("[通道] 没能请后台服务打开“允许控制本机”：{e}");
    }
    Ok(())
}

async fn session(
    weak: &Weak<Inner>,
    mut c: Conn,
    rx: &mut mpsc::UnboundedReceiver<Pending>,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let first = c.next_state().await?;
    {
        let Some(inner) = weak.upgrade() else {
            return Ok(());
        };
        // 设置先不照抄：空白的后台进程可能还要先接收界面的设置。
        apply_snapshot(&inner, &first, false);
    }
    let mut latest = None;
    if c.blank_identity {
        migrate(weak, &mut c, &first, &mut latest).await?;
    }
    let mut latest = latest.or(Some(first));
    let mut pending: HashMap<u64, oneshot::Sender<Result<ReplyBody, String>>> = HashMap::new();
    let mut next_id: u64 = 1_000_000;
    let r = loop {
        // 迁移期间攒下的最新快照（或刚连上时那条）：现在连设置一起照抄。
        if let Some(s) = latest.take() {
            let Some(inner) = weak.upgrade() else {
                break Ok(());
            };
            apply_snapshot(&inner, &s, true);
        }
        tokio::select! {
            m = c.recv() => match m {
                Err(e) => break Err(e),
                Ok(None) => break Err("后台服务断开了".into()),
                Ok(Some(ServerMsg::State { state })) => latest = Some(*state),
                Ok(Some(ServerMsg::Toast { text })) => {
                    let Some(inner) = weak.upgrade() else { break Ok(()) };
                    inner.update(|s| s.toast = Some(text));
                }
                Ok(Some(ServerMsg::Reply { id, ok, error, value })) => {
                    if let Some(tx) = pending.remove(&id) {
                        let _ = tx.send(if ok {
                            Ok(ReplyBody { value })
                        } else {
                            Err(error.unwrap_or_else(|| "后台服务没能完成".into()))
                        });
                    }
                }
                Ok(Some(ServerMsg::Error { message })) => {
                    tracing::warn!("[通道] 后台服务说：{message}");
                }
                Ok(Some(ServerMsg::Hello { .. })) => {}
            },
            p = rx.recv() => match p {
                None => break Ok(()),
                Some(p) => {
                    next_id += 1;
                    let id = next_id;
                    tracing::debug!("[通道] 发命令 {}", p.cmd.name());
                    if let Err(e) = c.send(&ClientMsg::Cmd { id, cmd: p.cmd }).await {
                        let _ = p.reply.send(Err(SERVICE_DOWN.to_string()));
                        break Err(e);
                    }
                    pending.insert(id, p.reply);
                }
            },
            r = stop.changed() => {
                if r.is_err() || *stop.borrow() {
                    break Ok(());
                }
            }
        }
    };
    for (_, tx) in pending {
        let _ = tx.send(Err(SERVICE_DOWN.to_string()));
    }
    r
}

// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd_line(id: u64, cmd: &Command) -> Vec<u8> {
        encode(&ClientMsg::Cmd {
            id,
            cmd: cmd.clone(),
        })
    }

    #[test]
    fn round_trip_all_messages() {
        let cmds = vec![
            Command::SetHostEnabled { on: true },
            Command::RegeneratePairingCode,
            Command::ResumePairing,
            Command::Revoke {
                peer_id: "abc".into(),
            },
            Command::EndExtend,
            Command::SetBuiltinServer { on: false },
            Command::BuiltinStart,
            Command::BuiltinUseFreePorts,
            Command::SetPublicAddress {
                address: "home.example.com".into(),
            },
            Command::ApplyJoinCode {
                code: "VV1XXXX".into(),
            },
            Command::JoinCode,
            Command::PushSettings {
                settings: Box::default(),
            },
            Command::ImportIdentity {
                host_key: "00".repeat(32),
                host_state: Some("{}".into()),
                trusted_devices: None,
            },
            Command::Shutdown,
            Command::ExportLogs,
        ];
        for (i, c) in cmds.iter().enumerate() {
            let line = cmd_line(i as u64, c);
            assert_eq!(*line.last().unwrap(), b'\n');
            assert!(!line[..line.len() - 1].contains(&b'\n'), "一行里不能有换行");
            match decode_client(&line[..line.len() - 1]) {
                Ok(ClientMsg::Cmd { id, cmd }) => {
                    assert_eq!(id, i as u64);
                    assert_eq!(cmd.name(), c.name());
                    assert_eq!(encode(&cmd), encode(c));
                }
                _ => panic!("{} 没解析回来", c.name()),
            }
        }
        let mut snap = HostSnapshot::default();
        snap.host.phase = HostPhase::Starting("正在准备…".into());
        snap.host.device_code = Some("123456789".into());
        snap.host.paused_until =
            Some(std::time::UNIX_EPOCH + Duration::from_millis(1_700_000_000_123));
        snap.builtin.reach = super::super::builtin_server::Reach::Maybe;
        let msgs = vec![
            ServerMsg::Hello {
                protocol: PROTOCOL_VERSION,
                version: "0.4.0".into(),
                blank_identity: true,
                features: server_features(),
            },
            ServerMsg::Hello {
                protocol: PROTOCOL_VERSION,
                version: "0.4.0".into(),
                blank_identity: false,
                features: Vec::new(),
            },
            ServerMsg::State {
                state: Box::new(snap),
            },
            ServerMsg::Reply {
                id: 3,
                ok: false,
                error: Some("不行".into()),
                value: None,
            },
            ServerMsg::Reply {
                id: 4,
                ok: true,
                error: None,
                value: Some(7843.into()),
            },
            ServerMsg::Toast { text: "x".into() },
            ServerMsg::Error {
                message: "y".into(),
            },
        ];
        for m in msgs {
            let line = encode(&m);
            assert_eq!(decode_server(&line[..line.len() - 1]).unwrap(), m);
        }
        // 时间写成 Unix 毫秒。
        let h = HostView {
            paused_until: Some(std::time::UNIX_EPOCH + Duration::from_millis(42)),
            ..Default::default()
        };
        let t = serde_json::to_string(&h).unwrap();
        assert!(t.contains(r#""paused_until":42"#), "{t}");
    }

    /// 导出日志这条命令：没有任何参数（带了也不认），旧的后台进程的招呼（没有 features）照样能解析。
    #[test]
    fn export_logs_protocol() {
        let line = cmd_line(5, &Command::ExportLogs);
        assert_eq!(
            String::from_utf8_lossy(&line).trim_end(),
            r#"{"type":"cmd","id":5,"cmd":{"name":"export_logs"}}"#
        );
        // 多给的字段（例如想指定路径）被忽略，命令本身不带路径。
        match decode_client(
            br#"{"type":"cmd","id":6,"cmd":{"name":"export_logs","dir":"C:/Windows"}}"#,
        ) {
            Ok(ClientMsg::Cmd { id: 6, cmd }) => {
                assert_eq!(cmd.name(), "export_logs");
                assert_eq!(encode(&cmd), encode(&Command::ExportLogs));
            }
            _ => panic!("没解析回来"),
        }
        // 旧版本的招呼。
        match decode_server(
            br#"{"type":"hello","protocol":1,"version":"0.4.0","blank_identity":false}"#,
        ) {
            Ok(ServerMsg::Hello { features, .. }) => assert!(features.is_empty()),
            other => panic!("{other:?}"),
        }
        // 新版本的招呼里声明了导出日志。
        let hello = encode(&ServerMsg::Hello {
            protocol: PROTOCOL_VERSION,
            version: "x".into(),
            blank_identity: false,
            features: server_features(),
        });
        assert!(String::from_utf8_lossy(&hello).contains(r#""features":["export_logs"]"#));
        // 回答里的路径要像导出文件、在固定的文件夹里、不能有“..”。
        let dir = std::env::temp_dir().join(format!("vv-acc-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("vv远程-日志-20261216-120000.zip");
        std::fs::write(&good, b"PK").unwrap();
        let v = |p: &Path| serde_json::json!({ "zip": p.display().to_string() });
        assert_eq!(accept_service_export(&v(&good), Some(&dir)).unwrap(), good);
        assert_eq!(accept_service_export(&v(&good), None).unwrap(), good);
        assert!(accept_service_export(&v(&good), Some(&dir.join("x"))).is_err());
        let wrong_name = dir.join("secret.zip");
        std::fs::write(&wrong_name, b"PK").unwrap();
        assert!(accept_service_export(&v(&wrong_name), None).is_err());
        let dotdot = dir.join("..").join("vv远程-日志-1.zip");
        assert!(accept_service_export(&v(&dotdot), None).is_err());
        assert!(accept_service_export(&serde_json::json!({}), None).is_err());
        assert!(accept_service_export(&serde_json::json!({"zip": 5}), None).is_err());
        let missing = dir.join("vv远程-日志-2.zip");
        assert!(accept_service_export(&v(&missing), None).is_err());
        #[cfg(unix)]
        {
            let link = dir.join("vv远程-日志-3.zip");
            std::os::unix::fs::symlink(&good, &link).unwrap();
            assert!(accept_service_export(&v(&link), None).is_err(), "不认链接");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_input_gives_errors_not_panics() {
        assert!(matches!(decode_client(b"not json"), Err((None, _))));
        assert!(matches!(decode_client(b"[1,2]"), Err((None, _))));
        assert!(matches!(decode_client(b"\"x\""), Err((None, _))));
        // 不认识的命令：能认出编号就带上。
        assert!(matches!(
            decode_client(br#"{"type":"cmd","id":9,"cmd":{"name":"rm_rf"}}"#),
            Err((Some(9), _))
        ));
        // 参数类型不对。
        assert!(matches!(
            decode_client(br#"{"type":"cmd","id":2,"cmd":{"name":"set_host_enabled","on":"yes"}}"#),
            Err((Some(2), _))
        ));
        assert!(matches!(
            decode_client(br#"{"type":"cmd","id":-1,"cmd":{"name":"shutdown"}}"#),
            Err((None, _))
        ));
        // 很深的嵌套：serde_json 有递归上限，返回错误。
        let deep = "[".repeat(100_000);
        assert!(decode_client(deep.as_bytes()).is_err());
        let deep_obj = format!(
            r#"{{"type":"cmd","id":1,"cmd":{{"name":"push_settings","settings":{}}}}}"#,
            "[".repeat(50_000)
        );
        assert!(decode_client(deep_obj.as_bytes()).is_err());
        // 握手。
        assert_eq!(hello_protocol(br#"{"type":"hello","protocol":1}"#), Ok(1));
        assert!(hello_protocol(br#"{"type":"hello","protocol":99999999999}"#).is_err());
        assert!(hello_protocol(br#"{"type":"state"}"#).is_err());
        assert!(hello_protocol(b"\xff\xfe").is_err());
        assert!(decode_server(b"{}").is_err());
    }

    /// 模糊测试：随机字节、对合法行做随机改动（删、改、插、截断），解析都不 panic。
    #[test]
    fn fuzz_decoders_never_panic() {
        let seeds: Vec<Vec<u8>> = vec![
            cmd_line(1, &Command::SetHostEnabled { on: true }),
            cmd_line(
                2,
                &Command::ImportIdentity {
                    host_key: "ab".repeat(32),
                    host_state: Some(r#"{"code":"123456789","token":"t"}"#.into()),
                    trusted_devices: Some(r#"{"version":1,"devices":[]}"#.into()),
                },
            ),
            cmd_line(
                3,
                &Command::PushSettings {
                    settings: Box::default(),
                },
            ),
            encode(&ServerMsg::State {
                state: Box::default(),
            }),
            br#"{"type":"hello","protocol":1,"version":"0.4.0"}"#.to_vec(),
        ];
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for round in 0..30_000 {
            let mut v = if round % 5 == 0 {
                (0..(next() % 300))
                    .map(|_| next() as u8)
                    .collect::<Vec<u8>>()
            } else {
                seeds[(next() % seeds.len() as u64) as usize].clone()
            };
            for _ in 0..(next() % 6) {
                if v.is_empty() {
                    break;
                }
                let i = (next() % v.len() as u64) as usize;
                match next() % 4 {
                    0 => {
                        v.remove(i);
                    }
                    1 => v[i] = next() as u8,
                    2 => {
                        let pool = b"{}[]\":,0-9e\\u";
                        v.insert(i, pool[(next() % pool.len() as u64) as usize]);
                    }
                    _ => v.truncate(i),
                }
            }
            let _ = decode_client(&v);
            let _ = decode_server(&v);
            let _ = hello_protocol(&v);
        }
    }

    #[tokio::test]
    async fn line_reader_limits_and_splits() {
        let data = b"abc\n\ndef\nlast".to_vec();
        let mut r = LineReader::new(&data[..], 10);
        assert_eq!(r.next_line().await.unwrap().unwrap(), b"abc");
        assert_eq!(r.next_line().await.unwrap().unwrap(), b"");
        assert_eq!(r.next_line().await.unwrap().unwrap(), b"def");
        assert_eq!(r.next_line().await.unwrap().unwrap(), b"last");
        assert!(r.next_line().await.unwrap().is_none());
        let long = [b'x'; 100];
        let mut r = LineReader::new(&long[..], 10);
        assert!(matches!(r.next_line().await, Err(LineError::TooLong)));
        let mut long_nl = vec![b'y'; 11];
        long_nl.push(b'\n');
        let mut r = LineReader::new(&long_nl[..], 10);
        assert!(matches!(r.next_line().await, Err(LineError::TooLong)));
        let mut ok = vec![b'z'; 10];
        ok.push(b'\n');
        let mut r = LineReader::new(&ok[..], 10);
        assert_eq!(r.next_line().await.unwrap().unwrap().len(), 10);
    }

    #[test]
    fn env_overrides_only_outside_release_service() {
        assert!(env_overrides_allowed(false, false));
        assert!(env_overrides_allowed(false, true));
        assert!(env_overrides_allowed(true, true));
        assert!(
            !env_overrides_allowed(true, false),
            "发布版的后台被控进程一律不读"
        );
    }

    #[test]
    fn addresses() {
        let d = Path::new("/tmp/x");
        if cfg!(windows) {
            assert_eq!(IpcAddr::default_for(d).as_str(), DEFAULT_PIPE_NAME);
            assert_eq!(IpcAddr::parse("abc").as_str(), r"\\.\pipe\abc");
        } else {
            assert_eq!(IpcAddr::default_for(d).as_str(), "/tmp/x/host.sock");
            assert_eq!(IpcAddr::parse(" /a/b.sock ").as_str(), "/a/b.sock");
        }
    }
}
