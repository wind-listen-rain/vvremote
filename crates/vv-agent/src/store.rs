//! 本地文件：密钥、被控端注册信息、信任列表（被控端）和已配对的被控端（主控端）。
//!
//! 默认都放在 `~/.vv`（Windows 为 `%USERPROFILE%\.vv`）。所有文件都先写临时文件再改名（原子替换），
//! Unix 上权限为 0600（目录 0700）；Windows 上依赖用户目录本身的访问控制。
//!
//! | 文件 | 用途 |
//! |---|---|
//! | `host.key` | 被控端 iroh 身份 |
//! | `host-state.json` | 被控端设备码、令牌、配对码 |
//! | `trusted-devices.json` | 被控端信任的主控端列表 |
//! | `controller.key` | 主控端 iroh 身份（被控端据此认出已配对的主控端） |
//! | `known-hosts.json` | 主控端记住的被控端身份（按设备码） |

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use iroh::SecretKey;
use serde::{Deserialize, Serialize};
use vv_proto::session::{from_hex, to_hex};

use crate::error::Error;

/// 被控端密钥文件名。
pub const HOST_KEY_FILE: &str = "host.key";
/// 被控端注册信息文件名。
pub const HOST_STATE_FILE: &str = "host-state.json";
/// 信任列表文件名。
pub const TRUSTED_DEVICES_FILE: &str = "trusted-devices.json";
/// 主控端密钥文件名。
pub const CONTROLLER_KEY_FILE: &str = "controller.key";
/// 主控端记住的被控端文件名。
pub const KNOWN_HOSTS_FILE: &str = "known-hosts.json";

/// 默认的数据目录：`~/.vv`（Windows 为 `%USERPROFILE%\.vv`）。
pub fn default_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .filter(|_| cfg!(windows))
        .or_else(|| std::env::var_os("HOME"))
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".vv")
}

fn storage_err(path: &Path, e: impl std::fmt::Display) -> Error {
    Error::Storage(format!("{}：{e}", path.display()))
}

/// 创建数据目录（Unix 上权限 0700）。
pub(crate) fn ensure_dir(dir: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(dir).map_err(|e| storage_err(dir, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// 原子地写文件：先写同目录下的临时文件（Unix 上权限 0600）并落盘，再改名覆盖。
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<(), Error> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure_dir(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "vv".to_string());
    let tmp = dir.join(format!(".{name}.tmp{:016x}", rand::random::<u64>()));
    let res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        // Windows 上 std::fs::rename 会覆盖已存在的目标文件（MoveFileEx + REPLACE_EXISTING）。
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(storage_err(path, e));
    }
    Ok(())
}

/// 读取密钥文件；不存在就生成并保存。返回 `(密钥, 是否新生成)`。
pub(crate) fn load_or_create_key(path: &Path) -> Result<(SecretKey, bool), Error> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            let bytes =
                from_hex(&s).ok_or_else(|| storage_err(path, "密钥文件内容不是十六进制"))?;
            let arr: [u8; 32] = bytes
                .try_into()
                .map_err(|_| storage_err(path, "密钥文件长度不对（应为 32 字节）"))?;
            Ok((SecretKey::from_bytes(&arr), false))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = SecretKey::generate();
            write_atomic(path, to_hex(&key.to_bytes()).as_bytes())?;
            Ok((key, true))
        }
        Err(e) => Err(storage_err(path, e)),
    }
}

/// 被控端保存在本地的状态。
///
/// `server`、`code`、`token` 是现在用的服务器和它给的设备码、令牌（旧版本只认这三项，所以一直保留）；
/// `registrations` 按服务器分别记住每台服务器给过的设备码和令牌，换到另一台服务器再换回来时，
/// 带上那台服务器当初给的令牌，就能拿回同一个设备码（0.3.1 起；旧文件读进来时自动补上）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct HostState {
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub token: String,
    /// 当前的 6 位配对码（只保存在本机，从不发给服务器）。
    #[serde(default)]
    pub pairing_code: String,
    /// 各台服务器给的设备码和令牌（最近用过的在前）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub registrations: Vec<ServerRegistration>,
}

/// 在一台服务器上的注册：这台服务器的地址（规范化后）和它给的设备码、令牌。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ServerRegistration {
    /// 这台服务器的地址（`http://主机:端口`，规范化后；一台服务器可以有好几个）。
    #[serde(default)]
    pub servers: Vec<String>,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub token: String,
    /// 最近一次用它的时间（Unix 秒），条目太多时淘汰最久没用的。
    #[serde(default)]
    pub last_used: u64,
}

/// 最多记住几台服务器的注册。
pub(crate) const MAX_REGISTRATIONS: usize = 8;

/// 服务器地址的规范写法（用来判断是不是同一台服务器）：`http://主机:端口`，主机名小写，没写端口时补 7843。
pub(crate) fn server_key(s: &str) -> String {
    vv_proto::joincode::canonical_server(s).unwrap_or_else(|| s.trim().to_ascii_lowercase())
}

impl HostState {
    /// 旧格式（只有一份设备码和令牌）补成按服务器记的格式，不丢现有的设备码。
    pub fn migrate(&mut self) {
        if self.registrations.is_empty() && !self.code.is_empty() {
            let servers = if self.server.trim().is_empty() {
                Vec::new()
            } else {
                vec![server_key(&self.server)]
            };
            self.registrations.push(ServerRegistration {
                servers,
                code: self.code.clone(),
                token: self.token.clone(),
                last_used: now_unix(),
            });
        }
    }

    /// 注册时要带上的设备码和令牌：`servers` 里任一个地址对得上的那台服务器给的；都对不上时（第一次用
    /// 这台服务器，或者它的地址变了）带最近用过的那一份——同一台服务器换了地址，令牌照样验证得过，
    /// 设备码不变；真是另一台服务器，令牌验证不过，换发新码，没有别的影响。
    pub fn credentials_for(&self, servers: &[String]) -> Option<(String, String)> {
        let keys: Vec<String> = servers.iter().map(|s| server_key(s)).collect();
        // 条目按最近用过的在前排好（见 record），所以取第一个对得上的。
        let matched = self
            .registrations
            .iter()
            .find(|r| r.servers.iter().any(|s| keys.contains(s)));
        matched
            .or_else(|| self.registrations.first())
            .filter(|r| !r.code.is_empty())
            .map(|r| (r.code.clone(), r.token.clone()))
    }

    /// 记下在 `servers`（同一台服务器的地址）上注册得到的设备码和令牌，并把它设为“现在用的”。
    ///
    /// 设备码和令牌都与某个条目相同的，就是同一份注册：把地址并进去。否则是另一台服务器（或那台服务器
    /// 换发了新码）：新建一条。这些地址从别的条目里去掉（同一个地址眼下属于这台服务器），去掉后没有地址的
    /// 条目删掉。最多留 [`MAX_REGISTRATIONS`] 条，淘汰最久没用的。
    pub fn record(&mut self, current: &str, servers: &[String], code: &str, token: &str) {
        let now = now_unix();
        let mut keys: Vec<String> = Vec::new();
        for s in std::iter::once(current).chain(servers.iter().map(String::as_str)) {
            let k = server_key(s);
            if !k.is_empty() && !keys.contains(&k) {
                keys.push(k);
            }
        }
        let pos = self
            .registrations
            .iter()
            .position(|r| r.code == code && r.token == token);
        for (i, r) in self.registrations.iter_mut().enumerate() {
            if Some(i) != pos {
                r.servers.retain(|s| !keys.contains(s));
            }
        }
        match pos {
            Some(i) => {
                let r = &mut self.registrations[i];
                for k in &keys {
                    if !r.servers.contains(k) {
                        r.servers.push(k.clone());
                    }
                }
                r.last_used = now;
            }
            None => self.registrations.push(ServerRegistration {
                servers: keys,
                code: code.to_string(),
                token: token.to_string(),
                last_used: now,
            }),
        }
        let is_cur = |r: &ServerRegistration| r.code == code && r.token == token;
        self.registrations
            .retain(|r| !r.servers.is_empty() || is_cur(r));
        // 最近用过的在前（刚记下的这条排最前）。
        self.registrations
            .sort_by_key(|r| (!is_cur(r), std::cmp::Reverse(r.last_used)));
        self.registrations.truncate(MAX_REGISTRATIONS);
        self.server = current.to_string();
        self.code = code.to_string();
        self.token = token.to_string();
    }
}

pub(crate) fn load_host_state(path: &Path) -> HostState {
    let mut st: HostState = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    st.migrate();
    st
}

pub(crate) fn save_host_state(path: &Path, st: &HostState) -> Result<(), Error> {
    let s = serde_json::to_string_pretty(st).map_err(|e| storage_err(path, e))?;
    write_atomic(path, s.as_bytes())
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 读一个 JSON 列表文件；不存在时为空。内容解析不了（断电、磁盘错误、被别的软件改写）时返回
/// [`LoadError::Corrupt`]，读不出来（没有权限、被占用）时返回 [`LoadError::Io`]：前者可以备份后重来，
/// 后者可能只是一时的，不能动文件。
fn load_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T, LoadError> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| LoadError::Corrupt(storage_err(path, e))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(LoadError::Io(storage_err(path, e))),
    }
}

enum LoadError {
    Corrupt(Error),
    Io(Error),
}

impl From<LoadError> for Error {
    fn from(e: LoadError) -> Self {
        match e {
            LoadError::Corrupt(e) | LoadError::Io(e) => e,
        }
    }
}

/// 同 [`load_json`]，但内容坏了时把原文件改名成 `<文件名>.损坏-<时间>` 留作备份，按空列表继续；
/// 第二项是给用户看的说明（没坏时为 `None`）。
fn load_or_set_aside<T: serde::de::DeserializeOwned + Default>(
    path: &Path,
) -> Result<(T, Option<String>), Error> {
    let e = match load_json(path) {
        Ok(v) => return Ok((v, None)),
        Err(LoadError::Io(e)) => return Err(e),
        Err(LoadError::Corrupt(e)) => e,
    };
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".损坏-{}", now_unix()));
    let backup = path.with_file_name(name);
    std::fs::rename(path, &backup).map_err(|e| storage_err(path, e))?;
    let msg = format!(
        "文件内容损坏，已改名备份为 {}，按空列表继续（{e}）",
        backup.display()
    );
    tracing::warn!("{msg}");
    Ok((T::default(), Some(msg)))
}

/// 被控端信任的一台主控端。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedDevice {
    /// 对方的身份（不透明字符串）。
    pub peer_id: String,
    /// 对方自报的设备名称。
    pub name: String,
    /// 配对时间（Unix 秒）。
    pub paired_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    devices: Vec<TrustedDevice>,
}

/// 被控端的信任列表。每次读取都从文件读，这样另一个进程（例如 `vv devices revoke`）
/// 的修改会立即生效；修改时先读后写，并在进程内加锁。
#[derive(Debug)]
pub(crate) struct TrustStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl TrustStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    fn load(&self) -> Result<TrustFile, Error> {
        Ok(load_json(&self.path)?)
    }

    /// 文件内容坏了就改名备份、从空列表开始，返回给用户看的说明；没坏（或读不出来）时什么也不做。
    /// 只在启动时和要修改列表时做：平时读到坏文件只当作“不信任”，不碰文件，也不断开正在控制的连接。
    pub fn repair(&self) -> Option<String> {
        let _g = self.lock.lock().expect("锁中毒");
        load_or_set_aside::<TrustFile>(&self.path)
            .ok()
            .and_then(|(_, w)| w)
    }

    fn save(&self, f: &TrustFile) -> Result<(), Error> {
        let s = serde_json::to_string_pretty(f).map_err(|e| storage_err(&self.path, e))?;
        write_atomic(&self.path, s.as_bytes())
    }

    pub fn list(&self) -> Result<Vec<TrustedDevice>, Error> {
        Ok(self.load()?.devices)
    }

    /// 是否信任；文件损坏时一律不信任（宁可拒绝）。
    pub fn get(&self, peer_id: &str) -> Option<TrustedDevice> {
        match self.load() {
            Ok(f) => f.devices.into_iter().find(|d| d.peer_id == peer_id),
            Err(e) => {
                tracing::warn!("读取信任列表失败，按不信任处理：{e}");
                None
            }
        }
    }

    /// 名单里确实没有这台设备。读不出来或内容坏了时返回 `false`（说不准）：正在控制的连接只在
    /// 这里返回 `true` 时才断开，免得文件一时被占用就把所有人断掉。
    pub fn surely_untrusted(&self, peer_id: &str) -> bool {
        self.load()
            .is_ok_and(|f| f.devices.iter().all(|d| d.peer_id != peer_id))
    }

    /// 添加或更新一台设备（原来的文件坏了时先备份，从空列表开始）。
    pub fn add(&self, peer_id: &str, name: &str) -> Result<TrustedDevice, Error> {
        let _g = self.lock.lock().expect("锁中毒");
        let (mut f, _) = load_or_set_aside::<TrustFile>(&self.path)?;
        f.version = 1;
        f.devices.retain(|d| d.peer_id != peer_id);
        let dev = TrustedDevice {
            peer_id: peer_id.to_string(),
            name: name.to_string(),
            paired_at: now_unix(),
        };
        f.devices.push(dev.clone());
        self.save(&f)?;
        Ok(dev)
    }

    /// 按完整身份移除。
    pub fn remove(&self, peer_id: &str) -> Result<Option<TrustedDevice>, Error> {
        let _g = self.lock.lock().expect("锁中毒");
        let (mut f, _) = load_or_set_aside::<TrustFile>(&self.path)?;
        let Some(pos) = f.devices.iter().position(|d| d.peer_id == peer_id) else {
            return Ok(None);
        };
        let dev = f.devices.remove(pos);
        f.version = 1;
        self.save(&f)?;
        Ok(Some(dev))
    }
}

/// 主控端记住的一台被控端。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownHost {
    /// 设备码（9 位纯数字）。
    pub device_code: String,
    /// 被控端身份（不透明字符串）。
    pub peer_id: String,
    /// 被控端自报的名称。
    pub name: String,
    /// 配对时间（Unix 秒）。
    pub paired_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct KnownFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    hosts: Vec<KnownHost>,
}

/// 主控端记住的被控端（按设备码）。
#[derive(Debug)]
pub(crate) struct KnownHosts {
    path: PathBuf,
}

/// 进程内串行化对 known-hosts 文件的修改（同一进程可能有多个主控端会话）。
static KNOWN_LOCK: Mutex<()> = Mutex::new(());

impl KnownHosts {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn load(&self) -> Result<KnownFile, Error> {
        Ok(load_json(&self.path)?)
    }

    /// 文件内容坏了就改名备份、从空列表开始，返回给用户看的说明；没坏（或读不出来）时什么也不做。
    /// 之后连每台电脑都要重新输入配对码（身份由配对重新确认，不会因此认错电脑）。
    pub fn repair(&self) -> Option<String> {
        let _g = KNOWN_LOCK.lock().expect("锁中毒");
        load_or_set_aside::<KnownFile>(&self.path)
            .ok()
            .and_then(|(_, w)| w)
    }

    fn save(&self, f: &KnownFile) -> Result<(), Error> {
        let s = serde_json::to_string_pretty(f).map_err(|e| storage_err(&self.path, e))?;
        write_atomic(&self.path, s.as_bytes())
    }

    pub fn list(&self) -> Result<Vec<KnownHost>, Error> {
        Ok(self.load()?.hosts)
    }

    pub fn by_code(&self, code: &str) -> Result<Option<KnownHost>, Error> {
        Ok(self
            .load()?
            .hosts
            .into_iter()
            .find(|h| h.device_code == code))
    }

    pub fn by_peer(&self, peer_id: &str) -> Result<Option<KnownHost>, Error> {
        Ok(self
            .load()?
            .hosts
            .into_iter()
            .find(|h| h.peer_id == peer_id))
    }

    /// 记住（或更新）设备码对应的被控端。
    pub fn pin(&self, code: &str, peer_id: &str, name: &str) -> Result<(), Error> {
        let _g = KNOWN_LOCK.lock().expect("锁中毒");
        let (mut f, _) = load_or_set_aside::<KnownFile>(&self.path)?;
        f.version = 1;
        f.hosts.retain(|h| h.device_code != code);
        f.hosts.push(KnownHost {
            device_code: code.to_string(),
            peer_id: peer_id.to_string(),
            name: name.to_string(),
            paired_at: now_unix(),
        });
        self.save(&f)
    }

    /// 忘记某个设备码；返回是否真的删掉了。
    pub fn forget(&self, code: &str) -> Result<bool, Error> {
        let _g = KNOWN_LOCK.lock().expect("锁中毒");
        let mut f = self.load()?;
        let before = f.hosts.len();
        f.hosts.retain(|h| h.device_code != code);
        if f.hosts.len() == before {
            return Ok(false);
        }
        self.save(&f)?;
        Ok(true)
    }
}

/// 列出数据目录里被控端信任的主控端（不需要被控端在运行）。
pub fn trusted_devices(data_dir: &Path) -> Result<Vec<TrustedDevice>, Error> {
    TrustStore::new(data_dir.join(TRUSTED_DEVICES_FILE)).list()
}

/// 在数据目录里移除一台受信任的主控端（`peer_id` 可以是唯一的前缀）。
///
/// 正在运行的被控端会在约 2 秒内发现并断开它的连接。返回被移除的设备。
pub fn revoke_trusted_device(
    data_dir: &Path,
    peer_id: &str,
) -> Result<Option<TrustedDevice>, Error> {
    let store = TrustStore::new(data_dir.join(TRUSTED_DEVICES_FILE));
    let all = store.list()?;
    let matches: Vec<&TrustedDevice> = all
        .iter()
        .filter(|d| d.peer_id.starts_with(peer_id))
        .collect();
    match matches.as_slice() {
        [one] => store.remove(&one.peer_id),
        [] => Ok(None),
        _ => Err(Error::InvalidConfig(format!(
            "前缀 {peer_id} 匹配到多台设备，请写得更长一些"
        ))),
    }
}

// ---------------------------------------------------------------------------------------------
// 被控端身份的搬家（桌面版改成“后台服务方式”时，把界面进程里的被控身份交给后台进程）

/// 被控端身份三件套的内容（文件原文）。`host_state`、`trusted_devices` 没有时为 `None`。
#[derive(Clone, PartialEq, Eq)]
pub struct HostIdentity {
    /// `host.key` 的内容（32 字节的十六进制）。
    pub host_key: String,
    /// `host-state.json` 的内容。
    pub host_state: Option<String>,
    /// `trusted-devices.json` 的内容。
    pub trusted_devices: Option<String>,
}

impl std::fmt::Debug for HostIdentity {
    /// 不打印内容（密钥、令牌、配对码）。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostIdentity")
            .field("host_key", &"…")
            .field("host_state", &self.host_state.as_ref().map(|s| s.len()))
            .field(
                "trusted_devices",
                &self.trusted_devices.as_ref().map(|s| s.len()),
            )
            .finish()
    }
}

/// 身份三件套里每个文件最多多大（超过就不认，免得被塞进巨大的内容）。
pub const HOST_IDENTITY_FILE_MAX: usize = 256 * 1024;

/// 三件套的文件名。
pub const HOST_IDENTITY_FILES: [&str; 3] = [HOST_KEY_FILE, HOST_STATE_FILE, TRUSTED_DEVICES_FILE];

/// 数据目录里还没有被控端身份（三个文件都不存在）。
pub fn host_identity_is_blank(data_dir: &Path) -> bool {
    HOST_IDENTITY_FILES
        .iter()
        .all(|f| !data_dir.join(f).exists())
}

/// 读出数据目录里的被控端身份（没有 `host.key` 时为 `None`）。只读，不改任何文件；内容会先校验一遍。
pub fn read_host_identity(data_dir: &Path) -> Result<Option<HostIdentity>, Error> {
    let read = |name: &str| -> Result<Option<String>, Error> {
        let p = data_dir.join(name);
        match std::fs::metadata(&p) {
            Ok(m) if m.len() > HOST_IDENTITY_FILE_MAX as u64 => {
                Err(storage_err(&p, "文件太大，不像是 vv远程 写的"))
            }
            Ok(_) => std::fs::read_to_string(&p)
                .map(Some)
                .map_err(|e| storage_err(&p, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(storage_err(&p, e)),
        }
    };
    let Some(host_key) = read(HOST_KEY_FILE)? else {
        return Ok(None);
    };
    let id = HostIdentity {
        host_key,
        host_state: read(HOST_STATE_FILE)?,
        trusted_devices: read(TRUSTED_DEVICES_FILE)?,
    };
    validate_host_identity(&id)?;
    Ok(Some(id))
}

/// 校验后的身份：按内容解析过，写文件时写重新生成的内容（不原样照抄对方给的字节）。
struct CheckedIdentity {
    key: [u8; 32],
    state: Option<HostState>,
    trusted: Option<TrustFile>,
}

fn check_identity(id: &HostIdentity) -> Result<CheckedIdentity, Error> {
    let bad = |what: &str| Error::InvalidConfig(format!("要导入的被控端身份不对：{what}"));
    let too_big = |s: &str| s.len() > HOST_IDENTITY_FILE_MAX;
    if too_big(&id.host_key)
        || id.host_state.as_deref().is_some_and(too_big)
        || id.trusted_devices.as_deref().is_some_and(too_big)
    {
        return Err(bad("内容太大"));
    }
    let key: [u8; 32] = from_hex(&id.host_key)
        .ok_or_else(|| bad("密钥不是十六进制"))?
        .try_into()
        .map_err(|_| bad("密钥长度不对"))?;
    let state = match &id.host_state {
        None => None,
        Some(s) => {
            let mut st: HostState =
                serde_json::from_str(s).map_err(|_| bad("host-state.json 格式不对"))?;
            let ok_code =
                |c: &str| c.is_empty() || (c.len() <= 32 && c.chars().all(|x| x.is_ascii_digit()));
            if !ok_code(&st.code)
                || !ok_code(&st.pairing_code)
                || st.registrations.iter().any(|r| !ok_code(&r.code))
                || st.registrations.len() > 64
            {
                return Err(bad("host-state.json 里的设备码或配对码不对"));
            }
            st.migrate();
            Some(st)
        }
    };
    let trusted = match &id.trusted_devices {
        None => None,
        Some(s) => {
            let f: TrustFile =
                serde_json::from_str(s).map_err(|_| bad("trusted-devices.json 格式不对"))?;
            if f.devices.len() > 1000 {
                return Err(bad("信任列表太长"));
            }
            Some(f)
        }
    };
    Ok(CheckedIdentity {
        key,
        state,
        trusted,
    })
}

/// 只校验，不写。
pub fn validate_host_identity(id: &HostIdentity) -> Result<(), Error> {
    check_identity(id).map(|_| ())
}

/// 把身份写进数据目录。只在这里还是空白身份（三个文件都不存在）时才写；先校验内容，写的是按内容重新生成的文件。
/// 写到哪里由本函数决定（就是 `data_dir` 下那三个固定的文件名），调用方不能指定路径。
pub fn import_host_identity(data_dir: &Path, id: &HostIdentity) -> Result<(), Error> {
    let c = check_identity(id)?;
    if !host_identity_is_blank(data_dir) {
        return Err(Error::InvalidConfig(
            "这里已经有被控端身份了，不能再导入".into(),
        ));
    }
    // 先写信任列表和状态，最后写密钥：中途失败时“有没有密钥”仍能说明身份是否完整（没写成密钥时，下次还是空白）。
    if let Some(t) = &c.trusted {
        let s = serde_json::to_string_pretty(t).map_err(|e| Error::Storage(e.to_string()))?;
        write_atomic(&data_dir.join(TRUSTED_DEVICES_FILE), s.as_bytes())?;
    }
    if let Some(st) = &c.state {
        save_host_state(&data_dir.join(HOST_STATE_FILE), st)?;
    }
    write_atomic(&data_dir.join(HOST_KEY_FILE), to_hex(&c.key).as_bytes())?;
    Ok(())
}

/// 列出主控端记住的被控端。
pub fn known_hosts(data_dir: &Path) -> Result<Vec<KnownHost>, Error> {
    KnownHosts::new(data_dir.join(KNOWN_HOSTS_FILE)).list()
}

/// 主控端忘记某个设备码对应的被控端（之后需要用配对码重新配对）。返回是否真的删掉了。
pub fn forget_host(data_dir: &Path, device_code: &str) -> Result<bool, Error> {
    let code = vv_proto::normalize_code(device_code).ok_or(Error::InvalidDeviceCode)?;
    KnownHosts::new(data_dir.join(KNOWN_HOSTS_FILE)).forget(&code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        std::env::temp_dir().join(format!("vv-store-test-{:016x}", rand::random::<u64>()))
    }

    #[test]
    fn atomic_write_and_trust_roundtrip() {
        let dir = tmp();
        let t = TrustStore::new(dir.join(TRUSTED_DEVICES_FILE));
        assert!(t.list().unwrap().is_empty());
        t.add("aa11", "电脑 A").unwrap();
        t.add("bb22", "电脑 B").unwrap();
        t.add("aa11", "电脑 A2").unwrap();
        let l = t.list().unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(t.get("aa11").unwrap().name, "电脑 A2");
        assert!(revoke_trusted_device(&dir, "zz").unwrap().is_none());
        assert_eq!(
            revoke_trusted_device(&dir, "bb").unwrap().unwrap().peer_id,
            "bb22"
        );
        assert!(t.get("bb22").is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(dir.join(TRUSTED_DEVICES_FILE)).unwrap();
            assert_eq!(m.permissions().mode() & 0o777, 0o600);
        }
        // 没有残留的临时文件。
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_hosts_pin_and_forget() {
        let dir = tmp();
        let k = KnownHosts::new(dir.join(KNOWN_HOSTS_FILE));
        k.pin("123456789", "p1", "A").unwrap();
        k.pin("123456789", "p2", "B").unwrap();
        assert_eq!(k.by_code("123456789").unwrap().unwrap().peer_id, "p2");
        assert!(k.by_peer("p1").unwrap().is_none());
        assert!(forget_host(&dir, "123 456 789").unwrap());
        assert!(!forget_host(&dir, "123456789").unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn v(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn registrations_per_server() {
        // 旧格式：迁移成一条，设备码不丢。
        let mut st: HostState = serde_json::from_str(
            r#"{"server":"http://203.0.113.5:7843","code":"111111111","token":"ta","pairing_code":"123456"}"#,
        )
        .unwrap();
        st.migrate();
        assert_eq!(st.registrations.len(), 1);
        assert_eq!(st.registrations[0].servers, v(&["http://203.0.113.5:7843"]));
        // 写法不同也认得出（没写端口、大小写、末尾的斜杠）。
        assert_eq!(
            st.credentials_for(&v(&["203.0.113.5"])),
            Some(("111111111".into(), "ta".into()))
        );

        // 换到本机的内置服务器：没记过，先带最近用过的那份；服务器换发了新码。
        let builtin = v(&["http://127.0.0.1:7843", "http://192.168.1.5:7843"]);
        assert_eq!(st.credentials_for(&builtin).unwrap().0, "111111111");
        st.record("http://127.0.0.1:7843", &builtin, "222222222", "tb");
        assert_eq!(st.code, "222222222");
        assert_eq!(st.registrations.len(), 2);
        // 换回原来的服务器：拿到它当初给的。
        assert_eq!(
            st.credentials_for(&v(&["http://203.0.113.5:7843/"]))
                .unwrap()
                .0,
            "111111111"
        );
        st.record("http://203.0.113.5:7843", &[], "111111111", "ta");
        assert_eq!(st.registrations[0].code, "111111111", "最近用的在前");
        // 内置服务器的任一个地址对得上都算同一台。
        assert_eq!(
            st.credentials_for(&v(&["http://192.168.1.5:7843"]))
                .unwrap()
                .0,
            "222222222"
        );

        // 同一台服务器换了地址（令牌验证得过、设备码没变）：地址并进原来那条。
        st.record(
            "http://203.0.113.6:7843",
            &v(&["http://203.0.113.6:7843"]),
            "111111111",
            "ta",
        );
        assert_eq!(st.registrations.len(), 2);
        assert_eq!(
            st.credentials_for(&v(&["http://203.0.113.6:7843"]))
                .unwrap()
                .0,
            "111111111"
        );

        // 别的网络里同一个局域网地址上是另一台服务器：新的一条接管这个地址，旧条目里去掉它。
        st.record(
            "http://192.168.1.5:7843",
            &v(&["http://192.168.1.5:7843"]),
            "333333333",
            "tc",
        );
        assert_eq!(
            st.credentials_for(&v(&["http://192.168.1.5:7843"]))
                .unwrap()
                .0,
            "333333333"
        );
        assert_eq!(
            st.credentials_for(&v(&["http://127.0.0.1:7843"]))
                .unwrap()
                .0,
            "222222222",
            "内置服务器那条还在（127.0.0.1 还是它的）"
        );

        // 最多 8 条，淘汰最久没用的。
        for i in 0..12u32 {
            st.record(
                &format!("http://10.0.0.{i}:7843"),
                &[],
                &format!("9000000{i:02}"),
                "t",
            );
            if let Some(r) = st.registrations.first_mut() {
                r.last_used += u64::from(i) + 100;
            }
        }
        assert_eq!(st.registrations.len(), MAX_REGISTRATIONS);
        assert_eq!(st.registrations[0].code, "900000011");
        assert!(st.credentials_for(&v(&["http://10.0.0.0:7843"])).unwrap().0 != "900000000");

        // 序列化往返；旧版本只读顶层三项，顶层总是现在用的。
        let back: HostState = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
        assert_eq!(back.registrations, st.registrations);
        assert_eq!(back.code, "900000011");
        // 什么都没记过时不带。
        assert_eq!(HostState::default().credentials_for(&builtin), None);
    }

    #[test]
    fn corrupted_trust_file_means_untrusted() {
        let dir = tmp();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(TRUSTED_DEVICES_FILE), b"not json").unwrap();
        let t = TrustStore::new(dir.join(TRUSTED_DEVICES_FILE));
        assert!(t.get("aa").is_none());
        assert!(t.list().is_err());
        assert!(
            !t.surely_untrusted("aa"),
            "读不懂时说不准，不能断开已有连接"
        );
        assert!(dir.join(TRUSTED_DEVICES_FILE).exists(), "只读不碰文件");
        // 配对（添加）时备份坏文件，从空列表开始。
        t.add("aa", "x").unwrap();
        assert_eq!(t.list().unwrap().len(), 1);
        assert!(!t.surely_untrusted("aa") && t.surely_untrusted("bb"));
        assert_eq!(backups(&dir, TRUSTED_DEVICES_FILE), [b"not json".to_vec()]);
        assert!(t.repair().is_none(), "没坏时什么也不做");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 备份文件的内容。
    fn backups(dir: &Path, name: &str) -> Vec<Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&format!("{name}.损坏-"))
            })
            .map(|p| std::fs::read(p).unwrap())
            .collect()
    }

    #[test]
    fn corrupted_known_hosts_is_set_aside() {
        let dir = tmp();
        std::fs::create_dir_all(&dir).unwrap();
        let bad = b"\xff\xfe{half".to_vec();
        std::fs::write(dir.join(KNOWN_HOSTS_FILE), &bad).unwrap();
        let k = KnownHosts::new(dir.join(KNOWN_HOSTS_FILE));
        assert!(k.by_code("123456789").is_err());
        assert!(k.repair().unwrap().contains("损坏"));
        assert!(k.by_code("123456789").unwrap().is_none());
        k.pin("123456789", "p1", "A").unwrap();
        assert!(k.repair().is_none());
        assert_eq!(k.list().unwrap().len(), 1);
        assert_eq!(backups(&dir, KNOWN_HOSTS_FILE), [bad]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 读不出来（不是内容坏了）：不动文件，也说不准信不信任。
    #[test]
    fn unreadable_file_is_left_alone() {
        let dir = tmp();
        let p = dir.join(TRUSTED_DEVICES_FILE);
        std::fs::create_dir_all(&p).unwrap(); // 同名文件夹：读会出错，但不是“不存在”
        let t = TrustStore::new(p.clone());
        assert!(t.repair().is_none());
        assert!(t.add("aa", "x").is_err());
        assert!(t.get("aa").is_none());
        assert!(!t.surely_untrusted("aa"));
        assert!(p.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 身份搬家：从一个目录读出，导入另一个空白目录后内容等价；不空白的目录拒绝；坏内容拒绝。
    #[test]
    fn host_identity_moves_between_dirs() {
        let a = tmp();
        let b = tmp();
        ensure_dir(&a).unwrap();
        assert!(host_identity_is_blank(&a));
        assert!(read_host_identity(&a).unwrap().is_none());
        let (key, _) = load_or_create_key(&a.join(HOST_KEY_FILE)).unwrap();
        let mut st = HostState::default();
        st.record("http://203.0.113.1:7843", &[], "123456789", "tok");
        st.pairing_code = "654321".into();
        save_host_state(&a.join(HOST_STATE_FILE), &st).unwrap();
        TrustStore::new(a.join(TRUSTED_DEVICES_FILE))
            .add("peer-1", "甲")
            .unwrap();
        assert!(!host_identity_is_blank(&a));
        let id = read_host_identity(&a).unwrap().unwrap();
        assert!(!format!("{id:?}").contains(&to_hex(&key.to_bytes())));

        import_host_identity(&b, &id).unwrap();
        let (k2, fresh) = load_or_create_key(&b.join(HOST_KEY_FILE)).unwrap();
        assert!(!fresh);
        assert_eq!(k2.to_bytes(), key.to_bytes());
        let st2 = load_host_state(&b.join(HOST_STATE_FILE));
        assert_eq!(
            (st2.code.as_str(), st2.pairing_code.as_str()),
            ("123456789", "654321")
        );
        assert_eq!(trusted_devices(&b).unwrap().len(), 1);
        // 已经有身份：拒绝，文件不变。
        assert!(import_host_identity(&b, &id).is_err());

        // 坏内容。
        let c = tmp();
        let mut bad = id.clone();
        bad.host_key = "zz".into();
        assert!(import_host_identity(&c, &bad).is_err());
        let mut bad = id.clone();
        bad.host_key = "00".repeat(31);
        assert!(import_host_identity(&c, &bad).is_err());
        let mut bad = id.clone();
        bad.host_state = Some("{not json".into());
        assert!(import_host_identity(&c, &bad).is_err());
        let mut bad = id.clone();
        bad.host_state = Some(r#"{"code":"../../etc"}"#.into());
        assert!(import_host_identity(&c, &bad).is_err());
        let mut bad = id.clone();
        bad.trusted_devices = Some("[1,2".into());
        assert!(import_host_identity(&c, &bad).is_err());
        let mut bad = id.clone();
        bad.trusted_devices = Some("x".repeat(HOST_IDENTITY_FILE_MAX + 1));
        assert!(import_host_identity(&c, &bad).is_err());
        assert!(host_identity_is_blank(&c), "坏内容一个文件都不写");
        // 只有密钥也行。
        let only_key = HostIdentity {
            host_key: id.host_key.clone(),
            host_state: None,
            trusted_devices: None,
        };
        import_host_identity(&c, &only_key).unwrap();
        assert!(c.join(HOST_KEY_FILE).exists() && !c.join(HOST_STATE_FILE).exists());
        for d in [a, b, c] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}
