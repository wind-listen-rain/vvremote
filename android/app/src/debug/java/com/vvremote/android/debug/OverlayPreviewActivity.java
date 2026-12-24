package com.vvremote.android.debug;

import android.annotation.SuppressLint;
import android.app.Activity;
import android.content.Context;
import android.graphics.Canvas;
import android.graphics.LinearGradient;
import android.graphics.Paint;
import android.graphics.RectF;
import android.graphics.Shader;
import android.os.Bundle;
import android.util.Log;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.view.Window;
import android.view.WindowManager;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.widget.FrameLayout;

import com.limelight.binding.input.KeyboardTranslator;
import com.vvremote.android.link.MicCapture;
import com.vvremote.android.link.VvGameHooks;
import com.vvremote.android.link.input.ImeTarget;
import com.vvremote.android.link.input.KeySink;
import com.vvremote.android.link.input.Keys;
import com.vvremote.android.stream.StreamOverlay;

/**
 * 只在调试版里有：不串流也能看串流画面上的悬浮按钮、菜单、辅助键排、文字输入条和操作说明。
 * 背景是一张画出来的假桌面；发按键和文字的出口换成只打日志的假实现（logcat 标签 VvPreview）。
 * 屏幕键盘打出的键按上游 Game 的做法翻译成键码（上游 KeyboardTranslator，修饰键位并上辅助键排锁住的键）。
 *
 * <p>麦克风：开关是假的“对方”（{@code --es mic ready|no_device|busy|off|old}，默认 ready），但打开时真的用
 * {@link MicCapture} 录音（会申请录音权限），每秒在日志里记一次录到多少个采样；不发给任何人。
 *
 * <p>启动：{@code adb shell am start -n com.vvremote.android/.debug.OverlayPreviewActivity [--ez reset true] [--ez stream_started true] [--es mic ready]
 * [--es notice reconnect|blocked|congested|all|cycle]}
 *
 * <p>画面上方的提示条：{@code --es notice} 取 reconnect（正在重连，常驻）、blocked（对方键鼠被拦住）、congested（线路拥堵，
 * 文字里的数字每秒都变，用来看会不会刷屏）、all（后两条一起）、cycle（被拦住 → 重连 6 秒 → 恢复）、none（全部收起）。
 * 预览开着时再用同样的命令换一个值即可（和真实连接一样，每秒通知一次）。
 */
public class OverlayPreviewActivity extends Activity {
    static final String TAG = "VvPreview";

    private boolean trackpad;
    private final MicCapture mic = new MicCapture();
    private boolean micOn;
    private volatile long micSamples;
    private StreamOverlay overlayRef;
    /** 假的连接状态（见类说明的 notice 参数）。 */
    private String noticeMode = "none";
    private int noticeSecs;

    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        if (getIntent().getBooleanExtra("reset", false)) {
            getSharedPreferences("vv_stream_overlay", MODE_PRIVATE).edit().clear().commit();
            Log.i(TAG, "已清除悬浮层设置");
        }
        // 和上游 Game 一样：全屏、沉浸
        requestWindowFeature(Window.FEATURE_NO_TITLE);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_FULLSCREEN | WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN);
        getWindow().getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION | View.SYSTEM_UI_FLAG_FULLSCREEN
                | View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY);

        FrameLayout content = new FrameLayout(this);
        final FakeDesktopView desk = new FakeDesktopView(this);
        content.addView(desk, new FrameLayout.LayoutParams(-1, -1));
        setContentView(content);
        desk.requestFocus();

        final KeySink sink = new KeySink() {
            @Override
            public void key(int vk, boolean down, int modifiers) {
                Log.i(TAG, "KEY " + (down ? "down" : "up  ") + " " + Keys.name(vk) + " mods=0x"
                        + Integer.toHexString(modifiers));
            }

            @Override
            public void text(String text) {
                Log.i(TAG, "TEXT len=" + text.length() + " 「" + text + "」");
            }
        };
        desk.sink = sink;

        final StreamOverlay overlay = StreamOverlay.attach(this, desk, sink, new StreamOverlay.Host() {
            @Override
            public boolean isTrackpadMode() {
                return trackpad;
            }

            @Override
            public void setTrackpadMode(boolean t) {
                trackpad = t;
                Log.i(TAG, "HOST 触摸方式 trackpad=" + t);
            }

            @Override
            public void disconnect() {
                Log.i(TAG, "HOST 断开连接");
                finish();
            }

            @Override
            public StreamOverlay.MicInfo mic() {
                String peer = getIntent().getStringExtra("mic");
                if (peer == null) {
                    peer = "ready";
                }
                StreamOverlay.MicInfo m = new StreamOverlay.MicInfo();
                m.supported = !"old".equals(peer);
                m.on = micOn;
                m.sending = micOn;
                m.canToggle = micOn || "ready".equals(peer);
                switch (peer) {
                    case "no_device":
                        m.text = "对方电脑还没有虚拟麦克风设备，用不了麦克风。";
                        break;
                    case "busy":
                        m.text = "另一台设备正在用对方电脑的麦克风，等它关掉之后再试。";
                        break;
                    case "off":
                        m.text = "对方电脑在设置里关掉了“允许对方使用麦克风”。";
                        break;
                    case "old":
                        m.text = "对方的 vv远程 版本较旧，不能用麦克风";
                        break;
                    default:
                        m.text = micOn ? "开启中：对方电脑能听到你的声音" : "把你的声音送到对方电脑的麦克风里";
                }
                return m;
            }

            @Override
            public void setMic(boolean on) {
                Log.i(TAG, "HOST 麦克风 " + (on ? "打开" : "关闭"));
                if (on) {
                    micSamples = 0;
                    micOn = mic.start(OverlayPreviewActivity.this, (buf, n) -> micSamples += n);
                    if (!micOn) {
                        Log.i(TAG, "麦克风打不开：" + mic.lastError());
                    }
                } else {
                    mic.stop();
                    micOn = false;
                    Log.i(TAG, "麦克风共录到 " + micSamples + " 个采样");
                }
                if (overlayRef != null) {
                    overlayRef.onMicChanged();
                }
            }
        });
        overlayRef = overlay;
        setNoticeMode(getIntent().getStringExtra("notice"));
        desk.overlay = overlay;
        desk.postDelayed(new Runnable() {
            @Override
            public void run() {
                if (micOn) {
                    Log.i(TAG, "麦克风录音中：已录 " + micSamples + " 个采样（"
                            + String.format(java.util.Locale.ROOT, "%.1f", micSamples / 48000.0) + " 秒）");
                }
                noticeSecs++;
                pushNotices();
                if (!isFinishing()) {
                    desk.postDelayed(this, 1000);
                }
            }
        }, 1000);
        if (getIntent().getBooleanExtra("stream_started", true)) {
            desk.postDelayed(overlay::onStreamStarted, 600);
        }
    }

    private void setNoticeMode(String mode) {
        if (mode == null) {
            return;
        }
        noticeMode = mode;
        noticeSecs = 0;
        Log.i(TAG, "提示条：" + mode);
        pushNotices();
    }

    /** 和真实连接一样，每秒把当前情况告诉悬浮层一次。 */
    private void pushNotices() {
        if (overlayRef == null) {
            return;
        }
        boolean cycle = "cycle".equals(noticeMode);
        boolean all = "all".equals(noticeMode);
        boolean reconnect = "reconnect".equals(noticeMode) || (cycle && noticeSecs >= 3 && noticeSecs < 9);
        boolean blocked = "blocked".equals(noticeMode) || all || cycle;
        boolean congested = "congested".equals(noticeMode) || all;
        overlayRef.setNotices(
                reconnect ? "网络不稳定，正在重新连接…" : null,
                blocked ? "对方电脑上正在显示权限确认框或锁屏，暂时控制不了，需要对方电脑前的人处理。"
                        + "对方安装 vv远程 时选“完整安装”，以后就能远程操作这类窗口。" : null,
                congested ? "线路持续拥堵（丢包 " + (8 + noticeSecs % 5) + "%），画面可能会卡。可以降低画质后重新连接，或换个网络。" : null);
    }

    @Override
    protected void onStop() {
        super.onStop();
        // 和串流界面一样：离开前台就关麦克风。
        if (micOn) {
            Log.i(TAG, "离开前台，关闭麦克风");
            mic.stop();
            micOn = false;
            if (overlayRef != null) {
                overlayRef.onMicChanged();
            }
        }
    }

    /**
     * 测试用：{@code adb shell am start -n ... --es type "要填的文字"} 把文字填进当前有焦点的输入框
     * （adb 的 input text 打不了中文）。
     */
    @Override
    protected void onNewIntent(android.content.Intent i) {
        super.onNewIntent(i);
        setNoticeMode(i.getStringExtra("notice"));
        String t = i.getStringExtra("type");
        View f = getCurrentFocus();
        if (t != null && f instanceof android.widget.EditText) {
            ((android.widget.EditText) f).append(t.replace("\\n", "\n"));
            Log.i(TAG, "已填入测试文字 " + t.length() + " 个字符");
        } else if (t != null) {
            Log.i(TAG, "没有有焦点的输入框，测试文字没填");
        }
    }

    /** 假桌面：画几个窗口；当屏幕键盘的输入目标（和上游 StreamView 一样转到 ImeTarget）；触摸和按键都打日志。 */
    static final class FakeDesktopView extends View {
        private final Paint p = new Paint(Paint.ANTI_ALIAS_FLAG);
        private final KeyboardTranslator translator = new KeyboardTranslator();
        KeySink sink;
        StreamOverlay overlay;
        private long threeFingerDown;

        FakeDesktopView(Context c) {
            super(c);
            setFocusable(true);
            setFocusableInTouchMode(true);
            // 和上游 Game.onKey 一样处理按键（简化：只做键码翻译和 UTF-8 文字）
            setOnKeyListener((v, keyCode, e) -> handleKey(e));
        }

        @Override
        public boolean onCheckIsTextEditor() {
            return ImeTarget.isEditor(this);
        }

        @Override
        public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
            return ImeTarget.createInputConnection(this, outAttrs);
        }

        private boolean handleKey(KeyEvent e) {
            if ((e.getFlags() & KeyEvent.FLAG_VIRTUAL_HARD_KEY) != 0) {
                return false;
            }
            if (e.getAction() == KeyEvent.ACTION_MULTIPLE) {
                if (e.getKeyCode() == KeyEvent.KEYCODE_UNKNOWN && e.getCharacters() != null) {
                    Log.i(TAG, "IME 文字（上游会用 sendUtf8Text 发）");
                    sink.text(e.getCharacters());
                    return true;
                }
                return false;
            }
            short t = translator.translate(e.getKeyCode(), -1);
            int mods = VvGameHooks.extraKeyModifiers();
            if (e.isShiftPressed()) mods |= Keys.MOD_SHIFT;
            if (e.isCtrlPressed()) mods |= Keys.MOD_CTRL;
            if (e.isAltPressed()) mods |= Keys.MOD_ALT;
            if (e.isMetaPressed()) mods |= Keys.MOD_META;
            if (t == 0) {
                int u = e.getUnicodeChar();
                if (e.getAction() == KeyEvent.ACTION_DOWN && (u & KeyCharacterMap.COMBINING_ACCENT) == 0 && u != 0) {
                    sink.text(String.valueOf((char) u));
                }
                return u != 0;
            }
            if (e.getRepeatCount() > 0) {
                return true;
            }
            Log.i(TAG, "IME 按键 keycode=" + KeyEvent.keyCodeToString(e.getKeyCode()));
            sink.key(t & 0xFF, e.getAction() == KeyEvent.ACTION_DOWN, mods);
            return true;
        }

        @SuppressLint("ClickableViewAccessibility")
        @Override
        public boolean onTouchEvent(MotionEvent e) {
            int a = e.getActionMasked();
            if (a == MotionEvent.ACTION_DOWN || a == MotionEvent.ACTION_UP || a == MotionEvent.ACTION_POINTER_DOWN) {
                Log.i(TAG, "画面收到触摸 " + MotionEvent.actionToString(a) + " (" + (int) e.getX() + "," + (int) e.getY()
                        + ") 指数=" + e.getPointerCount());
            }
            // 和上游一样的三指轻点
            if (a == MotionEvent.ACTION_POINTER_DOWN && e.getPointerCount() == 3) {
                threeFingerDown = e.getEventTime();
            } else if (a == MotionEvent.ACTION_UP && e.getEventTime() - threeFingerDown < 300) {
                Log.i(TAG, "三指轻点 → 键盘");
                overlay.toggleKeyboard();
            }
            return true;
        }

        @Override
        protected void onDraw(Canvas c) {
            int w = getWidth(), h = getHeight();
            p.setShader(new LinearGradient(0, 0, w, h, 0xFF2B5876, 0xFF4E4376, Shader.TileMode.CLAMP));
            c.drawRect(0, 0, w, h, p);
            p.setShader(null);
            p.setColor(0xF0F3F3F3);
            RectF win = new RectF(w * 0.08f, h * 0.10f, w * 0.58f, h * 0.70f);
            c.drawRoundRect(win, 12, 12, p);
            p.setColor(0xFFDDDDDD);
            c.drawRect(win.left, win.top, win.right, win.top + 48, p);
            p.setColor(0xFF333333);
            p.setTextSize(30);
            c.drawText("记事本 — 假桌面（调试预览，不是真实串流）", win.left + 20, win.top + 34, p);
            p.setColor(0xF0FFFFFF);
            RectF win2 = new RectF(w * 0.50f, h * 0.30f, w * 0.92f, h * 0.85f);
            c.drawRoundRect(win2, 12, 12, p);
            p.setColor(0xFF1752D9);
            c.drawRect(win2.left, win2.top, win2.right, win2.top + 48, p);
            p.setColor(0xFF202020);
            p.setColor(0xCC000000);
            c.drawRect(0, h - 56, w, h, p);
            p.setColor(0xFFFFFFFF);
            c.drawText("⊞  开始    任务栏", 24, h - 18, p);
        }
    }
}
