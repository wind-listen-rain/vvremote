//! JNI 导出函数。每个入口都用 `catch_unwind` 兜住：JNI 边界上的 panic 会直接杀掉应用。

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;

use jni::JNIEnv;
use jni::JavaVM;
use jni::objects::{GlobalRef, JClass, JObject, JShortArray, JString, JValue};
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jint, jlong, jstring};
use vv_client::{Event, MobileSession};

use crate::handles::HandleTable;

/// 全部会话（按句柄编号查）。
static SESSIONS: HandleTable<MobileSession> = HandleTable::new();

/// 执行 `f`，panic 时记日志并返回 `default`。
fn guard<R>(what: &str, default: R, f: impl FnOnce() -> R) -> R {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        tracing::error!("JNI 入口 {what} 内部 panic（已兜住）");
        default
    })
}

/// 清掉 Java 侧挂起的异常（如果有），记日志。
fn clear_exception(env: &mut JNIEnv, what: &str) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
        tracing::warn!("{what}：Java 抛出了异常（已清除）");
    }
}

/// 读 Java 字符串；`null` 或读取失败时为 `None`。
fn read_string(env: &mut JNIEnv, s: &JString, what: &str) -> Option<String> {
    if s.is_null() {
        return None;
    }
    match env.get_string(s) {
        Ok(v) => Some(v.into()),
        Err(e) => {
            clear_exception(env, what);
            tracing::warn!("{what}：读取 Java 字符串失败：{e}");
            None
        }
    }
}

/// Java 的 `VvBridge.Listener`：把事件以 JSON 交给它的 `onEvent(String)`。
struct JavaListener {
    vm: JavaVM,
    listener: GlobalRef,
}

impl JavaListener {
    /// 在当前线程上调用 `onEvent`。会话的事件线程第一次调用时会被永久附着到 JVM
    /// （线程结束时 jni 自动解除附着）；每次调用都在一个局部引用帧里进行，免得局部引用越积越多。
    fn deliver(&self, ev: &Event) {
        let json = ev.to_json();
        let mut env = match self.vm.attach_current_thread_permanently() {
            Ok(e) => e,
            Err(e) => {
                tracing::error!("无法把事件线程附着到 JVM：{e}");
                return;
            }
        };
        let listener = self.listener.as_obj();
        let r = env.with_local_frame(8, |env| -> jni::errors::Result<()> {
            let s = env.new_string(&json)?;
            env.call_method(
                listener,
                "onEvent",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&s)],
            )?;
            Ok(())
        });
        if env.exception_check().unwrap_or(false) {
            clear_exception(&mut env, "Listener.onEvent");
        } else if let Err(e) = r {
            tracing::warn!("调用 Listener.onEvent 失败：{e}");
        }
    }
}

/// `static native void nativeInit(Context context, String dataDir)`
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_vvremote_android_link_VvBridge_nativeInit<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    context: JObject<'l>,
    data_dir: JString<'l>,
) {
    guard("nativeInit", (), || {
        if let Some(dir) = read_string(&mut env, &data_dir, "nativeInit") {
            match vv_client::logging::init_file_logging(Path::new(&dir)) {
                Ok(p) => tracing::info!("[安卓] 日志写到 {}", p.display()),
                Err(e) => eprintln!("vv-android：{e}"),
            }
        }
        android::install_context(&mut env, &context);
    })
}

/// `static native long nativeStart(String configJson, VvBridge.Listener listener)`
///
/// 成功返回句柄（大于 0）。配置 JSON 格式不对、`listener` 为 `null` 等情况返回 0；
/// 有 `listener` 时，失败原因会在返回之前、在调用线程上以一个 `ended` 事件（代码 `invalid_config`）交给它。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_vvremote_android_link_VvBridge_nativeStart<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    config_json: JString<'l>,
    listener: JObject<'l>,
) -> jlong {
    guard("nativeStart", 0, || {
        if listener.is_null() {
            tracing::warn!("nativeStart：listener 为 null");
            return 0;
        }
        let vm = match env.get_java_vm() {
            Ok(vm) => vm,
            Err(e) => {
                tracing::error!("nativeStart：取不到 JavaVM：{e}");
                return 0;
            }
        };
        let gref = match env.new_global_ref(&listener) {
            Ok(g) => g,
            Err(e) => {
                clear_exception(&mut env, "nativeStart");
                tracing::error!("nativeStart：无法创建全局引用：{e}");
                return 0;
            }
        };
        let sink = Arc::new(JavaListener { vm, listener: gref });
        let fail = |message: String| {
            sink.deliver(&Event::Ended {
                ok: false,
                code: "invalid_config".into(),
                message,
                by_peer: false,
            });
            0
        };
        let Some(json) = read_string(&mut env, &config_json, "nativeStart") else {
            return fail("配置为空".into());
        };
        let s2 = sink.clone();
        match MobileSession::start_json(&json, move |ev| s2.deliver(&ev)) {
            Ok(s) => {
                let id = SESSIONS.insert(s);
                tracing::info!("[安卓] 会话 {id} 已创建");
                id
            }
            Err(e) => {
                tracing::warn!("nativeStart：{e}");
                fail(e)
            }
        }
    })
}

/// `static native boolean nativeCommand(long handle, String commandJson)`
///
/// 投递成功返回 `true`；句柄无效（含已关闭）或命令 JSON 格式不对时返回 `false`，什么也不做。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_vvremote_android_link_VvBridge_nativeCommand<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    handle: jlong,
    command_json: JString<'l>,
) -> jboolean {
    guard("nativeCommand", JNI_FALSE, || {
        // 先查句柄（取出后不持有表的锁），再读字符串。
        let Some(s) = SESSIONS.get(handle) else {
            return JNI_FALSE;
        };
        let Some(json) = read_string(&mut env, &command_json, "nativeCommand") else {
            return JNI_FALSE;
        };
        match s.command_json(&json) {
            Ok(()) => JNI_TRUE,
            Err(e) => {
                tracing::warn!("nativeCommand：{e}");
                JNI_FALSE
            }
        }
    })
}

/// `static native void nativeMicPcm(long handle, short[] pcm, int len)`
///
/// 交进来一段麦克风声音：`pcm` 的前 `len` 个采样（48 kHz 单声道 16 位，`AudioRecord` 读出来的原样）。
/// 在调用线程上编码并发出（每 20 毫秒的声音约几十微秒），不阻塞。句柄无效、没连上、麦克风关着、对方不能用时
/// 直接丢掉。`len` 超出数组长度时按数组长度；一次最多 48000 个采样（1 秒），多出的丢掉。不写日志（声音内容不进日志）。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_vvremote_android_link_VvBridge_nativeMicPcm<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    handle: jlong,
    pcm: JShortArray<'l>,
    len: jint,
) {
    guard("nativeMicPcm", (), || {
        let Some(s) = SESSIONS.get(handle) else {
            return;
        };
        if pcm.is_null() || len <= 0 {
            return;
        }
        let total = match env.get_array_length(&pcm) {
            Ok(n) => n.max(0) as usize,
            Err(_) => {
                clear_exception(&mut env, "nativeMicPcm");
                return;
            }
        };
        let n = (len as usize).min(total).min(MIC_MAX_SAMPLES);
        let mut buf = vec![0i16; n];
        if env.get_short_array_region(&pcm, 0, &mut buf).is_err() {
            clear_exception(&mut env, "nativeMicPcm");
            return;
        }
        s.push_mic_pcm(&buf);
    })
}

/// `nativeMicPcm` 一次最多收多少个采样（1 秒）。
const MIC_MAX_SAMPLES: usize = 48_000;

/// `static native void nativeClose(long handle)`
///
/// 不阻塞：会话在后台告别、收尾，最后发出 `ended`（代码 `closed`）。句柄无效或重复关闭时什么也不做。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_vvremote_android_link_VvBridge_nativeClose<'l>(
    _env: JNIEnv<'l>,
    _class: JClass<'l>,
    handle: jlong,
) {
    guard("nativeClose", (), || {
        if let Some(s) = SESSIONS.remove(handle) {
            tracing::info!("[安卓] 关闭会话 {handle}");
            s.close();
        }
    })
}

/// `static native String nativeParseJoinCode(String text)`
///
/// 解析用户粘贴的（或扫二维码得到的）连接码，返回 JSON（见 `vv_client::servers::parse_join_code_json`）：
/// 成功 `{"ok":true,"servers":[…],"access_key":"…"或null,"name":"…"或null}`，
/// 失败 `{"ok":false,"code":"damaged",…,"message":"给用户看的中文原因"}`。
/// `text` 为 `null` 时当作空字符串。不阻塞、不需要先 `nativeInit`、不写日志（连接码里有访问密钥）。
/// 只有内部出了意外（创建 Java 字符串失败、panic）时返回 `null`。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_vvremote_android_link_VvBridge_nativeParseJoinCode<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    text: JString<'l>,
) -> jstring {
    guard("nativeParseJoinCode", std::ptr::null_mut(), || {
        let input = read_string(&mut env, &text, "nativeParseJoinCode").unwrap_or_default();
        let json = vv_client::servers::parse_join_code_json(&input);
        match env.new_string(json) {
            Ok(s) => s.into_raw(),
            Err(e) => {
                clear_exception(&mut env, "nativeParseJoinCode");
                tracing::warn!("nativeParseJoinCode：无法创建 Java 字符串：{e}");
                std::ptr::null_mut()
            }
        }
    })
}

/// `static native String nativeMakeJoinCode(String requestJson)`
///
/// 用平板上保存的服务器设置生成连接码（“添加设备”用），返回 JSON（见 `vv_client::servers::make_join_code_json`）：
/// 输入 `{"servers":[…],"access_key":"…"或null,"name":"…"或null}`；
/// 成功 `{"ok":true,"join_code":"VV1…"}`，失败 `{"ok":false,"code":"no_server",…,"message":"给用户看的中文原因"}`。
/// `requestJson` 为 `null` 时当作空字符串（返回 `invalid`）。不阻塞、不需要先 `nativeInit`、不写日志（连接码里有访问密钥）。
/// 只有内部出了意外（创建 Java 字符串失败、panic）时返回 `null`。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_vvremote_android_link_VvBridge_nativeMakeJoinCode<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    request: JString<'l>,
) -> jstring {
    guard("nativeMakeJoinCode", std::ptr::null_mut(), || {
        let input = read_string(&mut env, &request, "nativeMakeJoinCode").unwrap_or_default();
        let json = vv_client::servers::make_join_code_json(&input);
        match env.new_string(json) {
            Ok(s) => s.into_raw(),
            Err(e) => {
                clear_exception(&mut env, "nativeMakeJoinCode");
                tracing::warn!("nativeMakeJoinCode：无法创建 Java 字符串：{e}");
                std::ptr::null_mut()
            }
        }
    })
}

/// `static native String nativeUpdateSources()`
///
/// 新版本提醒：清单地址（按顺序试）、固定的下载页和取清单时的限制，返回 JSON
/// （见 `vv_client::update::sources_json`）：
/// `{"sources":["https://…",…],"download_page":"https://…","check_interval_secs":86400,"timeout_secs":8,"max_bytes":65536}`。
/// 不阻塞、不需要先 `nativeInit`。只有内部出了意外时返回 `null`。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_vvremote_android_link_VvBridge_nativeUpdateSources<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
) -> jstring {
    guard("nativeUpdateSources", std::ptr::null_mut(), || {
        let json = vv_client::update::sources_json();
        match env.new_string(json) {
            Ok(s) => s.into_raw(),
            Err(e) => {
                clear_exception(&mut env, "nativeUpdateSources");
                tracing::warn!("nativeUpdateSources：无法创建 Java 字符串：{e}");
                std::ptr::null_mut()
            }
        }
    })
}

/// `static native String nativeCheckUpdate(String requestJson)`
///
/// 新版本提醒：把取到的清单文字、当前版本、用户忽略的版本交给 Rust 判断要不要提醒，返回 JSON
/// （见 `vv_client::update::decide_json`）。输入 `{"manifest":"…","current":"0.3.2","ignored":"0.4.0"或null}`；
/// 输出的 `result` 是 `available`、`up_to_date`、`ignored` 或 `no_info`。`requestJson` 为 `null` 时当作空字符串
/// （返回 `no_info`）。不阻塞、不联网、不需要先 `nativeInit`。只有内部出了意外时返回 `null`。
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_vvremote_android_link_VvBridge_nativeCheckUpdate<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    request: JString<'l>,
) -> jstring {
    guard("nativeCheckUpdate", std::ptr::null_mut(), || {
        let input = read_string(&mut env, &request, "nativeCheckUpdate").unwrap_or_default();
        let json = vv_client::update::decide_json(&input);
        match env.new_string(json) {
            Ok(s) => s.into_raw(),
            Err(e) => {
                clear_exception(&mut env, "nativeCheckUpdate");
                tracing::warn!("nativeCheckUpdate：无法创建 Java 字符串：{e}");
                std::ptr::null_mut()
            }
        }
    })
}

/// 只在安卓上才有意义的部分。**这一轮没法编译验证**（没有安卓工具链），改动时要格外小心。
#[cfg(target_os = "android")]
mod android {
    use std::sync::OnceLock;

    use jni::JNIEnv;
    use jni::objects::JObject;

    /// 为 iroh 安装 JNI 上下文（它读系统 DNS 设置时要用）。只做一次；应用上下文的全局引用故意不释放
    /// （iroh 要求它在进程退出前一直有效）。
    pub fn install_context(env: &mut JNIEnv, context: &JObject) {
        static DONE: OnceLock<()> = OnceLock::new();
        if DONE.get().is_some() || context.is_null() {
            return;
        }
        // 用应用上下文（Application），不用 Activity：Activity 会被销毁。
        let app = match env
            .call_method(
                context,
                "getApplicationContext",
                "()Landroid/content/Context;",
                &[],
            )
            .and_then(|v| v.l())
        {
            Ok(a) if !a.is_null() => a,
            _ => {
                super::clear_exception(env, "getApplicationContext");
                match env.new_local_ref(context) {
                    Ok(c) => c,
                    Err(_) => return,
                }
            }
        };
        let (Ok(vm), Ok(global)) = (env.get_java_vm(), env.new_global_ref(&app)) else {
            super::clear_exception(env, "install_context");
            tracing::warn!("[安卓] 没能为 iroh 安装 JNI 上下文，DNS 将用备用服务器");
            return;
        };
        if DONE.set(()).is_err() {
            return;
        }
        // SAFETY：JavaVM 指针在进程内一直有效；`global` 是全局引用，下面故意泄漏，进程退出前一直有效。
        unsafe {
            iroh::dns::install_android_jni_context(
                vm.get_java_vm_pointer().cast(),
                global.as_obj().as_raw().cast(),
            );
        }
        std::mem::forget(global);
        tracing::info!("[安卓] 已为 iroh 安装 JNI 上下文");
    }
}

/// 非安卓平台上（本机编译、测试）什么也不做。
#[cfg(not(target_os = "android"))]
mod android {
    use jni::JNIEnv;
    use jni::objects::JObject;

    pub fn install_context(_env: &mut JNIEnv, _context: &JObject) {}
}
