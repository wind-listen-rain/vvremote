package com.vvremote.android.link;

import android.content.Context;

/**
 * 调用 Rust（libvv_android.so）的唯一入口。声明必须与 crates/vv-android/src/bridge.rs 的 JNI 导出一致，
 * 用法见 crates/vv-android/JAVA接口说明.md。类名、包名、方法名、签名都不能改。
 */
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

    /**
     * 交进来一段麦克风声音：pcm 的前 len 个采样（48 kHz 单声道 16 位，AudioRecord 读出来的原样）。
     * 在调用线程上编码发出，不阻塞；没连上、麦克风关着时直接丢掉（接口说明第 12 节）。一般经 {@link MicCapture} 调用。
     */
    public static native void nativeMicPcm(long handle, short[] pcm, int len);

    /**
     * 解析连接码（粘贴的文字或扫二维码得到的文字），返回 JSON（接口说明第 10 节）。
     * 不阻塞，不需要先 nativeInit；只有内部出了意外时返回 null。一般经 {@link JoinCode#parse} 调用。
     */
    public static native String nativeParseJoinCode(String text);

    /**
     * 用保存的服务器设置生成连接码（“添加设备”），返回 JSON（接口说明第 10 节）。
     * 不阻塞，不需要先 nativeInit；只有内部出了意外时返回 null。一般经 {@link JoinCode#make} 调用。
     */
    public static native String nativeMakeJoinCode(String requestJson);

    /**
     * 新版本提醒：清单地址（按顺序试）、固定的下载页、检查间隔、超时和大小上限，返回 JSON（接口说明第 11 节）。
     * 不阻塞，不需要先 nativeInit；只有内部出了意外时返回 null。一般经 {@link UpdateCheck#sources} 调用。
     */
    public static native String nativeUpdateSources();

    /**
     * 新版本提醒：把取到的清单、当前版本、忽略的版本交给 Rust 判断要不要提醒，返回 JSON（接口说明第 11 节）。
     * 不阻塞、不联网，不需要先 nativeInit；只有内部出了意外时返回 null。一般经 {@link UpdateCheck#decide} 调用。
     */
    public static native String nativeCheckUpdate(String requestJson);

    private VvBridge() {}
}
