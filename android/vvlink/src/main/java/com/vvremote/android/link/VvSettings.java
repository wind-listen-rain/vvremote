package com.vvremote.android.link;

import android.content.Context;
import android.content.SharedPreferences;
import android.os.Build;
import android.provider.Settings;

import java.io.File;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/**
 * 应用自己的设置：服务器地址、访问密钥、本机名称、最高码率、最高帧率。存在应用私有的 SharedPreferences 里
 * （不参与备份，见应用清单）。访问密钥只在这里读写，不进日志。
 *
 * <p>服务器地址（2026-12-07 起）：{@code servers} 是同一台服务器的一组候选地址（按优先顺序，换行分隔，
 * 一般来自连接码，连上后会按服务器告诉的新地址自动更新）；{@code server} 总等于它的第一个，
 * 所以旧版本照常能读。旧版本只存了 {@code server}：升级后就当只有这一个地址，不用重新填。
 * 被旧版本改过（{@code server} 不在列表里）时以 {@code server} 为准。</p>
 */
public final class VvSettings {
    private static final String PREFS = "vv_settings";
    private static final String KEY_SERVER = "server";
    private static final String KEY_SERVERS = "servers";
    private static final String KEY_SERVER_NAME = "server_name";
    private static final String KEY_ACCESS_KEY = "access_key";
    private static final String KEY_DEVICE_NAME = "device_name";
    private static final String KEY_MAX_MBPS = "max_mbps";
    private static final String KEY_MAX_FPS = "max_fps";

    /** 自动码率的默认上限（与电脑版相同）。 */
    public static final int DEFAULT_MAX_MBPS = 20;

    /**
     * 默认最高 60 帧。高刷新率（120/144 Hz）的平板以前会选 120 帧：同样的码率下每帧分到的数据少一半，
     * 画面更糊，也更费电（0.3.1 起改为默认 60，用户可以在设置里改成 120）。
     */
    public static final int DEFAULT_MAX_FPS = 60;

    private final SharedPreferences prefs;
    private final Context context;

    public VvSettings(Context context) {
        this.context = context.getApplicationContext();
        this.prefs = this.context.getSharedPreferences(PREFS, Context.MODE_PRIVATE);
    }

    /** Rust 的数据目录（本机身份、已配对的电脑、日志）。每次都必须是同一个。 */
    public static File dataDir(Context context) {
        return new File(context.getFilesDir(), "vv");
    }

    public static File logsDir(Context context) {
        return new File(dataDir(context), "logs");
    }

    /** 第一个（最优先的）服务器地址；没设置时为空字符串。 */
    public String server() {
        List<String> l = servers();
        return l.isEmpty() ? "" : l.get(0);
    }

    /** 全部候选地址（按优先顺序；没设置时为空列表）。 */
    public List<String> servers() {
        return effectiveServers(prefs.getString(KEY_SERVER, ""), prefs.getString(KEY_SERVERS, ""));
    }

    /** 服务器名称（来自连接码，可能为空字符串）。 */
    public String serverName() {
        String n = prefs.getString(KEY_SERVER_NAME, "");
        return n == null ? "" : n.trim();
    }

    public String accessKey() {
        String k = prefs.getString(KEY_ACCESS_KEY, "");
        Redactor.add(k);
        return k;
    }

    public boolean hasAccessKey() {
        return !accessKey().isEmpty();
    }

    public boolean isConfigured() {
        return !servers().isEmpty();
    }

    /** 手动填写的服务器：只有这一个地址，没有名称。 */
    public void saveServer(String server, String accessKey) {
        String s = server == null ? "" : server.trim();
        List<String> one = new ArrayList<>();
        if (!s.isEmpty()) {
            one.add(s);
        }
        saveServers(one, accessKey, "");
    }

    /** 用连接码设置服务器：候选地址、访问密钥、名称一起替换。 */
    public void saveServers(List<String> servers, String accessKey, String name) {
        Redactor.add(accessKey);
        List<String> l = clean(servers);
        prefs.edit()
                .putString(KEY_SERVER, l.isEmpty() ? "" : l.get(0))
                .putString(KEY_SERVERS, join(l))
                .putString(KEY_ACCESS_KEY, accessKey == null ? "" : accessKey.trim())
                .putString(KEY_SERVER_NAME, name == null ? "" : name.trim())
                .apply();
    }

    /** 服务器告诉了新的候选地址（会话的 server 事件）：只换地址列表，密钥和名称不变。 */
    public void updateServers(List<String> servers) {
        List<String> l = clean(servers);
        if (l.isEmpty()) {
            return;
        }
        prefs.edit()
                .putString(KEY_SERVER, l.get(0))
                .putString(KEY_SERVERS, join(l))
                .apply();
    }

    /**
     * 由存下的两项算出实际的候选地址（纯函数，便于测试）：
     * 有列表且 {@code server} 在列表里（或为空）时用列表；否则（旧版本只存了 server、或被旧版本改过）只用 server。
     */
    public static List<String> effectiveServers(String server, String serversJoined) {
        String first = server == null ? "" : server.trim();
        List<String> list = new ArrayList<>();
        if (serversJoined != null) {
            for (String line : serversJoined.split("\n")) {
                String t = line.trim();
                if (!t.isEmpty() && !list.contains(t)) {
                    list.add(t);
                }
            }
        }
        if (!list.isEmpty() && (first.isEmpty() || list.contains(first))) {
            if (!first.isEmpty() && !list.get(0).equals(first)) {
                list.remove(first);
                list.add(0, first);
            }
            return Collections.unmodifiableList(list);
        }
        if (first.isEmpty()) {
            return Collections.emptyList();
        }
        return Collections.singletonList(first);
    }

    private static List<String> clean(List<String> servers) {
        List<String> l = new ArrayList<>();
        if (servers != null) {
            for (String s : servers) {
                String t = s == null ? "" : s.trim();
                if (!t.isEmpty() && t.indexOf('\n') < 0 && !l.contains(t)) {
                    l.add(t);
                }
            }
        }
        return l;
    }

    private static String join(List<String> l) {
        StringBuilder sb = new StringBuilder();
        for (String s : l) {
            if (sb.length() > 0) {
                sb.append('\n');
            }
            sb.append(s);
        }
        return sb.toString();
    }

    /** 本机名称：用户设过就用设的，否则用系统的设备名称，再不行用机型。 */
    public String deviceName() {
        String n = prefs.getString(KEY_DEVICE_NAME, "");
        if (n != null && !n.trim().isEmpty()) {
            return n.trim();
        }
        return systemDeviceName();
    }

    public String customDeviceName() {
        return prefs.getString(KEY_DEVICE_NAME, "");
    }

    public void saveDeviceName(String name) {
        prefs.edit().putString(KEY_DEVICE_NAME, name == null ? "" : name.trim()).apply();
    }

    public String systemDeviceName() {
        String n = null;
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N_MR1) {
            try {
                n = Settings.Global.getString(context.getContentResolver(), Settings.Global.DEVICE_NAME);
            } catch (RuntimeException ignored) {
                // 个别系统不让读
            }
        }
        if (n == null || n.trim().isEmpty()) {
            n = Build.MODEL;
        }
        return n == null || n.trim().isEmpty() ? "安卓平板" : n.trim();
    }

    public int maxMbps() {
        return prefs.getInt(KEY_MAX_MBPS, DEFAULT_MAX_MBPS);
    }

    public void saveMaxMbps(int mbps) {
        prefs.edit().putInt(KEY_MAX_MBPS, Math.max(1, Math.min(150, mbps))).apply();
    }

    /** 最高帧率：60 或 120（默认 60）。 */
    public int maxFps() {
        return normalizeMaxFps(prefs.getInt(KEY_MAX_FPS, DEFAULT_MAX_FPS));
    }

    public void saveMaxFps(int fps) {
        prefs.edit().putInt(KEY_MAX_FPS, normalizeMaxFps(fps)).apply();
    }

    /** 只有 60、120 两档；别的值按 60。 */
    public static int normalizeMaxFps(int fps) {
        return fps == 120 ? 120 : DEFAULT_MAX_FPS;
    }

    /** 屏幕刷新率够不够 120 帧（与 Rust 选帧率的规则一致：差半赫兹以内算够）。 */
    public static boolean screenAllows120(float refreshHz) {
        return refreshHz + 0.5f >= 120f;
    }

    /** 设备码只留数字。 */
    public static String normalizeDeviceCode(String code) {
        if (code == null) {
            return "";
        }
        StringBuilder sb = new StringBuilder();
        for (char c : code.toCharArray()) {
            if (c >= '0' && c <= '9') {
                sb.append(c);
            }
        }
        return sb.toString();
    }

    /** 设备码按 3 位一组显示（“123 456 789”）。 */
    public static String formatDeviceCode(String code) {
        String d = normalizeDeviceCode(code);
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < d.length(); i++) {
            if (i > 0 && i % 3 == 0) {
                sb.append(' ');
            }
            sb.append(d.charAt(i));
        }
        return sb.toString();
    }
}
