package com.vvremote.android.ui;

import android.app.Activity;
import android.app.AlertDialog;
import android.os.Bundle;
import android.text.InputFilter;
import android.text.InputType;
import android.view.View;
import android.view.WindowManager;
import android.widget.Button;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.TextView;
import android.widget.Toast;

import com.vvremote.android.R;
import com.vvremote.android.link.VvSettings;
import com.vvremote.android.session.ConnectionController;
import com.vvremote.android.session.ConnectionController.Phase;

/**
 * 一次连接的进度页：进度、配对码输入、画质和线路；准备好后自动打开串流界面（上游 Game 叠在它上面）；
 * 串流界面关掉后回到这里，可以重新打开画面或断开。返回键 = 断开。
 */
public class ConnectActivity extends Activity implements ConnectionController.Observer {
    private ConnectionController c;
    private AlertDialog codeDialog;
    private boolean resumed;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        c = ConnectionController.get(this);
        setContentView(R.layout.activity_connect);
        Ui.applyInsets(findViewById(R.id.root));
        Ui.header(this, getString(R.string.app_name), true);
        c.addObserver(this);
    }

    @Override
    protected void onDestroy() {
        c.removeObserver(this);
        if (codeDialog != null) {
            codeDialog.dismiss();
        }
        super.onDestroy();
    }

    @Override
    protected void onResume() {
        super.onResume();
        resumed = true;
        if (c.phase == Phase.IDLE) {
            finish();
            return;
        }
        onChanged();
    }

    @Override
    protected void onPause() {
        resumed = false;
        super.onPause();
    }

    @Override
    public void onBackPressed() {
        if (c.isActive()) {
            new AlertDialog.Builder(this, R.style.VvDialog)
                    .setTitle("断开连接？")
                    .setMessage("将断开与 " + c.displayName() + " 的连接。")
                    .setPositiveButton("断开", (d, w) -> c.disconnect())
                    .setNegativeButton("取消", null)
                    .show();
        } else {
            c.acknowledgeEnded();
            finish();
        }
    }

    @Override
    public void onChanged() {
        if (isFinishing()) {
            return;
        }
        boolean closing = c.isClosing();
        boolean busy = closing || c.phase == Phase.CONNECTING || c.phase == Phase.PREPARING
                || (c.phase == Phase.READY && c.shouldAutoLaunch());
        // 连接、准备期间保持屏幕常亮
        if (busy) {
            getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        } else {
            getWindow().clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        }

        ((TextView) findViewById(R.id.host_title)).setText(c.displayName());
        ((TextView) findViewById(R.id.host_subtitle)).setText(
                c.hostName != null ? "设备码 " + VvSettings.formatDeviceCode(c.deviceCode) : "");
        TextView status = findViewById(R.id.status);
        View progress = findViewById(R.id.progress);
        TextView details = findViewById(R.id.details);
        TextView notice = findViewById(R.id.notice);
        Button primary = findViewById(R.id.primary);
        Button secondary = findViewById(R.id.secondary);

        primary.setVisibility(View.GONE);
        primary.setOnClickListener(null);
        secondary.setVisibility(View.VISIBLE);
        secondary.setEnabled(true);
        secondary.setText("断开连接");
        secondary.setOnClickListener(v -> c.disconnect());
        progress.setVisibility(busy ? View.VISIBLE : View.INVISIBLE);
        status.setTextColor(Ui.color(this, R.color.vv_text));

        switch (c.phase) {
            case CONNECTING:
                status.setText(c.stageText != null ? c.stageText : "正在连接…");
                secondary.setText("取消");
                break;
            case NEED_CODE:
                status.setText("需要配对码");
                secondary.setText("取消");
                break;
            case PREPARING:
                if (c.pictureError != null) {
                    status.setText("画面配对没有完成");
                    status.setTextColor(Ui.color(this, R.color.vv_error));
                    progress.setVisibility(View.INVISIBLE);
                    primary.setVisibility(View.VISIBLE);
                    primary.setText("重试画面配对");
                    primary.setOnClickListener(v -> c.retryPicturePairing());
                } else {
                    status.setText(c.stageText != null && !c.stageText.isEmpty() ? c.stageText : "正在准备画面…");
                }
                break;
            case READY:
                if (c.extendRefused()) {
                    // 要当副屏，但对方没能准备好：说明原因，可以改为普通控制（对方的画面服务没有改动）。
                    progress.setVisibility(View.INVISIBLE);
                    status.setText("没能当对方的副屏");
                    status.setTextColor(Ui.color(this, R.color.vv_error));
                    primary.setVisibility(View.VISIBLE);
                    primary.setText("改为普通控制");
                    primary.setOnClickListener(v -> {
                        c.useNormalControl();
                        c.openStream(this);
                    });
                    break;
                }
                status.setText(c.holdStream ? "已就绪，可以打开远程画面" : "正在打开远程画面…");
                primary.setVisibility(View.VISIBLE);
                primary.setText("打开远程画面");
                primary.setOnClickListener(v -> c.openStream(this));
                break;
            case STREAMING:
                status.setText("正在串流");
                break;
            case PAUSED:
                status.setText("远程画面已关闭，连接还在");
                primary.setVisibility(View.VISIBLE);
                primary.setText("重新打开远程画面");
                primary.setOnClickListener(v -> c.openStream(this));
                break;
            case ENDED:
                progress.setVisibility(View.INVISIBLE);
                if (c.endOk) {
                    // 用户自己断开的：直接回到首页
                    Toast.makeText(this, "已断开", Toast.LENGTH_SHORT).show();
                    c.acknowledgeEnded();
                    finish();
                    return;
                }
                status.setText(c.endMessage != null ? c.endMessage : "连接已结束");
                status.setTextColor(Ui.color(this, c.hostQuitMessage != null ? R.color.vv_text : R.color.vv_error));
                secondary.setText("返回");
                secondary.setOnClickListener(v -> {
                    c.acknowledgeEnded();
                    finish();
                });
                if (canRetry(c.endCode)) {
                    primary.setVisibility(View.VISIBLE);
                    primary.setText("重新连接");
                    final String code = c.deviceCode;
                    final boolean ext = c.extendRequested;
                    primary.setOnClickListener(v -> c.connect(this, code, null, c.holdStream, ext));
                }
                break;
            default:
                break;
        }
        primary.setEnabled(!(c.phase == Phase.READY || c.phase == Phase.PAUSED) || c.canOpenStream()
                || (c.phase == Phase.READY && c.extendRefused()));

        if (closing) {
            // 正在收尾（一般不到一秒）：不管停在哪个阶段都这样显示
            status.setText(c.isSwitching() ? "正在结束上一个连接…" : "正在断开…");
            status.setTextColor(Ui.color(this, R.color.vv_text));
            progress.setVisibility(View.VISIBLE);
            primary.setVisibility(View.GONE);
            secondary.setText(c.isSwitching() ? "取消" : "断开连接");
            secondary.setEnabled(c.isSwitching());
        }

        details.setText(closing ? "" : detailsText());
        String n = closing ? null : noticeText();
        notice.setVisibility(n == null ? View.GONE : View.VISIBLE);
        notice.setText(n);

        if (!closing && c.phase == Phase.NEED_CODE && c.pairingPrompt != null) {
            showCodeDialog();
        } else if (codeDialog != null) {
            codeDialog.dismiss();
            codeDialog = null;
        }

        if (resumed && c.shouldAutoLaunch()) {
            c.openStream(this);
        }
    }

    private static boolean canRetry(String code) {
        if (code == null) {
            return true;
        }
        switch (code) {
            case "invalid_config":
            case "invalid_device_code":
            case "access_denied":
            case "identity_changed":
            case "protocol":
                return false;
            default:
                return true;
        }
    }

    private String detailsText() {
        StringBuilder sb = new StringBuilder();
        if (c.extendRequested) {
            if (c.extendMode != null) {
                sb.append("副屏：").append(c.extendMode).append('\n');
            } else if (c.extendState == null && c.phase != Phase.ENDED) {
                sb.append("副屏：等对方准备…\n");
            } else if (c.extendFallback) {
                sb.append("副屏：没有当成，改为普通控制\n");
            }
        }
        if (c.httpPort != 0) {
            sb.append("线路：").append(c.pathText()).append('\n');
        }
        if (c.qualityKnown) {
            sb.append("画质：").append(c.qualitySummary != null ? c.qualitySummary : "").append('\n');
            if (c.qualityReason != null) {
                sb.append("　").append(c.qualityReason).append('\n');
            }
        } else if (c.phase == Phase.PREPARING) {
            sb.append("画质：正在测网速…\n");
        }
        if (c.pictureStatus != null) {
            sb.append("画面：").append(c.pictureStatus).append('\n');
        }
        if (c.statsText != null && c.phase == Phase.STREAMING) {
            sb.append("实时：").append(c.statsText).append('\n');
        }
        return sb.toString().trim();
    }

    private String noticeText() {
        StringBuilder sb = new StringBuilder();
        String ext = null;
        if (c.extendRefused()) {
            ext = c.extendMessage;
        } else if (c.extendActive()) {
            ext = "副屏主要用来显示：两边同时操作时会抢同一个鼠标指针。";
        }
        for (String s : new String[]{ext, c.pictureError, c.reconnectText, c.hostInputNotice, c.linkAdvice,
                c.qualityNotice, c.paceNotice}) {
            if (s != null && !s.isEmpty() && c.phase != Phase.ENDED) {
                if (sb.length() > 0) {
                    sb.append('\n');
                }
                sb.append(s);
            }
        }
        return sb.length() == 0 ? null : sb.toString();
    }

    private void showCodeDialog() {
        if (codeDialog != null && codeDialog.isShowing()) {
            codeDialog.setMessage(c.pairingPrompt);
            return;
        }
        final EditText input = new EditText(this);
        input.setInputType(InputType.TYPE_CLASS_NUMBER);
        input.setFilters(new InputFilter[]{new InputFilter.LengthFilter(6)});
        input.setHint("6 位配对码");
        input.setTextSize(24);
        input.setSingleLine(true);
        FrameLayout box = new FrameLayout(this);
        int pad = (int) (24 * getResources().getDisplayMetrics().density);
        box.setPadding(pad, 0, pad, 0);
        box.addView(input);
        codeDialog = new AlertDialog.Builder(this, R.style.VvDialog)
                .setTitle(c.pairingWrong ? "配对码不对" : "输入配对码")
                .setMessage(c.pairingPrompt)
                .setView(box)
                .setCancelable(false)
                .setPositiveButton("确定", null)
                .setNegativeButton("取消连接", (d, w) -> {
                    codeDialog = null;
                    c.disconnect();
                })
                .create();
        codeDialog.setOnShowListener(x -> {
            input.requestFocus();
            codeDialog.getWindow().setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_VISIBLE);
            codeDialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener(v -> {
                String code = input.getText().toString().trim();
                if (code.length() != 6) {
                    input.setError("配对码是 6 位数字");
                    return;
                }
                AlertDialog d = codeDialog;
                codeDialog = null;
                d.dismiss();
                c.submitPairingCode(code);
            });
        });
        codeDialog.show();
    }
}
