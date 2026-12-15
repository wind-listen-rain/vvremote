package com.vvremote.android.link;

import android.content.Context;
import android.content.SharedPreferences;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.List;

/**
 * 最近连接过的电脑（设备码、对方名称、上次连接时间），最多 20 台，存在应用私有的 SharedPreferences 里。
 * 是否已配对由 Rust 记在数据目录里（已配对的再次连接不需要任何码），这里只为界面显示。
 */
public final class RecentHosts {
    private static final String PREFS = "vv_recent";
    private static final String KEY = "hosts";
    private static final int MAX = 20;

    public static final class Entry {
        public final String deviceCode;
        public final String hostName;
        public final long lastConnectedMs;

        Entry(String deviceCode, String hostName, long lastConnectedMs) {
            this.deviceCode = deviceCode;
            this.hostName = hostName;
            this.lastConnectedMs = lastConnectedMs;
        }
    }

    private final SharedPreferences prefs;

    public RecentHosts(Context context) {
        prefs = context.getApplicationContext().getSharedPreferences(PREFS, Context.MODE_PRIVATE);
    }

    public synchronized List<Entry> list() {
        List<Entry> out = new ArrayList<>();
        try {
            JSONArray a = new JSONArray(prefs.getString(KEY, "[]"));
            for (int i = 0; i < a.length(); i++) {
                JSONObject o = a.getJSONObject(i);
                out.add(new Entry(o.optString("code"), o.optString("name"), o.optLong("time")));
            }
        } catch (JSONException e) {
            AppLog.w("最近连接列表损坏，已忽略", e);
        }
        return out;
    }

    /** 记一次成功连接（放到最前面）。 */
    public synchronized void touch(String deviceCode, String hostName) {
        String code = VvSettings.normalizeDeviceCode(deviceCode);
        if (code.isEmpty()) {
            return;
        }
        List<Entry> all = list();
        String name = hostName;
        for (int i = all.size() - 1; i >= 0; i--) {
            if (all.get(i).deviceCode.equals(code)) {
                if (name == null || name.isEmpty()) {
                    name = all.get(i).hostName;
                }
                all.remove(i);
            }
        }
        all.add(0, new Entry(code, name == null ? "" : name, System.currentTimeMillis()));
        save(all);
    }

    public synchronized void remove(String deviceCode) {
        List<Entry> all = list();
        for (int i = all.size() - 1; i >= 0; i--) {
            if (all.get(i).deviceCode.equals(deviceCode)) {
                all.remove(i);
            }
        }
        save(all);
    }

    private void save(List<Entry> all) {
        JSONArray a = new JSONArray();
        for (int i = 0; i < all.size() && i < MAX; i++) {
            Entry e = all.get(i);
            try {
                a.put(new JSONObject().put("code", e.deviceCode).put("name", e.hostName).put("time", e.lastConnectedMs));
            } catch (JSONException ignored) {
                // 不会发生
            }
        }
        prefs.edit().putString(KEY, a.toString()).apply();
    }
}
