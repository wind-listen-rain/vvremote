//! 设置：保存在数据目录里的 `vvremote.json`（Unix 上权限 0600，里面有访问密钥）。

use std::collections::BTreeMap;
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

/// 设置文件名。
pub const SETTINGS_FILE: &str = "vvremote.json";

/// 当前的设置格式版本。
///
/// - 2：0.2.0 及以前。
/// - 3：加了服务器的候选地址（`server_candidates`）、服务器显示名（`server_name`）和内置服务器（`builtin_server`）。
///   旧文件读进来时自动迁移（见 [`Settings::migrate`]）；旧版本程序读新文件时忽略不认识的字段，`server` 仍然有效。
pub const SETTINGS_VERSION: u32 = 3;

// 串流画质相关的类型和服务器地址的规范化已原样搬到共享的 `vv-client` crate（安卓版也用），
// 序列化格式不变；这里在原位置转出，桌面版其它代码照旧用 `core::settings::…`。
pub use vv_client::stream::{
    BitrateMode, DisplayMode, FPS_CHOICES, LinkOutcome, OUTCOMES_KEEP, OUTCOMES_MAX_AGE,
    OutcomeKind, Resolution, StreamSettings, normalize_server,
};

/// 记住的一台远程电脑。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedHost {
    /// 9 位设备码（纯数字）。
    pub device_code: String,
    /// 对方报告的名称。
    pub name: String,
    /// 用户自己起的名称（优先显示）。
    #[serde(default)]
    pub custom_name: Option<String>,
    /// 上次连上的时间（Unix 秒）。
    #[serde(default)]
    pub last_connected: u64,
    /// 上次测得的线路速度。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_link: Option<LinkMemo>,
    /// 最近几次串流的结果（跑得顺的码率、因拥堵降下来的码率），自动码率据此更保守，规则见 `quality::history`。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<LinkOutcome>,
}

/// 记住的一次线路测速结果（连接时先显示出来，让用户心里有数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkMemo {
    /// 测得的速度（kbps）。
    pub estimate_kbps: u32,
    /// 是“至少这么多”（没测到线路的极限）。
    pub at_least: bool,
    /// 往返时延（毫秒）。
    #[serde(default)]
    pub rtt_ms: Option<u32>,
    /// 测量时间（Unix 秒）。
    pub measured_at: u64,
}

impl LinkMemo {
    /// 给普通用户看的一句话，例如“上次测得网速约 3.9 Mbps”“上次测得网速 26 Mbps 以上”（“最近连接”里显示）。
    pub fn short_text(&self) -> String {
        let m = super::quality::mbps_text((self.estimate_kbps + 50) / 100 * 100);
        if self.at_least {
            format!("上次测得网速 {m} 以上")
        } else {
            format!("上次测得网速约 {m}")
        }
    }

    /// 连接时显示的一句话，例如“上次测得网速约 3.9 Mbps，延迟 250 毫秒”。
    pub fn describe(&self) -> String {
        format!(
            "{}{}",
            self.short_text(),
            self.rtt_ms
                .map_or(String::new(), |r| format!("，延迟 {r} 毫秒"))
        )
    }
}

impl RememberedHost {
    pub fn display_name(&self) -> &str {
        self.custom_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.name)
    }
}

/// 全部设置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    /// 会合服务器地址，例如 `http://1.2.3.4:7843`。有候选地址时总是等于第一个（旧版本程序只认这一项）。
    pub server: String,
    /// 同一台服务器的一组候选地址（按优先顺序，例如家里 Wi-Fi 里的地址、外面能用的地址），一般来自连接码。
    /// 连接时同时去试，排在前面的通了就用它。为空时只用 `server`。用 [`Settings::servers`] 读、
    /// [`Settings::set_servers`] 写。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub server_candidates: Vec<String>,
    /// 服务器的显示名（来自连接码，例如“书房电脑”），可为空。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub server_name: String,
    /// 把这台电脑当服务器（内置服务器）。
    pub builtin_server: BuiltinServerSettings,
    /// 会合服务器的访问密钥（可为空）。
    pub access_key: String,
    /// 本机名称；空表示用计算机名。
    pub device_name: String,
    /// 登录系统后自动启动。
    pub autostart: bool,
    /// 启动时最小化窗口。
    pub start_minimized: bool,
    /// “允许控制本机”是否打开（下次启动时恢复）。
    pub host_enabled: bool,
    /// 首次设置是否已完成。
    pub setup_done: bool,
    pub stream: StreamSettings,
    /// 线路变差时自动降低画质并重连（每次连接最多两次）。
    pub auto_lower_quality: bool,
    /// 记住的远程电脑，最近连接的在前。
    pub remembered: Vec<RememberedHost>,
    /// 设备码 → 本地监听地址（127.0.0.x）。Moonlight 部分按地址区分电脑，所以一旦分配就不再改变。
    pub loopback_map: BTreeMap<String, Ipv4Addr>,
    /// Sunshine 程序位置（空表示默认位置）。
    pub sunshine_path: String,
    /// Moonlight 程序位置（空表示默认位置）。
    pub moonlight_path: String,
    /// 上次 Sunshine 自动选定的编码器（以及当时的显卡列表）。之后启动时直接指定它，
    /// Sunshine 只检测这一个编码器，省去逐个尝试的时间；显卡变了或它不可用时自动清除。
    pub encoder_memory: Option<EncoderMemory>,
    /// 控制远程电脑时按 Mac 的习惯使用快捷键（只在 macOS 上有这个选项）：Command 当作 Ctrl，
    /// Control 当作 Windows 徽标键。见 `core::keymap`。
    pub mac_shortcuts: bool,
    /// 被控端最近一次使用的键位方案（主控端请求的，见 `core::keymap`）；下次启动画面服务时直接用它，
    /// 免得同一台主控端每次连接都要重启一次画面服务。
    pub sunshine_keymap: String,
    /// 同步剪贴板文字：会话进行中，一台电脑上复制的文字可以在另一台上直接粘贴。两端都开着才同步。
    /// 见 `vv_agent::clipboard`。
    pub clipboard_sync: bool,
    /// 允许接收对方发来的文件（关掉时对方的“发送文件”不可用）。见 `vv_agent::transfer`。
    pub allow_receive_files: bool,
    /// 收到的文件放在哪里；空表示默认（系统“下载”文件夹下的 `vv远程`）。
    pub receive_dir: String,
    /// 经服务器中转时传文件的速度上限（Mbps），0 为不限。
    pub relay_file_mbps: u32,
    /// 自动检查新版本（图形界面启动约 30 秒后一次，之后每 24 小时一次；见 `core::update`）。
    /// 旧版本程序读到这个字段时忽略；旧文件里没有它时取默认值（开）。
    pub auto_check_update: bool,
    /// 允许控制本机时，允许对方使用麦克风（把对方的声音放进本机的虚拟麦克风设备）。默认开；
    /// 本机没有虚拟麦克风设备时对方本来就用不了。见 `core::mic`。
    pub mic_allow: bool,
    /// 允许控制本机时用哪个虚拟麦克风设备（播放设备名里包含这段文字就算，不分大小写）；空表示自动识别
    /// （VB-CABLE、Steam Streaming Microphone、BlackHole 2ch）。
    pub mic_output: String,
    /// 控制远程电脑时用本机的哪个麦克风（输入设备名）；空表示跟随系统默认。
    pub mic_input: String,
}

/// 内置服务器（“把这台电脑当服务器”）的设置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BuiltinServerSettings {
    /// 打开着（程序启动时自动拉起）。
    pub enabled: bool,
    /// 服务器端口（TCP 给连接用，同一个 UDP 端口给打洞用）。
    pub port: u16,
    /// 中转端口段的第一个端口（一共 [`super::builtin_server::RELAY_PORT_COUNT`] 个）。
    pub relay_start: u16,
    /// 用户手填的“对外地址”（域名、动态域名，或做了路由器端口转发的公网地址），可为空。
    pub public_address: String,
    /// 最近一次确认“有外网的设备连上过”的时间（Unix 秒，0 为没有）。
    pub outside_confirmed_at: u64,
}

impl Default for BuiltinServerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            port: super::builtin_server::DEFAULT_PORT,
            relay_start: super::builtin_server::DEFAULT_RELAY_START,
            public_address: String::new(),
            outside_confirmed_at: 0,
        }
    }
}

/// “经服务器中转时传文件的速度上限”可选的几档（Mbps，0 为不限）。
pub const RELAY_FILE_MBPS_CHOICES: [u32; 6] = [2, 4, 8, 16, 32, 0];

/// 记住的编码器。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderMemory {
    /// Sunshine 的编码器名称，例如 `nvenc`、`quicksync`、`amdvce`。
    pub encoder: String,
    /// 记下时的显卡（显示适配器）名称列表。
    pub adapters: Vec<String>,
    /// 记下的时间（Unix 秒）。
    pub saved_at: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            server: String::new(),
            server_candidates: Vec::new(),
            server_name: String::new(),
            builtin_server: BuiltinServerSettings::default(),
            access_key: String::new(),
            device_name: String::new(),
            autostart: false,
            start_minimized: false,
            host_enabled: false,
            setup_done: false,
            stream: StreamSettings::default(),
            auto_lower_quality: true,
            remembered: Vec::new(),
            loopback_map: BTreeMap::new(),
            sunshine_path: String::new(),
            moonlight_path: String::new(),
            encoder_memory: None,
            mac_shortcuts: true,
            sunshine_keymap: vv_proto::session::keymap::DEFAULT.into(),
            clipboard_sync: true,
            allow_receive_files: true,
            receive_dir: String::new(),
            relay_file_mbps: vv_agent::transfer::DEFAULT_RELAY_LIMIT_MBPS,
            auto_check_update: true,
            mic_allow: true,
            mic_output: String::new(),
            mic_input: String::new(),
        }
    }
}

impl Settings {
    /// 收到的文件放在哪里（没设置时为默认位置）。
    pub fn receive_dir_path(&self) -> std::path::PathBuf {
        let d = self.receive_dir.trim();
        if d.is_empty() {
            vv_agent::transfer::sys::default_receive_dir()
        } else {
            std::path::PathBuf::from(d)
        }
    }

    /// 文件互传的设置。
    pub fn transfer_settings(&self) -> vv_agent::TransferSettings {
        vv_agent::TransferSettings {
            receive_dir: self.receive_dir_path(),
            allow_receive: self.allow_receive_files,
            relay_limit: vv_agent::transfer::mbps_to_bytes(self.relay_file_mbps),
        }
    }

    /// 访问密钥（空字符串视为没有）。
    pub fn access_key_opt(&self) -> Option<String> {
        let k = self.access_key.trim();
        (!k.is_empty()).then(|| k.to_string())
    }

    /// 规范化服务器地址：去掉首尾空白；没写 `http://` 时补上；没写端口时补默认的 7843。
    pub fn normalized_server(&self) -> String {
        normalize_server(&self.server)
    }

    /// 实际要用的服务器地址（规范化过，按优先顺序）：有候选地址、且 `server` 是其中之一（或为空）时用候选地址；
    /// 否则只用 `server`（`server` 不在候选地址里，说明它是后来被旧版本程序或手工改过的，以它为准）。
    pub fn servers(&self) -> Vec<String> {
        let primary = self.normalized_server();
        let cands: Vec<String> = self
            .server_candidates
            .iter()
            .map(|s| normalize_server(s))
            .filter(|s| !s.is_empty())
            .collect();
        let list = if !cands.is_empty() && (primary.is_empty() || cands.contains(&primary)) {
            cands
        } else {
            vec![primary]
        };
        vv_agent::server_list("", &list)
    }

    /// 换一组服务器地址（按优先顺序）：`server` 设为第一个，只有一个时不另存候选地址。
    pub fn set_servers(&mut self, list: &[String]) {
        let list = vv_agent::server_list(
            "",
            &list.iter().map(|s| normalize_server(s)).collect::<Vec<_>>(),
        );
        self.server = list.first().cloned().unwrap_or_default();
        self.server_candidates = if list.len() > 1 { list } else { Vec::new() };
    }

    /// 读进旧版本的设置文件后调用：补上新版本的默认值，修正不一致的地方。
    pub fn migrate(&mut self) {
        if self.version < 3 {
            // 2 → 3：只有 `server` 一项，候选地址留空（等于只用它）；内置服务器默认关闭（字段缺省时已是默认值）。
            self.server_candidates.clear();
        }
        // 候选地址和 `server` 对不上（例如被旧版本程序改过 `server`）：以 `server` 为准，丢掉过时的候选地址。
        let primary = self.normalized_server();
        if !self.server_candidates.is_empty()
            && !primary.is_empty()
            && !self
                .server_candidates
                .iter()
                .any(|c| normalize_server(c) == primary)
        {
            self.server_candidates.clear();
        }
        if self.builtin_server.port == 0 {
            self.builtin_server.port = super::builtin_server::DEFAULT_PORT;
        }
        if self.builtin_server.relay_start == 0 {
            self.builtin_server.relay_start = super::builtin_server::DEFAULT_RELAY_START;
        }
        self.version = SETTINGS_VERSION;
    }

    /// 设置页点“保存”前调用：草稿是打开设置页时抄的一份，期间程序自己记下的东西（最近连接、测速和串流历史、
    /// 本地地址分配、编码器、键位方案、开关）可能已经变了，从最新的 `now` 抄回来，免得被旧值盖掉。
    /// 服务器相关的几项另外处理（见 `ui::server::sync_server_fields`）。
    pub fn keep_runtime_fields(&mut self, now: &Settings) {
        self.host_enabled = now.host_enabled;
        self.setup_done = now.setup_done;
        self.remembered = now.remembered.clone();
        self.loopback_map = now.loopback_map.clone();
        self.encoder_memory = now.encoder_memory.clone();
        self.sunshine_keymap = now.sunshine_keymap.clone();
    }

    /// 找到记住的电脑。
    pub fn remembered(&self, device_code: &str) -> Option<&RememberedHost> {
        self.remembered
            .iter()
            .find(|h| h.device_code == device_code)
    }

    /// 连上后记住（或更新）一台电脑，并把它放到最前面。
    pub fn remember(&mut self, device_code: &str, name: &str, now: u64) {
        let mut entry = match self
            .remembered
            .iter()
            .position(|h| h.device_code == device_code)
        {
            Some(i) => self.remembered.remove(i),
            None => RememberedHost {
                device_code: device_code.to_string(),
                name: String::new(),
                custom_name: None,
                last_connected: 0,
                last_link: None,
                outcomes: Vec::new(),
            },
        };
        entry.name = name.to_string();
        entry.last_connected = now;
        self.remembered.insert(0, entry);
    }

    /// 记下一次测速结果。
    pub fn remember_link(&mut self, device_code: &str, memo: LinkMemo) {
        if let Some(h) = self
            .remembered
            .iter_mut()
            .find(|h| h.device_code == device_code)
        {
            h.last_link = Some(memo);
        }
    }

    /// 记下一次串流的结果：只留 [`OUTCOMES_KEEP`] 条、[`OUTCOMES_MAX_AGE`] 秒以内的。
    pub fn record_outcome(&mut self, device_code: &str, o: LinkOutcome) {
        if let Some(h) = self
            .remembered
            .iter_mut()
            .find(|h| h.device_code == device_code)
        {
            h.outcomes
                .retain(|x| o.at.saturating_sub(x.at) <= OUTCOMES_MAX_AGE);
            h.outcomes.push(o);
            let n = h.outcomes.len();
            if n > OUTCOMES_KEEP {
                h.outcomes.drain(..n - OUTCOMES_KEEP);
            }
        }
    }

    /// 改名（空名称表示恢复对方报告的名称）。
    pub fn rename(&mut self, device_code: &str, name: &str) -> bool {
        match self
            .remembered
            .iter_mut()
            .find(|h| h.device_code == device_code)
        {
            Some(h) => {
                let n = name.trim();
                h.custom_name = (!n.is_empty()).then(|| n.to_string());
                true
            }
            None => false,
        }
    }

    /// 忘记一台电脑。它的本地地址**不**释放：Moonlight 部分按地址区分电脑，
    /// 把同一个地址分给另一台电脑会让 Moonlight 以为“地址后面换了电脑”而拒绝连接。
    pub fn forget(&mut self, device_code: &str) -> bool {
        let before = self.remembered.len();
        self.remembered.retain(|h| h.device_code != device_code);
        before != self.remembered.len()
    }

    /// 为一台远程电脑分配（或取回）固定的本地回环地址：127.0.0.2、127.0.0.3……
    /// 127.0.0.1 留给本机自己的 Sunshine。地址用完时返回 `None`。
    pub fn loopback_for(&mut self, device_code: &str) -> Option<Ipv4Addr> {
        if let Some(a) = self.loopback_map.get(device_code) {
            return Some(*a);
        }
        let used: std::collections::HashSet<Ipv4Addr> =
            self.loopback_map.values().copied().collect();
        let addr = (2..=254u8)
            .map(|n| Ipv4Addr::new(127, 0, 0, n))
            .find(|a| !used.contains(a))?;
        self.loopback_map.insert(device_code.to_string(), addr);
        Some(addr)
    }
}

// ---------------------------------------------------------------------------------------------
// 后台服务方式（见 `core::host_ipc`）：设置分成“被控这一半”和“界面（主控）这一半”
//
// 被控那一半跑在后台进程里时，后台进程是被控相关设置的唯一真相。每个字段归哪边：
//
// | 字段 | 归属 | 界面推给后台时，后台是否采用 | 后台报给界面时，界面是否照抄 |
// |---|---|---|---|
// | `version` | 各自 | 否 | 否 |
// | `server`、`server_candidates`、`server_name`、`access_key` | 两边共用，以后台为准 | 是 | 是 |
// | `device_name` | 两边共用，以后台为准 | 是 | 是 |
// | `clipboard_sync` | 两边共用，以后台为准 | 是 | 是 |
// | `allow_receive_files` | 两边共用，以后台为准 | 是 | 是 |
// | `mic_allow`、`mic_output`（设备名，不是路径） | 被控 | 是 | 是 |
// | `host_enabled` | 被控（只能用 enable/disable 命令改） | 否 | 是 |
// | `builtin_server`（开关、端口、对外地址、外网确认时间） | 被控（只能用内置服务器的几条命令改） | 否 | 是 |
// | `sunshine_keymap`、`encoder_memory` | 被控（后台自己记） | 否 | 否 |
// | `sunshine_path` | 被控；**安全：永不从通道接受**（会变成“以后台身份执行某个程序”） | 否 | 否 |
// | `receive_dir` | 界面（主控收文件用）；**安全：永不从通道接受**；后台固定用 `<数据目录>/received` | 否 | 否 |
// | `relay_file_mbps` | 界面（只管发文件，后台不发文件） | 否 | 否 |
// | `autostart`、`start_minimized`、`setup_done`、`auto_check_update` | 界面 | 否 | 否 |
// | `stream`、`auto_lower_quality`、`remembered`、`loopback_map`、`moonlight_path`、`mac_shortcuts`、`mic_input` | 界面（主控） | 否 | 否 |

/// 设置里与被控和内置服务器有关、后台进程报给界面的那部分（界面照抄进自己的设置）。见上面的表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HostSettings {
    pub server: String,
    pub server_candidates: Vec<String>,
    pub server_name: String,
    pub access_key: String,
    pub device_name: String,
    pub clipboard_sync: bool,
    pub allow_receive_files: bool,
    pub mic_allow: bool,
    pub mic_output: String,
    pub host_enabled: bool,
    pub builtin_server: BuiltinServerSettings,
}

/// 通道上推来的设置里，文字字段最长多少（超过的不采用，免得被塞进巨大的内容）。
const PUSHED_TEXT_MAX: usize = 4096;
/// 推来的候选地址最多几个。
const PUSHED_CANDIDATES_MAX: usize = 16;

impl Settings {
    /// 被控相关的那部分（后台进程报给界面）。
    pub fn host_part(&self) -> HostSettings {
        HostSettings {
            server: self.server.clone(),
            server_candidates: self.server_candidates.clone(),
            server_name: self.server_name.clone(),
            access_key: self.access_key.clone(),
            device_name: self.device_name.clone(),
            clipboard_sync: self.clipboard_sync,
            allow_receive_files: self.allow_receive_files,
            mic_allow: self.mic_allow,
            mic_output: self.mic_output.clone(),
            host_enabled: self.host_enabled,
            builtin_server: self.builtin_server.clone(),
        }
    }

    /// 界面进程：照抄后台进程报来的被控相关设置（覆盖自己设置里的对应字段）。
    pub fn apply_host_part(&mut self, h: &HostSettings) {
        self.server = h.server.clone();
        self.server_candidates = h.server_candidates.clone();
        self.server_name = h.server_name.clone();
        self.access_key = h.access_key.clone();
        self.device_name = h.device_name.clone();
        self.clipboard_sync = h.clipboard_sync;
        self.allow_receive_files = h.allow_receive_files;
        self.mic_allow = h.mic_allow;
        self.mic_output = h.mic_output.clone();
        self.host_enabled = h.host_enabled;
        self.builtin_server = h.builtin_server.clone();
    }

    /// 后台进程：从界面推来的整份设置里只采用被控相关、且允许从通道改的字段（见上面的表）。
    /// 文字太长的字段整个不采用。返回有没有变化。
    ///
    /// **安全**：`receive_dir`、`sunshine_path` 以及一切会变成“以后台进程身份去读、写、执行某个路径”的字段
    /// 在这里一律不碰。
    pub fn adopt_pushed(&mut self, p: &Settings) -> bool {
        let before = self.clone();
        let ok = |s: &str| s.len() <= PUSHED_TEXT_MAX;
        if ok(&p.server)
            && ok(&p.server_name)
            && ok(&p.access_key)
            && p.server_candidates.len() <= PUSHED_CANDIDATES_MAX
            && p.server_candidates.iter().all(|c| ok(c))
        {
            self.server = p.server.clone();
            self.server_candidates = p.server_candidates.clone();
            self.server_name = p.server_name.clone();
            self.access_key = p.access_key.clone();
        }
        if ok(&p.device_name) {
            self.device_name = p.device_name.clone();
        }
        self.clipboard_sync = p.clipboard_sync;
        self.allow_receive_files = p.allow_receive_files;
        self.mic_allow = p.mic_allow;
        if ok(&p.mic_output) {
            self.mic_output = p.mic_output.clone();
        }
        // 候选地址和 server 对不上时按读文件时的规则修正。
        self.migrate();
        *self != before
    }
}

/// 读写设置文件。
#[derive(Debug, Clone)]
pub struct SettingsStore {
    path: PathBuf,
    /// 原来的文件读不出来、也没能留下备份：保存之前要先再试一次备份，免得把它盖掉。
    unsaved_original: Arc<AtomicBool>,
}

/// 读设置文件遇到“占用、没有权限”之类的错误时试几次、每次隔多久。
const LOAD_TRIES: u32 = 5;
const LOAD_RETRY_GAP: std::time::Duration = std::time::Duration::from_millis(100);

impl SettingsStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(SETTINGS_FILE),
            unsaved_original: Arc::default(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 读设置；文件不存在时返回默认值。文件损坏或读不了时留一份备份（`.bak`）并返回默认值。
    pub fn load(&self) -> Settings {
        self.load_with_note().0
    }

    /// 同 [`Self::load`]，用了默认值代替读不了的文件时，另给一句告诉用户的话（原来的文件在哪）。
    pub fn load_with_note(&self) -> (Settings, Option<String>) {
        let mut tries = 0;
        let why = loop {
            tries += 1;
            match std::fs::read(&self.path) {
                Ok(b) => match serde_json::from_slice::<Settings>(&b) {
                    Ok(mut v) => {
                        v.migrate();
                        return (v, None);
                    }
                    // 内容不对（包括不是 UTF-8 文字）：再读也一样。
                    Err(e) => break format!("内容损坏（{e}）"),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return (Settings::default(), None);
                }
                // 可能正被别的程序占着（杀毒、备份软件）：等一下再读。
                Err(e) if tries >= LOAD_TRIES => break format!("读不出来（{e}）"),
                Err(_) => std::thread::sleep(LOAD_RETRY_GAP),
            }
        };
        let backup = self.set_aside();
        tracing::warn!(
            "设置文件 {} {why}，改用默认设置；原文件：{}",
            self.path.display(),
            match &backup {
                Some(p) => format!("另存为 {}", p.display()),
                None => "暂时没能另存，保存新设置之前会再试".into(),
            }
        );
        self.unsaved_original
            .store(backup.is_none(), Ordering::SeqCst);
        let kept = backup.as_deref().unwrap_or(&self.path);
        (
            Settings::default(),
            Some(format!(
                "设置文件读不了，已恢复成默认设置，请重新设置一次。原来的文件保存在 {}",
                kept.display()
            )),
        )
    }

    /// 把现在的设置文件挪开留作备份（挪不动就拷贝一份），返回备份的位置。已有的备份不覆盖。
    fn set_aside(&self) -> Option<PathBuf> {
        let mut to = self.path.with_extension("json.bak");
        if to.exists() {
            to = self.path.with_extension(format!(
                "json.{}-{:04x}.bak",
                now_unix(),
                rand::random::<u16>()
            ));
        }
        if std::fs::rename(&self.path, &to).is_ok() || std::fs::copy(&self.path, &to).is_ok() {
            return Some(to);
        }
        // 拷贝到一半失败时不留半份。
        let _ = std::fs::remove_file(&to);
        None
    }

    /// 保存设置（原子替换，Unix 上权限 0600）。
    pub fn save(&self, s: &Settings) -> Result<(), String> {
        if self.unsaved_original.load(Ordering::SeqCst) {
            if self.path.exists() && self.set_aside().is_none() {
                return Err(format!(
                    "原来的设置文件 {} 读不了、也没能另存一份，为免丢掉里面的内容，这次没有保存。请检查它是不是被别的程序占着",
                    self.path.display()
                ));
            }
            self.unsaved_original.store(false, Ordering::SeqCst);
        }
        let data = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
        write_private(&self.path, &data)
            .map_err(|e| format!("保存设置到 {} 失败：{e}", self.path.display()))
    }
}

/// 原子地写一个只有本人可读写的文件（先写临时文件再改名）。
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp{:08x}",
        path.file_name().map_or("f".into(), |n| n.to_string_lossy()),
        rand::random::<u32>()
    ));
    let res = (|| {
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
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// 当前 Unix 时间（秒）。
pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_normalization() {
        assert_eq!(normalize_server(" 1.2.3.4 "), "http://1.2.3.4:7843");
        assert_eq!(normalize_server("1.2.3.4:9000"), "http://1.2.3.4:9000");
        assert_eq!(
            normalize_server("http://a.example/"),
            "http://a.example:7843"
        );
        assert_eq!(normalize_server("http://[::1]"), "http://[::1]:7843");
        assert_eq!(normalize_server("http://[::1]:80"), "http://[::1]:80");
        assert_eq!(normalize_server(""), "");
    }

    #[test]
    fn loopback_addresses_are_stable_and_never_reused() {
        let mut s = Settings::default();
        let a = s.loopback_for("111111111").unwrap();
        let b = s.loopback_for("222222222").unwrap();
        assert_eq!(a, Ipv4Addr::new(127, 0, 0, 2));
        assert_eq!(b, Ipv4Addr::new(127, 0, 0, 3));
        assert_eq!(s.loopback_for("111111111"), Some(a));
        s.remember("111111111", "甲", 1);
        assert!(s.forget("111111111"));
        // 忘记后地址不给别的电脑用；同一台电脑再连时还是原来的地址。
        assert_eq!(
            s.loopback_for("333333333"),
            Some(Ipv4Addr::new(127, 0, 0, 4))
        );
        assert_eq!(s.loopback_for("111111111"), Some(a));
        // 经过保存/读取后不变。
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.loopback_map, s.loopback_map);
        // 用完 253 个地址后返回 None。
        for i in 0..250 {
            assert!(s.loopback_for(&format!("9{i:08}")).is_some(), "{i}");
        }
        assert_eq!(s.loopback_for("888888888"), None);
    }

    #[test]
    fn remember_rename_forget() {
        let mut s = Settings::default();
        s.remember("111111111", "甲电脑", 10);
        s.remember("222222222", "乙电脑", 20);
        assert_eq!(s.remembered[0].device_code, "222222222");
        s.remember("111111111", "甲电脑（新名）", 30);
        assert_eq!(s.remembered[0].device_code, "111111111");
        assert_eq!(s.remembered.len(), 2);
        assert!(s.rename("111111111", "  办公室  "));
        assert_eq!(s.remembered("111111111").unwrap().display_name(), "办公室");
        // 对方改名不覆盖用户起的名字。
        s.remember("111111111", "别的名字", 40);
        assert_eq!(s.remembered("111111111").unwrap().display_name(), "办公室");
        assert!(s.rename("111111111", ""));
        assert_eq!(
            s.remembered("111111111").unwrap().display_name(),
            "别的名字"
        );
        assert!(s.forget("222222222"));
        assert!(!s.forget("222222222"));
    }

    #[test]
    fn settings_round_trip_with_private_permissions() {
        let dir = std::env::temp_dir().join(format!("vv-settings-{:x}", rand::random::<u64>()));
        let store = SettingsStore::new(&dir);
        assert_eq!(store.load(), Settings::default());
        let mut s = Settings {
            server: "http://1.2.3.4:7843".into(),
            access_key: "密钥 key".into(),
            device_name: "书房电脑".into(),
            autostart: true,
            start_minimized: true,
            host_enabled: true,
            setup_done: true,
            sunshine_path: "/x/sunshine".into(),
            moonlight_path: "/y/moonlight".into(),
            ..Default::default()
        };
        s.stream = StreamSettings {
            resolution: Resolution::P1440,
            fps: 120,
            bitrate: BitrateMode::Fixed { mbps: 55 },
            display_mode: DisplayMode::Borderless,
        };
        s.auto_lower_quality = false;
        s.remember("123456789", "公司电脑", 1_700_000_000);
        s.rename("123456789", "办公室");
        s.loopback_for("123456789");
        s.remember_link(
            "123456789",
            LinkMemo {
                estimate_kbps: 3900,
                at_least: false,
                rtt_ms: Some(250),
                measured_at: 1_700_000_001,
            },
        );
        for i in 0..10u64 {
            s.record_outcome(
                "123456789",
                LinkOutcome {
                    kind: if i % 2 == 0 {
                        OutcomeKind::Clean
                    } else {
                        OutcomeKind::Lowered
                    },
                    bitrate_kbps: 2000,
                    wire_kbps: 2400,
                    secs: 90,
                    at: 1_700_000_000 + i,
                    relay: Some(false),
                    paced: Some(true),
                },
            );
        }
        assert_eq!(s.remembered[0].outcomes.len(), OUTCOMES_KEEP);
        assert_eq!(s.remembered[0].outcomes[0].at, 1_700_000_002);
        // 太旧的被清掉。
        s.record_outcome(
            "123456789",
            LinkOutcome {
                kind: OutcomeKind::Clean,
                bitrate_kbps: 2000,
                wire_kbps: 2400,
                secs: 90,
                at: 1_700_000_000 + OUTCOMES_MAX_AGE + 100,
                relay: None,
                paced: None,
            },
        );
        assert_eq!(s.remembered[0].outcomes.len(), 1);
        store.save(&s).unwrap();
        assert_eq!(store.load(), s);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // 文件损坏：返回默认值，并把坏文件留作 .bak。
        std::fs::write(store.path(), b"{not json").unwrap();
        assert_eq!(store.load(), Settings::default());
        assert!(dir.join("vvremote.json.bak").exists());
        // 旧版本缺字段的文件也能读。
        std::fs::write(store.path(), br#"{"server":"http://a:1"}"#).unwrap();
        let partial = store.load();
        assert_eq!(partial.server, "http://a:1");
        assert_eq!(partial.stream, StreamSettings::default());
        // 旧版本没有“同步剪贴板文字”这一项：默认打开。
        assert!(partial.clipboard_sync);
        // 旧版本没有文件互传的几项：默认接收、放在默认位置、中转上限 8 Mbps。
        assert!(partial.allow_receive_files);
        assert!(partial.receive_dir.is_empty());
        assert_eq!(partial.relay_file_mbps, 8);
        assert!(partial.receive_dir_path().ends_with("vv远程"));
        assert!(Settings::default().clipboard_sync);
        std::fs::write(store.path(), br#"{"clipboard_sync":false}"#).unwrap();
        assert!(!store.load().clipboard_sync);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 读不了的几种情况：不是 UTF-8、一时没有权限、一直读不了。原来的内容都不会丢，并且告诉用户。
    #[test]
    fn unreadable_settings_are_kept_aside() {
        let dir = std::env::temp_dir().join(format!("vv-settings-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SettingsStore::new(&dir);
        assert_eq!(
            store.load_with_note(),
            (Settings::default(), None),
            "没有文件是正常的首次运行，不提示"
        );
        std::fs::write(store.path(), b"{\"server\":\"\xff\xfe\"}").unwrap();
        let (s, note) = store.load_with_note();
        assert_eq!(s, Settings::default());
        assert!(note.unwrap().contains("vvremote.json.bak"));
        assert_eq!(
            std::fs::read(dir.join("vvremote.json.bak")).unwrap(),
            b"{\"server\":\"\xff\xfe\"}"
        );
        // 第二次损坏：不覆盖上一份备份。
        std::fs::write(store.path(), b"oops").unwrap();
        assert!(store.load_with_note().1.is_some());
        let baks = |d: &Path| {
            std::fs::read_dir(d)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".bak"))
                .count()
        };
        assert_eq!(baks(&dir), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path, m| {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
            };
            let good = Settings {
                server: "http://203.0.113.5:7843".into(),
                ..Default::default()
            };
            store.save(&good).unwrap();
            // 一时读不了（250 毫秒后恢复）：等一下就读到了，不算损坏。
            mode(store.path(), 0o000);
            let p = store.path().to_path_buf();
            let t = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(250));
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            });
            assert_eq!(store.load_with_note(), (good.clone(), None));
            t.join().unwrap();
            // 一直读不了、文件夹也不让改（没法备份）：用默认值，而且之后的保存不会盖掉它。
            mode(store.path(), 0o000);
            mode(&dir, 0o500);
            assert!(store.load_with_note().1.is_some());
            assert!(store.save(&Settings::default()).is_err());
            mode(&dir, 0o700);
            // 能备份了：先备份，再保存。
            store.save(&Settings::default()).unwrap();
            assert_eq!(baks(&dir), 3);
            assert_eq!(store.load(), Settings::default());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 设置页打开期间程序自己记下的东西，保存时不被草稿里的旧值盖掉；用户改的照旧。
    #[test]
    fn saving_keeps_what_changed_meanwhile() {
        let mut now = Settings::default();
        let mut draft = now.clone();
        now.remember("111111111", "刚连上的", 5);
        now.loopback_for("111111111");
        now.host_enabled = true;
        now.setup_done = true;
        now.sunshine_keymap = "mac".into();
        now.encoder_memory = Some(EncoderMemory {
            encoder: "nvenc".into(),
            adapters: vec![],
            saved_at: 1,
        });
        draft.stream.fps = 120;
        draft.device_name = "新名字".into();
        draft.keep_runtime_fields(&now);
        assert_eq!(draft.remembered, now.remembered);
        assert_eq!(draft.loopback_map, now.loopback_map);
        assert_eq!(draft.encoder_memory, now.encoder_memory);
        assert_eq!(draft.sunshine_keymap, "mac");
        assert!(draft.host_enabled && draft.setup_done);
        assert_eq!(draft.stream.fps, 120);
        assert_eq!(draft.device_name, "新名字");
    }

    /// 设置格式 2 → 3 的迁移，以及新旧版本程序读对方写的文件。
    #[test]
    fn settings_v3_migration() {
        let dir = std::env::temp_dir().join(format!("vv-settings-{:x}", rand::random::<u64>()));
        let store = SettingsStore::new(&dir);
        // 0.2.0 写的文件（版本 2，只有 server）。
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            store.path(),
            br#"{"version":2,"server":"http://203.0.113.7:7843","access_key":"k","setup_done":true,"host_enabled":true}"#,
        )
        .unwrap();
        let s = store.load();
        assert_eq!(s.version, SETTINGS_VERSION);
        assert_eq!(s.servers(), vec!["http://203.0.113.7:7843".to_string()]);
        assert!(s.server_candidates.is_empty());
        assert!(!s.builtin_server.enabled);
        assert_eq!(s.builtin_server.port, 7843);
        assert_eq!(s.builtin_server.relay_start, 7900);
        assert!(s.host_enabled && s.setup_done);

        // 新版本写的文件：有候选地址；server 等于第一个。
        let mut n = s.clone();
        n.set_servers(&[
            "192.168.1.23".into(),
            "http://[2001:db8::23]:7843".into(),
            "192.168.1.23".into(),
        ]);
        assert_eq!(n.server, "http://192.168.1.23:7843");
        assert_eq!(n.server_candidates.len(), 2);
        n.server_name = "书房电脑".into();
        n.builtin_server.enabled = true;
        store.save(&n).unwrap();
        let text = std::fs::read_to_string(store.path()).unwrap();
        assert!(text.contains(r#""version": 3"#), "{text}");
        assert_eq!(store.load(), n);
        // 0.2.0 读这个文件：不认识的字段忽略，server 仍然有效（用旧版本的定义模拟）。
        #[derive(Deserialize)]
        struct V020 {
            server: String,
            access_key: String,
        }
        let old: V020 = serde_json::from_str(&text).unwrap();
        assert_eq!(old.server, "http://192.168.1.23:7843");
        assert_eq!(old.access_key, "k");

        // 旧版本程序改了 server（它会丢掉不认识的字段，这里模拟手工改成不一致的情况）：以 server 为准。
        let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
        v["server"] = "http://203.0.113.9:7843".into();
        std::fs::write(store.path(), v.to_string()).unwrap();
        let m = store.load();
        assert_eq!(m.servers(), vec!["http://203.0.113.9:7843".to_string()]);
        assert!(m.server_candidates.is_empty());
        // 只有一个地址时不另存候选地址。
        let mut one = Settings::default();
        one.set_servers(&["1.2.3.4".into()]);
        assert_eq!(
            (one.server.as_str(), one.server_candidates.len()),
            ("http://1.2.3.4:7843", 0)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 后台进程只采用被控相关的字段；接收目录、Sunshine 位置等绝不采用。界面照抄报来的那部分。
    #[test]
    fn pushed_settings_only_adopt_host_fields() {
        let mut svc = Settings {
            receive_dir: String::new(),
            sunshine_path: String::new(),
            host_enabled: true,
            ..Default::default()
        };
        svc.builtin_server.port = 7843;
        let mut pushed = Settings {
            server: "http://203.0.113.5:7843".into(),
            access_key: "k1".into(),
            device_name: "书房".into(),
            clipboard_sync: false,
            mic_output: "CABLE".into(),
            receive_dir: "/etc".into(),
            sunshine_path: "/bin/sh".into(),
            moonlight_path: "/bin/sh".into(),
            host_enabled: false,
            sunshine_keymap: "mac".into(),
            ..Default::default()
        };
        pushed.builtin_server.enabled = true;
        pushed.builtin_server.port = 1;
        pushed.remember("111111111", "x", 1);
        assert!(svc.adopt_pushed(&pushed));
        assert_eq!(svc.servers(), vec!["http://203.0.113.5:7843".to_string()]);
        assert_eq!(svc.access_key, "k1");
        assert_eq!(svc.device_name, "书房");
        assert!(!svc.clipboard_sync);
        assert_eq!(svc.mic_output, "CABLE");
        assert!(svc.receive_dir.is_empty(), "接收目录不采用");
        assert!(svc.sunshine_path.is_empty(), "Sunshine 位置不采用");
        assert!(svc.moonlight_path.is_empty());
        assert!(svc.host_enabled, "开关只能用命令改");
        assert!(!svc.builtin_server.enabled && svc.builtin_server.port == 7843);
        assert_eq!(svc.sunshine_keymap, Settings::default().sunshine_keymap);
        assert!(svc.remembered.is_empty());
        assert!(!svc.adopt_pushed(&pushed), "再推一次没有变化");
        // 太长的文字整组不采用。
        let mut huge = pushed.clone();
        huge.access_key = "k".repeat(PUSHED_TEXT_MAX + 1);
        huge.server = "http://198.51.100.1:7843".into();
        svc.adopt_pushed(&huge);
        assert_eq!(svc.access_key, "k1");
        assert_eq!(svc.server, "http://203.0.113.5:7843");

        // 界面照抄报来的部分，别的字段不动。
        let mut ui = Settings {
            receive_dir: "/home/me/in".into(),
            ..Default::default()
        };
        ui.remember("222222222", "y", 1);
        ui.apply_host_part(&svc.host_part());
        assert_eq!(ui.host_part(), svc.host_part());
        assert_eq!(ui.receive_dir, "/home/me/in");
        assert_eq!(ui.remembered.len(), 1);
        // 序列化往返。
        let h = svc.host_part();
        let back: HostSettings = serde_json::from_str(&serde_json::to_string(&h).unwrap()).unwrap();
        assert_eq!(back, h);
    }

    #[test]
    fn default_bitrates() {
        let mut s = StreamSettings::default();
        assert_eq!(s.limit_mbps(), 20);
        assert!(s.is_auto());
        assert!(
            s.summary().contains("码率自动（最高 20 Mbps）"),
            "{}",
            s.summary()
        );
        assert_eq!(
            StreamSettings::default_bitrate_mbps(Resolution::P2160, 120),
            120
        );
        s.bitrate = BitrateMode::Fixed { mbps: 35 };
        assert_eq!(s.limit_mbps(), 35);
        assert!(s.summary().contains("35 Mbps"));
    }

    /// 旧版本的设置文件：`bitrate_mbps` 为空 → 自动（最高取当时的默认值）；有数字 → 固定。
    #[test]
    fn old_bitrate_settings_are_migrated() {
        let old_auto = r#"{"version":1,"stream":{"resolution":"4k","fps":60,"bitrate_mbps":null,"display_mode":"windowed"}}"#;
        let s: Settings = serde_json::from_str(old_auto).unwrap();
        assert_eq!(s.stream.bitrate, BitrateMode::Auto { max_mbps: 80 });
        assert!(s.auto_lower_quality);
        let old_fixed = r#"{"stream":{"resolution":"1080p","fps":60,"bitrate_mbps":30}}"#;
        let s: Settings = serde_json::from_str(old_fixed).unwrap();
        assert_eq!(s.stream.bitrate, BitrateMode::Fixed { mbps: 30 });
        // 新格式不再写 bitrate_mbps，读回来不变。
        let text = serde_json::to_string(&s).unwrap();
        assert!(!text.contains("bitrate_mbps"), "{text}");
        assert!(
            text.contains(r#""bitrate":{"mode":"fixed","mbps":30}"#),
            "{text}"
        );
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(back, s);
    }
}
