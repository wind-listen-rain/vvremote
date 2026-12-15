package com.vvremote.android.ui;

import android.app.Activity;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.graphics.Bitmap;
import android.graphics.drawable.BitmapDrawable;
import android.os.Build;
import android.os.Bundle;
import android.os.PersistableBundle;
import android.view.View;
import android.view.WindowManager;
import android.widget.ImageView;
import android.widget.TextView;
import android.widget.Toast;

import com.vvremote.android.R;
import com.vvremote.android.link.AppLog;
import com.vvremote.android.link.JoinCode;
import com.vvremote.android.link.VvSettings;
import com.vvremote.android.scan.QrImage;

import java.util.List;

/**
 * 添加设备：把这台平板用的服务器（候选地址、访问密钥、名称）做成连接码和二维码，给别的设备用。
 * 连接码由 Rust 生成（{@link JoinCode#make}，规则与电脑版相同：本机回环地址不放进去）。
 * 连接码里有访问密钥：不写日志。这一页不禁止截屏（用户可能要拍下来发给别人）。
 */
public class AddDeviceActivity extends Activity {
    /** 安全提示（与电脑版 ui/server.rs 的 JOIN_SAFETY 同一句话）。 */
    static final String JOIN_SAFETY = "连接码里有这台服务器的访问密钥，只发给你信任的人。"
            + "别人有了它也控制不了你的电脑：要控制某台电脑，仍然需要那台电脑屏幕上的配对码。";

    private String code;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setContentView(R.layout.activity_add_device);
        Ui.applyInsets(findViewById(R.id.root));
        Ui.header(this, "添加设备", true);
        ((TextView) findViewById(R.id.add_safety)).setText(JOIN_SAFETY);
        // 二维码要让别的设备扫：这一页亮度不自动变暗
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);

        VvSettings s = new VvSettings(this);
        List<String> servers = s.servers();
        String name = s.serverName();
        ((TextView) findViewById(R.id.add_server)).setText(ServerActivity.currentServerText(s));
        JoinCode.Result r = JoinCode.make(servers, s.accessKey(), name);
        if (!r.ok) {
            AppLog.i("添加设备：生成不了连接码（" + r.code + "）");
            showError(r.message);
            return;
        }
        // 自检：生成的连接码要能解析回来，密钥、名称一致（地址由 Rust 规范写法、去掉本机回环地址，这里只看有没有）。
        JoinCode.Result back = JoinCode.parse(r.joinCode);
        boolean same = back.ok && eq(back.accessKey, emptyToNull(s.accessKey())) && eq(back.name, emptyToNull(name))
                && !back.servers.isEmpty();
        AppLog.i("添加设备：已生成连接码（" + (back.ok ? back.servers.size() : 0) + " 个地址，"
                + (same ? "自检通过：能解析回同样的内容" : "自检不通过") + "）");
        if (!same) {
            showError("生成的连接码有问题，请在菜单里导出日志发给开发者。");
            return;
        }
        code = r.joinCode;
        ((TextView) findViewById(R.id.add_code)).setText(code);
        int side = Math.round(252 * getResources().getDisplayMetrics().density);
        Bitmap qr = QrImage.bitmap(code, side);
        if (qr != null) {
            BitmapDrawable d = new BitmapDrawable(getResources(), qr);
            d.setFilterBitmap(false); // 放大时不要模糊黑白格的边
            ((ImageView) findViewById(R.id.add_qr)).setImageDrawable(d);
        }
        findViewById(R.id.add_copy).setOnClickListener(v -> copy());
        findViewById(R.id.add_share).setOnClickListener(v -> share());
    }

    private void showError(String message) {
        TextView e = findViewById(R.id.add_error);
        e.setText(message);
        e.setVisibility(View.VISIBLE);
        findViewById(R.id.add_qr).setVisibility(View.GONE);
        findViewById(R.id.add_code).setVisibility(View.GONE);
        findViewById(R.id.add_buttons).setVisibility(View.GONE);
    }

    private void copy() {
        ClipboardManager cm = (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
        if (cm == null || code == null) {
            return;
        }
        ClipData clip = ClipData.newPlainText("vv远程 连接码", code);
        if (Build.VERSION.SDK_INT >= 24) {
            // Android 13 起系统会在屏幕下方预览复制的内容：标为敏感，预览里不显示（里面有访问密钥）。
            PersistableBundle extras = new PersistableBundle();
            extras.putBoolean(Build.VERSION.SDK_INT >= 33 ? ClipDescription.EXTRA_IS_SENSITIVE
                    : "android.content.extra.IS_SENSITIVE", true);
            clip.getDescription().setExtras(extras);
        }
        cm.setPrimaryClip(clip);
        AppLog.i("添加设备：复制了连接码");
        // Android 13 起系统自己会提示“已复制”，再弹一次就重复了
        if (Build.VERSION.SDK_INT < 33) {
            Toast.makeText(this, "已复制连接码", Toast.LENGTH_SHORT).show();
        }
    }

    private void share() {
        if (code == null) {
            return;
        }
        Intent send = new Intent(Intent.ACTION_SEND);
        send.setType("text/plain");
        send.putExtra(Intent.EXTRA_TEXT, "vv远程 连接码（在 vv远程 里选“粘贴连接码”或“我有连接码”，粘贴这一整段）：\n" + code);
        AppLog.i("添加设备：打开分享");
        startActivity(Intent.createChooser(send, "发送连接码（只发给你信任的人）"));
    }

    private static String emptyToNull(String s) {
        return s == null || s.trim().isEmpty() ? null : s.trim();
    }

    private static boolean eq(String a, String b) {
        return a == null ? b == null : a.equals(b);
    }
}
