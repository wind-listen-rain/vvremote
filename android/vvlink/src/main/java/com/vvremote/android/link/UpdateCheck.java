package com.vvremote.android.link;

import android.content.Context;
import android.content.SharedPreferences;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URI;
import java.net.URL;
import java.nio.ByteBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.CodingErrorAction;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Locale;

/**
 * 新版本提醒：去取版本清单（仓库里的 docs/latest.json，由 GitHub Pages 发布）、记住检查结果、判断要不要提醒。
 *
 * <ul>
 *   <li>清单地址、固定的下载页、超时和大小上限都由 Rust 给（{@link VvBridge#nativeUpdateSources}），与电脑版同一套；
 *       “要不要提醒”也交给 Rust 判断（{@link VvBridge#nativeCheckUpdate}）。这里只负责联网和存状态。</li>
 *   <li>取清单用系统自带的 {@code HttpsURLConnection}（系统的证书校验）：只允许 https，重定向也只跟随到 https，
 *       不带 cookie，User-Agent 是 {@code vvremote-android/<版本>}，除此之外不发送任何信息。按顺序试几个地址，
 *       第一个成功的为准；全失败就安静地算了（只写一行日志）。</li>
 *   <li>只提醒、不下载：“去下载”只用浏览器打开 Rust 给的固定下载页，绝不使用清单里的任何网址。</li>
 *   <li>状态存在 SharedPreferences {@code vv_update}：自动检查开关、上次检查时间和是否成功、忽略的版本、上次取到的清单原文
 *       （下次打开时不联网也能按它显示提醒；程序升级后自然不再提醒）。</li>
 * </ul>
 * 联网的方法都会阻塞，必须在后台线程调用。
 */
public final class UpdateCheck {
    private static final String PREFS = "vv_update";
    private static final String KEY_AUTO = "auto";
    private static final String KEY_LAST_CHECK = "last_check_ms";
    private static final String KEY_LAST_OK = "last_ok";
    private static final String KEY_IGNORED = "ignored";
    private static final String KEY_MANIFEST = "manifest";

    /** 上次自动检查失败时，过多久再试（成功时按 Rust 给的间隔，24 小时）。 */
    static final long RETRY_AFTER_FAILURE_MS = 6L * 3600 * 1000;
    /** 最多跟随几次重定向。 */
    static final int MAX_REDIRECTS = 5;

    /** 调试版：由启动参数指定的清单地址（可以是 http，例如模拟器里访问电脑的 http://10.0.2.2:端口/…）。发布版永远是 null。 */
    private static volatile List<String> debugSources;

    /** 本次运行里用户点“关闭”收起的版本（同一版本本次运行不再显示卡片）；用户主动检查到新版本时清掉。 */
    private static volatile String closedVersion;

    private UpdateCheck() {}

    // ------------------------------------------------------------ 地址与限制

    /** Rust 给的清单地址、下载页和限制。 */
    public static final class Sources {
        public final List<String> urls;
        public final String downloadPage;
        public final long intervalMs;
        public final int timeoutMs;
        public final int maxBytes;
        /** 是不是调试版的测试地址（允许 http）。 */
        public final boolean debugOverride;

        Sources(List<String> urls, String downloadPage, long intervalMs, int timeoutMs, int maxBytes,
                boolean debugOverride) {
            this.urls = urls;
            this.downloadPage = downloadPage;
            this.intervalMs = intervalMs;
            this.timeoutMs = timeoutMs;
            this.maxBytes = maxBytes;
            this.debugOverride = debugOverride;
        }
    }

    /** 调试版专用：替换清单地址（逗号分隔）。只应在 BuildConfig.DEBUG 时调用；传 null 或空恢复内置地址。 */
    public static void setDebugSources(String commaSeparated) {
        List<String> l = parseList(commaSeparated);
        debugSources = l.isEmpty() ? null : Collections.unmodifiableList(l);
        AppLog.i("[调试] 新版本清单地址" + (debugSources == null ? "恢复为内置地址" : "改为 " + debugSources));
    }

    /** 读 Rust 给的地址和限制；读不到（库没加载等）时返回 null。 */
    public static Sources sources() {
        String json;
        try {
            json = VvBridge.nativeUpdateSources();
        } catch (Throwable t) {
            AppLog.e("读取新版本清单地址时出了意外", t);
            return null;
        }
        if (json == null) {
            return null;
        }
        try {
            JSONObject o = new JSONObject(json);
            List<String> urls = new ArrayList<>();
            JSONArray a = o.getJSONArray("sources");
            for (int i = 0; i < a.length(); i++) {
                urls.add(a.getString(i));
            }
            List<String> dbg = debugSources;
            return new Sources(dbg != null ? dbg : Collections.unmodifiableList(urls),
                    o.getString("download_page"),
                    o.getLong("check_interval_secs") * 1000,
                    (int) o.getLong("timeout_secs") * 1000,
                    o.getInt("max_bytes"),
                    dbg != null);
        } catch (JSONException e) {
            AppLog.e("新版本清单地址的格式不对", e);
            return null;
        }
    }

    /** 逗号分隔的地址列表（去掉空白和空项）。 */
    static List<String> parseList(String s) {
        List<String> out = new ArrayList<>();
        if (s == null) {
            return out;
        }
        for (String p : s.split(",")) {
            String t = p.trim();
            if (!t.isEmpty()) {
                out.add(t);
            }
        }
        return out;
    }

    /** 允许访问的地址：https；或者（只在调试版的测试地址里）http。 */
    static boolean allowedUrl(String url, boolean allowHttp) {
        if (url == null) {
            return false;
        }
        try {
            URI u = new URI(url);
            String scheme = u.getScheme() == null ? "" : u.getScheme().toLowerCase(Locale.ROOT);
            if (u.getHost() == null || u.getHost().isEmpty()) {
                return false;
            }
            return "https".equals(scheme) || (allowHttp && "http".equals(scheme));
        } catch (Exception e) {
            return false;
        }
    }

    // ------------------------------------------------------------ 联网

    /** 取清单的结果：成功时 {@link #text} 和 {@link #source} 有值；失败时 {@link #errors} 是每个地址的原因。 */
    public static final class Fetched {
        public final String text;
        public final String source;
        public final List<String> errors;

        Fetched(String text, String source, List<String> errors) {
            this.text = text;
            this.source = source;
            this.errors = errors;
        }

        public boolean ok() {
            return text != null;
        }
    }

    /** 按顺序去取，第一个成功的为准（阻塞）。 */
    public static Fetched fetch(List<String> urls, int timeoutMs, int maxBytes, String userAgent, boolean allowHttp) {
        List<String> errors = new ArrayList<>();
        for (String u : urls) {
            try {
                return new Fetched(fetchOne(u, timeoutMs, maxBytes, userAgent, allowHttp), u, errors);
            } catch (Exception e) {
                errors.add(u + "：" + e.getMessage());
            }
        }
        return new Fetched(null, null, errors);
    }

    /** 取一个地址（阻塞）。手动跟随重定向，每一跳都必须是允许的地址。内容必须是 UTF-8 文字，最多 maxBytes 字节。 */
    static String fetchOne(String url, int timeoutMs, int maxBytes, String userAgent, boolean allowHttp)
            throws IOException {
        long deadline = System.currentTimeMillis() + timeoutMs;
        String cur = url;
        for (int hop = 0; ; hop++) {
            if (!allowedUrl(cur, allowHttp)) {
                throw new IOException(hop == 0 ? "只允许 https 地址" : "被重定向到了不是 https 的地址");
            }
            HttpURLConnection c = (HttpURLConnection) new URL(cur).openConnection();
            try {
                c.setInstanceFollowRedirects(false);
                c.setUseCaches(false);
                c.setConnectTimeout(timeoutMs);
                c.setReadTimeout(timeoutMs);
                c.setRequestProperty("User-Agent", userAgent);
                c.setRequestProperty("Accept", "application/json");
                // 不带 cookie：本应用没有设置 CookieHandler；这里也不发送任何别的信息。
                int code = c.getResponseCode();
                if (code >= 300 && code < 400) {
                    String loc = c.getHeaderField("Location");
                    if (loc == null || hop >= MAX_REDIRECTS) {
                        throw new IOException(loc == null ? "重定向没有给出地址" : "重定向次数太多");
                    }
                    cur = new URL(new URL(cur), loc).toString();
                    continue;
                }
                if (code != 200) {
                    throw new IOException("服务器回复 " + code);
                }
                int len = c.getContentLength(); // -1 表示不知道（minSdk 21 没有 getContentLengthLong）
                if (len > maxBytes) {
                    throw new IOException("文件太大（超过 " + maxBytes / 1024 + " KB）");
                }
                try (InputStream in = c.getInputStream()) {
                    byte[] body = readLimited(in, maxBytes, deadline);
                    return decodeUtf8(body);
                }
            } finally {
                c.disconnect();
            }
        }
    }

    /** 读完整个流，超过 max 字节或过了 deadline（毫秒时间戳）就抛异常。 */
    static byte[] readLimited(InputStream in, int max, long deadline) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buf = new byte[8192];
        int n;
        while ((n = in.read(buf)) != -1) {
            if (out.size() + n > max) {
                throw new IOException("文件太大（超过 " + max / 1024 + " KB）");
            }
            out.write(buf, 0, n);
            if (System.currentTimeMillis() > deadline) {
                throw new IOException("读取超时");
            }
        }
        return out.toByteArray();
    }

    /** 严格按 UTF-8 解码；不是合法的 UTF-8 时抛异常。 */
    static String decodeUtf8(byte[] b) throws IOException {
        try {
            return StandardCharsets.UTF_8.newDecoder()
                    .onMalformedInput(CodingErrorAction.REPORT)
                    .onUnmappableCharacter(CodingErrorAction.REPORT)
                    .decode(ByteBuffer.wrap(b)).toString();
        } catch (CharacterCodingException e) {
            throw new IOException("内容不是文字（不是 UTF-8）");
        }
    }

    /** 把各地址的失败原因连成一行（minSdk 21 没有 String.join）。 */
    public static String joinErrors(List<String> errors) {
        StringBuilder b = new StringBuilder();
        for (String e : errors) {
            if (b.length() > 0) {
                b.append("；");
            }
            b.append(e);
        }
        return b.toString();
    }

    // ------------------------------------------------------------ 判断

    /** 判断结果（Rust 的 nativeCheckUpdate 返回值，加上“取清单失败”）。 */
    public static final class Result {
        /** available、up_to_date、ignored、no_info，或 failed（所有地址都没取到）。 */
        public final String kind;
        public final String version;
        public final String title;
        public final String message;
        public final boolean belowMin;
        public final String downloadPage;
        public final String current;

        Result(String kind, String version, String title, String message, boolean belowMin, String downloadPage,
               String current) {
            this.kind = kind;
            this.version = version;
            this.title = title;
            this.message = message;
            this.belowMin = belowMin;
            this.downloadPage = downloadPage;
            this.current = current;
        }

        static Result simple(String kind, String current) {
            return new Result(kind, null, null, null, false, null, current);
        }

        public boolean available() {
            return "available".equals(kind);
        }

        /** 设置页“检查更新”后显示的一行字。 */
        public String line() {
            switch (kind) {
                case "available":
                case "ignored":
                    return "有新版本 " + version;
                case "up_to_date":
                    return "已是最新版本 " + current;
                case "failed":
                    return "检查失败，可能是网络连不上 GitHub";
                default:
                    return "没有查到安卓版的版本信息，稍后再试";
            }
        }
    }

    /** 把清单交给 Rust 判断。{@code ignored} 为 null 时不考虑“不再提醒”。 */
    public static Result decide(String manifest, String current, String ignored) {
        String json;
        try {
            JSONObject req = new JSONObject();
            req.put("manifest", manifest);
            req.put("platform", "android");
            req.put("current", current);
            req.put("ignored", ignored == null || ignored.isEmpty() ? JSONObject.NULL : ignored);
            json = VvBridge.nativeCheckUpdate(req.toString());
        } catch (Throwable t) {
            AppLog.e("判断新版本时出了意外", t);
            json = null;
        }
        if (json == null) {
            return Result.simple("no_info", current);
        }
        try {
            JSONObject o = new JSONObject(json);
            String kind = o.optString("result", "no_info");
            if ("no_info".equals(kind)) {
                AppLog.i("[更新] 清单里没有可用的信息：" + o.optString("reason"));
            }
            String version = o.has("version") ? o.optString("version") : o.optString("latest", null);
            return new Result(kind, version, o.optString("title", null), o.optString("message", null),
                    o.optBoolean("below_min"), o.optString("download_page", null), current);
        } catch (JSONException e) {
            AppLog.e("新版本判断结果的格式不对", e);
            return Result.simple("no_info", current);
        }
    }

    // ------------------------------------------------------------ 状态

    private static SharedPreferences prefs(Context c) {
        return c.getApplicationContext().getSharedPreferences(PREFS, Context.MODE_PRIVATE);
    }

    /** 自动检查新版本（默认开）。 */
    public static boolean autoEnabled(Context c) {
        return prefs(c).getBoolean(KEY_AUTO, true);
    }

    public static void setAutoEnabled(Context c, boolean on) {
        prefs(c).edit().putBoolean(KEY_AUTO, on).apply();
    }

    /** 自动检查是不是到时间了（开关关着时永远不到）。 */
    public static boolean isDue(Context c, long intervalMs) {
        SharedPreferences p = prefs(c);
        return autoEnabled(c) && isDue(System.currentTimeMillis(), p.getLong(KEY_LAST_CHECK, 0),
                p.getBoolean(KEY_LAST_OK, false), intervalMs);
    }

    /** 到时间了没有：成功过就隔 intervalMs，失败了隔 6 小时；从没查过、或时钟往回调过时算到了。 */
    static boolean isDue(long now, long last, boolean lastOk, long intervalMs) {
        long wait = lastOk ? intervalMs : RETRY_AFTER_FAILURE_MS;
        return last <= 0 || now < last || now - last >= wait;
    }

    /** “这个版本不再提醒”。 */
    public static void ignore(Context c, String version) {
        prefs(c).edit().putString(KEY_IGNORED, version == null ? "" : version).apply();
        AppLog.i("[更新] 用户选了版本 " + version + " 不再提醒");
    }

    /** 主界面的卡片点了“关闭”：这个版本本次运行不再显示（不存盘）。 */
    public static void closeForNow(String version) {
        closedVersion = version;
        AppLog.i("[更新] 用户关闭了版本 " + version + " 的提示（本次运行不再显示）");
    }

    /** 这个版本的卡片本次运行里是不是被关掉了。 */
    public static boolean isClosedForNow(String version) {
        return version != null && version.equals(closedVersion);
    }

    /** 检查出了结果：是用户主动查的、又有新版本，就让关掉过的卡片重新出现。 */
    static void onChecked(boolean manual, Result r) {
        if (manual && r.available()) {
            closedVersion = null;
        }
    }

    /** 按上次取到的清单判断（不联网）；从没取到过时返回 null。 */
    public static Result cached(Context c, String current) {
        String m = prefs(c).getString(KEY_MANIFEST, null);
        if (m == null || m.isEmpty()) {
            return null;
        }
        return decide(m, current, prefs(c).getString(KEY_IGNORED, ""));
    }

    /**
     * 检查一次（阻塞，必须在后台线程调用），记下时间和取到的清单。
     * {@code manual} 为 true 时是用户点了“检查更新”：不考虑“不再提醒”，照实说有没有新版本。
     */
    public static Result check(Context c, String current, boolean manual) {
        Sources s = sources();
        if (s == null) {
            return Result.simple("failed", current);
        }
        Fetched f = fetch(s.urls, s.timeoutMs, s.maxBytes, "vvremote-android/" + current, s.debugOverride);
        SharedPreferences.Editor e = prefs(c).edit().putLong(KEY_LAST_CHECK, System.currentTimeMillis());
        if (!f.ok()) {
            e.putBoolean(KEY_LAST_OK, false).apply();
            AppLog.i("[更新] 没能检查新版本（" + joinErrors(f.errors) + "）");
            return Result.simple("failed", current);
        }
        e.putBoolean(KEY_LAST_OK, true).putString(KEY_MANIFEST, f.text).apply();
        Result r = decide(f.text, current, manual ? null : prefs(c).getString(KEY_IGNORED, ""));
        if (manual && r.available() && r.version != null
                && r.version.equals(prefs(c).getString(KEY_IGNORED, ""))) {
            // 用户主动检查又看到了这个版本：取消“不再提醒”，主界面的卡片会重新出现
            prefs(c).edit().putString(KEY_IGNORED, "").apply();
            AppLog.i("[更新] 用户主动检查到版本 " + r.version + "，取消对它的“不再提醒”");
        }
        onChecked(manual, r);
        AppLog.i("[更新] 检查完成（" + f.source + "）：当前 " + current + "，结果 " + r.kind
                + (r.version != null ? " " + r.version : ""));
        return r;
    }
}
