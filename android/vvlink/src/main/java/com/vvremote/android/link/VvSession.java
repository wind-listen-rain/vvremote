package com.vvremote.android.link;

import android.content.Context;
import android.net.ConnectivityManager;
import android.net.LinkProperties;
import android.net.Network;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;

import org.json.JSONException;
import org.json.JSONObject;

/**
 * 一次连接（Rust 的 MobileSession）在 Java 一侧的包装：
 * <ul>
 *   <li>事件从 Rust 的后台线程转到界面线程，按顺序交给 {@link Callback}；最后一个一定是 {@code ended}；</li>
 *   <li>会话期间监听系统网络变化并发 {@code network_changed}（500 毫秒内只发一次）；</li>
 *   <li>会话期间开着前台服务 {@link LinkService}；</li>
 *   <li>收到 {@code ended} 后调用 {@code nativeClose} 释放句柄。</li>
 * </ul>
 * 同一时间只能有一个会话（本机端口与对方相同，只能开一份）。
 */
public final class VvSession {
    /** 在界面线程上调用。 */
    public interface Callback {
        void onEvent(String type, JSONObject event);
    }

    private static final Object LOCK = new Object();
    private static VvSession current;

    private final Context context;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final Callback callback;
    private volatile long handle;
    private volatile boolean ended;
    /** 已经请 Rust 断开，还没收到 ended。 */
    private volatile boolean closing;
    /** Rust 已经发出 ended（在 Rust 的事件线程上置位，界面线程忙时也能看到）。 */
    private volatile boolean nativeEnded;
    private ConnectivityManager.NetworkCallback netCallback;
    private long lastNetNotify;
    /** 注册网络回调时系统会立刻报一次当前网络，那不是“变化”，这段时间内的回调忽略。 */
    private long netQuietUntil;
    private boolean netNotifyPending;

    private VvSession(Context context, Callback callback) {
        this.context = context.getApplicationContext();
        this.callback = callback;
    }

    /** 当前正在进行的会话（没有时为 null）。 */
    public static VvSession current() {
        synchronized (LOCK) {
            return current;
        }
    }

    /**
     * 开始一次连接。已有会话时先关掉它。返回的会话可能马上就收到 ended（配置有误时）。
     * 必须在界面线程上调用。
     */
    public static VvSession start(Context context, JSONObject config, Callback callback) {
        VvSession old = current();
        if (old != null) {
            old.close();
        }
        VvSession s = new VvSession(context, callback);
        synchronized (LOCK) {
            current = s;
        }
        s.begin(config);
        return s;
    }

    private void begin(JSONObject config) {
        String code = config.optString("device_code");
        org.json.JSONArray servers = config.optJSONArray("servers");
        AppLog.i("开始连接：设备码 " + code + "，服务器 " + config.optString("server")
                + (servers != null && servers.length() > 1 ? "（共 " + servers.length() + " 个候选地址）" : "")
                + (config.has("pairing_code") ? "（带配对码）" : ""));
        LinkService.start(context, "正在连接…");
        long h = VvBridge.nativeStart(config.toString(), json -> {
            // Rust 的事件线程。异常不能抛回 Rust（会丢事件），自己兜住。
            try {
                JSONObject ev = new JSONObject(json);
                if ("ended".equals(ev.optString("type"))) {
                    nativeEnded = true;
                }
                main.post(() -> dispatch(ev));
            } catch (JSONException | RuntimeException e) {
                AppLog.e("解析事件失败", e);
            }
        });
        handle = h;
        if (h != 0) {
            registerNetworkCallback();
        }
        // h 为 0 时，原因已经作为 ended 事件（在本线程上）交出，dispatch 会收尾。
    }

    private void dispatch(JSONObject ev) {
        String type = ev.optString("type");
        if (ended) {
            return;
        }
        if ("ended".equals(type)) {
            ended = true;
            finish();
        }
        try {
            callback.onEvent(type, ev);
        } catch (RuntimeException e) {
            AppLog.e("处理事件 " + type + " 时出错", e);
        }
    }

    private void finish() {
        unregisterNetworkCallback();
        long h = handle;
        handle = 0;
        if (h != 0) {
            VvBridge.nativeClose(h); // 收到 ended 之后也要调用一次，释放句柄
        }
        boolean last;
        synchronized (LOCK) {
            if (current == this) {
                current = null;
            }
            last = current == null;
        }
        // 只有没有别的会话时才停前台服务（旧会话收尾晚于新会话开始时，不能把新会话的服务停掉）。
        if (last) {
            LinkService.stop(context);
        }
    }

    public boolean isEnded() {
        return ended;
    }

    /** 已经在断开（用户点了断开、通知栏的断开等），还没收尾完。 */
    public boolean isClosing() {
        return closing && !ended;
    }

    /**
     * 在界面线程上最多等 {@code timeoutMs} 毫秒，直到 Rust 收尾完毕（发出 ended）。
     * 只给“应用被划掉”这种马上就要被杀的场合用。返回是否等到了。
     */
    public boolean awaitNativeEnd(long timeoutMs) {
        long deadline = SystemClock.elapsedRealtime() + timeoutMs;
        while (!nativeEnded && SystemClock.elapsedRealtime() < deadline) {
            SystemClock.sleep(20);
        }
        return nativeEnded;
    }

    /** 发命令；会话已结束时返回 false。 */
    public boolean command(JSONObject cmd) {
        long h = handle;
        if (h == 0) {
            return false;
        }
        return VvBridge.nativeCommand(h, cmd.toString());
    }

    public boolean command(String cmd) {
        try {
            return command(new JSONObject().put("cmd", cmd));
        } catch (JSONException e) {
            return false;
        }
    }

    /**
     * 交进来一段麦克风声音（48 kHz 单声道 16 位的前 n 个采样）。可以在任何线程（录音线程）调用，不阻塞；
     * 会话已结束时什么也不做。
     */
    public void micPcm(short[] buf, int n) {
        long h = handle;
        if (h != 0 && n > 0) {
            VvBridge.nativeMicPcm(h, buf, n);
        }
    }

    /** 主动断开：Rust 在后台告诉对方、收尾，然后发出 ended（code 为 closed）。 */
    public void close() {
        long h = handle;
        if (h != 0) {
            AppLog.i("主动断开");
            closing = true;
            VvBridge.nativeClose(h);
        }
    }

    // ---- 网络变化 ----

    private void registerNetworkCallback() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.N) {
            return; // registerDefaultNetworkCallback 要 Android 7；更老的系统靠 Rust 自己重连
        }
        ConnectivityManager cm = connectivityManager();
        if (cm == null) {
            return;
        }
        netCallback = new ConnectivityManager.NetworkCallback() {
            @Override
            public void onAvailable(Network network) {
                onMain("可用");
            }

            @Override
            public void onLost(Network network) {
                onMain("断开");
            }

            @Override
            public void onLinkPropertiesChanged(Network network, LinkProperties lp) {
                onMain("地址变化");
            }

            /** Android 7 的回调在系统的线程上，转回界面线程；8 起本来就在界面线程上。 */
            private void onMain(String what) {
                if (Looper.myLooper() == Looper.getMainLooper()) {
                    notifyNetworkChanged(what);
                } else {
                    main.post(() -> notifyNetworkChanged(what));
                }
            }
        };
        netQuietUntil = SystemClock.elapsedRealtime() + 1000;
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                cm.registerDefaultNetworkCallback(netCallback, main);
            } else {
                cm.registerDefaultNetworkCallback(netCallback); // 带 Handler 的重载要 Android 8
            }
        } catch (RuntimeException e) {
            AppLog.w("注册网络回调失败", e);
            netCallback = null;
        }
    }

    /** 按名字取（minSdk 21：getSystemService(Class) 要 API 23）。 */
    private ConnectivityManager connectivityManager() {
        return (ConnectivityManager) context.getSystemService(Context.CONNECTIVITY_SERVICE);
    }

    private void unregisterNetworkCallback() {
        if (netCallback == null) {
            return;
        }
        ConnectivityManager cm = connectivityManager();
        try {
            if (cm != null) {
                cm.unregisterNetworkCallback(netCallback);
            }
        } catch (RuntimeException ignored) {
            // 已经注销
        }
        netCallback = null;
    }

    /** 在界面线程上调用；500 毫秒内只发一次（多出来的合并到窗口结束时发）。 */
    private void notifyNetworkChanged(String what) {
        if (ended) {
            return;
        }
        long now = SystemClock.elapsedRealtime();
        if (now < netQuietUntil) {
            return;
        }
        long wait = lastNetNotify + 500 - now;
        if (wait <= 0) {
            lastNetNotify = now;
            AppLog.i("[网络] 系统报告网络" + what + "，通知连接层");
            command("network_changed");
        } else if (!netNotifyPending) {
            netNotifyPending = true;
            main.postDelayed(() -> {
                netNotifyPending = false;
                notifyNetworkChanged(what);
            }, wait);
        }
    }
}
