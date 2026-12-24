package com.vvremote.android.ui;

import android.Manifest;
import android.app.Activity;
import android.app.AlertDialog;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.os.Build;
import android.os.Bundle;
import android.text.Editable;
import android.text.TextWatcher;
import android.text.format.DateUtils;
import android.view.LayoutInflater;
import android.view.View;
import android.view.inputmethod.EditorInfo;
import android.widget.Button;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.PopupMenu;
import android.widget.TextView;
import android.widget.Toast;

import com.limelight.preferences.StreamSettings;
import com.vvremote.android.BuildConfig;
import com.vvremote.android.R;
import com.vvremote.android.link.AppLog;
import com.vvremote.android.link.JoinCode;
import com.vvremote.android.link.LogExporter;
import com.vvremote.android.link.RecentHosts;
import com.vvremote.android.link.UpdateCheck;
import com.vvremote.android.link.VvSettings;
import com.vvremote.android.session.ConnectionController;

import java.io.File;
import java.util.List;

/**
 * 入口：填服务器（第一次）、输入设备码连接、最近连接、菜单（服务器设置、高级串流设置、导出日志、关于）。
 * 窄屏一列，宽屏（≥840dp）两栏（见 layout-w840dp）。
 */
public class MainActivity extends Activity {
    /** 调试版专用的启动参数（发布版忽略），用于在模拟器上用 adb 自动化测试。 */
    private static final String DEBUG_SERVER = "vv_server";
    private static final String DEBUG_ACCESS_KEY = "vv_access_key";
    private static final String DEBUG_DEVICE_CODE = "vv_device_code";
    private static final String DEBUG_PAIRING_CODE = "vv_pairing_code";
    private static final String DEBUG_HOLD_STREAM = "vv_hold_stream";
    /** 调试版：由启动参数发起的连接“当作对方的副屏”。 */
    private static final String DEBUG_EXTEND = "vv_extend";
    /** 调试版：打开设置页，把这段文字放进“粘贴连接码”（相当于用户粘贴）。 */
    private static final String DEBUG_JOIN_CODE = "vv_join_code";
    /** 调试版：把这段文字放到剪贴板（用来测“粘贴”按钮）。 */
    private static final String DEBUG_SET_CLIPBOARD = "vv_set_clipboard";
    /** 调试版：打开设置页并“扫码”，扫的是 files/ 下的这张图片（不用摄像头）。 */
    private static final String DEBUG_SCAN_IMAGE = "vv_scan_image";
    /** 调试版：打开某一页（server、add_device）。 */
    private static final String DEBUG_OPEN = "vv_open";
    /** 调试版：替换新版本清单的地址（逗号分隔，可以是 http://10.0.2.2:端口/…），并立刻检查一次。 */
    private static final String DEBUG_UPDATE_SOURCE = "vv_update_source";
    /** 调试版：隧道就绪、对方说可以用之后，自动打开麦克风录这么多秒再关（不打开画面也能测麦克风）。 */
    private static final String DEBUG_MIC_TEST = "vv_mic_test";
    /** 调试版：本进程里之后的每次连接都停在打开画面之前（由 vv_hold_stream 打开）。 */
    private static boolean debugHoldAll;
    /** 正在后台检查新版本（免得重复检查）。 */
    private static volatile boolean updateChecking;
    /** 下次打开时不管到没到时间都检查一次（调试版指定了测试地址时）。 */
    private static boolean forceUpdateCheck;
    /** 卡片上正在显示的新版本。 */
    private UpdateCheck.Result shownUpdate;

    private VvSettings settings;
    private RecentHosts recent;
    private EditText deviceCode;
    private boolean formatting;

    /** 申请通知权限的请求码。 */
    private static final int REQ_NOTIFICATIONS = 1;
    private static final String STATE_CONNECT_CODE = "pending_connect_code";
    private static final String STATE_CONNECT_HOLD = "pending_connect_hold";
    private static final String STATE_CONNECT_EXTEND = "pending_connect_extend";

    /** 等用户回答通知权限的对话框，回答之后（不管允不允许）再发起的连接。 */
    private static final class PendingConnect {
        String code;
        String pairingCode;
        boolean hold;
        boolean extend;
    }

    private PendingConnect pendingConnect;
    /** 发出申请之后，窗口失去过焦点（对话框确实出来过）。 */
    private boolean permissionDialogShown;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        settings = new VvSettings(this);
        recent = new RecentHosts(this);
        buildUi();
        if (savedInstanceState != null && savedInstanceState.getString(STATE_CONNECT_CODE) != null) {
            // 权限对话框还开着时界面被重建（例如系统切换了深色）：回答之后仍要接着连
            pendingConnect = new PendingConnect();
            pendingConnect.code = savedInstanceState.getString(STATE_CONNECT_CODE);
            pendingConnect.hold = savedInstanceState.getBoolean(STATE_CONNECT_HOLD);
            pendingConnect.extend = savedInstanceState.getBoolean(STATE_CONNECT_EXTEND);
            permissionDialogShown = true;
        }
        handleDebugIntent(getIntent());
    }

    @Override
    protected void onSaveInstanceState(Bundle out) {
        super.onSaveInstanceState(out);
        if (pendingConnect != null) {
            out.putString(STATE_CONNECT_CODE, pendingConnect.code);
            out.putBoolean(STATE_CONNECT_HOLD, pendingConnect.hold);
            out.putBoolean(STATE_CONNECT_EXTEND, pendingConnect.extend);
        }
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        handleDebugIntent(intent);
    }

    @Override
    public void onConfigurationChanged(android.content.res.Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        // 横竖屏切换时换用对应的布局（窄屏一列 / 宽屏两栏），保留已输入的设备码和“当作对方的副屏”的勾选
        String typed = deviceCode != null ? deviceCode.getText().toString() : "";
        android.widget.CheckBox old = findViewById(R.id.extend_display);
        boolean extend = old != null && old.isChecked();
        buildUi();
        ((android.widget.CheckBox) findViewById(R.id.extend_display)).setChecked(extend);
        deviceCode.setText(typed);
        deviceCode.setSelection(deviceCode.getText().length());
        refresh();
    }

    private void buildUi() {
        setContentView(R.layout.activity_main);
        Ui.applyInsets(findViewById(R.id.root));
        Ui.header(this, getString(R.string.app_name), false);
        View menu = findViewById(R.id.header_menu);
        menu.setVisibility(View.VISIBLE);
        menu.setOnClickListener(this::showMenu);

        deviceCode = findViewById(R.id.device_code);
        // 输入框是数字键盘，但要允许粘贴整段文字（连接码、“设备码：123 456 789”这种）：
        // 默认的数字输入法过滤器会把字母直接丢掉，这里换成不过滤的，由下面统一处理。
        deviceCode.setKeyListener(new android.text.method.DigitsKeyListener() {
            @Override
            public int getInputType() {
                return android.text.InputType.TYPE_CLASS_NUMBER;
            }

            @Override
            public CharSequence filter(CharSequence source, int start, int end, android.text.Spanned dest,
                                       int dstart, int dend) {
                return null; // 不过滤
            }
        });
        // 输入框里已有的文字对象还挂着布局里那个数字过滤器：重新设一次过滤器，换成上面这个
        deviceCode.setFilters(deviceCode.getFilters());
        deviceCode.addTextChangedListener(new TextWatcher() {
            @Override public void beforeTextChanged(CharSequence s, int st, int c, int a) {}
            @Override public void onTextChanged(CharSequence s, int st, int b, int c) {}

            @Override
            public void afterTextChanged(Editable s) {
                if (formatting) {
                    return;
                }
                String text = s.toString();
                if (ServerActivity.mayBeJoinCode(text) && !JoinCode.parse(text).isNotJoinCode()) {
                    // 粘贴的是连接码：清空设备码框，转到服务器设置去确认
                    formatting = true;
                    s.clear();
                    formatting = false;
                    AppLog.i("设备码框里粘贴了连接码，转到服务器设置");
                    Toast.makeText(MainActivity.this, "这是一个连接码（用来设置服务器），已经转到服务器设置里了",
                            Toast.LENGTH_LONG).show();
                    startActivity(new Intent(MainActivity.this, ServerActivity.class)
                            .putExtra(ServerActivity.EXTRA_JOIN_TEXT, text));
                    return;
                }
                String f = VvSettings.formatDeviceCode(text);
                if (f.length() > 11) {
                    f = f.substring(0, 11); // 9 位数字加两个空格
                }
                if (!f.equals(s.toString())) {
                    formatting = true;
                    s.replace(0, s.length(), f);
                    formatting = false;
                }
            }
        });
        deviceCode.setOnEditorActionListener((v, actionId, event) -> {
            if (actionId == EditorInfo.IME_ACTION_GO || actionId == EditorInfo.IME_ACTION_DONE) {
                onConnectClicked();
                return true;
            }
            return false;
        });
        findViewById(R.id.connect_button).setOnClickListener(v -> onConnectClicked());
        ((android.widget.CheckBox) findViewById(R.id.extend_display)).setOnCheckedChangeListener(
                (b, checked) -> findViewById(R.id.extend_help).setVisibility(checked ? View.VISIBLE : View.GONE));
        findViewById(R.id.setup_scan).setOnClickListener(v ->
                startActivity(ServerActivity.intent(this, ServerActivity.MODE_SCAN)));
        findViewById(R.id.setup_paste).setOnClickListener(v ->
                startActivity(ServerActivity.intent(this, ServerActivity.MODE_PASTE)));
        findViewById(R.id.setup_manual).setOnClickListener(v ->
                startActivity(ServerActivity.intent(this, ServerActivity.MODE_MANUAL)));
        findViewById(R.id.server_summary).setOnClickListener(v -> showServerDialog());
        findViewById(R.id.active_session_button).setOnClickListener(v ->
                startActivity(new Intent(this, ConnectActivity.class)));
        findViewById(R.id.update_download).setOnClickListener(v -> openDownloadPage());
        findViewById(R.id.update_ignore).setOnClickListener(v -> {
            if (shownUpdate != null) {
                UpdateCheck.ignore(this, shownUpdate.version);
            }
            showUpdate(null);
        });
        findViewById(R.id.update_close).setOnClickListener(v -> {
            if (shownUpdate != null) {
                UpdateCheck.closeForNow(shownUpdate.version);
            }
            showUpdate(null);
        });
        showUpdate(shownUpdate);
    }

    @Override
    protected void onResume() {
        super.onResume();
        refresh();
        // 新版本提醒：先按上次取到的清单显示（不联网），到时间了再在后台检查一次。
        showUpdate(UpdateCheck.cached(this, BuildConfig.VERSION_NAME));
        maybeCheckUpdate();
    }

    // ------------------------------------------------------------ 新版本提醒

    /** 自动检查：开关开着、距上次检查超过 24 小时（上次失败则 6 小时）时，在后台查一次。 */
    private void maybeCheckUpdate() {
        UpdateCheck.Sources s = UpdateCheck.sources();
        if (s == null || updateChecking) {
            return;
        }
        boolean force = forceUpdateCheck;
        forceUpdateCheck = false;
        if (!force && !UpdateCheck.isDue(this, s.intervalMs)) {
            return;
        }
        runUpdateCheck(false);
    }

    /** 在后台检查一次；manual 为 true 时（菜单里的“检查更新”）把结果用一句话告诉用户。 */
    private void runUpdateCheck(boolean manual) {
        if (updateChecking) {
            if (manual) {
                Toast.makeText(this, "正在检查新版本…", Toast.LENGTH_SHORT).show();
            }
            return;
        }
        updateChecking = true;
        if (manual) {
            Toast.makeText(this, "正在检查新版本…", Toast.LENGTH_SHORT).show();
        }
        android.content.Context app = getApplicationContext();
        new Thread(() -> {
            UpdateCheck.Result r;
            try {
                r = UpdateCheck.check(app, BuildConfig.VERSION_NAME, manual);
            } finally {
                updateChecking = false;
            }
            UpdateCheck.Result shown = r;
            runOnUiThread(() -> {
                if (isFinishing() || isDestroyed()) {
                    return;
                }
                if (manual) {
                    Toast.makeText(this, shown.line(), Toast.LENGTH_LONG).show();
                }
                if (shown.available()) {
                    showUpdate(shown);
                } else if (!"failed".equals(shown.kind)) {
                    showUpdate(UpdateCheck.cached(this, BuildConfig.VERSION_NAME));
                }
            });
        }, "vv-update-check").start();
    }

    /** 显示（或隐藏）主界面顶部的“有新版本”卡片。 */
    private void showUpdate(UpdateCheck.Result r) {
        View card = findViewById(R.id.update_card);
        if (card == null) {
            return;
        }
        boolean show = r != null && r.available() && r.version != null && !UpdateCheck.isClosedForNow(r.version);
        shownUpdate = show ? r : null;
        card.setVisibility(show ? View.VISIBLE : View.GONE);
        findViewById(R.id.update_gap).setVisibility(show ? View.VISIBLE : View.GONE);
        if (!show) {
            return;
        }
        ((TextView) findViewById(R.id.update_title)).setText(r.title);
        TextView msg = findViewById(R.id.update_message);
        msg.setText(r.message);
        msg.setTextColor(Ui.color(this, r.belowMin ? R.color.vv_warning : R.color.vv_text_secondary));
    }

    /** “去下载”：用浏览器打开固定的下载页（Rust 里写死的地址，绝不用清单里的网址）。没有浏览器时复制地址。 */
    private void openDownloadPage() {
        UpdateCheck.Sources s = UpdateCheck.sources();
        if (s == null) {
            return;
        }
        AppLog.i("[更新] 打开下载页 " + s.downloadPage);
        try {
            startActivity(new Intent(Intent.ACTION_VIEW, android.net.Uri.parse(s.downloadPage))
                    .addCategory(Intent.CATEGORY_BROWSABLE));
        } catch (android.content.ActivityNotFoundException e) {
            android.content.ClipboardManager cm =
                    (android.content.ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
            cm.setPrimaryClip(android.content.ClipData.newPlainText("下载地址", s.downloadPage));
            Toast.makeText(this, "没有找到浏览器，已复制下载地址：" + s.downloadPage, Toast.LENGTH_LONG).show();
        }
    }

    private void refresh() {
        boolean configured = settings.isConfigured();
        findViewById(R.id.setup_card).setVisibility(configured ? View.GONE : View.VISIBLE);
        findViewById(R.id.connect_card).setVisibility(configured ? View.VISIBLE : View.GONE);

        ConnectionController c = ConnectionController.get(this);
        View active = findViewById(R.id.active_session);
        if (c.isActive()) {
            active.setVisibility(View.VISIBLE);
            ((TextView) findViewById(R.id.active_session_text)).setText("正在连接 " + c.displayName());
        } else {
            active.setVisibility(View.GONE);
        }

        TextView summary = findViewById(R.id.server_summary);
        summary.setText(configured
                ? ServerActivity.currentServerText(settings) + "　点此修改"
                : "还没有设置服务器");

        LinearLayout list = findViewById(R.id.recent_list);
        list.removeAllViews();
        List<RecentHosts.Entry> entries = recent.list();
        findViewById(R.id.recent_empty).setVisibility(entries.isEmpty() ? View.VISIBLE : View.GONE);
        findViewById(R.id.recent_hint).setVisibility(entries.isEmpty() ? View.GONE : View.VISIBLE);
        LayoutInflater inf = LayoutInflater.from(this);
        for (RecentHosts.Entry e : entries) {
            View item = inf.inflate(R.layout.vv_item_recent, list, false);
            String code = VvSettings.formatDeviceCode(e.deviceCode);
            ((TextView) item.findViewById(R.id.recent_name)).setText(e.hostName.isEmpty() ? code : e.hostName);
            CharSequence when = DateUtils.getRelativeTimeSpanString(e.lastConnectedMs, System.currentTimeMillis(),
                    DateUtils.MINUTE_IN_MILLIS);
            ((TextView) item.findViewById(R.id.recent_detail)).setText("设备码 " + code + " · 上次连接 " + when);
            item.setOnClickListener(v -> connect(e.deviceCode, null, false, takeExtend()));
            item.setOnLongClickListener(v -> {
                new AlertDialog.Builder(this, R.style.VvDialog)
                        .setTitle("从列表中移除？")
                        .setMessage((e.hostName.isEmpty() ? code : e.hostName)
                                + "\n\n只是从这个列表里去掉。再连接时如果对方仍信任本机，不需要配对码。")
                        .setPositiveButton("移除", (d, w) -> {
                            recent.remove(e.deviceCode);
                            refresh();
                        })
                        .setNegativeButton("取消", null)
                        .show();
                return true;
            });
            list.addView(item);
        }
    }

    private void onConnectClicked() {
        String code = VvSettings.normalizeDeviceCode(deviceCode.getText().toString());
        if (code.length() != 9) {
            deviceCode.setError("设备码是 9 位数字");
            return;
        }
        connect(code, null, false, takeExtend());
    }

    /** “当作对方的副屏”勾上了没有；只影响这一次连接，读完就取消勾选。 */
    private boolean takeExtend() {
        android.widget.CheckBox b = findViewById(R.id.extend_display);
        if (b == null) {
            return false;
        }
        boolean on = b.isChecked();
        b.setChecked(false);
        return on;
    }

    private void connect(String code, String pairingCode, boolean hold, boolean extend) {
        if (!settings.isConfigured()) {
            showServerDialog();
            return;
        }
        if (pendingConnect != null) {
            return; // 权限对话框已经弹出来了（连点两下）：等它的结果
        }
        if (needNotificationPermission()) {
            // 先等用户回答再打开连接页：同时打开的话，对话框会被连接页和远程画面压在下面，用户看不到。
            pendingConnect = new PendingConnect();
            pendingConnect.code = code;
            pendingConnect.pairingCode = pairingCode;
            pendingConnect.hold = hold;
            pendingConnect.extend = extend;
            permissionDialogShown = false;
            requestPermissions(new String[]{Manifest.permission.POST_NOTIFICATIONS}, REQ_NOTIFICATIONS);
            return;
        }
        startConnect(code, pairingCode, hold, extend);
    }

    private void startConnect(String code, String pairingCode, boolean hold, boolean extend) {
        ConnectionController.get(this).connect(this, code, pairingCode, hold || debugHoldAll, extend);
        startActivity(new Intent(this, ConnectActivity.class));
    }

    /** Android 13 起显示通知要用户允许（连接期间的前台服务通知）。拒绝了也照常连接。 */
    private boolean needNotificationPermission() {
        return Build.VERSION.SDK_INT >= 33
                && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED;
    }

    /** 权限的事有结果了：接着连（没有等着的连接时什么也不做）。 */
    private void continuePendingConnect() {
        PendingConnect p = pendingConnect;
        pendingConnect = null;
        if (p != null) {
            startConnect(p.code, p.pairingCode, p.hold, p.extend);
        }
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(requestCode, permissions, results);
        if (requestCode == REQ_NOTIFICATIONS) {
            // 允许、拒绝、被打断（结果为空）都接着连：通知只影响通知栏里的“断开”
            AppLog.i("通知权限：" + (results.length == 0 ? "没有回答"
                    : results[0] == PackageManager.PERMISSION_GRANTED ? "允许" : "拒绝"));
            continuePendingConnect();
        }
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        // 兜底：对话框已经不在了（窗口重新拿到焦点）却没有收到结果时也接着连，免得“连接”按不动。
        // 正常情况下结果先到，这里没有等着的连接。
        if (!hasFocus) {
            permissionDialogShown = pendingConnect != null;
        } else if (permissionDialogShown) {
            permissionDialogShown = false;
            continuePendingConnect();
        }
    }

    private void showMenu(View anchor) {
        PopupMenu m = new PopupMenu(this, anchor);
        if (settings.isConfigured()) {
            m.getMenu().add(0, 5, 0, "添加设备（给别的设备连接码）");
        }
        m.getMenu().add(0, 1, 0, "服务器与本机设置");
        m.getMenu().add(0, 2, 0, getString(R.string.advanced_settings));
        m.getMenu().add(0, 3, 0, "导出日志");
        m.getMenu().add(0, 6, 0, "检查更新");
        m.getMenu().add(0, 4, 0, "关于");
        m.setOnMenuItemClickListener(item -> {
            switch (item.getItemId()) {
                case 1:
                    showServerDialog();
                    return true;
                case 2:
                    startActivity(new Intent(this, StreamSettings.class));
                    return true;
                case 3:
                    exportLogs();
                    return true;
                case 4:
                    startActivity(new Intent(this, AboutActivity.class));
                    return true;
                case 5:
                    startActivity(new Intent(this, AddDeviceActivity.class));
                    return true;
                case 6:
                    runUpdateCheck(true);
                    return true;
                default:
                    return false;
            }
        });
        m.show();
    }

    private void exportLogs() {
        Toast.makeText(this, "正在打包日志…", Toast.LENGTH_SHORT).show();
        new Thread(() -> {
            try {
                File zip = LogExporter.export(this, BuildConfig.VERSION_NAME + "（" + BuildConfig.VERSION_CODE + "）");
                runOnUiThread(() -> LogExporter.share(this, zip));
            } catch (Exception e) {
                AppLog.e("导出日志失败", e);
                runOnUiThread(() -> Toast.makeText(this, "导出日志失败：" + e.getMessage(), Toast.LENGTH_LONG).show());
            }
        }, "vv-export-logs").start();
    }

    private void showServerDialog() {
        startActivity(ServerActivity.intent(this, null));
    }

    /** 调试版：adb 带参数启动时自动填服务器、发起连接（发布版不处理这些参数）。 */
    private void handleDebugIntent(Intent i) {
        if (!BuildConfig.DEBUG || i == null || i.getExtras() == null) {
            return;
        }
        if (i.hasExtra(DEBUG_SERVER)) {
            settings.saveServer(i.getStringExtra(DEBUG_SERVER), i.getStringExtra(DEBUG_ACCESS_KEY));
            AppLog.i("[调试] 由启动参数设置了服务器");
        }
        String updateSource = i.getStringExtra(DEBUG_UPDATE_SOURCE);
        if (updateSource != null) {
            UpdateCheck.setDebugSources(updateSource);
            forceUpdateCheck = true; // onResume 里立刻检查一次（onNewIntent 之后也会走 onResume）
        }
        if (i.hasExtra(DEBUG_MIC_TEST)) {
            ConnectionController.debugMicTestSecs = i.getIntExtra(DEBUG_MIC_TEST, 0);
            AppLog.i("[调试] 之后的连接在隧道就绪后自动开麦克风 " + ConnectionController.debugMicTestSecs + " 秒");
        }
        if (i.getBooleanExtra(DEBUG_HOLD_STREAM, false)) {
            debugHoldAll = true;
            AppLog.i("[调试] 之后的连接都停在打开画面之前");
        }
        String clip = i.getStringExtra(DEBUG_SET_CLIPBOARD);
        if (clip != null) {
            android.content.ClipboardManager cm =
                    (android.content.ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
            cm.setPrimaryClip(android.content.ClipData.newPlainText("调试", clip));
            AppLog.i("[调试] 由启动参数设置了剪贴板");
        }
        String join = i.getStringExtra(DEBUG_JOIN_CODE);
        if (join != null) {
            startActivity(new Intent(this, ServerActivity.class).putExtra(ServerActivity.EXTRA_JOIN_TEXT, join));
        }
        String scanImage = i.getStringExtra(DEBUG_SCAN_IMAGE);
        if (scanImage != null) {
            startActivity(ServerActivity.intent(this, ServerActivity.MODE_SCAN)
                    .putExtra(ServerActivity.EXTRA_DEBUG_SCAN_IMAGE, scanImage));
        }
        String open = i.getStringExtra(DEBUG_OPEN);
        if ("server".equals(open)) {
            startActivity(ServerActivity.intent(this, i.getStringExtra("vv_mode")));
        } else if ("add_device".equals(open)) {
            startActivity(new Intent(this, AddDeviceActivity.class));
        }
        String code = i.getStringExtra(DEBUG_DEVICE_CODE);
        if (code != null) {
            AppLog.i("[调试] 由启动参数发起连接");
            connect(code, i.getStringExtra(DEBUG_PAIRING_CODE), i.getBooleanExtra(DEBUG_HOLD_STREAM, false),
                    i.getBooleanExtra(DEBUG_EXTEND, false));
        }
        setIntent(new Intent(i).replaceExtras((Bundle) null));
    }
}
