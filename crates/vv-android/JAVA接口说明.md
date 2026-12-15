# vv-android：Java 接口说明

这份说明是写安卓 Java 代码（在 moonlight-android 的基础上）的唯一依据。Rust 一侧的实现在
`crates/vv-client/src/mobile/`（会话逻辑）和 `crates/vv-android/src/bridge.rs`（JNI 导出函数）。
JSON 的字段名和取值由 `crates/vv-client/tests/json_contract.rs` 固定，改动必须两边一起改。

## 1. 分工

| Java（moonlight-android） | Rust（libvv_android.so） |
|---|---|
| 界面：输入服务器地址、设备码、配对码；显示进度和提示 | 按设备码找到对方、设备配对（6 位配对码）、打洞 / 中转 |
| 画面配对：`PairingManager.pair(serverInfo, pin)`，PIN 由 Java 自己生成 | 在本机 127.0.0.1 上开与对方 Sunshine 相同的端口，把流量经隧道转过去 |
| 串流：`Game` Activity | 测速并选画质、请对方平滑发送、把 PIN 经控制通道交给对方 |
| 监听系统网络变化，通知 Rust | 对方退出 / 断线 / 重连的事件、线路统计 |

第一版不做：剪贴板同步、文件互传、Mac 键位方案、串流中自动降画质并重开。

## 2. Java 声明

```java
package com.vvremote.android.link;

import android.content.Context;

public final class VvBridge {
    static {
        System.loadLibrary("vv_android"); // libvv_android.so
    }

    /** 事件回调。在 Rust 的后台线程（每个会话一个，名为 vv-events）上调用，不是界面线程。 */
    public interface Listener {
        void onEvent(String json);
    }

    /** 进程启动后调用一次（在任何 nativeStart 之前）：初始化日志，并为网络库安装 JNI 上下文。 */
    public static native void nativeInit(Context context, String dataDir);

    /** 创建会话，返回句柄（> 0）；失败返回 0（原因已作为 ended 事件交给 listener）。 */
    public static native long nativeStart(String configJson, Listener listener);

    /** 发命令。投递成功返回 true；句柄无效 / 已关闭、或命令 JSON 格式不对时返回 false。不阻塞。 */
    public static native boolean nativeCommand(long handle, String commandJson);

    /** 关闭会话并释放句柄。不阻塞；无效或重复的句柄什么也不做。 */
    public static native void nativeClose(long handle);

    /** 交进来一段麦克风声音：pcm 的前 len 个采样（48 kHz 单声道 16 位）。不阻塞（见第 12 节）。 */
    public static native void nativeMicPcm(long handle, short[] pcm, int len);

    /** 解析连接码（粘贴的文字或扫二维码得到的文字），返回 JSON（见第 10 节）。不阻塞，不需要先 nativeInit。 */
    public static native String nativeParseJoinCode(String text);

    /** 用服务器设置生成连接码（“添加设备”），返回 JSON（见第 10 节）。不阻塞，不需要先 nativeInit。 */
    public static native String nativeMakeJoinCode(String requestJson);

    /** 新版本提醒：清单地址、固定下载页和取清单时的限制，返回 JSON（见第 11 节）。不阻塞，不需要先 nativeInit。 */
    public static native String nativeUpdateSources();

    /** 新版本提醒：判断要不要提醒（清单由 Java 去取），返回 JSON（见第 11 节）。不阻塞、不联网，不需要先 nativeInit。 */
    public static native String nativeCheckUpdate(String requestJson);

    private VvBridge() {}
}
```

九个方法都是 `static native`（JNI 函数名是 `Java_com_vvremote_android_link_VvBridge_nativeXxx`，第二个参数是 `jclass`）。
`nativeParseJoinCode`、`nativeMakeJoinCode` 是 2026-12-07 加的（连接码），Java 一侧已声明并使用（`link/JoinCode.java`）。
`nativeUpdateSources`、`nativeCheckUpdate` 是 2026-12-15 加的（新版本提醒），Java 一侧在 `link/UpdateCheck.java`。
`nativeMicPcm` 是 2026-12-15 加的（麦克风，见第 12 节），Java 一侧在 `link/MicCapture.java`。
类名、包名、方法名、签名都不能改；`Listener` 必须是 `VvBridge` 的嵌套接口，方法名必须是 `onEvent(String)`
（Rust 按名字和签名 `(Ljava/lang/String;)V` 调用它）。

R8 / ProGuard 要保留（实际放在 `android/vvlink/consumer-rules.pro`，随 `:vvlink` 带给应用模块）：

```
-keep class com.vvremote.android.link.VvBridge { native <methods>; }
-keep interface com.vvremote.android.link.VvBridge$Listener { *; }
-keepclassmembers class * implements com.vvremote.android.link.VvBridge$Listener {
    public void onEvent(java.lang.String);
}
```

### 线程与生命周期

- `onEvent` 在 Rust 的后台线程上调用：更新界面要 `post` 到主线程。回调里不要做耗时的事（事件会排队，
  但不会卡住连接本身）。回调里可以直接调用 `nativeCommand` / `nativeClose`，不会死锁。
- `onEvent` 抛出的异常会被 Rust 清除并写日志，不会让应用崩溃；但也就丢了这个事件，所以回调里要自己 try/catch。
- 同一个会话的事件按顺序到达，最后一个一定是 `ended`，之后不会再有任何事件。
- 所有 native 方法都可以在任意线程调用，都不阻塞。
- `nativeClose`：会话在后台告诉对方“主控端已退出”、收尾，然后发出 `ended`（`code` 为 `closed`）——
  所以关闭之后 `onEvent` 还会被调用一次。**收到 `ended` 之后也要调用一次 `nativeClose(handle)`**，释放句柄表里的这一项（无害）。
- 句柄只是编号，不是指针。用已关闭的句柄调用 `nativeCommand` 返回 `false`，什么也不做。

## 3. 配置 JSON（`nativeStart` 的第一个参数）

```json
{
  "server": "1.2.3.4",
  "servers": ["http://192.168.1.23:7843", "http://[2001:db8::23]:7843"],
  "access_key": "服务器的访问密钥",
  "data_dir": "/data/user/0/com.vvremote.android/files/vv",
  "device_name": "我的平板",
  "device_code": "123 456 789",
  "pairing_code": "654321",
  "quality": {
    "bitrate": {"mode": "auto", "max_mbps": 20},
    "max_resolution": null,
    "max_fps": 60,
    "screen_width": 2560,
    "screen_height": 1600,
    "screen_refresh_hz": 120.0
  },
  "listen_ip": "127.0.0.1",
  "auto_probe": true
}
```

| 字段 | 必填 | 说明 |
|---|---|---|
| `server` | 是（有 `servers` 时可省略） | 会合服务器地址。`1.2.3.4`、`1.2.3.4:7843`、`http://1.2.3.4:7843` 都行（没写端口时补 7843）。 |
| `servers` | 否 | **2026-12-07 新增**。同一台服务器的一组候选地址（按优先顺序，例如家里 Wi-Fi 里的地址、外面能用的地址），一般来自连接码。非空时取代 `server`：连接时同时去试，排在前面的通了就用它（后面的先通时再等前面的约 0.3 秒），断线重连连不上服务器时自动重新选。省略或为空时只用 `server`（与旧版本一样）。建议同时把第一个填进 `server`。 |
| `access_key` | 否 | 访问密钥；服务器没设置时省略或 `null`。空字符串视为没有。 |
| `data_dir` | 是 | 数据目录的绝对路径。本机身份密钥、已配对的电脑、串流记录、日志都放这里。用 `new File(getFilesDir(), "vv").getAbsolutePath()`，**每次都用同一个**（换了目录就成了一台新设备，要重新配对）。 |
| `device_name` | 否 | 本机名称，对方“已信任设备”里显示它。省略时为“安卓设备”。建议用 `Settings.Global.DEVICE_NAME` 或 `Build.MODEL`。 |
| `device_code` | 是 | 对方的 9 位设备码，可以带空格或连字符。 |
| `pairing_code` | 否 | 对方屏幕上的 6 位配对码。只有第一次连接某台电脑时需要；不知道是不是第一次就省略，需要时会收到 `pairing_code_required`。 |
| `quality.bitrate` | 否 | `{"mode":"auto","max_mbps":20}`：按测速自动选，不超过 20 Mbps（默认）；`{"mode":"fixed","mbps":30}`：总用 30 Mbps（线路带不动时只提醒）。 |
| `quality.max_resolution` | 否 | 分辨率上限：`"720p"`、`"1080p"`、`"1440p"`、`"4k"`；`null` 或省略为自动（按屏幕）。 |
| `quality.max_fps` | 否 | 帧率上限（整数）；`null` 或省略为自动（按屏幕刷新率取 30/60/120 里不超过它的最高一档）。**安卓应用 0.3.1 起总是传 60（默认）或 120**（“服务器与本机设置”里的“最高帧率”，存在 `VvSettings`；120 只在屏幕刷新率够时可选）：144 Hz 的平板自动选了 120 帧，同样码率下画面更糊、也更费电。 |
| `quality.screen_width` / `screen_height` | 否 | 屏幕原生分辨率（像素，横竖不论），用 `WindowMetrics` / `Display.getRealSize`。不知道时 0（按 1080P）。 |
| `quality.screen_refresh_hz` | 否 | 屏幕刷新率（`Display.getRefreshRate()`）。不知道时 0（按 60 帧）。 |
| `listen_ip` | 否 | 本地监听地址，默认 `127.0.0.1`，一般不要改。 |
| `auto_probe` | 否 | 默认 `true`：连上后自动测速选画质。`false` 时用 `probe` 命令自己发起。 |
| `local_base_port` | 否 | **只给自动化测试用，正常必须省略**（本地端口必须与对方相同，Moonlight 才能用）。 |
| `extend_display` | 否 | 默认 `false`。为 `true` 时“当作对方的副屏”（2026-12-15 新增，见第 13 节）：连上后请对方建一块虚拟屏，画面显示那块屏。只影响这一次连接。 |

分辨率和帧率是上限：先取 min(上限, 屏幕)，再按测速结果往下降（码率撑不起时先降分辨率、最低 720P，再降帧率、最低 30 帧）。

配置有误（设备码不是 9 位、服务器地址为空等）不会让 `nativeStart` 返回 0，而是很快收到 `ended`。
只有 JSON 本身格式不对（或 `listener` 为 `null`、内部资源创建失败）时才返回 0。

## 4. 命令 JSON（`nativeCommand` 的第二个参数）

| 命令 | 什么时候发 |
|---|---|
| `{"cmd":"pairing_code","code":"123456"}` | 收到 `pairing_code_required` 后，用户输入了配对码。 |
| `{"cmd":"submit_pin","pin":"1234","client_name":"我的平板"}` | 画面配对时，把 Java 生成的 4 位 PIN 交给对方的 Sunshine。`client_name` 可省略（默认“vv远程”），是对方 Sunshine 里显示的客户端名称。结果见 `pin_result`。 |
| `{"cmd":"probe"}` | `auto_probe` 为 `false` 时，自己发起测速选画质；正在测时再发会被忽略。结果见 `quality_chosen`。 |
| `{"cmd":"set_pace","bitrate_kbps":8000}` | 自己改了画面码率时：按码率的 1.5 倍请对方平滑发送。 |
| `{"cmd":"set_pace","pace_kbps":12000}` | 直接给平滑速率（kbps）；`0` 关闭平滑发送。 |
| `{"cmd":"stream_started","bitrate_kbps":8000}` | `Game` 开始串流后。`bitrate_kbps` 是实际交给 Moonlight 的码率，可省略（按选定的画质）。 |
| `{"cmd":"stream_stopped"}` | `Game` 结束后。 |
| `{"cmd":"network_changed"}` | 系统报告网络变了（见第 7 节）。 |
| `{"cmd":"mic","on":true}` / `{"cmd":"mic","on":false}` | 打开 / 关闭麦克风（见第 12 节）。每次连接默认关着。结果见 `mic` 事件。 |
| `{"cmd":"close"}` | 与 `nativeClose` 的效果相同（但不释放句柄），一般直接用 `nativeClose`。 |

选定画质后，Rust 会自动按画面码率的 1.5 倍请对方平滑发送（结果见 `pace` 事件）；Java 发过 `set_pace` 之后就不再自动请求。
断线重连后，平滑速率会自动重新下发，不用再发。

## 5. 事件 JSON（`Listener.onEvent` 的参数）

每个事件是一个对象，`type` 说明是哪种。可选字段没有值时是 `null`（不会省略）。
**不认识的 `type` 要忽略，不认识的字段也要忽略**（以后的版本可能增加）。

### `stage`：进度

```json
{"type":"stage","stage":"connecting","text":"正在查找并连接对方电脑…"}
```

`stage` 的取值：

| 取值 | 含义 |
|---|---|
| `connecting` | 正在向服务器查找对方并建立连接（已配对过）。 |
| `pairing` | 正在用配对码配对并建立连接（第一次）。 |
| `preparing_remote` | 已连上；对方正在切换按键处理方式（或正在为副屏建虚拟屏）、要重启它的画面服务（几秒到半分钟）。等 `tunnel_ready`，这期间**不要**开始画面配对。 |
| `probing` | 正在测网速（约 1～3 秒；双方网络容易直连时可能先多等几秒让直连打通）。 |

`text` 可以直接显示给用户。

### `pairing_code_required`：需要配对码

```json
{"type":"pairing_code_required","wrong_code":false,"attempts_left":null,"message":"第一次连接这台电脑，需要输入对方屏幕上显示的 6 位配对码。"}
{"type":"pairing_code_required","wrong_code":true,"attempts_left":2,"message":"配对码不对，请核对对方屏幕上的 6 位配对码。再错 2 次，对方的配对码会自动更换。"}
```

- `wrong_code`：`false` 为第一次连接；`true` 为刚才的配对码不对（或格式不对，此时 `attempts_left` 为 `null`）。
- `attempts_left`：还能错几次；`0` 表示对方已经换了新的配对码，要向对方要新的。
- 会话不会因此结束，等着 `pairing_code` 命令（或关闭）。

### `paired`：配对成功

```json
{"type":"paired","host_name":"书房电脑"}
```

以后连接这台电脑不再需要配对码（记在 `data_dir` 里）。

### `tunnel_ready`：隧道已就绪，可以开始画面配对

```json
{
  "type":"tunnel_ready",
  "host_name":"书房电脑",
  "host_id":"对方身份（不透明字符串）",
  "listen_ip":"127.0.0.1",
  "http_port":47989,
  "https_port":47984,
  "tcp_ports":[47984,47989,48010],
  "udp_ports":[47998,47999,48000,48001],
  "moonlight_address":"127.0.0.1:47989",
  "path":"direct",
  "rtt_ms":12.5,
  "probe_supported":true,
  "pace_supported":true
}
```

- Moonlight 连 `listen_ip` 的 `http_port`（HTTP 基准端口）。端口与对方 Sunshine 的相同，一般是 47989；
  对方的端口被占用时会换成别的（例如 48089），所以**一定要用这里给的端口**，不要写死 47989。
- `path`：`"direct"`（直连）、`"relay"`（经服务器中转）、`"iroh_relay"`（不会出现）或 `null`（还不知道）。
- `host_id`：可以用来区分“同一个设备码背后换了电脑”。
- 每个会话只发一次；断线重连后发的是 `reconnected`，本地端口不变。

### `quality_chosen`：已选定画质

```json
{
  "type":"quality_chosen",
  "width":1280,"height":720,"fps":60,"bitrate_kbps":2600,
  "summary":"720P · 60 帧 · 2.6 Mbps",
  "reason":"测得网速约 3.9 Mbps，已自动改用 720P · 60 帧 · 2.6 Mbps",
  "notice":"测得网速约 3.9 Mbps，已自动改用 720P · 60 帧 · 2.6 Mbps",
  "detail":"（写进日志的详细理由）",
  "probe":{"outcome":"measured","estimate_kbps":3900,"at_least":false,"clean_kbps":3900,"rtt_ms":250.0,"text":"（测速摘要）"}
}
```

- 用 `width`、`height`、`fps`、`bitrate_kbps` 设置 Moonlight 的 `StreamConfiguration`。分辨率是 16:9 的标准档
  （1280×720、1920×1080、2560×1440、3840×2160）。
- `reason`：给用户看的一句话；`notice`：需要特别提醒时才有（例如固定码率可能带不动），否则 `null`。
- `probe.outcome`：`"measured"`（测成了）、`"unsupported"`（对方版本较旧，按设定的画质）、`"failed"`（没测成，按设定的画质）。
- 一定在 `tunnel_ready` 之后到达（测得早的会等 `tunnel_ready` 发出后再发）。每发一次 `probe` 命令就再来一次。

### `pace`：平滑发送的结果

```json
{"type":"pace","status":"applied","pace_kbps":3900,"message":null}
```

`status`：`applied`（已生效；`pace_kbps` 为 0 时表示已关闭）、`unsupported`（对方版本较旧，画面照常只是不平滑，`message` 里有说明）、
`pending`（正在重连，连上后自动下发）、`failed`（`message` 里有原因）。只需要在 `unsupported` 时轻提示一次。

### `pin_result`：画面配对 PIN 的结果

```json
{"type":"pin_result","ok":true,"message":null}
{"type":"pin_result","ok":false,"message":"对方电脑没能完成画面配对：……"}
```

不含 PIN 本身。`ok` 为 `false` 时 Moonlight 那边的 `pair` 不会成功，应取消它并显示 `message`。

### `link_stats`：线路统计（两次之间至少隔 0.95 秒，约每秒一次）

```json
{"type":"link_stats","path":"relay","rtt_ms":80.0,"down_mbps":7.5,"up_mbps":0.25,
 "loss_pct":3.0,"level":"unstable","level_text":"线路不稳","streaming":true,"advice":null}
```

- `down_mbps`：画面方向（对方 → 本机）的速率；`loss_pct`：画面方向近几秒的丢失比例（%），对方版本较旧或没有流量时为 `null`。
- `level`：`"good"`（<2%）、`"unstable"`（2%～8%）、`"congested"`（≥8%）或 `null`；`level_text` 是对应的中文。
- `streaming`：Java 是否报告了 `stream_started`。
- `advice`：串流期间线路持续变差时的建议（拥堵 6 秒，或不稳 15 秒；开始串流后 5 秒内不判断），否则 `null`。
  第一版不会自动降画质，可以提示用户“降低画质后重新连接”。

### `path_changed`：路径变了

```json
{"type":"path_changed","path":"direct","rtt_ms":10.0}
```

### `host_input`：对方电脑的键盘鼠标被系统拦住 / 恢复

```json
{"type":"host_input","blocked":true,"reason":"secure_desktop","message":"对方电脑上正在显示权限确认框或锁屏，暂时控制不了，需要对方电脑前的人处理。"}
{"type":"host_input","blocked":false,"reason":null,"message":null}
```

`reason`：`"elevated"`（最前面的窗口需要管理员权限）、`"secure_desktop"`（权限确认框、锁屏、登录界面）、`"unknown"`。
状态变了才发；连上之前就受阻的，连上后会补发一次。

### `mic`：麦克风的情况（2026-12-15 新增，见第 12 节）

```json
{"type":"mic","supported":true,"on":true,"sending":true,"state":"ready","device":"CABLE Input (VB-Audio Virtual Cable)","message":null}
{"type":"mic","supported":true,"on":false,"sending":false,"state":"no_device","device":null,"message":"对方电脑还没有虚拟麦克风设备，用不了麦克风。……"}
```

隧道就绪时（紧跟在 `tunnel_ready` 之后）发一次，之后情况变了、或收到 `mic` 命令时再发。`supported`：对方支持麦克风
（对方版本较旧时为 `false`，界面上不该让用户打开）；`on`：本机的麦克风开关；`sending`：声音正在发过去（开着、连着、
对方说可以用）；`state`：对方说的状态，`"ready"`（可以用）、`"no_device"`（对方电脑没有虚拟麦克风设备）、`"busy"`
（另一台设备正在用）、`"off"`（对方在设置里关掉了“允许对方使用麦克风”）、`"unknown"`，对方还没说时为 `null`；
`device`：对方用的设备名（`ready` 时才有）；`message`：不能用时给用户看的原因（`mic` 命令没成功时是失败的原因，
例如对方版本较旧）。**本机开着、对方说不能用时 Rust 会自动关掉（`on` 变成 `false`），这时应停止录音并把 `message` 告诉用户。**

### `extend`：副屏的结果（2026-12-15 新增，见第 13 节）

```json
{"type":"extend","state":"ready","width":1920,"height":1080,"fps":60,"message":null}
{"type":"extend","state":"driver_missing","width":2560,"height":1440,"fps":60,"message":"对方电脑还没有装虚拟显示器驱动，不能当它的副屏。（对方说：……）"}
{"type":"extend","state":"ended","width":1920,"height":1080,"fps":60,"message":"网络中断过，对方已经结束了副屏。请重新连接。"}
```

只在配置的 `extend_display` 为 `true` 时出现：**在 `tunnel_ready` 之前**发一次。`state`：`"ready"`（对方的虚拟屏准备好了，
`width`/`height`/`fps` 是它的模式，之后的 `quality_chosen` 就按这个模式给，`summary` 以“副屏”开头）；`"driver_missing"`
（对方电脑没装虚拟显示器驱动）；`"busy"`（对方正被别的设备使用）；`"unsupported"`（对方版本较旧或系统不支持）；
`"failed"`（其它原因，对方已恢复原样）。不是 `ready` 时 `message` 是给用户看的原因，`width`/`height`/`fps` 是请求的模式。
串流中隧道断过又重连时再发一次，`state` 为 `"ended"`：对方在连接断开时已经结束了副屏。

### `reconnecting` / `reconnected`：网络中断与恢复

```json
{"type":"reconnecting","reason":"连接断开：……","message":"网络不稳定，正在重新连接…"}
{"type":"reconnected","path":"direct","rtt_ms":15.0}
```

重连期间可能收到多次 `reconnecting`。本地端口一直开着，`Game` 不用主动关闭；Moonlight 若因长时间没有画面而自己结束了，
收到 `reconnected` 后可以重新打开 `Game`（画面配对不用重做）。

### `host_quit`：对方主动停止了被控

```json
{"type":"host_quit","message":"对方退出了 vv远程，或关闭了“允许控制本机”，连接已结束。"}
```

对方退出程序、关闭“允许控制本机”时发出。**应立即结束 `Game`** 并显示 `message`。随后一定会收到 `ended`（`by_peer` 为 `true`）。

### `server`：选定了（或换了）服务器地址（2026-12-07 新增）

```json
{"type":"server","url":"http://192.168.1.23:7843","servers":["http://192.168.1.23:7843","http://[2001:db8::23]:7843"],"changed":true}
```

- `url`：这次用的地址。
- `servers`：**应当保存下来的候选地址列表**。服务器是电脑版的“内置服务器”时，会告诉客户端它自己最新的地址
  （家里宽带的地址过几天会变），Rust 已经按规则把它和配置里的列表合并好了。
- `changed` 为 `true` 时，把 `servers` 存起来，下次连接作为配置的 `servers`（`server` 填它的第一个）。为 `false` 时不用管。
- 连上之前发一次；断线重连时换了地址会再发。旧版服务器不告诉地址，这时 `servers` 就是配置里的、`changed` 为 `false`。

### `warning`：不影响运行的问题

```json
{"type":"warning","message":"……"}
```

写日志或轻提示即可。

### `ended`：会话已结束（最后一个事件）

```json
{"type":"ended","ok":true,"code":"closed","message":"已断开。","by_peer":false}
{"type":"ended","ok":false,"code":"device_not_found","message":"找不到这台电脑。可能是设备码不对，或者对方没有打开“允许控制本机”；也可能是对方换了服务器——请在对方电脑上点“添加设备”，在这台设备上重新扫码或粘贴连接码。","by_peer":false}
```

- `ok`：只有调用方主动关闭时为 `true`。
- `code`：稳定的错误代码，可以按它分支：

| `code` | 含义 | 建议 |
|---|---|---|
| `closed` | 调用方主动关闭 | — |
| `host_quit` | 对方主动停止了被控（`by_peer` 为 `true`） | 结束 `Game` |
| `invalid_config` | 配置有误（服务器地址为空、数据目录不可用、JSON 格式不对等） | 回到设置 |
| `invalid_device_code` | 设备码不是 9 位数字 | 让用户重输 |
| `server_unreachable` | 连不上服务器。0.3.1 起：保存的地址全是局域网地址或连接码给的（没有公网 IPv4 和域名）时，`message` 换成“连不上当服务器的那台电脑……”那一段（代码不变） | 检查服务器地址和网络；显示 `message` |
| `captive_portal` | **0.3.1 新增**。这个网络要先在浏览器里登录才能上网（学校、酒店的 Wi-Fi）：访问服务器时被重定向到别的主机，或回来的是网页而不是服务器的回答 | 显示 `message`，可以提供“打开浏览器”的按钮 |
| `access_denied` | 访问密钥不对（或本机时间不准） | 回到设置 |
| `device_not_found` | 设备码不对、对方没开“允许控制本机”，或对方换了服务器 | 显示 `message`（0.3.1 起多了“对方换了服务器”那一句） |
| `rate_limited` | 查询太频繁，被服务器限流 | 过几分钟再试 |
| `server_error` | 服务器出错 | — |
| `relay_unavailable` | 服务器没开中转 | — |
| `local_port_in_use` | 本机端口被占用（另一个连接或应用在用） | 先断开别的连接 |
| `connect_failed` | 直连和中转都没连通 | — |
| `pairing_paused` | 对方暂停接受新设备配对（输错太多次） | 稍后再试 |
| `identity_changed` | 安全警告：设备码对应的电脑身份变了 | 醒目提示；对方重装过才可以“忘记”后重配 |
| `not_trusted` | 对方不再信任本机 | 要新的配对码重新配对 |
| `revoked` | 对方移除了对本机的信任 | 同上 |
| `host_busy` | 对方正忙 | 稍后再试 |
| `host_starting` | 对方正在启动 | 稍后再试 |
| `timeout` | 等待对方回复超时 | — |
| `protocol` | 双方版本不兼容 | 都更新 |
| `storage` | 读写数据目录失败 | — |
| `network` | 其它网络错误 | — |
| `internal` | 内部错误（程序缺陷） | 请用户导出日志 |
| `other` | 其它 | 显示 `message` |

- `message`：给用户看的说明，直接显示。
- 收到 `ended` 时如果 `Game` 还开着，要关闭它；然后调用 `nativeClose(handle)` 释放句柄。

## 6. 调用顺序

### 应用启动

```java
File dataDir = new File(context.getFilesDir(), "vv");
VvBridge.nativeInit(context.getApplicationContext(), dataDir.getAbsolutePath());
```

只需一次（重复调用无害）。日志写到 `dataDir/logs/vvremote.log`（超过 5 MB 轮转为 `vvremote.log.old`），
“导出日志”时把这两个文件带上。日志里不会出现配对码和 PIN。

### 一次连接

1. `handle = VvBridge.nativeStart(configJson, listener)`；为 0 时看 listener 收到的 `ended`。
2. `stage` → 显示进度。
3. `pairing_code_required` → 弹出配对码输入框（`message` 显示在框里）→ `pairing_code` 命令；用户取消则 `nativeClose`。
4. `tunnel_ready` → 开始**画面配对**（这时 Rust 已在自动测速，两件事并行，和电脑版一样）：
   1. 用 `listen_ip` + `http_port`（和 `https_port`）直接构造上游的 `NvHTTP`，查询它的 `serverinfo`（见第 8 节的注意事项）。
      实际做法（`android/app/.../glue/PicturePairing.java`）不经过上游的电脑列表，Sunshine 的证书按 `host_id` 自己存
      （`glue/CertStore.java`），有证书时用 HTTPS 查配对状态；
   2. 已配对（`PairState.PAIRED`）就跳过；否则：
      - `String pin = PairingManager.generatePinString();`
      - 在工作线程里调用 `pairingManager.pair(serverInfo, pin)`（它会阻塞，等对方 Sunshine 收到 PIN）；
      - **大约 1 秒后**（让 `pair` 先把请求发到对方；电脑版等 0.5 秒）发 `{"cmd":"submit_pin","pin":pin}`。**每次 `pair` 只发一次** PIN；
      - `pin_result` 的 `ok` 为 `false` 时取消 `pair`，显示 `message`；
      - `pair` 返回 `PAIRED` 即成功。超时（电脑版给 45 秒）就提示“对方的画面服务没有回应”，可以重试。
5. `quality_chosen` → 记下 `width`/`height`/`fps`/`bitrate_kbps`（`reason` 显示给用户）。Rust 会自动请对方平滑发送（`pace` 事件）。
6. 画面配对完成**并且**收到 `quality_chosen` 之后，用这个画质打开 `Game`；开始串流后发 `stream_started`
   （若用户在界面上改了码率，带上实际码率，并发 `set_pace` 的 `bitrate_kbps`）。
7. 串流中：`link_stats` 显示线路；`host_input`、`path_changed`、`reconnecting`/`reconnected` 显示提示。
8. `Game` 结束（用户退出）→ 发 `stream_stopped` → 用户不再继续时 `nativeClose(handle)`。
9. 收到 `ended` → 关闭 `Game`（如果还开着）→ `nativeClose(handle)`。

### 对方退出时

收到 `host_quit` 就立即结束 `Game`（Moonlight 自己要等超时才会发现），显示 `message`；之后的 `ended` 只需 `nativeClose(handle)`。

## 7. 网络变化

安卓上 Rust 的网络库听不到系统的网络变化，要由 Java 告诉它：

```java
ConnectivityManager cm = context.getSystemService(ConnectivityManager.class);
cm.registerDefaultNetworkCallback(new ConnectivityManager.NetworkCallback() {
    @Override public void onAvailable(Network n) { notifyChanged(); }
    @Override public void onLost(Network n) { notifyChanged(); }
    @Override public void onLinkPropertiesChanged(Network n, LinkProperties lp) { notifyChanged(); }
});

void notifyChanged() {
    long h = currentHandle;
    if (h != 0) VvBridge.nativeCommand(h, "{\"cmd\":\"network_changed\"}");
}
```

多发、在网络其实没变时发都无害（可以简单去抖，例如 500 毫秒内只发一次）。会话结束后记得 `unregisterNetworkCallback`。

实际实现（`android/vvlink/.../VvSession.java`）：500 毫秒内只发一次；注册后 1 秒内的回调忽略（注册时系统会立刻报一次当前网络，
那不是变化）。2026-12-07 在模拟器上开关飞行模式验证过：Rust 日志里出现“应用通知本机网络可能变了”，连接没断，路径恢复为直连。

## 8. 权限与注意事项

`AndroidManifest.xml` 需要：

```xml
<uses-permission android:name="android.permission.INTERNET" />
<uses-permission android:name="android.permission.ACCESS_NETWORK_STATE" />
```

（`ACCESS_NETWORK_STATE` 用于第 7 节的网络回调。moonlight-android 原有的权限照旧保留。）

注意事项：

- **本地端口**：Rust 在 127.0.0.1 上监听与对方 Sunshine 相同的端口（默认 47984、47989、48010 的 TCP，47998～48001 的 UDP）。
  同一时间只能有一个会话；有别的应用占用这些端口时会收到 `ended`（`local_port_in_use`）。
- **Moonlight 只能经 127.0.0.1 找对方**：moonlight-android 会记住 Sunshine 在 serverinfo 里自报的局域网地址、外网地址，
  并在后台轮询这些地址。对 vv 管理的电脑要只用 `127.0.0.1:http_port` 这一个地址（电脑版也专门清掉了 Moonlight 记住的“直接地址”），
  否则可能连到不相干的地址，或者在对方不在同一局域网时一直显示离线。
- **端口不一定是 47989**：一定用 `tunnel_ready` 里的 `http_port`；moonlight-android 添加电脑时要支持“地址:端口”的写法。
- **会合服务器用 http://**：这是 Rust 直接发的请求，不受安卓“明文流量”策略限制，不用为它改 `usesCleartextTraffic`。
- **后台**：应用退到后台时系统可能限制网络。第一版在整个会话期间开着前台服务（`LinkService`，类型 `specialUse`，
  需要 `FOREGROUND_SERVICE`、`FOREGROUND_SERVICE_SPECIAL_USE`，Android 13 起还要 `POST_NOTIFICATIONS` 才显示通知），
  通知栏可以“断开”；用户从最近任务里划掉应用时，服务的 `onTaskRemoved` 调 `nativeClose` 并最多等 1.5 秒让 Rust 告诉对方（实测约 0.13 秒）。
- **画质**：`quality_chosen` 的宽、高、帧率、码率经 `Game` 启动意图里的 `vv.width`、`vv.height`、`vv.fps`、`vv.bitrate_kbps`
  覆盖上游串流设置（上游 `Game.java` 的一处小改，见 `android/UPSTREAM.md`）。`stream_started` 在上游 `Game.connectionStarted`
  里经 `VvGameHooks` 发出，`stream_stopped` 在 `Game` 销毁时发出。

## 9. Java 一侧的实现在哪里（2026-12-07）

| 文件 | 作用 |
|---|---|
| `android/vvlink/.../link/VvBridge.java` | 本文第 2 节的声明，原样 |
| `android/vvlink/.../link/VvSession.java` | 一次会话的包装：事件转到界面线程、网络回调、前台服务、`ended` 后释放句柄 |
| `android/vvlink/.../link/LinkService.java` | 前台服务和通知 |
| `android/app/.../session/ConnectionController.java` | 事件到界面状态的编排、自动打开 `Game` |
| `android/app/.../glue/PicturePairing.java` | 画面配对（`PairingManager.pair` 在单独线程上，约 1 秒后发一次 `submit_pin`，最多等 45 秒） |
| `android/app/.../glue/GameLauncher.java` | `Game` 的启动意图 |
| `android/vvlink/.../link/LogExporter.java` | “导出日志”：`vvremote.log`、`app.log`、本进程 logcat、说明，打成 zip 走系统分享 |
| `android/vvlink/.../link/JoinCode.java` | 连接码：`nativeParseJoinCode`、`nativeMakeJoinCode` 的 JSON 包装（Java 不自己解析格式） |
| `android/vvlink/.../link/VvSettings.java` | 候选地址列表（`servers`，`server` 总等于第一个，旧版本只存了 `server` 时照常能用）、服务器名称 |
| `android/app/.../ui/ServerActivity.java` | 服务器设置三选一（扫二维码 / 粘贴连接码 / 手动填写） |
| `android/app/.../ui/ScanActivity.java`、`scan/QrDecoder.java` | 扫二维码（系统相机接口 + ZXing core，不依赖谷歌服务） |
| `android/app/.../ui/AddDeviceActivity.java`、`scan/QrImage.java` | “添加设备”：连接码文字和二维码、复制、分享、安全提示 |
- **日志**：`dataDir/logs/` 下的文件可以随“导出日志”一起给出；里面没有配对码和 PIN。

## 10. 连接码（2026-12-07 新增；安卓界面同日做好，见第 9 节）

连接码是一串以 `VV1` 开头、只有大写字母和数字的文字（例如 `VV1042G9G5804BG2486400GVE0004…`），里面是服务器的一组候选地址、
访问密钥和可选的服务器名称，带校验。电脑版的“添加设备”显示它和它的二维码（二维码的内容就是这串文字本身）。
格式见 `crates/vv-proto/src/joincode.rs` 开头的说明。

```java
String json = VvBridge.nativeParseJoinCode(text);   // text 可以是用户粘贴的整段文字，也可以是扫码结果
```

成功：

```json
{"ok":true,"servers":["http://192.168.1.23:7843","http://[2001:db8::23]:7843"],"access_key":"0f3a9c2b7d1e4f60a5b8c9d0e1f2a3b4","name":"书房电脑"}
```

- `servers`：按优先顺序，至少一个；存起来作为会话配置的 `servers`（`server` 填第一个）。
- `access_key`：服务器没设密钥时为 `null`。
- `name`：服务器的显示名，可能为 `null`。界面上可以显示“已加入「书房电脑」的服务器”。

失败：

```json
{"ok":false,"code":"damaged","message":"连接码不完整或有抄错的地方。请直接复制粘贴整段连接码，或者扫二维码，不要手抄。"}
```

| `code` | 含义 |
|---|---|
| `empty` | 什么都没填 |
| `not_join_code` | 不是 vv远程 的连接码（例如粘贴了网址） |
| `damaged` | 不完整或抄错了（校验不对） |
| `newer_version` | 来自更新版本的 vv远程，请先升级 |
| `too_long` | 粘贴的内容太长 |
| `no_server` | 里面没有能用的服务器地址 |
| `invalid` / `internal` | 其它（显示 `message`） |

- `message` 是给用户看的中文，直接显示。
- 解析时容忍首尾和中间的空白、换行、全角空格、全角字母数字、各种引号，以及前面的说明文字（例如“连接码：”）；大小写不分，
  `I`/`L` 当 `1`、`O` 当 `0`。任何输入都返回合法的 JSON；只有内部出了意外时返回 `null`。
- **连接码里有访问密钥，不要写进日志**（`AppLog`/`Redactor` 要把 `VV` 加数字开头、后面跟 12 个以上字母数字的串遮掉，
  电脑版的规则见 `vv_proto::joincode::redact`）。界面上加一句：“连接码只发给你信任的人。”
- 访问密钥只是“能用这台服务器”的凭证；控制某台电脑仍然要那台电脑上的配对码。

### 生成连接码（“添加设备”）

```java
String json = VvBridge.nativeMakeJoinCode(
    "{\"servers\":[\"http://192.168.1.23:7843\"],\"access_key\":\"…\",\"name\":\"书房电脑\"}");
```

输入：`servers`（保存的候选地址，写法随意，Rust 会规范成 `http://主机:端口`）、`access_key`、`name`（后两个可省略、可为 `null`，
空字符串视为没有）。规则与电脑版相同（`vv_client::servers::join_code_for`）：本机回环地址（`127.0.0.1`、`localhost`、`[::1]`）
对别的设备没用，不放进去；最多 8 个地址。

成功：

```json
{"ok":true,"join_code":"VV1042G9G5804BG2486400GVE…"}
```

失败（`code` 的取值同上表；输入的 JSON 本身不对时为 `invalid`）：

```json
{"ok":false,"code":"no_server","message":"现在保存的服务器地址只能在本机上用（例如 127.0.0.1），生成不了给别的设备用的连接码。"}
```

只有内部出了意外时返回 `null`。JSON 形状由 `vv-client/tests/json_contract.rs` 的 `make_join_code_json` 固定。

### 安卓一侧的做法（2026-12-07）

- 设置里存候选地址列表（`VvSettings.servers()`），连接时放进配置的 `servers`（`server` 填第一个）；收到 `server` 事件且
  `changed` 为 `true` 时存下 `servers`（连接期间用户改过服务器设置的话不覆盖）。
- 二维码的内容就是连接码文字本身；扫到的文字一律交给 `nativeParseJoinCode`，不是连接码时提示并继续扫。
- `Redactor` 按上面的样子遮连接码（与 `vv_proto::joincode::redact` 同一规则），并遮登记过的访问密钥；应用日志和导出日志都经过它。

## 11. 新版本提醒（2026-12-15 新增）

规则在 `vv_client::update`（电脑版共用同一套）：清单是仓库里的 `docs/latest.json`（由 GitHub Pages 发布），按平台分别给版本。
**取清单由 Java 做**（`HttpsURLConnection`，用系统自带的证书校验，免得在 Rust 里处理安卓的证书根），判断交给 Rust。
程序只提醒、不下载：“去下载”只用浏览器打开 `download_page`（写死在 Rust 里的固定地址），**绝不使用清单里的任何网址**。

### `nativeUpdateSources()`

```json
{"sources":["https://wind-listen-rain.github.io/vvremote/latest.json","https://cdn.jsdelivr.net/gh/…","https://fastly.jsdelivr.net/gh/…"],
 "download_page":"https://github.com/wind-listen-rain/vvremote/releases/latest",
 "check_interval_secs":86400,"timeout_secs":8,"max_bytes":65536}
```

按顺序试 `sources`，第一个成功的为准；每个地址连接和读取各最多 `timeout_secs` 秒，响应超过 `max_bytes` 字节就当这个地址不可用；
只允许 https（重定向也只跟随到 https），不带 cookie，User-Agent 用 `vvremote-android/<版本>`，除此之外不发送任何信息。
全部失败时安静地算了（自动检查时只写一行日志）。

### `nativeCheckUpdate(requestJson)`

输入：`{"manifest":"清单原文","current":"0.3.2","ignored":"0.4.0"或null}`（可加 `"platform":"android"`，默认就是 android）。
用户点“检查更新”时 `ignored` 传 `null`（照实说有没有新版本）。

输出（`result` 四选一）：

```json
{"result":"available","version":"0.4.0","current":"0.3.2","notes":"……","below_min":false,
 "title":"有新版本 0.4.0（当前 0.3.2）","message":"……（现成的中文说明，可能含换行）","download_page":"https://github.com/…/releases/latest"}
{"result":"up_to_date","latest":"0.4.0","current":"0.4.0"}
{"result":"ignored","version":"0.4.0"}
{"result":"no_info","reason":"只写日志用的原因"}
```

- `below_min`：当前版本低于清单的 `min_supported`，`message` 的措辞会加重；这时即使用户忽略过这个版本也返回 `available`。
- `notes` 已经清理过（纯文本，没有控制字符和改变文字方向的字符，最多 300 字）。
- 输入不对、清单格式不对、清单里没有 android 时都是 `no_info`，不会抛异常。只有内部出了意外时返回 `null`。

JSON 形状由 `vv-client/tests/json_contract.rs` 的 `update_json` 固定。

### 安卓一侧的做法（2026-12-15）

- `link/UpdateCheck.java`：取清单（后台线程）、调 `nativeCheckUpdate`、把“上次检查时间 / 忽略的版本 / 自动检查开关 / 上次看到的结果”
  存在 SharedPreferences `vv_update`。
- `MainActivity` 打开时如果开着自动检查、且距上次检查超过 24 小时（上次失败则 6 小时）就查一次；有新版本时主界面顶部显示一张卡片
  （“去下载”“这个版本不再提醒”、关闭）。设置页的“本机”卡片里有“自动检查新版本”开关和“检查更新”按钮。
- 调试版启动参数 `vv_update_source`（逗号分隔，可以是 `http://10.0.2.2:端口/…`）替换清单地址，只在本进程里有效；发布版忽略。

## 12. 麦克风（2026-12-15 新增）

把平板的麦克风声音送到对方电脑，对方电脑把它放进一个“虚拟线缆”设备（VB-CABLE、BlackHole 之类，要对方自己装），
对方电脑上的会议、语音聊天程序把线缆的另一头选作麦克风。不经过 Sunshine 和 Moonlight。

- 会话总是向对方声明麦克风功能。打开：`{"cmd":"mic","on":true}`；关闭：`{"cmd":"mic","on":false}`。结果和对方的状态见 `mic` 事件。
- 打开后（`mic` 事件里 `on` 为 `true`）用 `AudioRecord` 录音：音源 `VOICE_COMMUNICATION`（多数机器会打开系统的回声消除），
  48000 Hz、单声道、16 位（`ENCODING_PCM_16BIT`）。在一个专门的线程上循环 `read(short[], 0, n)`，每读到一段就
  `nativeMicPcm(handle, buf, n)`（每段多长都行，建议 10～20 毫秒，即 480～960 个采样；一次最多 48000 个）。Rust 在这个线程上
  分成 20 毫秒一帧、Opus 编码（约 32 kbps）、发出；麦克风关着、没连上、对方不能用时交进来的声音直接丢掉。
- 要 `RECORD_AUDIO` 运行时权限（Android 6 起），第一次打开时申请。
- **停止录音的时机**：用户关掉；`mic` 事件里 `on` 变成 `false`（对方不能用而自动关掉）；串流界面离开前台（`onStop`）、
  关闭；会话结束（`ended`）。停止时同时发 `{"cmd":"mic","on":false}`。只在串流界面在前台时录音，所以不需要 `microphone`
  类型的前台服务。
- 声音内容不进日志；日志里只有开关、对方的设备名、帧数和丢包统计。
- 不做：回声消除以外的处理（降噪、增益）；对方电脑上的虚拟线缆要对方自己装（对方电脑的 vv远程 里有说明）。

## 13. 副屏（2026-12-15 新增）

把平板当作对方电脑的一块额外的扩展屏：对方电脑原来的显示器照常用，平板上显示新增的那块屏。对方电脑建一块虚拟屏
（macOS 用系统的私有接口；Windows 要对方自己装 Virtual Display Driver），再让它的画面服务改为采集那块屏（不传声音），
这要重启对方的画面服务，所以只能在打开画面**之前**做，同一时间对方电脑只能被“控制”或当“副屏”之一。

- 配置里 `extend_display: true`。Rust 连上后（先定好键位方案）发请求，按 `quality` 算出的分辨率（平板屏幕放得下的最高标准档，
  不超过 `max_resolution`）和帧率（不超过 `max_fps`）请求；对方只能建它支持的模式时按最接近的标准档建。
- 等 `extend` 事件：
  - `ready`：之后照常画面配对、等 `quality_chosen`、打开 `Game`（分辨率、帧率就是 `quality_chosen` 里的，已按虚拟屏的模式）。
    副屏方式下触摸默认用“点哪是哪”（绝对坐标落在副屏上；触控板模式移的是对方电脑唯一的那个指针，可能跑到主屏上去）。
  - 其它：把 `message` 告诉用户，提供“改为普通控制”（照常画面配对、打开 `Game` 即可，对方的画面服务没有改动）和“断开”。
  - `ended`（串流中）：关闭 `Game`，提示重新连接。
- 关闭会话（`close`）时 Rust 会告诉对方结束副屏；连接断开时对方也会自动删屏、改回原来的屏。
- 两边的人同时操作会抢同一个鼠标指针（系统本身的限制）：界面上提示“副屏主要用来显示”。
