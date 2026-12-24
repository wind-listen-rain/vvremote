//! 被控端角色（“允许控制本机”）：启动随附的 Sunshine，再启动连接库的被控端，
//! 把 Moonlight 配对 PIN 从隧道转交给 Sunshine 的标准输入；关闭时依次停掉两者。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use vv_agent::{
    ExtendMode, ExtendReply, ExtendRequest, Host, HostConfig, HostEvent, KeymapReply,
    KeymapRequest, PathInfo, PathKind, TransportOptions,
};
use vv_proto::session::{extend_state, keymap_reason};

use super::app::MarkRole;
use super::app::{CoreConfig, HostCmd, Inner};
use super::errors::{friendly, retry_wait, retryable, server_lost};
use super::extend::{self, DisplayBackend, ScreenGuard, ScreenHooks};
use super::input_guard::{self, Blocked, Debouncer};
use super::keymap;
use super::settings::{EncoderMemory, Settings, now_unix};
use super::state::{ConnectedPeer, ExtendDriver, HostPhase, HostView, InputNotice, TrustedPeer};
use super::sunshine::{self, SunEvent, SunEventFn, SunshineStatus, SupervisorHandle};
use crate::platform;

/// 告诉主控端“被控端已停止被控”时的说明（新版本的主控端会结束会话、显示这句话）。
const BYE_STOPPED: &str = "对方关闭了“允许控制本机”或退出了 vv远程";
const BYE_FAILED: &str = "对方的画面服务出了问题，已停止被控";

/// 关闭时告诉主控端的话：有特别的原因（例如正以管理员身份重新启动）时用它。
fn bye(inner: &Inner) -> String {
    inner
        .bye_reason
        .lock()
        .expect("锁中毒")
        .clone()
        .unwrap_or_else(|| BYE_STOPPED.to_string())
}

/// 环境变量（开发用）：追加到 Sunshine 配置里的几行，写法 `键=值;键=值`，例如 `min_log_level=debug`。
pub const ENV_SUNSHINE_CONF_EXTRA: &str = "VV_SUNSHINE_CONF_EXTRA";

/// 组装 Sunshine 的附加配置：平台相关的几项、记住的编码器（有的话）、键位方案（需要时）、开发用的追加项。
///
/// `allow_env` 为假时不读开发用的环境变量 [`ENV_SUNSHINE_CONF_EXTRA`]：后台被控进程（`host-service`）的发布版
/// 将来以 SYSTEM 身份运行，Sunshine 的配置只能由程序自己按固定逻辑生成，不能让环境变量往里塞任意配置项
/// （例如改日志、改文件位置）。判断见 `core::host_ipc::env_overrides_allowed`。
fn sunshine_extra(
    base: &[(String, String)],
    encoder: Option<&str>,
    scheme: &str,
    swap_here: bool,
    allow_env: bool,
) -> Vec<(String, String)> {
    let mut v = base.to_vec();
    if let Some(e) = encoder {
        v.push(("encoder".into(), e.to_string()));
    }
    if let Some(k) = keymap::keybindings(scheme, swap_here) {
        v.push(("keybindings".into(), k));
    }
    if allow_env && let Ok(extra) = std::env::var(ENV_SUNSHINE_CONF_EXTRA) {
        for kv in extra.split(';') {
            if let Some((k, val)) = kv.split_once('=')
                && !k.trim().is_empty()
            {
                v.push((k.trim().to_string(), val.trim().to_string()));
            }
        }
    }
    v
}

/// 写 Sunshine 配置要用到的东西（换键位方案时重写配置用）。
#[derive(Clone)]
struct ConfWriter {
    dir: std::path::PathBuf,
    program: std::path::PathBuf,
    base_port: u16,
    device_name: String,
    base_extra: Vec<(String, String)>,
    encoder: Option<String>,
    swap_here: bool,
    /// 读不读开发用的环境变量追加项（见 [`sunshine_extra`]）。
    allow_env: bool,
}

impl ConfWriter {
    async fn write(&self, scheme: &str) -> Result<sunshine::SunshineSetup, String> {
        self.write_with(scheme, &[]).await
    }

    /// 写配置，另加几项（副屏：让 Sunshine 采集虚拟屏、不传声音）。
    async fn write_with(
        &self,
        scheme: &str,
        display: &[(String, String)],
    ) -> Result<sunshine::SunshineSetup, String> {
        let mut extra = sunshine_extra(
            &self.base_extra,
            self.encoder.as_deref(),
            scheme,
            self.swap_here,
            self.allow_env,
        );
        extra.extend(display.iter().cloned());
        let refs: Vec<(&str, &str)> = extra
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        sunshine::prepare(
            &self.dir,
            &self.program,
            self.base_port,
            &self.device_name,
            &refs,
        )
        .await
    }
}

/// 一次键位方案切换的结果。
enum SwitchOutcome {
    /// 已换成新方案，画面服务已就绪。
    Applied,
    /// 另一台设备正在串流，没换。
    Busy,
    /// 没换成（附原因）；`restored` 表示原来的方案已恢复、画面服务已就绪。
    Failed { why: String, restored: bool },
}

/// 正在进行的切换。
struct Switching {
    target: String,
    requester: String,
    waiters: Vec<oneshot::Sender<KeymapReply>>,
}

/// 重启画面服务并等它准备好；准备好返回 `Ok`，否则返回原因。
async fn restart_and_wait(
    sup: &SupervisorHandle,
    limit: Duration,
) -> Result<std::time::Duration, String> {
    let t0 = std::time::Instant::now();
    sup.restart().await?;
    let mut st = sup.status();
    let r = tokio::time::timeout(limit, async {
        loop {
            let cur = st.borrow_and_update().clone();
            match cur {
                SunshineStatus::Running { .. } => return Ok(()),
                SunshineStatus::Starting => {}
                SunshineStatus::Restarting { reason, .. } => {
                    return Err(format!("画面服务刚启动就退出了（{reason}）"));
                }
                SunshineStatus::Failed(m) => return Err(m),
                SunshineStatus::Stopped => return Err("画面服务已停止".into()),
            }
            if st.changed().await.is_err() {
                return Err("画面服务的看管任务已经结束".into());
            }
        }
    })
    .await;
    match r {
        Ok(Ok(())) => Ok(t0.elapsed()),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(format!("画面服务 {} 秒内没有准备好", limit.as_secs())),
    }
}

/// 副屏生效期间重启画面服务：前后包上虚拟屏的两步（[`ScreenHooks`]）。macOS 上是“启动那一刻让虚拟屏临时当主屏、
/// 就绪后换回去”，否则在接了别的显示器的 Mac 上，点击会落到主屏上（原因见 `platform/display_macos.rs`）。
/// 不管重启成功与否，第二步都会做。
async fn restart_wrapped(
    sup: &SupervisorHandle,
    limit: Duration,
    hooks: ScreenHooks,
) -> Result<std::time::Duration, String> {
    let h = hooks.clone();
    let _ = tokio::task::spawn_blocking(move || h.before_sunshine_start()).await;
    let r = restart_and_wait(sup, limit).await;
    let _ = tokio::task::spawn_blocking(move || hooks.after_sunshine_start()).await;
    r
}

/// 切换键位方案：别人正在串流时不换；否则按新方案重写配置并重启画面服务，失败时恢复原来的方案。
async fn switch_keymap(
    inner: Arc<Inner>,
    sup: SupervisorHandle,
    conf: ConfWriter,
    req: KeymapRequest,
    from: String,
) -> SwitchOutcome {
    if req.activity.others_streaming().await {
        return SwitchOutcome::Busy;
    }
    // 运行中清除了记住的编码器（怀疑它有问题）：重启时也不再指定它。
    let mut conf = conf;
    if conf.encoder.is_some() && inner.settings().encoder_memory.map(|m| m.encoder) != conf.encoder
    {
        conf.encoder = None;
    }
    let limit = inner.cfg.keymap_switch_limit;
    inner.progress(format!(
        "[本机] 「{}」要求改用「{}」，正在重启画面服务（约需几秒到半分钟）…",
        req.peer_name,
        keymap::label(&req.scheme)
    ));
    let first = match conf.write(&req.scheme).await {
        Ok(_) => restart_and_wait(&sup, limit).await,
        Err(e) => Err(format!("没能写入画面服务的配置：{e}")),
    };
    match first {
        Ok(took) => {
            inner.progress(format!(
                "[本机] 已改用「{}」，画面服务重启用了 {:.1} 秒",
                keymap::label(&req.scheme),
                took.as_secs_f64()
            ));
            SwitchOutcome::Applied
        }
        Err(why) => {
            inner.progress(format!(
                "[本机] 改用「{}」没有成功（{why}），正在恢复原来的设置…",
                keymap::label(&req.scheme)
            ));
            let back = match conf.write(&from).await {
                Ok(_) => restart_and_wait(&sup, limit).await,
                Err(e) => Err(e),
            };
            if let Err(e) = &back {
                inner.progress(format!("[本机] 恢复原来的设置也没有成功（{e}）"));
            }
            SwitchOutcome::Failed {
                why,
                restored: back.is_ok(),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 副屏（见 `core::extend`）

/// 正在当副屏：给哪条连接、建好的虚拟屏。丢掉时（被控端关闭、出错返回）删屏、删掉记号。
struct ActiveExtend {
    conn: u64,
    peer: String,
    mode: ExtendMode,
    guard: Option<ScreenGuard>,
    data_dir: std::path::PathBuf,
}

impl Drop for ActiveExtend {
    fn drop(&mut self) {
        // 先删屏（ScreenGuard 的 Drop 会做），再删记号。
        drop(self.guard.take());
        extend::clear_marker(&self.data_dir);
    }
}

/// 副屏进行中画面服务意外退出后，我们自己“前后包好的重启”连续失败多少次就不再插手。
const REWRAP_MAX_FAILURES: u32 = 2;

/// 正在进行的副屏操作（建屏并重启画面服务，或删屏并恢复）。
struct ExtJob {
    conn: u64,
    peer: String,
    /// 是在收拾（删屏、恢复），不是在准备。
    stopping: bool,
    /// 准备期间对方说不要了或断开了：准备好之后马上收拾。
    cancelled: bool,
    reply: Option<oneshot::Sender<ExtendReply>>,
}

/// 副屏操作的结果。
enum ExtDone {
    /// 准备的结果：成功时是虚拟屏和画面服务重启用的时间，失败时是要回给主控端的话（已恢复原样）。
    Started(Result<(ScreenGuard, Duration), ExtendReply>),
    /// 收拾完了：画面服务是否已经恢复就绪。
    Stopped { ok: bool },
}

/// 给主控端的拒绝。
fn ext_refuse(state: &str, mode: ExtendMode, msg: impl Into<String>) -> ExtendReply {
    ExtendReply::refused(state, mode, msg)
}

/// 看一下本机能不能做副屏（在阻塞线程里问后端），更新界面。
async fn refresh_extend_driver(
    inner: &Inner,
    backend: &Arc<dyn DisplayBackend>,
) -> extend::Availability {
    let b = backend.clone();
    let a = tokio::task::spawn_blocking(move || b.availability())
        .await
        .unwrap_or_else(|_| extend::Availability::Unsupported("检查副屏时出错".into()));
    let d = match &a {
        extend::Availability::Ready(n) => ExtendDriver::Ready(n.clone()),
        extend::Availability::DriverMissing(m) => ExtendDriver::Missing(m.clone()),
        extend::Availability::Unsupported(m) => ExtendDriver::Unsupported(m.clone()),
    };
    let changed = inner.read(|s| s.host.extend.driver.as_ref() != Some(&d));
    if changed {
        match &d {
            ExtendDriver::Ready(n) => tracing::info!("[副屏] 本机可以当副屏的被控端（{n}）"),
            ExtendDriver::Missing(_) => {
                tracing::info!("[副屏] 本机没有可用的虚拟显示器驱动，别的设备暂时不能当它的副屏")
            }
            ExtendDriver::Unsupported(m) => tracing::info!("[副屏] 本机不能当副屏的被控端：{m}"),
        }
        inner.update(|s| s.host.extend.driver = Some(d));
    }
    a
}

/// 准备副屏：别人正在串流时不做；建虚拟屏 → 写配置让画面服务采集它（不传声音）→ 重启画面服务并等它就绪。
/// 任何一步失败都删屏、恢复原来的配置并重启画面服务，回“失败”和原因。
async fn start_extend(
    inner: Arc<Inner>,
    sup: SupervisorHandle,
    conf: ConfWriter,
    backend: Arc<dyn DisplayBackend>,
    req: ExtendRequest,
    scheme: String,
) -> Result<(ScreenGuard, Duration), ExtendReply> {
    let mode = req.mode;
    if !extend::sane_request(mode) {
        return Err(ext_refuse(
            extend_state::FAILED,
            mode,
            format!("请求的模式（{}）不合理", mode.label()),
        ));
    }
    if req.activity.others_streaming().await {
        return Err(ext_refuse(
            extend_state::BUSY,
            mode,
            "对方电脑正被另一台设备使用，这时改成副屏会打断对方",
        ));
    }
    if let Some((st, msg)) = refresh_extend_driver(&inner, &backend).await.refusal() {
        return Err(ext_refuse(st, mode, msg));
    }
    // 运行中清除了记住的编码器（怀疑它有问题）：重启时也不再指定它。
    let mut conf = conf;
    if conf.encoder.is_some() && inner.settings().encoder_memory.map(|m| m.encoder) != conf.encoder
    {
        conf.encoder = None;
    }
    inner.progress(format!(
        "[本机] 「{}」要当这台电脑的副屏（{}），正在建虚拟屏…",
        req.peer_name,
        mode.label()
    ));
    let b = backend.clone();
    let guard = match tokio::task::spawn_blocking(move || b.create(mode)).await {
        Ok(Ok(s)) => ScreenGuard::new(s),
        Ok(Err(e)) => {
            inner.progress(format!("[本机] 没能建虚拟屏：{}", e.message));
            return Err(ext_refuse(e.state, mode, e.message));
        }
        Err(e) => {
            return Err(ext_refuse(
                extend_state::FAILED,
                mode,
                format!("建虚拟屏时出错：{e}"),
            ));
        }
    };
    let disp = extend::sunshine_conf_for(&guard.sunshine_conf());
    inner.progress(format!(
        "[本机] 已建好{}，画面服务改为采集它（不传声音），正在重启画面服务…",
        guard.describe()
    ));
    tracing::info!(
        "[副屏] 写入画面服务配置：{}",
        disp.iter()
            .map(|(k, v)| format!("{k} = {v}"))
            .collect::<Vec<_>>()
            .join("；")
    );
    let limit = inner.cfg.keymap_switch_limit;
    let first = match conf.write_with(&scheme, &disp).await {
        Ok(_) => restart_wrapped(&sup, limit, guard.hooks()).await,
        Err(e) => Err(format!("没能写入画面服务的配置：{e}")),
    };
    match first {
        Ok(took) => Ok((guard, took)),
        Err(why) => {
            inner.progress(format!(
                "[本机] 画面服务没能改为采集虚拟屏（{why}），正在删屏并恢复原来的设置…"
            ));
            let removed = tokio::task::spawn_blocking(move || guard.remove())
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            if let Err(e) = &removed {
                inner.progress(format!("[本机] 删虚拟屏时出了问题：{e}"));
            }
            let back = match conf.write(&scheme).await {
                Ok(_) => restart_and_wait(&sup, limit).await,
                Err(e) => Err(e),
            };
            if let Err(e) = &back {
                inner.progress(format!("[本机] 恢复原来的设置也没有成功（{e}）"));
            }
            Err(ext_refuse(
                extend_state::FAILED,
                mode,
                if back.is_ok() && removed.is_ok() {
                    format!(
                        "对方的画面服务没能改为采集虚拟屏（{why}），已恢复原样，普通控制不受影响"
                    )
                } else {
                    format!("对方的画面服务没能改为采集虚拟屏（{why}），恢复时也出了问题")
                },
            ))
        }
    }
}

/// 收拾副屏：删屏 → 配置改回采集原来的屏 → 重启画面服务（`restart` 为假时不重启，例如被控端正在关闭）。
async fn stop_extend(
    inner: Arc<Inner>,
    sup: SupervisorHandle,
    conf: ConfWriter,
    guard: ScreenGuard,
    scheme: String,
    restart: bool,
) -> bool {
    let d = guard.describe();
    match tokio::task::spawn_blocking(move || guard.remove()).await {
        Ok(Ok(())) => inner.progress(format!("[本机] 已删掉{d}")),
        Ok(Err(e)) => inner.progress(format!("[本机] 删{d}时出了问题：{e}")),
        Err(e) => inner.progress(format!("[本机] 删{d}时出错：{e}")),
    }
    extend::clear_marker(&inner.cfg.data_dir);
    let mut conf = conf;
    if conf.encoder.is_some() && inner.settings().encoder_memory.map(|m| m.encoder) != conf.encoder
    {
        conf.encoder = None;
    }
    if let Err(e) = conf.write(&scheme).await {
        inner.progress(format!("[本机] 没能把画面服务的配置改回原样：{e}"));
        return false;
    }
    if !restart {
        return true;
    }
    match restart_and_wait(&sup, inner.cfg.keymap_switch_limit).await {
        Ok(t) => {
            inner.progress(format!(
                "[本机] 画面服务已改回采集原来的屏（重启用了 {:.1} 秒）",
                t.as_secs_f64()
            ));
            true
        }
        Err(e) => {
            inner.progress(format!("[本机] 画面服务改回原来的屏时没能重启（{e}）"));
            false
        }
    }
}

pub(crate) fn path_label(p: &PathInfo) -> &'static str {
    match p.kind {
        PathKind::Direct => "直连",
        _ => "中转",
    }
}

fn trusted_of(host: &Host) -> Vec<TrustedPeer> {
    host.trusted_devices()
        .unwrap_or_default()
        .into_iter()
        .map(|d| TrustedPeer {
            peer_id: d.peer_id,
            name: d.name,
            paired_at: d.paired_at,
        })
        .collect()
}

fn step(inner: &Inner, text: &str) {
    let t = text.to_string();
    inner.update(|s| s.host.phase = HostPhase::Starting(t));
    inner.progress(format!("[本机] {text}"));
}

/// 还没有选服务器时“允许控制本机”停在这句话上；选好服务器后自动重新打开（见 `Core::resume_host_if_waiting`）。
pub const NO_SERVER: &str = "还没有选服务器。请在“设置”里粘贴别人的连接码，或手动填写服务器地址；选好后会自动重新打开“允许控制本机”。";

/// 出错停止，过一会儿重试可能会好（例如显卡驱动还没准备好、端口暂时被占）。
/// 后台被控进程会自动重试（见 `core::watchdog`）；图形界面照旧等用户点“重试”。
fn fail(inner: &Inner, msg: String) {
    fail_with(inner, msg, true);
}

/// 出错停止，而且不改设置、不装东西、不给权限的话，重试也没有用。
fn fail_for_good(inner: &Inner, msg: String) {
    fail_with(inner, msg, false);
}

/// 画面服务放弃了：按它给的原因决定值不值得重试（没有录屏权限、文件夹不可写不值得）。
fn fail_sunshine(inner: &Inner, sup: &SupervisorHandle, msg: String) {
    fail_with(inner, msg, !sup.last_failure_is_permanent());
}

fn fail_with(inner: &Inner, msg: String, worth_retrying: bool) {
    inner.progress(format!("[本机] 出错：{msg}"));
    // 先记下值不值得重试，再改阶段：看护看到 `Failed` 时，这个标记一定已经是这一次的。
    inner
        .host_retry_worthwhile
        .store(worth_retrying, Ordering::SeqCst);
    inner.update(|s| {
        s.host.phase = HostPhase::Failed(msg);
        s.host.device_code = None;
        s.host.pairing_code = None;
        s.host.connected.clear();
        s.host.paused_until = None;
        s.host.server_notice = None;
    });
}

/// 等待期间只处理“停止”和“移除信任”。等够了返回 `None`；收到停止时返回要回复的那个（调用方收完尾、
/// 状态改成“已关闭”之后再回复：等着重新打开的那一方一收到回复就会启动新的一份，回早了两份会撞在一起）。
async fn wait_or_stop(
    inner: &Inner,
    rx: &mut mpsc::UnboundedReceiver<HostCmd>,
    d: Duration,
) -> Option<Option<oneshot::Sender<()>>> {
    let sleep = tokio::time::sleep(d);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return None,
            c = rx.recv() => match c {
                None => return Some(None),
                Some(HostCmd::Stop(tx)) => return Some(Some(tx)),
                // 被控端还没连上服务器：直接改信任列表文件，启动后读到的就是改过的。
                Some(HostCmd::Revoke(peer)) => revoke_in_file(inner, &peer),
                Some(_) => {}
            },
        }
    }
}

/// 被控端没在运行（或还没启动好）时移除信任：直接改信任列表文件，更新界面并提示。
pub(crate) fn revoke_in_file(inner: &Inner, peer_id: &str) {
    let r = vv_agent::revoke_trusted_device(&inner.cfg.data_dir, peer_id);
    let trusted = inner.load_trusted();
    inner.update(|s| {
        match r {
            Ok(Some(d)) => s.toast = Some(format!("已移除「{}」", d.name)),
            Ok(None) => {}
            Err(e) => s.toast = Some(friendly(&e)),
        }
        s.host.trusted = trusted;
    });
}

/// 被控端在运行时移除信任（正在连着的会被断开），更新界面并提示。
fn revoke_live(inner: &Inner, host: &Host, peer_id: &str) {
    match host.revoke(peer_id) {
        Ok(Some(d)) => inner.update(|s| s.toast = Some(format!("已移除「{}」", d.name))),
        Ok(None) => {}
        Err(e) => inner.update(|s| s.toast = Some(friendly(&e))),
    }
    let t = trusted_of(host);
    inner.update(|s| s.host.trusted = t);
}

fn set_off(inner: &Inner) {
    let trusted = inner.load_trusted();
    inner.update(|s| {
        s.host = HostView {
            trusted,
            ..Default::default()
        }
    });
}

/// 设置里的 Sunshine 位置。后台被控进程（发布版）一律不看它：以高权限运行的程序只从本程序自己的安装目录里找
/// （数据目录里的设置文件在完整安装时虽然只有管理员能改，也不留这个口子）。调试版照看（开发、测试用）。
fn sunshine_setting<'a>(cfg: &CoreConfig, settings: &'a Settings) -> &'a str {
    if cfg.host_service && !cfg!(debug_assertions) {
        ""
    } else {
        &settings.sunshine_path
    }
}

pub(crate) async fn run(inner: Arc<Inner>, mut rx: mpsc::UnboundedReceiver<HostCmd>) {
    let settings = inner.settings();
    let trusted = inner.load_trusted();
    inner.update(|s| {
        s.host = HostView {
            phase: HostPhase::Starting("正在准备…".into()),
            trusted,
            ..Default::default()
        }
    });
    let servers = settings.servers();
    let Some(server) = servers.first().cloned() else {
        return fail_for_good(&inner, NO_SERVER.into());
    };

    // 1. 找到 Sunshine。
    let program = match inner.cfg.sunshine_program.clone() {
        Some(p) => p,
        None => match platform::locate_sunshine_with(
            sunshine_setting(&inner.cfg, &settings),
            inner.env_overrides_allowed(),
        ) {
            Ok(p) => p,
            Err(msg) => return fail_for_good(&inner, msg),
        },
    };
    if let Err(msg) = platform::check_sunshine_folder(&program) {
        return fail_for_good(&inner, msg);
    }
    let sdir = inner.cfg.data_dir.join("sunshine");
    platform::kill_stale_sunshine(&sdir.join("sunshine.pid"));
    // macOS：包里的 Sunshine 要先装到包外才能用（见 platform::macos 的说明），要拷文件，放到阻塞线程里。
    let program =
        match tokio::task::spawn_blocking(move || platform::prepare_sunshine(&program)).await {
            Ok(Ok(p)) => p,
            Ok(Err(msg)) => return fail(&inner, msg),
            Err(e) => return fail(&inner, format!("准备画面服务时出错：{e}")),
        };

    // 1.5 副屏：上次没有正常结束时按记号恢复（Windows 上可能改过虚拟显示器的设置）。
    let ext_backend: Arc<dyn DisplayBackend> = inner
        .cfg
        .extend_backend
        .clone()
        .unwrap_or_else(|| platform::display_backend(&inner.cfg.data_dir));
    {
        let b = ext_backend.clone();
        let dir = inner.cfg.data_dir.clone();
        if let Ok(msgs) =
            tokio::task::spawn_blocking(move || extend::recover_after_crash(&dir, &*b)).await
        {
            for m in msgs {
                inner.progress(format!("[本机] {m}"));
            }
        }
    }

    // 2. 选端口。
    step(&inner, "正在检查端口…");
    let preferred = inner.cfg.default_base_port;
    let base = match tokio::task::spawn_blocking(move || sunshine::choose_base_port(preferred))
        .await
        .ok()
        .flatten()
    {
        Some(b) => b,
        None => {
            return fail(
                &inner,
                "找不到可用的网络端口，请关闭其它远程串流软件后重试。".into(),
            );
        }
    };
    if base != preferred {
        inner.progress(format!(
            "[本机] 端口 {preferred} 已被其它程序（可能是另一个 Sunshine）占用，改用 {base}"
        ));
    }

    // 3. 启动 Sunshine（能用记住的编码器时直接指定，Sunshine 只检测这一个）。
    step(&inner, "正在启动画面服务…");
    let device_name = inner.device_name();
    let gpus = tokio::task::spawn_blocking(platform::gpu_names)
        .await
        .unwrap_or_default();
    let base_extra: Vec<(String, String)> = platform::sunshine_extra_config()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let mut using_mem: Option<String> = None;
    match &settings.encoder_memory {
        Some(m) if m.adapters != gpus => {
            inner.progress(format!(
                "[本机] 显卡和上次记下编码器 {} 时不同，改为自动选择编码器",
                m.encoder
            ));
            forget_encoder(&inner);
        }
        Some(m) if inner.use_encoder_memory() => {
            inner.progress(format!(
                "[本机] 使用上次记下的编码器 {}（Sunshine 只检测这一个）",
                m.encoder
            ));
            using_mem = Some(m.encoder.clone());
        }
        _ => {}
    }
    // 键位方案：沿用上次主控端要求的（免得同一台主控端每次连接都要重启一次画面服务）。
    let swap_here = keymap::swap_needed_here(inner.cfg.keymap_swap_anywhere);
    let mut cur_scheme = if keymap::known(&settings.sunshine_keymap) {
        settings.sunshine_keymap.clone()
    } else {
        keymap::DEFAULT.to_string()
    };
    if keymap::keybindings(&cur_scheme, swap_here).is_some() {
        inner.progress(format!(
            "[本机] 按上次的要求使用「{}」（Command 当作 Ctrl，Control 当作徽标键）",
            keymap::label(&cur_scheme)
        ));
    }
    let conf = ConfWriter {
        dir: sdir.clone(),
        program: program.clone(),
        base_port: base,
        device_name: device_name.clone(),
        base_extra,
        encoder: using_mem.clone(),
        swap_here,
        allow_env: inner.env_overrides_allowed(),
    };
    let setup = match conf.write(&cur_scheme).await {
        Ok(s) => s,
        Err(msg) => return fail(&inner, msg),
    };
    let spawner = inner
        .cfg
        .sunshine_spawner
        .clone()
        .unwrap_or_else(|| platform::sunshine_spawner(&program));
    let sun_cb: SunEventFn = {
        let inner = inner.clone();
        let using = using_mem.clone();
        Arc::new(move |e| on_sun_event(&inner, &using, &gpus, e))
    };
    // Windows：先占住手柄驱动授权服务的管道名，免得 Sunshine 每次启动白等约 7.8 秒（见 platform 里的说明）。
    // 持有到本函数返回（被控端关闭或出错）为止，覆盖看管任务的每一次重启。
    let _broker_pipe = platform::BrokerPipePlaceholder::start();
    let sup = sunshine::supervise(setup, spawner, inner.cfg.supervisor.clone(), Some(sun_cb));

    // 4. 启动连接库的被控端（连不上服务器时自动重试）。
    let cfg = HostConfig {
        server: server.clone(),
        server_candidates: servers.clone(),
        access_key: settings.access_key_opt(),
        device_name: device_name.clone(),
        data_dir: inner.cfg.data_dir.clone(),
        base_port: base,
        path_mode: inner.path_mode(),
        transport: TransportOptions::default(),
        iroh_relay_url: None,
        stats_interval: Some(inner.cfg.stats_interval),
        pairing_limits: Default::default(),
        // Sunshine 开始监听之前不接受主控端（对方会看到“对方正在启动，请稍后再试”）。
        accept_controllers: false,
        clipboard: inner.clip.clone(),
        transfer: Some(inner.xfer.clone()),
        mic: Some(inner.mic_backend.clone()),
        extend_display: true,
        legacy_peer: false,
    };
    step(&inner, "正在连接服务器…");
    // 本机正当服务器时，等它启动好（一般不到一秒），免得第一次连不上、白等 10 秒重试。
    inner.wait_builtin_ready(Duration::from_secs(8)).await;
    let (host, mut events) = loop {
        match Host::start(cfg.clone()).await {
            Ok(x) => break x,
            Err(e) if retryable(&e) => {
                let wait = retry_wait(&e, inner.cfg.host_retry, inner.cfg.host_retry_denied);
                let secs = wait.as_secs().max(1);
                let msg = format!("{} {secs} 秒后自动重试…", friendly(&e));
                inner.update(|s| s.host.phase = HostPhase::Starting(msg.clone()));
                inner.progress(format!("[本机] {msg}"));
                if let Some(reply) = wait_or_stop(&inner, &mut rx, wait).await {
                    sup.stop().await;
                    set_off(&inner);
                    if let Some(tx) = reply {
                        let _ = tx.send(());
                    }
                    return;
                }
                let st = sup.status().borrow().clone();
                if let SunshineStatus::Failed(m) = st {
                    sup.stop().await;
                    return fail_sunshine(&inner, &sup, m);
                }
            }
            Err(e @ vv_agent::Error::InvalidConfig(_)) => {
                sup.stop().await;
                return fail_for_good(&inner, friendly(&e));
            }
            Err(e) => {
                sup.stop().await;
                return fail(&inner, friendly(&e));
            }
        }
    };
    {
        let sup = sup.clone();
        host.set_sunshine_pin_handler(vv_agent::sunshine_pin_handler(move |req| {
            let sup = sup.clone();
            async move { sup.submit_pin(&req.pin).await }
        }));
    }
    // 键位方案的请求交给下面的主循环处理（要知道当前方案、是否正在切换）。
    let (km_tx, mut km_rx) =
        mpsc::unbounded_channel::<(KeymapRequest, oneshot::Sender<KeymapReply>)>();
    host.set_keymap_handler(vv_agent::keymap_handler(move |req| {
        let tx = km_tx.clone();
        async move {
            let (rtx, rrx) = oneshot::channel();
            let closing = || KeymapReply::refused(keymap_reason::FAILED, "被控端正在关闭");
            if tx.send((req, rtx)).is_err() {
                return closing();
            }
            rrx.await.unwrap_or_else(|_| closing())
        }
    }));

    // 副屏的请求也交给主循环（要知道是否正在切换、谁在用）。
    let (ex_tx, mut ex_rx) =
        mpsc::unbounded_channel::<(ExtendRequest, oneshot::Sender<ExtendReply>)>();
    host.set_extend_handler(vv_agent::extend_handler(move |req| {
        let tx = ex_tx.clone();
        async move {
            let mode = req.mode;
            let (rtx, rrx) = oneshot::channel();
            let closing = || ext_refuse(extend_state::FAILED, mode, "被控端正在关闭");
            if tx.send((req, rtx)).is_err() {
                return closing();
            }
            rrx.await.unwrap_or_else(|_| closing())
        }
    }));
    {
        let inner = inner.clone();
        let b = ext_backend.clone();
        tokio::spawn(async move {
            refresh_extend_driver(&inner, &b).await;
        });
    }

    // 4.5 等 Sunshine 真正开始监听，才显示设备码、接受连接。
    let mut status = sup.status();
    let waited = std::time::Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut first_wait = true;
    loop {
        let st = status.borrow().clone();
        match st {
            SunshineStatus::Running { warning } => {
                inner.update(|s| s.host.notice = warning);
                break;
            }
            SunshineStatus::Failed(m) => {
                if using_mem.is_some() && sup.last_exit_suspects_encoder() {
                    forget_encoder_because(&inner, "使用记住的编码器时画面服务没能启动");
                }
                host.shutdown_with(BYE_FAILED).await;
                sup.stop().await;
                return fail_sunshine(&inner, &sup, m);
            }
            SunshineStatus::Restarting { .. }
                if using_mem.is_some() && sup.last_exit_suspects_encoder() =>
            {
                // 还没开始监听就退出了：很可能是记住的编码器（或它的驱动）有问题。
                // 这次的重启仍按原配置进行，清除记忆只影响下次打开。
                forget_encoder_because(&inner, "使用记住的编码器时画面服务刚启动就退出了");
            }
            _ => {}
        }
        tokio::select! {
            _ = status.changed() => {}
            _ = tick.tick() => {
                let secs = waited.elapsed().as_secs();
                if secs >= STARTUP_LIMIT.as_secs() {
                    host.shutdown_with(BYE_FAILED).await;
                    sup.stop().await;
                    return fail(
                        &inner,
                        format!("画面服务 {} 秒内没有准备好。请重试；如果一直这样，请把日志发给开发者。", STARTUP_LIMIT.as_secs()),
                    );
                }
                let text = format!("正在启动画面服务，第一次可能需要半分钟（已 {secs} 秒）");
                if first_wait {
                    first_wait = false;
                    inner.progress(format!("[本机] {text}"));
                }
                inner.update(|s| s.host.phase = HostPhase::Starting(text));
            }
            c = rx.recv() => match c {
                None | Some(HostCmd::Stop(_)) => {
                    inner.update(|s| s.host.phase = HostPhase::Stopping);
                    host.shutdown_with(&bye(&inner)).await;
                    sup.stop().await;
                    set_off(&inner);
                    inner.progress("[本机] 已关闭“允许控制本机”");
                    if let Some(HostCmd::Stop(tx)) = c {
                        let _ = tx.send(());
                    }
                    return;
                }
                Some(HostCmd::Revoke(peer)) => revoke_live(&inner, &host, &peer),
                // 设备码和配对码还没显示出来，其它指令此时没有意义。
                Some(_) => {}
            },
        }
    }
    host.set_accepting(true);
    inner.mark(
        MarkRole::Host,
        "host_ready",
        "被控端开始接受连接（显示设备码）",
    );
    inner.progress(format!(
        "[本机] 画面服务已就绪（等了 {:.1} 秒）",
        waited.elapsed().as_secs_f64()
    ));
    let (code, pcode, trusted) = (host.device_code(), host.pairing_code(), trusted_of(&host));
    inner.update(|s| {
        s.host.phase = HostPhase::Running;
        s.host.device_code = Some(code.clone());
        s.host.pairing_code = Some(pcode.clone());
        s.host.base_port = Some(base);
        s.host.trusted = trusted;
    });
    // 配对码不写进日志文件（日志会被导出发给别人）；无界面模式的屏幕上照样显示。
    inner.progress_secret(
        format!(
            "[本机] 已允许控制本机。设备码：{}  配对码：{}",
            vv_proto::format_code(&code),
            spaced_pairing(&pcode)
        ),
        format!(
            "[本机] 已允许控制本机。设备码：{}（配对码不写进日志）",
            vv_proto::format_code(&code)
        ),
    );

    // 5. 运行，直到被关闭或出错。
    // 有主控端连着时，每 10 秒把隧道统计写进日志（路径、往返时延、丢包、分片、各项丢弃、送达率）。
    let mut last_log = std::time::Instant::now() - Duration::from_secs(60);
    let mut switching: Option<Switching> = None;
    let (sw_tx, mut sw_rx) = mpsc::unbounded_channel::<SwitchOutcome>();
    // 副屏：正在当谁的副屏、正在准备或收拾。
    let mut ext_active: Option<ActiveExtend> = None;
    let mut ext_job: Option<ExtJob> = None;
    let (exd_tx, mut exd_rx) = mpsc::unbounded_channel::<ExtDone>();
    // 副屏进行中画面服务意外退出时，由我们再做一次前后包好的重启（见 `restart_wrapped`）：
    // 看管任务自己的重启包不住。进行中为 `Some`，里面是这期间要求的“结束副屏”（等重启完再收拾，免得两边同时重启）。
    let mut rewrap: Option<Option<String>> = None;
    // 连续没成功的次数：到上限就不再插手，交给看管任务按原样重启（点击可能落到主屏上，但不会无休止地重启）。
    let mut rewrap_failures: u32 = 0;
    let (rwd_tx, mut rwd_rx) = mpsc::unbounded_channel::<Result<Duration, String>>();
    // 开始收拾正在进行的副屏（对方说不要了、对方断开、本机点了“结束副屏”）。
    // 正在做上面那种重启时先记下，重启完再收拾。
    macro_rules! begin_stop {
        ($why:expr) => {
            if let Some(pending) = rewrap.as_mut() {
                if ext_active.is_some() && pending.is_none() {
                    *pending = Some($why);
                }
            } else if let Some(mut a) = ext_active.take() {
                let why: String = $why;
                inner.progress(format!("[本机] 「{}」的副屏结束（{why}），正在删屏并恢复画面服务…", a.peer));
                inner.update(|s| {
                    s.host.extend.active = None;
                    s.host.notice = Some("副屏已结束，画面服务正在改回原来的屏…".into());
                });
                host.set_accepting(false);
                let guard = a.guard.take().expect("副屏开着时总有虚拟屏");
                ext_job = Some(ExtJob {
                    conn: a.conn,
                    peer: a.peer.clone(),
                    stopping: true,
                    cancelled: false,
                    reply: None,
                });
                drop(a);
                let done = exd_tx.clone();
                let job = stop_extend(inner.clone(), sup.clone(), conf.clone(), guard, cur_scheme.clone(), true);
                tokio::spawn(async move {
                    let ok = job.await;
                    let _ = done.send(ExtDone::Stopped { ok });
                });
            }
        };
    }
    // 副屏进行中画面服务意外退出：马上做一次前后包好的重启（看管任务正在等待重启时，这次重启会取代它）。
    macro_rules! begin_rewrap {
        () => {
            if rewrap.is_none()
                && ext_job.is_none()
                && switching.is_none()
                && rewrap_failures < REWRAP_MAX_FAILURES
                && let Some(hooks) = ext_active.as_ref().and_then(|a| a.guard.as_ref()).map(|g| g.hooks())
            {
                inner.progress("[本机] 副屏进行中画面服务意外退出，按副屏的方式重新启动它…");
                rewrap = Some(None);
                host.set_accepting(false);
                let done = rwd_tx.clone();
                let sup2 = sup.clone();
                let limit = inner.cfg.keymap_switch_limit;
                tokio::spawn(async move {
                    let r = restart_wrapped(&sup2, limit, hooks).await;
                    let _ = done.send(r);
                });
            }
        };
    }
    // 键盘鼠标是否被系统拦住：有主控端连着时定时检测（只有 Windows 上有检测方法）。
    let probe = inner.cfg.input_probe.clone();
    let mut input_tick = tokio::time::interval(inner.cfg.input_probe_interval);
    input_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut input_guard = Debouncer::new(inner.cfg.input_debounce);
    // 麦克风：隔一会儿看一下虚拟麦克风设备还在不在（插拔、装驱动），变了就告诉主控端们。
    let mut mic_tick = tokio::time::interval(MIC_CHECK_INTERVAL);
    mic_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = mic_tick.tick() => {
                if refresh_mic_status(&inner).await {
                    host.mic_changed();
                }
            }
            _ = input_tick.tick(), if probe.is_some() => {
                let f = probe.clone().expect("上面检查过");
                check_input(&inner, &host, &f, &mut input_guard).await;
            }
            ev = events.recv() => match ev {
                Some(e) => {
                    if let HostEvent::ExtendEnded { conn, reason, .. } = &e {
                        if ext_active.as_ref().is_some_and(|a| a.conn == *conn) {
                            begin_stop!(reason.clone());
                        } else if let Some(j) = ext_job.as_mut()
                            && j.conn == *conn
                            && !j.stopping
                        {
                            j.cancelled = true;
                        }
                    }
                    if let HostEvent::Stats(r) = &e
                        && !inner.snapshot().host.connected.is_empty()
                        && last_log.elapsed() >= Duration::from_secs(10)
                    {
                        last_log = std::time::Instant::now();
                        tracing::info!("[隧道] {}", r.line);
                    }
                    on_event(&inner, &host, e)
                }
                None => {
                    sup.stop().await;
                    return fail(&inner, "连接服务意外停止".into());
                }
            },
            ch = status.changed() => {
                if ch.is_err() {
                    host.shutdown_with(BYE_FAILED).await;
                    return fail(&inner, "画面服务的看管任务意外结束".into());
                }
                let st = status.borrow().clone();
                // 正在换键位方案或副屏：画面服务的重启是有意的，起停只影响是否接受新连接，失败由切换任务处理。
                if switching.is_some() || ext_job.is_some() || rewrap.is_some() {
                    host.set_accepting(matches!(st, SunshineStatus::Running { .. }));
                    continue;
                }
                match st {
                    SunshineStatus::Running { warning } => {
                        if let Some(w) = &warning {
                            inner.progress(format!("[本机] 注意：{w}"));
                        }
                        host.set_accepting(true);
                        inner.update(|s| s.host.notice = warning);
                    }
                    SunshineStatus::Restarting { attempt, reason } => {
                        host.set_accepting(false);
                        if using_mem.is_some() {
                            if sup.last_exit_suspects_encoder() {
                                forget_encoder_because(
                                    &inner,
                                    "使用记住的编码器时画面服务在刚启动或刚开始串流时就退出了",
                                );
                            } else if inner.settings().encoder_memory.is_some() {
                                inner.progress(
                                    "[本机] 画面服务已正常运行过，这次退出不像是编码器的问题（可能是断网、睡眠等），保留记住的编码器",
                                );
                            }
                        }
                        let n = format!("画面服务意外退出，正在重新启动（第 {attempt} 次）…");
                        inner.progress(format!("[本机] {n}（{reason}）"));
                        inner.update(|s| s.host.notice = Some(n));
                        begin_rewrap!();
                    }
                    SunshineStatus::Starting => host.set_accepting(false),
                    SunshineStatus::Failed(msg) => {
                        if using_mem.is_some() && sup.last_exit_suspects_encoder() {
                            forget_encoder_because(&inner, "使用记住的编码器时画面服务没能启动");
                        }
                        host.shutdown_with(BYE_FAILED).await;
                        sup.stop().await;
                        return fail_sunshine(&inner, &sup, msg);
                    }
                    SunshineStatus::Stopped => {}
                }
            }
            Some((req, reply)) = km_rx.recv() => {
                let scheme = req.scheme.clone();
                if !keymap::known(&scheme) {
                    let _ = reply.send(KeymapReply::refused(
                        keymap_reason::UNKNOWN_SCHEME,
                        format!("被控端的 vv远程 不认识键位方案“{scheme}”"),
                    ));
                    continue;
                }
                if let Some(a) = ext_active.as_ref().map(|a| a.peer.clone()).or_else(|| ext_job.as_ref().map(|j| j.peer.clone())) {
                    if scheme == cur_scheme {
                        let _ = reply.send(KeymapReply::applied());
                    } else {
                        let _ = reply.send(KeymapReply::refused(
                            keymap_reason::BUSY,
                            format!("对方电脑正在当「{a}」的副屏，这时换键位要重启画面服务，会打断它"),
                        ));
                    }
                    continue;
                }
                if let Some(sw) = switching.as_mut() {
                    if sw.target == scheme {
                        sw.waiters.push(reply);
                    } else {
                        let _ = reply.send(KeymapReply::refused(
                            keymap_reason::BUSY,
                            format!("对方正在为「{}」切换键位，请稍后再试", sw.requester),
                        ));
                    }
                    continue;
                }
                if scheme == cur_scheme {
                    let _ = reply.send(KeymapReply::applied());
                    continue;
                }
                if keymap::keybindings(&scheme, swap_here) == keymap::keybindings(&cur_scheme, swap_here) {
                    // 换个名字、实际按键处理一样（例如 Mac 被控端上的 Mac 习惯）：不用重启。
                    cur_scheme = scheme.clone();
                    remember_keymap(&inner, &scheme);
                    let _ = reply.send(KeymapReply::applied());
                    continue;
                }
                inner.update(|s| {
                    s.host.notice = Some(format!(
                        "正在按「{}」的要求切换快捷键习惯，画面服务马上重启…",
                        req.peer_name
                    ))
                });
                switching = Some(Switching {
                    target: scheme.clone(),
                    requester: req.peer_name.clone(),
                    waiters: vec![reply],
                });
                let done = sw_tx.clone();
                let job = switch_keymap(inner.clone(), sup.clone(), conf.clone(), req, cur_scheme.clone());
                tokio::spawn(async move {
                    let r = job.await;
                    let _ = done.send(r);
                });
            }
            Some((req, reply)) = ex_rx.recv() => {
                let mode = req.mode;
                if let Some(a) = &ext_active {
                    if a.conn == req.conn {
                        let _ = reply.send(ExtendReply::ready(a.mode));
                    } else {
                        let _ = reply.send(ext_refuse(
                            extend_state::BUSY,
                            mode,
                            format!("对方电脑正在当「{}」的副屏", a.peer),
                        ));
                    }
                    continue;
                }
                if ext_job.is_some() || switching.is_some() {
                    let _ = reply.send(ext_refuse(
                        extend_state::BUSY,
                        mode,
                        "对方电脑正在切换画面服务，请稍后再试",
                    ));
                    continue;
                }
                inner.update(|s| {
                    s.host.extend.starting = Some(req.peer_name.clone());
                    s.host.notice = Some(format!("正在为「{}」准备副屏，画面服务马上重启…", req.peer_name));
                });
                ext_job = Some(ExtJob {
                    conn: req.conn,
                    peer: req.peer_name.clone(),
                    stopping: false,
                    cancelled: false,
                    reply: Some(reply),
                });
                inner.mark(MarkRole::Host, "extend_start", "被控端：收到副屏请求");
                let done = exd_tx.clone();
                let job = start_extend(inner.clone(), sup.clone(), conf.clone(), ext_backend.clone(), req, cur_scheme.clone());
                tokio::spawn(async move {
                    let r = job.await;
                    let _ = done.send(ExtDone::Started(r));
                });
            }
            Some(done) = exd_rx.recv() => {
                let Some(mut job) = ext_job.take() else { continue };
                inner.update(|s| {
                    s.host.extend.starting = None;
                    s.host.notice = None;
                });
                match done {
                    ExtDone::Started(Ok((guard, took))) => {
                        let mode = guard.mode();
                        if job.cancelled {
                            if let Some(r) = job.reply.take() {
                                let _ = r.send(ext_refuse(extend_state::FAILED, mode, "对方已经断开"));
                            }
                            ext_active = Some(ActiveExtend {
                                conn: job.conn,
                                peer: job.peer.clone(),
                                mode,
                                guard: Some(guard),
                                data_dir: inner.cfg.data_dir.clone(),
                            });
                            begin_stop!("准备好之前对方就断开了".to_string());
                            continue;
                        }
                        inner.mark(MarkRole::Host, "extend_ready", "被控端：副屏已就绪");
                        inner.progress(format!(
                            "[本机] 已为「{}」准备好副屏（{}，画面服务重启用了 {:.1} 秒）",
                            job.peer,
                            mode.label(),
                            took.as_secs_f64()
                        ));
                        extend::write_marker(&inner.cfg.data_dir, &job.peer, &guard.describe());
                        if let Some(r) = job.reply.take() {
                            let _ = r.send(ExtendReply::ready(mode));
                        }
                        let (peer, label) = (job.peer.clone(), mode.label());
                        inner.update(|s| s.host.extend.active = Some((peer, label)));
                        ext_active = Some(ActiveExtend {
                            conn: job.conn,
                            peer: job.peer,
                            mode,
                            guard: Some(guard),
                            data_dir: inner.cfg.data_dir.clone(),
                        });
                    }
                    ExtDone::Started(Err(r)) => {
                        inner.progress(format!(
                            "[本机] 没有为「{}」准备副屏：{}",
                            job.peer,
                            r.message.as_deref().unwrap_or("原因不明")
                        ));
                        if let Some(tx) = job.reply.take() {
                            let _ = tx.send(r);
                        }
                    }
                    ExtDone::Stopped { ok } => {
                        if !ok {
                            inner.update(|s| {
                                s.host.notice = Some("副屏结束后画面服务没能正常重启，对方可能看不到画面。可以关闭再打开“允许控制本机”。".into())
                            });
                        }
                    }
                }
                // 操作期间没有处理的状态变化，现在按当前状态补上。
                let st = status.borrow().clone();
                match st {
                    SunshineStatus::Running { warning } => {
                        host.set_accepting(true);
                        if warning.is_some() {
                            inner.update(|s| s.host.notice = warning);
                        }
                    }
                    SunshineStatus::Failed(msg) => {
                        host.shutdown_with(BYE_FAILED).await;
                        sup.stop().await;
                        return fail_sunshine(&inner, &sup, msg);
                    }
                    _ => host.set_accepting(false),
                }
            }
            Some(r) = rwd_rx.recv() => {
                let Some(pending_stop) = rewrap.take() else { continue };
                match r {
                    Ok(t) => {
                        rewrap_failures = 0;
                        inner.progress(format!(
                            "[本机] 画面服务已按副屏的方式重新启动（用了 {:.1} 秒）",
                            t.as_secs_f64()
                        ));
                        inner.update(|s| s.host.notice = None);
                    }
                    Err(e) => {
                        rewrap_failures += 1;
                        inner.progress(format!(
                            "[本机] 按副屏的方式重新启动画面服务没有成功（{e}）{}",
                            if rewrap_failures >= REWRAP_MAX_FAILURES {
                                "，之后交给自动重启（在接了别的显示器的 Mac 上，点击可能落到主屏上）"
                            } else {
                                ""
                            }
                        ));
                    }
                }
                // 重启期间没有处理的状态变化，现在按当前状态补上。
                let st = status.borrow().clone();
                match st {
                    SunshineStatus::Running { warning } => {
                        host.set_accepting(true);
                        if warning.is_some() {
                            inner.update(|s| s.host.notice = warning);
                        }
                    }
                    SunshineStatus::Failed(msg) => {
                        host.shutdown_with(BYE_FAILED).await;
                        sup.stop().await;
                        return fail_sunshine(&inner, &sup, msg);
                    }
                    SunshineStatus::Restarting { .. } if pending_stop.is_none() => {
                        host.set_accepting(false);
                        begin_rewrap!();
                    }
                    _ => host.set_accepting(false),
                }
                if let Some(why) = pending_stop {
                    begin_stop!(why);
                }
            }
            Some(outcome) = sw_rx.recv() => {
                let Some(sw) = switching.take() else { continue };
                inner.update(|s| s.host.notice = None);
                let reply = match &outcome {
                    SwitchOutcome::Applied => {
                        cur_scheme = sw.target.clone();
                        remember_keymap(&inner, &sw.target);
                        KeymapReply::applied()
                    }
                    SwitchOutcome::Busy => {
                        inner.progress(format!(
                            "[本机] 「{}」要求改用「{}」，但另一台设备正在使用本机，没有切换（切换要重启画面服务，会打断对方）",
                            sw.requester,
                            keymap::label(&sw.target)
                        ));
                        KeymapReply::refused(keymap_reason::BUSY, "对方电脑正被另一台设备使用")
                    }
                    SwitchOutcome::Failed { why, .. } => {
                        KeymapReply::refused(keymap_reason::FAILED, format!("对方没能切换：{why}"))
                    }
                };
                for w in sw.waiters {
                    let _ = w.send(reply.clone());
                }
                // 切换期间没有处理的状态变化，现在按当前状态补上。
                let st = status.borrow().clone();
                match st {
                    SunshineStatus::Running { warning } => {
                        host.set_accepting(true);
                        inner.update(|s| s.host.notice = warning);
                    }
                    SunshineStatus::Failed(msg) => {
                        host.shutdown_with(BYE_FAILED).await;
                        sup.stop().await;
                        return fail_sunshine(&inner, &sup, msg);
                    }
                    _ => host.set_accepting(false),
                }
                if let SwitchOutcome::Failed { restored: false, .. } = outcome {
                    inner.update(|s| {
                        s.host.notice = Some("画面服务没能正常重启，对方可能看不到画面。可以关闭再打开“允许控制本机”。".into())
                    });
                }
            }
            c = rx.recv() => match c {
                None | Some(HostCmd::Stop(_)) => {
                    inner.update(|s| s.host.phase = HostPhase::Stopping);
                    inner.progress("[本机] 正在关闭…");
                    host.shutdown_with(&bye(&inner)).await;
                    sup.stop().await;
                    // 副屏开着：删屏（画面服务已经停了，配置下次启动时重新生成）。
                    if let Some(mut a) = ext_active.take() {
                        if let Some(g) = a.guard.take() {
                            let d = g.describe();
                            match tokio::task::spawn_blocking(move || g.remove()).await {
                                Ok(Ok(())) => inner.progress(format!("[本机] 已删掉{d}")),
                                Ok(Err(e)) => inner.progress(format!("[本机] 删{d}时出了问题：{e}")),
                                Err(e) => inner.progress(format!("[本机] 删{d}时出错：{e}")),
                            }
                        }
                        drop(a);
                    }
                    // 正在准备或收拾：等它结束（画面服务已停，最多几秒），准备好的虚拟屏随结果一起被丢掉、删掉。
                    if ext_job.take().is_some()
                        && let Ok(Some(ExtDone::Started(Ok((g, _))))) =
                            tokio::time::timeout(Duration::from_secs(30), exd_rx.recv()).await
                    {
                        let _ = tokio::task::spawn_blocking(move || g.remove()).await;
                        extend::clear_marker(&inner.cfg.data_dir);
                    }
                    set_off(&inner);
                    inner.progress("[本机] 已关闭“允许控制本机”");
                    if let Some(HostCmd::Stop(tx)) = c {
                        let _ = tx.send(());
                    }
                    return;
                }
                Some(HostCmd::Regenerate) => {
                    host.regenerate_pairing_code();
                }
                Some(HostCmd::EndExtend) => {
                    begin_stop!("本机结束了副屏".to_string());
                }
                Some(HostCmd::Resume) => host.resume_pairing(),
                Some(HostCmd::MicChanged { restart }) => {
                    if restart {
                        host.mic_stop("本机换了虚拟麦克风设备，请对方重新打开麦克风").await;
                    }
                    refresh_mic_status(&inner).await;
                    host.mic_changed();
                }
                Some(HostCmd::Revoke(peer)) => revoke_live(&inner, &host, &peer),
            },
        }
    }
}

/// 检测一次远程的键盘鼠标是否被系统拦住；认定的状态变了时写日志、更新界面、告诉主控端。
/// 没有主控端连着时不检测（并清掉之前的状态）。
async fn check_input(
    inner: &Inner,
    host: &Host,
    probe: &super::app::InputProbeFn,
    guard: &mut Debouncer,
) {
    if inner.read(|s| s.host.connected.is_empty()) {
        if let Some(old) = guard.reset() {
            inner.progress(format!(
                "[本机] 主控端都已断开，不再检测键盘鼠标是否被系统拦住（之前：{}）",
                old.log_text()
            ));
            apply_input(inner, host, None);
        }
        return;
    }
    let p = probe.clone();
    let facts = match tokio::task::spawn_blocking(move || p()).await {
        Ok(Some(f)) => f,
        // 这次查不了：说不准，当作没有变化。
        _ => return,
    };
    tracing::debug!("[本机] 键盘鼠标检测：{facts:?}");
    let now = input_guard::classify(&facts);
    let before = guard.current().cloned();
    if let Some(changed) = guard.feed(now) {
        match (&before, &changed) {
            (_, Some(b)) => {
                inner.progress(format!("[本机] 远程的键盘鼠标被系统拦住：{}", b.log_text()))
            }
            (Some(b), None) => inner.progress(format!(
                "[本机] 远程的键盘鼠标恢复正常（之前：{}）",
                b.log_text()
            )),
            (None, None) => {}
        }
        apply_input(inner, host, changed.as_ref());
    }
}

/// 把认定的状态显示在界面上，并告诉主控端（只说种类）。
fn apply_input(inner: &Inner, host: &Host, b: Option<&Blocked>) {
    let notice = b.map(|b| InputNotice {
        text: b.host_text(),
        offer_admin: matches!(b, Blocked::Elevated { .. }),
    });
    inner.update(|s| s.host.input_notice = notice);
    host.set_input_block(b.map(Blocked::wire));
}

/// Sunshine 最多等这么久开始监听（Windows 上启动时检测编码器可能要半分钟以上）。
const STARTUP_LIMIT: Duration = Duration::from_secs(180);

/// 记下被控端当前的键位方案（下次启动画面服务时直接用）。
fn remember_keymap(inner: &Inner, scheme: &str) {
    if inner.settings().sunshine_keymap != scheme
        && let Err(e) = inner.modify_settings(|s| s.sunshine_keymap = scheme.to_string())
    {
        tracing::warn!("{e}");
    }
}

fn forget_encoder(inner: &Inner) {
    if let Err(e) = inner.modify_settings(|s| s.encoder_memory = None) {
        tracing::warn!("{e}");
    }
}

fn forget_encoder_because(inner: &Inner, why: &str) {
    if inner.settings().encoder_memory.is_some() {
        inner.progress(format!("[本机] {why}，已清除记住的编码器，下次自动选择"));
        forget_encoder(inner);
    }
}

/// Sunshine 日志里的事件：计时节点转发出去；选定编码器时记下来（或发现记住的不可用时清除）。
fn on_sun_event(inner: &Inner, using: &Option<String>, gpus: &[String], e: SunEvent) {
    match e {
        SunEvent::Mark { key, label } => inner.mark(MarkRole::Host, key, label),
        SunEvent::EncoderChosen(name) => match using {
            None => {
                let same = inner
                    .settings()
                    .encoder_memory
                    .is_some_and(|m| m.encoder == name && m.adapters == gpus);
                if !same {
                    inner.progress(format!(
                        "[本机] Sunshine 选定编码器 {name}，记下来，下次启动时直接使用"
                    ));
                    let mem = EncoderMemory {
                        encoder: name,
                        adapters: gpus.to_vec(),
                        saved_at: now_unix(),
                    };
                    if let Err(e) = inner.modify_settings(|s| s.encoder_memory = Some(mem.clone()))
                    {
                        tracing::warn!("{e}");
                    }
                }
            }
            Some(m) if *m != name => forget_encoder_because(
                inner,
                &format!("记住的编码器 {m} 没有被采用（Sunshine 改用了 {name}）"),
            ),
            Some(_) => {}
        },
        SunEvent::EncoderRejected(name) => {
            if using.is_some() {
                forget_encoder_because(
                    inner,
                    &format!("记住的编码器 {name} 没有通过 Sunshine 的检测"),
                );
            }
        }
    }
}

fn spaced_pairing(c: &str) -> String {
    if c.len() == 6 {
        format!("{} {}", &c[..3], &c[3..])
    } else {
        c.to_string()
    }
}

/// 多久看一次虚拟麦克风设备还在不在。
const MIC_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// 看一下本机的虚拟麦克风设备（在阻塞线程里列设备），更新界面；返回有没有变。
/// 测试用的文件出口不碰声卡。
async fn refresh_mic_status(inner: &Arc<Inner>) -> bool {
    let manual = inner.settings().mic_output;
    let st = if inner.cfg.mic_wav.is_some() {
        super::mic::CableStatus {
            device: Some("测试文件出口".into()),
            is_default_output: false,
        }
    } else {
        match tokio::task::spawn_blocking(move || super::mic::cable_status(&manual)).await {
            Ok(s) => s,
            Err(_) => return false,
        }
    };
    let changed = inner.read(|s| {
        !s.host.mic.checked
            || s.host.mic.device != st.device
            || s.host.mic.default_output != st.is_default_output
    });
    if changed {
        match &st.device {
            Some(d) if st.is_default_output => tracing::warn!(
                "[麦克风] 虚拟麦克风设备「{d}」同时是系统的默认播放设备，电脑的所有声音都会进到这个麦克风里"
            ),
            Some(d) => tracing::info!("[麦克风] 本机的虚拟麦克风设备：「{d}」"),
            None => tracing::info!(
                "[麦克风] 本机没有找到虚拟麦克风设备（VB-CABLE、BlackHole 等），对方用不了麦克风"
            ),
        }
        inner.update(|s| {
            s.host.mic.checked = true;
            s.host.mic.device = st.device.clone();
            s.host.mic.default_output = st.is_default_output;
        });
    }
    changed
}

fn on_event(inner: &Inner, host: &Host, e: HostEvent) {
    match e {
        HostEvent::MicStarted { name, device, .. } => {
            inner.progress(format!(
                "[本机] 「{name}」的麦克风开启中（声音放进「{device}」）"
            ));
            inner.update(|s| s.host.mic.active = Some((name, device)));
        }
        HostEvent::MicStopped { name, reason, .. } => {
            inner.progress(format!("[本机] 「{name}」的麦克风已关闭（{reason}）"));
            inner.update(|s| s.host.mic.active = None);
        }
        HostEvent::Registered { device_code } => {
            if inner.snapshot().host.device_code.as_deref() != Some(device_code.as_str()) {
                inner.progress(format!(
                    "[本机] 设备码变为：{}",
                    vv_proto::format_code(&device_code)
                ));
                inner.update(|s| s.host.device_code = Some(device_code));
            }
        }
        HostEvent::PairingCodeChanged { pairing_code, .. } => {
            if inner.snapshot().host.pairing_code.as_deref() != Some(pairing_code.as_str()) {
                inner.progress_secret(
                    format!("[本机] 配对码变为：{}", spaced_pairing(&pairing_code)),
                    "[本机] 配对码已更换（新的配对码不写进日志）",
                );
                inner.update(|s| s.host.pairing_code = Some(pairing_code));
            }
        }
        HostEvent::Paired { name, .. } => {
            inner.progress(format!("[本机] 「{name}」配对成功，已加入信任列表"));
            let t = trusted_of(host);
            inner.update(|s| s.host.trusted = t);
        }
        HostEvent::PairingFailed {
            consecutive_failures,
            ..
        } => inner.progress(format!(
            "[本机] 有设备输错了配对码（连续 {consecutive_failures} 次）"
        )),
        HostEvent::PairingPaused { until } => {
            inner.progress("[本机] 短时间内配对码输错太多次，已更换配对码并暂停新设备配对");
            inner.update(|s| s.host.paused_until = Some(until));
        }
        HostEvent::PairingResumed { .. } => {
            inner.progress("[本机] 已恢复接受新设备配对");
            inner.update(|s| s.host.paused_until = None);
        }
        HostEvent::PairingRefusedWhilePaused { .. } => {
            inner.progress("[本机] 暂停期间拒绝了一次配对请求");
        }
        HostEvent::ControllerConnected {
            peer_id,
            name,
            path,
        } => {
            inner.mark(
                MarkRole::Host,
                "host_peer_connected",
                "被控端：主控端已连上",
            );
            inner.progress(format!(
                "[本机] 「{name}」已连接（{}）",
                path.as_ref().map_or("线路未知".to_string(), |p| format!(
                    "{}，延迟 {:.0} 毫秒",
                    path_label(p),
                    p.rtt_ms
                ))
            ));
            inner.update(|s| {
                s.host.connected.retain(|c| c.peer_id != peer_id);
                s.host.connected.push(ConnectedPeer {
                    peer_id,
                    name,
                    path_label: path.as_ref().map(|p| path_label(p).to_string()),
                    rtt_ms: path.as_ref().map(|p| p.rtt_ms),
                });
            });
        }
        HostEvent::ControllerDisconnected {
            peer_id,
            name,
            reason,
        } => {
            inner.mark(
                MarkRole::Host,
                "host_peer_disconnected",
                "被控端：主控端已断开",
            );
            inner.progress(format!("[本机] 「{name}」已断开（{reason}）"));
            inner.update(|s| s.host.connected.retain(|c| c.peer_id != peer_id));
        }
        HostEvent::PathChanged { peer_id, path } => inner.update(|s| {
            if let Some(c) = s.host.connected.iter_mut().find(|c| c.peer_id == peer_id) {
                c.path_label = Some(path_label(&path).to_string());
                c.rtt_ms = Some(path.rtt_ms);
            }
        }),
        HostEvent::Revoked { name, .. } => {
            inner.progress(format!("[本机] 已移除「{name}」"));
            let t = trusted_of(host);
            inner.update(|s| s.host.trusted = t);
        }
        HostEvent::SunshinePinRequested { name, .. } => {
            inner.progress(format!("[本机] 正在为「{name}」自动完成画面配对"));
        }
        HostEvent::Stats(r) => inner.update(|s| {
            // 统计里的路径不带对方身份；只有一台在连时才能对上号。
            if let ([c], [p]) = (s.host.connected.as_mut_slice(), r.paths.as_slice()) {
                c.path_label = Some(path_label(p).to_string());
                c.rtt_ms = Some(p.rtt_ms);
            }
        }),
        HostEvent::NetworkReport(r) => {
            // 详细情况连接库已经写进日志；这里记下结论（导出日志用），并在主界面上显示一句话。
            super::network::save_latest(&inner.cfg.data_dir, "允许控制本机", &r, None);
            let line = super::network::local_sentence(&r);
            inner.update(|s| s.local_net = line);
        }
        HostEvent::Server { url, addresses } => inner.refresh_candidates(&url, &addresses),
        HostEvent::NetworkLogin { required } => {
            let msg = vv_agent::CAPTIVE_PORTAL_MSG;
            if required {
                inner.progress(format!("[本机] {msg}"));
            }
            inner.update(|s| s.host.server_notice = required.then(|| msg.to_string()));
        }
        // 与上面那条互斥，切换时连接库先发前一个的解除，所以共用一个位置不会互相覆盖。
        HostEvent::ServerContact { lost, error } => {
            let msg = lost.then(|| server_lost(error.as_ref()));
            inner.progress(match &msg {
                Some(m) => format!("[本机] {m}"),
                None => "[本机] 又联系上服务器了".into(),
            });
            inner.update(|s| s.host.server_notice = msg);
        }
        HostEvent::Warning(w) => tracing::warn!("连接库：{w}"),
        _ => {}
    }
}
