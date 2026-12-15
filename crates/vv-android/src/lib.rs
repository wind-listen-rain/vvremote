//! vv远程 安卓主控端的 JNI 薄层。
//!
//! Java 侧的类是 `com.vvremote.android.link.VvBridge`（声明和用法见本 crate 目录下的 `JAVA接口说明.md`）。
//! 接口面很小，配置、命令、事件都用 JSON 字符串传：
//!
//! - `nativeInit(Context, String dataDir)`：初始化日志；安卓上还为 iroh 安装 JNI 上下文；
//! - `nativeStart(String configJson, VvBridge.Listener listener) -> long`：创建会话，返回句柄；
//! - `nativeCommand(long handle, String commandJson) -> boolean`：发命令；
//! - `nativeClose(long handle)`：关闭会话；
//! - `nativeMicPcm(long handle, short[] pcm, int len)`：交进来一段麦克风声音（不走 JSON）；
//! - `nativeParseJoinCode(String text) -> String`：解析连接码；
//! - `nativeMakeJoinCode(String requestJson) -> String`：用服务器设置生成连接码（“添加设备”）；
//! - `nativeUpdateSources() -> String`、`nativeCheckUpdate(String requestJson) -> String`：新版本提醒
//!   （清单由 Java 去取，判断交给 Rust）。
//!
//! 会话逻辑全在 [`vv_client::MobileSession`] 里，这里只做 Java 与 Rust 之间的搬运。
//! 交给 Java 的句柄只是 [`handles::HandleTable`] 里的编号，不是指针。
//!
//! JNI 部分（`bridge` 模块）不在 Windows 上编译（Windows 版不需要它，工作区整体编译时这里只是空壳）；
//! 只有安卓才编译的代码集中在 `bridge::android` 里。

pub mod handles;

#[cfg(not(windows))]
mod bridge;
