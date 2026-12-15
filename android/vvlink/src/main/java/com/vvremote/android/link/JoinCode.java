package com.vvremote.android.link;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/**
 * 连接码：一串以 VV1 开头的文字（或它的二维码），里面是服务器的候选地址、访问密钥和服务器名称。
 * 解析和生成都交给 Rust（{@link VvBridge#nativeParseJoinCode}、{@link VvBridge#nativeMakeJoinCode}），
 * 这里只读写 JSON，不在 Java 里重写格式。连接码里有访问密钥：不要把它写进日志（{@link Redactor} 兜底遮盖）。
 */
public final class JoinCode {
    /** 解析或生成的结果。 */
    public static final class Result {
        public final boolean ok;
        /** 失败时的稳定代码（empty、not_join_code、damaged、newer_version、too_long、no_server、invalid、internal）。 */
        public final String code;
        /** 失败时给用户看的中文原因（Rust 给的，原样显示）。 */
        public final String message;
        /** 解析成功时：候选地址（按优先顺序，至少一个）。 */
        public final List<String> servers;
        /** 解析成功时：访问密钥，没有时为 null。 */
        public final String accessKey;
        /** 解析成功时：服务器名称，没有时为 null。 */
        public final String name;
        /** 生成成功时：连接码。 */
        public final String joinCode;

        private Result(boolean ok, String code, String message, List<String> servers, String accessKey,
                       String name, String joinCode) {
            this.ok = ok;
            this.code = code;
            this.message = message;
            this.servers = servers;
            this.accessKey = accessKey;
            this.name = name;
            this.joinCode = joinCode;
        }

        static Result error(String code, String message) {
            return new Result(false, code, message, Collections.emptyList(), null, null, null);
        }

        /** 用户粘贴的是不是“看起来就不是连接码”的东西（什么都没填、或者明显是别的文字）。 */
        public boolean isNotJoinCode() {
            return !ok && ("empty".equals(code) || "not_join_code".equals(code));
        }

        /** 一句话说明识别出的服务器，例如“「书房电脑」的服务器，2 个地址，带访问密钥”。 */
        public String describe() {
            String who = name != null ? "「" + name + "」的服务器" : "一台服务器";
            return who + "，" + servers.size() + " 个地址" + (accessKey != null ? "，带访问密钥" : "");
        }
    }

    private JoinCode() {}

    /** 解析连接码。{@code text} 可以是整段粘贴的文字（前后带说明文字也行），也可以是扫码结果。 */
    public static Result parse(String text) {
        String json;
        try {
            json = VvBridge.nativeParseJoinCode(text == null ? "" : text);
        } catch (Throwable t) { // UnsatisfiedLinkError 等：不让界面崩
            AppLog.e("解析连接码时出了意外", t);
            json = null;
        }
        if (json == null) {
            return Result.error("internal", "识别连接码时出了意外，请再试一次。如果一直这样，请在菜单里导出日志发给开发者。");
        }
        try {
            JSONObject o = new JSONObject(json);
            if (!o.optBoolean("ok")) {
                return Result.error(o.optString("code", "invalid"), o.optString("message", "连接码不对。"));
            }
            List<String> servers = new ArrayList<>();
            JSONArray a = o.optJSONArray("servers");
            if (a != null) {
                for (int i = 0; i < a.length(); i++) {
                    String s = a.optString(i, "").trim();
                    if (!s.isEmpty()) {
                        servers.add(s);
                    }
                }
            }
            if (servers.isEmpty()) {
                return Result.error("no_server", "这个连接码里没有服务器地址，请让对方重新生成一个。");
            }
            String key = optNonEmpty(o, "access_key");
            Redactor.add(key);
            return new Result(true, null, null, Collections.unmodifiableList(servers), key, optNonEmpty(o, "name"),
                    null);
        } catch (JSONException e) {
            AppLog.e("连接码的解析结果格式不对", e);
            return Result.error("internal", "识别连接码时出了意外，请再试一次。");
        }
    }

    /** 用服务器设置生成连接码（“添加设备”）。本机回环地址会被去掉；一个可用的地址都没有时失败。 */
    public static Result make(List<String> servers, String accessKey, String name) {
        String json;
        try {
            JSONObject req = new JSONObject();
            req.put("servers", new JSONArray(servers));
            req.put("access_key", accessKey == null || accessKey.trim().isEmpty() ? JSONObject.NULL : accessKey.trim());
            req.put("name", name == null || name.trim().isEmpty() ? JSONObject.NULL : name.trim());
            json = VvBridge.nativeMakeJoinCode(req.toString());
        } catch (Throwable t) {
            AppLog.e("生成连接码时出了意外", t);
            json = null;
        }
        if (json == null) {
            return Result.error("internal", "生成连接码时出了意外，请再试一次。");
        }
        try {
            JSONObject o = new JSONObject(json);
            if (!o.optBoolean("ok")) {
                return Result.error(o.optString("code", "invalid"), o.optString("message", "生成不了连接码。"));
            }
            return new Result(true, null, null, Collections.emptyList(), null, null, o.getString("join_code"));
        } catch (JSONException e) {
            AppLog.e("生成连接码的结果格式不对", e);
            return Result.error("internal", "生成连接码时出了意外，请再试一次。");
        }
    }

    private static String optNonEmpty(JSONObject o, String key) {
        if (o.isNull(key)) {
            return null;
        }
        String v = o.optString(key, "").trim();
        return v.isEmpty() ? null : v;
    }
}
