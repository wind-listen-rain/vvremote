package com.vvremote.android.ui;

import android.Manifest;
import android.app.Activity;
import android.app.AlertDialog;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.provider.Settings;
import android.text.Editable;
import android.text.InputType;
import android.text.TextWatcher;
import android.view.View;
import android.widget.Button;
import android.widget.CheckBox;
import android.widget.EditText;
import android.widget.RadioButton;
import android.widget.RadioGroup;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import com.vvremote.android.BuildConfig;
import com.vvremote.android.R;
import com.vvremote.android.link.AppLog;
import com.vvremote.android.link.JoinCode;
import com.vvremote.android.link.UpdateCheck;
import com.vvremote.android.link.VvSettings;
import com.vvremote.android.session.ScreenInfo;

import java.util.List;

/**
 * 服务器与本机设置。服务器三选一（与电脑版的“我有连接码 / 手动填写”同一套说法）：
 * <ul>
 *   <li>扫二维码（平板上的首选）：打开 {@link ScanActivity}，扫到的连接码放进“粘贴连接码”里让用户确认；</li>
 *   <li>粘贴连接码：输入框 + “粘贴”按钮（不自动读剪贴板），边输边识别，确认后保存；</li>
 *   <li>手动填写：原来的地址和访问密钥。把连接码粘进地址框也会被认出来，转到“粘贴连接码”。</li>
 * </ul>
 * 解析一律走 Rust（{@link JoinCode#parse}）。本机名称和最高码率离开页面时自动保存。
 */
public class ServerActivity extends Activity {
    /** 打开时选中哪一种：{@link #MODE_SCAN}（并直接打开扫码）、{@link #MODE_PASTE}、{@link #MODE_MANUAL}。 */
    public static final String EXTRA_MODE = "mode";
    /** 预先放进“粘贴连接码”里的文字（主界面的设备码框里粘贴了连接码时）。 */
    public static final String EXTRA_JOIN_TEXT = "join_text";
    /** 调试版：扫码界面改为识别这张图片（应用私有目录下的文件名）。 */
    public static final String EXTRA_DEBUG_SCAN_IMAGE = "vv_scan_image";

    public static final String MODE_SCAN = "scan";
    public static final String MODE_PASTE = "paste";
    public static final String MODE_MANUAL = "manual";

    private static final int REQ_CAMERA = 11;
    private static final int REQ_SCAN = 12;
    private static final String STATE_CHOICE = "choice";

    private VvSettings settings;
    private String choice;
    private EditText joinInput;
    private TextView joinStatus;
    private Button joinUse;
    private EditText server;
    private EditText accessKey;
    private EditText deviceName;
    private EditText maxMbps;
    private RadioGroup maxFps;
    private JoinCode.Result recognized;
    private boolean movingJoinCode;
    private String debugScanImage;

    /** 打开设置页。{@code mode} 可为 null（已配置时不预选；没配置时选“扫二维码”但不自动打开摄像头）。 */
    public static Intent intent(Context c, String mode) {
        Intent i = new Intent(c, ServerActivity.class);
        if (mode != null) {
            i.putExtra(EXTRA_MODE, mode);
        }
        return i;
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        settings = new VvSettings(this);
        setContentView(R.layout.activity_server);
        Ui.applyInsets(findViewById(R.id.root));
        Ui.header(this, "服务器与本机设置", true);

        joinInput = findViewById(R.id.join_input);
        joinStatus = findViewById(R.id.join_status);
        joinUse = findViewById(R.id.join_use);
        server = findViewById(R.id.server);
        accessKey = findViewById(R.id.access_key);
        deviceName = findViewById(R.id.device_name);
        maxMbps = findViewById(R.id.max_mbps);
        maxFps = findViewById(R.id.max_fps);

        findViewById(R.id.choice_scan).setOnClickListener(v -> select(MODE_SCAN));
        findViewById(R.id.choice_paste).setOnClickListener(v -> select(MODE_PASTE));
        findViewById(R.id.choice_manual).setOnClickListener(v -> select(MODE_MANUAL));
        findViewById(R.id.scan_button).setOnClickListener(v -> startScan());
        findViewById(R.id.paste_button).setOnClickListener(v -> pasteFromClipboard());
        joinUse.setOnClickListener(v -> useJoinCode());
        findViewById(R.id.manual_save).setOnClickListener(v -> saveManual());

        joinInput.addTextChangedListener(new SimpleWatcher(this::recognize));
        server.addTextChangedListener(new SimpleWatcher(this::checkServerFieldForJoinCode));

        CheckBox show = findViewById(R.id.show_key);
        show.setOnCheckedChangeListener((b, on) -> {
            accessKey.setInputType(InputType.TYPE_CLASS_TEXT | (on
                    ? InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
                    : InputType.TYPE_TEXT_VARIATION_PASSWORD));
            accessKey.setSelection(accessKey.getText().length());
        });

        // 手动填写那一项先填上现在的设置（只有一个地址、没有名称时才是手动填的；连接码的多个地址不往这里摆）。
        List<String> current = settings.servers();
        if (current.size() == 1 && settings.serverName().isEmpty()) {
            server.setText(current.get(0));
            accessKey.setText(settings.accessKey());
        }
        deviceName.setText(settings.customDeviceName());
        deviceName.setHint(settings.systemDeviceName());
        maxMbps.setText(String.valueOf(settings.maxMbps()));
        setupMaxFps();
        setupUpdate();
        showCurrent();

        Intent in = getIntent();
        String mode = in.getStringExtra(EXTRA_MODE);
        String text = in.getStringExtra(EXTRA_JOIN_TEXT);
        debugScanImage = in.getStringExtra(EXTRA_DEBUG_SCAN_IMAGE);
        if (savedInstanceState != null) {
            select(savedInstanceState.getString(STATE_CHOICE));
        } else if (text != null) {
            select(MODE_PASTE);
            joinInput.setText(text);
        } else if (mode != null) {
            select(mode);
            if (MODE_SCAN.equals(mode)) {
                startScan();
            }
        } else if (!settings.isConfigured()) {
            select(MODE_SCAN);
        } else {
            select(null);
        }
    }

    @Override
    protected void onSaveInstanceState(Bundle out) {
        super.onSaveInstanceState(out);
        out.putString(STATE_CHOICE, choice);
    }

    @Override
    protected void onPause() {
        super.onPause();
        saveLocal();
    }

    /** 本机名称、最高码率：离开页面时自动保存。 */
    private void saveLocal() {
        int mbps;
        try {
            mbps = Integer.parseInt(maxMbps.getText().toString().trim());
        } catch (NumberFormatException e) {
            mbps = VvSettings.DEFAULT_MAX_MBPS;
        }
        String name = deviceName.getText().toString().trim();
        int fps = maxFps.getCheckedRadioButtonId() == R.id.fps_120 ? 120 : 60;
        if (!name.equals(settings.customDeviceName()) || mbps != settings.maxMbps()
                || fps != settings.maxFps()) {
            settings.saveDeviceName(name);
            settings.saveMaxMbps(mbps);
            settings.saveMaxFps(fps);
            AppLog.i("本机设置已保存：最高码率 " + settings.maxMbps() + " Mbps，最高帧率 " + settings.maxFps());
        }
    }

    /** 新版本检查：自动检查的开关（改了立刻保存）、“检查更新”按钮和结果。 */
    private void setupUpdate() {
        CheckBox auto = findViewById(R.id.auto_update);
        auto.setChecked(UpdateCheck.autoEnabled(this));
        auto.setOnCheckedChangeListener((b, on) -> {
            UpdateCheck.setAutoEnabled(this, on);
            AppLog.i("[更新] 自动检查新版本：" + (on ? "开" : "关"));
        });
        TextView status = findViewById(R.id.update_status);
        status.setText("当前版本 " + BuildConfig.VERSION_NAME);
        Button check = findViewById(R.id.check_update);
        check.setOnClickListener(v -> {
            check.setEnabled(false);
            status.setText("正在检查…");
            android.content.Context app = getApplicationContext();
            new Thread(() -> {
                UpdateCheck.Result r = UpdateCheck.check(app, BuildConfig.VERSION_NAME, true);
                runOnUiThread(() -> {
                    check.setEnabled(true);
                    status.setText(r.available() || "ignored".equals(r.kind)
                            ? r.line() + "（回到主界面可以去下载）" : r.line());
                });
            }, "vv-update-check").start();
        });
    }

    /** 最高帧率：60（默认）或 120；屏幕刷新率不到 120 Hz 时 120 不能选。 */
    private void setupMaxFps() {
        float hz = ScreenInfo.of(this).refreshHz;
        boolean can120 = VvSettings.screenAllows120(hz);
        RadioButton b120 = findViewById(R.id.fps_120);
        b120.setEnabled(can120);
        TextView note = findViewById(R.id.fps_note);
        if (!can120) {
            note.setVisibility(View.VISIBLE);
            note.setText(hz > 1
                    ? "这块屏幕最高 " + Math.round(hz) + " Hz，用不上 120 帧。"
                    : "读不到这块屏幕的刷新率，先用 60 帧。");
        }
        maxFps.check(can120 && settings.maxFps() == 120 ? R.id.fps_120 : R.id.fps_60);
    }

    private void showCurrent() {
        TextView cur = findViewById(R.id.server_current);
        TextView intro = findViewById(R.id.server_intro);
        if (settings.isConfigured()) {
            cur.setVisibility(View.VISIBLE);
            cur.setText(currentServerText(settings));
            intro.setText("要换一台服务器，请选一种方式：");
        } else {
            cur.setVisibility(View.GONE);
            intro.setText("两台设备要通过一台“服务器”互相找到。vv远程 没有公共服务器，请选一种方式：");
        }
    }

    /** 一句话描述现在用的服务器（与电脑版设置页顶部的说法一致）。 */
    static String currentServerText(VvSettings s) {
        List<String> list = s.servers();
        String name = s.serverName();
        String key = s.hasAccessKey() ? "，已设置访问密钥" : "，没有访问密钥";
        if (list.isEmpty()) {
            return "还没有设置服务器";
        } else if (!name.isEmpty()) {
            return "现在用的服务器：「" + name + "」（" + list.size() + " 个地址" + key + "）";
        } else if (list.size() == 1) {
            return "现在用的服务器：" + list.get(0) + "（" + key.substring(1) + "）";
        } else {
            return "现在用的服务器：" + list.get(0) + "（共 " + list.size() + " 个地址" + key + "）";
        }
    }

    private void select(String mode) {
        choice = mode;
        setChoice(R.id.choice_scan, R.id.choice_scan_radio, R.id.panel_scan, MODE_SCAN.equals(mode));
        setChoice(R.id.choice_paste, R.id.choice_paste_radio, R.id.panel_paste, MODE_PASTE.equals(mode));
        setChoice(R.id.choice_manual, R.id.choice_manual_radio, R.id.panel_manual, MODE_MANUAL.equals(mode));
    }

    private void setChoice(int row, int radio, int panel, boolean on) {
        findViewById(row).setSelected(on);
        ((RadioButton) findViewById(radio)).setChecked(on);
        findViewById(panel).setVisibility(on ? View.VISIBLE : View.GONE);
    }

    // ---- 粘贴连接码 ----

    /** 只在用户点“粘贴”时读剪贴板（自动读会让系统弹出“已读取剪贴板”的提示）。 */
    private void pasteFromClipboard() {
        ClipboardManager cm = (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
        CharSequence text = null;
        if (cm != null && cm.hasPrimaryClip()) {
            ClipData clip = cm.getPrimaryClip();
            if (clip != null && clip.getItemCount() > 0) {
                text = clip.getItemAt(0).coerceToText(this);
            }
        }
        if (text == null || text.toString().trim().isEmpty()) {
            Toast.makeText(this, "剪贴板里没有文字。请先在别处复制连接码。", Toast.LENGTH_LONG).show();
            return;
        }
        joinInput.setText(text);
        joinInput.setSelection(joinInput.getText().length());
    }

    private void recognize() {
        String text = joinInput.getText().toString();
        if (text.trim().isEmpty()) {
            recognized = null;
            joinStatus.setVisibility(View.GONE);
            joinUse.setEnabled(false);
            return;
        }
        JoinCode.Result r = JoinCode.parse(text);
        joinStatus.setVisibility(View.VISIBLE);
        if (r.ok) {
            recognized = r;
            joinStatus.setTextColor(Ui.color(this, R.color.vv_good));
            joinStatus.setText("已识别：" + r.describe() + "。");
        } else {
            recognized = null;
            joinStatus.setTextColor(Ui.color(this, R.color.vv_error));
            joinStatus.setText(r.message);
        }
        joinUse.setEnabled(r.ok);
    }

    private void useJoinCode() {
        final JoinCode.Result r = recognized;
        if (r == null || !r.ok) {
            return;
        }
        if (!settings.isConfigured()) {
            applyJoinCode(r);
            return;
        }
        new AlertDialog.Builder(this, R.style.VvDialog)
                .setTitle("换成这台服务器？")
                .setMessage("新的：" + r.describe() + "。\n\n原来的服务器设置会被替换。")
                .setPositiveButton("换成它", (d, w) -> applyJoinCode(r))
                .setNegativeButton("取消", null)
                .show();
    }

    private void applyJoinCode(JoinCode.Result r) {
        settings.saveServers(r.servers, r.accessKey, r.name);
        AppLog.i("用连接码设置了服务器：" + r.servers.size() + " 个地址"
                + (r.accessKey != null ? "，有访问密钥" : "，没有访问密钥") + (r.name != null ? "，有名称" : ""));
        Toast.makeText(this, "已保存：" + r.describe(), Toast.LENGTH_LONG).show();
        finish();
    }

    // ---- 手动填写 ----

    /** 地址框里粘贴了连接码：转到“粘贴连接码”那一项（与电脑版一样）。 */
    private void checkServerFieldForJoinCode() {
        if (movingJoinCode) {
            return;
        }
        String text = server.getText().toString();
        if (!mayBeJoinCode(text)) {
            return;
        }
        JoinCode.Result r = JoinCode.parse(text);
        if (r.isNotJoinCode()) {
            return;
        }
        movingJoinCode = true;
        server.setText("");
        movingJoinCode = false;
        select(MODE_PASTE);
        joinInput.setText(text);
        Toast.makeText(this, "这是一个连接码，已经放到“粘贴连接码”里了", Toast.LENGTH_LONG).show();
    }

    /**
     * 粗看一段文字里可能有连接码（“VV”加一位数字，后面还有一串字母数字）。只用来决定要不要交给 Rust 去认，
     * 真正的识别仍由 {@link JoinCode#parse} 做。
     */
    static boolean mayBeJoinCode(String text) {
        if (text == null || text.length() < 12) {
            return false;
        }
        String t = text.toUpperCase(java.util.Locale.ROOT);
        for (int i = t.indexOf("VV"); i >= 0; i = t.indexOf("VV", i + 1)) {
            if (i + 2 < t.length() && Character.isDigit(t.charAt(i + 2))) {
                return true;
            }
        }
        return false;
    }

    private void saveManual() {
        String s = server.getText().toString().trim();
        if (s.isEmpty()) {
            server.setError("请填写服务器地址");
            return;
        }
        Runnable save = () -> {
            settings.saveServer(s, accessKey.getText().toString());
            AppLog.i("手动设置了服务器：" + s + (settings.hasAccessKey() ? "（有访问密钥）" : "（没有访问密钥）"));
            Toast.makeText(this, "已保存服务器设置", Toast.LENGTH_SHORT).show();
            finish();
        };
        if (settings.servers().size() > 1 || !settings.serverName().isEmpty()) {
            new AlertDialog.Builder(this, R.style.VvDialog)
                    .setTitle("换成手动填写的服务器？")
                    .setMessage("现在用的是连接码设置的服务器（" + settings.servers().size()
                            + " 个地址）。保存后只留下你填写的这一个地址。")
                    .setPositiveButton("保存", (d, w) -> save.run())
                    .setNegativeButton("取消", null)
                    .show();
        } else {
            save.run();
        }
    }

    // ---- 扫二维码 ----

    private void startScan() {
        if (!getPackageManager().hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY) && debugScanImage == null) {
            new AlertDialog.Builder(this, R.style.VvDialog)
                    .setTitle("这台设备没有摄像头")
                    .setMessage("扫不了二维码。请改用“粘贴连接码”：在提供服务器的电脑上点“添加设备”→“复制连接码”，"
                            + "用微信、QQ 等发到这台平板上，再粘贴进来。")
                    .setPositiveButton("改用粘贴", (d, w) -> select(MODE_PASTE))
                    .show();
            return;
        }
        if (Build.VERSION.SDK_INT >= 23 && debugScanImage == null
                && checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[]{Manifest.permission.CAMERA}, REQ_CAMERA);
            return;
        }
        Intent i = new Intent(this, ScanActivity.class);
        if (debugScanImage != null) {
            i.putExtra(ScanActivity.EXTRA_DEBUG_IMAGE, debugScanImage);
            debugScanImage = null;
        }
        startActivityForResult(i, REQ_SCAN);
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(requestCode, permissions, results);
        if (requestCode != REQ_CAMERA) {
            return;
        }
        if (results.length > 0 && results[0] == PackageManager.PERMISSION_GRANTED) {
            AppLog.i("用户允许了摄像头权限");
            startScan();
            return;
        }
        // 再也不会弹出系统的询问（用户选了“不再询问”或拒绝了两次）时，只能去系统设置里打开。
        boolean canAskAgain = Build.VERSION.SDK_INT >= 23
                && shouldShowRequestPermissionRationale(Manifest.permission.CAMERA);
        AppLog.i("用户没有允许摄像头权限" + (canAskAgain ? "" : "（系统不会再询问）"));
        AlertDialog.Builder b = new AlertDialog.Builder(this, R.style.VvDialog)
                .setTitle("没有摄像头权限")
                .setMessage("不允许使用摄像头就扫不了二维码。\n\n也可以改用“粘贴连接码”：在提供服务器的电脑上点“添加设备”→"
                        + "“复制连接码”，用微信、QQ 等发到这台平板上，再粘贴进来。"
                        + (canAskAgain ? "" : "\n\n要扫码的话，请到系统设置里给 vv远程 打开“相机”权限。"))
                .setPositiveButton("改用粘贴", (d, w) -> select(MODE_PASTE))
                .setNegativeButton("取消", null);
        if (!canAskAgain) {
            b.setNeutralButton("去系统设置", (d, w) -> {
                try {
                    startActivity(new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                            Uri.fromParts("package", getPackageName(), null)));
                } catch (RuntimeException e) {
                    Toast.makeText(this, "打不开系统设置，请自己到“设置 → 应用 → vv远程 → 权限”里打开。",
                            Toast.LENGTH_LONG).show();
                }
            });
        }
        b.show();
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQ_SCAN && resultCode == RESULT_OK && data != null) {
            String text = data.getStringExtra(ScanActivity.RESULT_TEXT);
            if (text != null) {
                select(MODE_PASTE);
                joinInput.setText(text);
                Toast.makeText(this, "已扫到连接码，请核对后点“使用这台服务器”", Toast.LENGTH_LONG).show();
                ScrollView sv = findViewById(R.id.scroll);
                sv.post(() -> sv.smoothScrollTo(0, offsetInScroll(findViewById(R.id.choice_paste), sv)));
            }
        } else if (requestCode == REQ_SCAN && resultCode == ScanActivity.RESULT_USE_PASTE) {
            select(MODE_PASTE);
        }
    }

    /** 视图在滚动内容里的纵向位置。 */
    private static int offsetInScroll(View v, ScrollView sv) {
        int y = 0;
        for (View p = v; p != null && p != sv; p = (View) p.getParent()) {
            y += p.getTop();
            if (!(p.getParent() instanceof View)) {
                break;
            }
        }
        return y;
    }

    /** 只关心改完之后的文字。 */
    static final class SimpleWatcher implements TextWatcher {
        private final Runnable after;

        SimpleWatcher(Runnable after) {
            this.after = after;
        }

        @Override public void beforeTextChanged(CharSequence s, int st, int c, int a) {}
        @Override public void onTextChanged(CharSequence s, int st, int b, int c) {}

        @Override
        public void afterTextChanged(Editable s) {
            after.run();
        }
    }
}
