package com.vvremote.android.stream;

import android.Manifest;
import android.annotation.SuppressLint;
import android.app.Activity;
import android.content.Intent;
import android.net.Uri;
import android.provider.Settings;
import android.content.Context;
import android.content.SharedPreferences;
import android.content.res.Configuration;
import android.graphics.Typeface;
import android.os.Build;
import android.os.SystemClock;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.view.WindowManager;
import android.view.inputmethod.InputMethodManager;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import com.vvremote.android.link.AppLog;
import com.vvremote.android.link.MicCapture;
import com.vvremote.android.link.VvGameHooks;
import com.vvremote.android.link.input.ImeTarget;
import com.vvremote.android.link.input.KeySink;
import com.vvremote.android.link.input.ModifierLatch;
import com.vvremote.android.link.input.TextPlan;

/**
 * 串流画面上 vv远程 自己加的一层：悬浮按钮和菜单、屏幕键盘、辅助键排、文字输入条、操作说明、画面上方的提示条。
 *
 * <p>这一层是串流界面自己窗口里的普通视图（{@code addContentView} 加在最上面），不是系统悬浮窗，不需要任何权限。
 * 空白处不接触摸（直接落到下面的画面上）；按钮、菜单、键排、输入条都把落在自己身上的触摸吃掉，不会漏给对面电脑。
 *
 * <p>和上游的接口只有三样：画面视图（屏幕键盘的输入目标，见 {@link ImeTarget}）、{@link KeySink}（发按键和文字）、
 * {@link Host}（切换触摸方式、断开）。调试版的预览界面用假的实现，不串流也能看效果。只在界面线程上使用。
 */
public final class StreamOverlay implements FloatingButton.Callbacks, KeyBar.Callbacks, TextBar.Callbacks,
        GuidePanel.Callbacks, ModifierLatch.Listener, ImeTarget.KeyObserver {

    public interface Host {
        /** 现在是不是“当触摸板用”（false = 点哪是哪）。 */
        boolean isTrackpadMode();

        /** 切换触摸方式：立即生效并记住。 */
        void setTrackpadMode(boolean trackpad);

        /** 断开连接。 */
        void disconnect();

        /** 麦克风现在的情况（菜单和按钮上的标记用）。 */
        MicInfo mic();

        /** 打开或关闭麦克风。打开时这一层已经确认过有录音权限。 */
        void setMic(boolean on);
    }

    /** 麦克风的情况（由 Host 给出）。 */
    public static final class MicInfo {
        /** 对方支持麦克风。 */
        public boolean supported;
        /** 开着。 */
        public boolean on;
        /** 声音正在发过去。 */
        public boolean sending;
        /** 开关现在能不能点。 */
        public boolean canToggle;
        /** 菜单里的一行说明。 */
        public String text = "";
        /** 不能用、或者打开失败的原因（没有时为 null）。 */
        public String message;
    }

    private enum Mode { NONE, KEYBOARD, TEXT }

    private static final String PREFS = "vv_stream_overlay";
    private static final String TAG = "VvOverlay";
    /** 申请录音权限的请求码（结果不经 onRequestPermissionsResult：上游 Game 不转给我们，见 {@link #onWindowFocus}）。 */
    private static final int REQ_MIC = 0x7631;
    /** 提示条离屏幕上边多远。 */
    private static final int NOTICE_TOP_DP = 10;
    /** 地方再小，菜单也至少留这么高（盖住一点辅助键也比缩没了好）。 */
    private static final int MENU_MIN_DP = 150;

    private final Activity activity;
    private final View imeView;
    private final Host host;
    private final SharedPreferences prefs;
    private final ModifierLatch latch;
    private final TextSender textSender;

    private final FrameLayout root;
    private final LinearLayout dock;
    private final KeyBar keyBar;
    private final TextBar textBar;
    private final FloatingButton fab;
    private final View scrim;
    /** 菜单面板：上面是可以滚动的各项（{@link #menu}），下面是固定不动的一栏（{@link #menuFooter}，“断开连接”）。 */
    private final LinearLayout menuPanel;
    private final ScrollView menuScroll;
    private final LinearLayout menu;
    private final LinearLayout menuFooter;
    /** 画面上方的提示条（正在重连、对方键鼠被拦住、线路拥堵）。不接触摸，点它等于点下面的画面。 */
    private final TextView notice;
    private final NoticeBoard notices = new NoticeBoard();
    private final Runnable refreshNotice = this::refreshNotice;
    private final GuidePanel guide;

    private Mode mode = Mode.NONE;
    private boolean keyBarPinned;
    private boolean menuConfirming;
    private boolean guideAuto;
    private boolean imeVisible;
    private int imeBottom;
    private int navBottom;
    /** 底部被屏幕键盘、输入条、辅助键排占住的高度（菜单、说明、按钮都让开）。 */
    private int reservedBottom;
    private long showRequestedAt;
    /** 正在等录音权限的对话框回来。 */
    private boolean micPermissionPending;
    /** 菜单里显示“权限被拒绝、去系统设置”。 */
    private boolean micDeniedPrompt;
    /** 上次看到的麦克风开关（用来发现“对方说不能用、自动关掉了”）。 */
    private boolean micWasOn;
    /** 菜单里麦克风那一项上次的内容。 */
    private String micShown;

    public static StreamOverlay attach(Activity a, View imeView, KeySink sink, Host host) {
        return new StreamOverlay(a, imeView, sink, host);
    }

    @SuppressLint("ClickableViewAccessibility")
    private StreamOverlay(Activity a, View imeView, KeySink sink, Host host) {
        this.activity = a;
        this.imeView = imeView;
        this.host = host;
        this.prefs = a.getSharedPreferences(PREFS, Context.MODE_PRIVATE);
        this.latch = new ModifierLatch(sink);
        this.textSender = new TextSender(sink);
        latch.setListener(this);
        ImeTarget.setKeyObserver(this);

        // 屏幕键盘弹出时不让系统挪动或缩放串流画面（键盘盖在画面上面；“画面上移”留到以后做），
        // 也不在窗口获得焦点时自动弹键盘。
        a.getWindow().setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_HIDDEN
                | WindowManager.LayoutParams.SOFT_INPUT_ADJUST_NOTHING);

        root = new FrameLayout(a) {
            @Override
            protected void onSizeChanged(int w, int h, int ow, int oh) {
                super.onSizeChanged(w, h, ow, oh);
                post(StreamOverlay.this::relayout);
            }

            @Override
            protected void onConfigurationChanged(Configuration c) {
                super.onConfigurationChanged(c);
                // 画中画里不显示这一层
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                    setVisibility(activity.isInPictureInPictureMode() ? GONE : VISIBLE);
                }
            }
        };
        root.setFocusable(false);

        dock = new LinearLayout(a);
        dock.setOrientation(LinearLayout.VERTICAL);
        int m = Style.dp(a, 6);
        dock.setPadding(m, 0, m, m);
        textBar = new TextBar(a, this);
        keyBar = new KeyBar(a, latch, this);
        LinearLayout.LayoutParams tlp = new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT);
        tlp.bottomMargin = Style.dp(a, 6);
        dock.addView(textBar, tlp);
        dock.addView(keyBar, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT));
        textBar.setVisibility(View.GONE);
        keyBar.setVisibility(View.GONE);
        dock.setVisibility(View.GONE);
        root.addView(dock, new FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM));
        // 输入条打了多行字变高时，按钮和菜单跟着让开
        dock.addOnLayoutChangeListener((v, l, t, r, b, ol, ot, or, ob) -> {
            if (b - t != ob - ot) {
                updateReserved();
            }
        });

        notice = Style.text(a, "", 15, Style.TEXT);
        notice.setBackground(Style.panel(a));
        notice.setPadding(Style.dp(a, 16), Style.dp(a, 9), Style.dp(a, 16), Style.dp(a, 9));
        notice.setMaxWidth(Style.dp(a, 680));
        notice.setGravity(Gravity.CENTER);
        notice.setVisibility(View.GONE);
        notice.setAccessibilityLiveRegion(View.ACCESSIBILITY_LIVE_REGION_POLITE);
        FrameLayout.LayoutParams nlp = new FrameLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.TOP | Gravity.CENTER_HORIZONTAL);
        nlp.topMargin = Style.dp(a, NOTICE_TOP_DP);
        nlp.leftMargin = nlp.rightMargin = Style.dp(a, 12);
        root.addView(notice, nlp);

        fab = new FloatingButton(a, prefs, this);
        root.addView(fab, new FrameLayout.LayoutParams(Style.dp(a, FloatingButton.SIZE_DP),
                Style.dp(a, FloatingButton.SIZE_DP), Gravity.TOP | Gravity.START));

        // 菜单、说明打开时盖在画面上的一层：点它收起菜单，这一下不会落到画面上
        scrim = new View(a);
        scrim.setVisibility(View.GONE);
        scrim.setOnTouchListener((v, e) -> {
            if (e.getActionMasked() == MotionEvent.ACTION_UP) {
                closePopups();
            }
            return true;
        });
        root.addView(scrim, new FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT));

        menu = new LinearLayout(a);
        menu.setOrientation(LinearLayout.VERTICAL);
        int mp = Style.dp(a, 6);
        menu.setPadding(mp, mp, mp, 0);
        menuScroll = new ScrollView(a);
        menuScroll.setScrollbarFadingEnabled(false); // 放不下时一直显示滚动条，看得出下面还有
        menuScroll.addView(menu);
        menuFooter = new LinearLayout(a);
        menuFooter.setOrientation(LinearLayout.VERTICAL);
        menuFooter.setPadding(mp, 0, mp, mp);
        menuPanel = new LinearLayout(a);
        menuPanel.setOrientation(LinearLayout.VERTICAL);
        menuPanel.setBackground(Style.panel(a));
        menuPanel.addView(menuScroll, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT, 1f)); // 高度不够时只压缩这一块
        menuPanel.addView(menuFooter, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT));
        menuPanel.setVisibility(View.GONE);
        menuPanel.setClickable(true);
        root.addView(menuPanel, new FrameLayout.LayoutParams(Style.dp(a, 290),
                ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.TOP | Gravity.START));

        guide = new GuidePanel(a, this);
        guide.setVisibility(View.GONE);
        root.addView(guide, new FrameLayout.LayoutParams(Style.dp(a, 600), Style.dp(a, 600), Gravity.CENTER));

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            root.setOnApplyWindowInsetsListener((v, in) -> {
                onInsets(in.isVisible(WindowInsets.Type.ime()), in.getInsets(WindowInsets.Type.ime()).bottom,
                        in.getInsets(WindowInsets.Type.navigationBars()).bottom);
                return in;
            });
        }

        a.addContentView(root, new ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT));
        // 录音权限的对话框是系统的另一个界面：它关掉、窗口重新拿到焦点时看结果。
        root.getViewTreeObserver().addOnWindowFocusChangeListener(this::onWindowFocus);
        onMicChanged();
        debug("悬浮层已加上（Android " + Build.VERSION.SDK_INT + "）");
    }

    // ---- 外部调用 ----

    /** 呼出 / 收起屏幕键盘（菜单和上游三指轻点都走这里）。 */
    public void toggleKeyboard() {
        if (mode == Mode.KEYBOARD) {
            hideKeyboard();
        } else {
            showKeyboard();
        }
    }

    /** 串流开始了：第一次自动弹出操作说明。 */
    public void onStreamStarted() {
        if (prefs.getBoolean("guide_auto", true) && guide.getVisibility() != View.VISIBLE) {
            showGuide(true);
        }
    }

    /** 抬起所有按住的键（界面暂停、断开前调用）。 */
    public void releaseKeys() {
        latch.releaseAll();
        textSender.cancel();
    }

    /** 麦克风的情况变了（Host 通知）：更新按钮上的标记和打开着的菜单；被自动关掉时说明原因。 */
    public void onMicChanged() {
        MicInfo m = host.mic();
        fab.setMicOn(m.on);
        if (micWasOn && !m.on && m.message != null) {
            Toast.makeText(activity, m.message, Toast.LENGTH_LONG).show();
        }
        micWasOn = m.on;
        // 连接状态每秒都会通知一次：麦克风这一项没变就不重建菜单，免得正好按着的那一项被换掉、点了没反应
        String shown = m.on + "|" + m.sending + "|" + m.canToggle + "|" + m.text;
        boolean same = shown.equals(micShown);
        micShown = shown;
        if (!same && menuPanel.getVisibility() == View.VISIBLE && !menuConfirming) {
            buildMenu();
            positionMenu();
        }
    }

    /**
     * 连接的情况（没有的传 null）：正在重连、对方键鼠被拦住、线路拥堵。连接状态每次通知都可以调，
     * 内容没变就什么也不做（规则见 {@link NoticeBoard}）。
     */
    public void setNotices(String reconnect, String hostInput, String advice) {
        notices.update(SystemClock.uptimeMillis(), reconnect, hostInput, advice);
        refreshNotice();
    }

    private void refreshNotice() {
        long now = SystemClock.uptimeMillis();
        root.removeCallbacks(refreshNotice);
        String t = notices.text(now);
        if (t == null) {
            notice.setVisibility(View.GONE);
        } else {
            if (!t.contentEquals(notice.getText())) {
                notice.setText(t);
            }
            if (notice.getVisibility() != View.VISIBLE) {
                notice.setVisibility(View.VISIBLE);
                debug("提示条：" + t);
            }
        }
        long next = notices.nextIn(now);
        if (next >= 0) {
            root.postDelayed(refreshNotice, next + 20);
        }
    }

    public void destroy() {
        root.removeCallbacks(refreshNotice);
        releaseKeys();
        ImeTarget.setKeyObserver(null);
        ImeTarget.release(imeView);
        VvGameHooks.setExtraKeyModifiers(0);
    }

    // ---- 屏幕键盘 ----

    private void showKeyboard() {
        closePopups();
        if (mode == Mode.TEXT) {
            closeTextBar(false);
        }
        mode = Mode.KEYBOARD;
        showRequestedAt = SystemClock.uptimeMillis();
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            imeVisible = true; // 旧系统看不到键盘的真实状态，按“请求了就是显示着”算
        }
        ImeTarget.show(imeView);
        AppLog.i("呼出屏幕键盘");
        updateDock();
    }

    private void hideKeyboard() {
        mode = Mode.NONE;
        ImeTarget.hide(imeView);
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            imeVisible = false;
        }
        AppLog.i("收起屏幕键盘");
        updateDock();
    }

    private void onInsets(boolean visible, int imeH, int navH) {
        boolean was = imeVisible;
        imeVisible = visible;
        imeBottom = visible ? imeH : 0;
        navBottom = navH;
        if (was != visible) {
            debug("屏幕键盘" + (visible ? "显示，高 " + imeH + " 像素" : "已隐藏"));
        }
        if (was && !visible && mode == Mode.KEYBOARD
                && SystemClock.uptimeMillis() - showRequestedAt > 800) {
            // 用户自己用返回键或键盘上的按钮收起了键盘
            mode = Mode.NONE;
            ImeTarget.release(imeView);
        }
        updateDock();
    }

    // ---- 文字输入条 ----

    private void openTextBar() {
        closePopups();
        if (mode == Mode.KEYBOARD) {
            ImeTarget.release(imeView);
        }
        mode = Mode.TEXT;
        showRequestedAt = SystemClock.uptimeMillis();
        updateDock();
        final View input = textBar.input;
        input.requestFocus();
        input.post(() -> {
            InputMethodManager imm = (InputMethodManager) activity.getSystemService(Context.INPUT_METHOD_SERVICE);
            if (imm != null) {
                imm.showSoftInput(input, 0);
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R && input.getWindowInsetsController() != null) {
                input.getWindowInsetsController().show(WindowInsets.Type.ime());
            }
        });
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            imeVisible = true;
        }
        AppLog.i("打开文字输入条");
    }

    private void closeTextBar(boolean refocusStream) {
        View input = textBar.input;
        InputMethodManager imm = (InputMethodManager) activity.getSystemService(Context.INPUT_METHOD_SERVICE);
        if (imm != null) {
            imm.hideSoftInputFromWindow(input.getWindowToken(), 0);
        }
        input.clearFocus();
        if (refocusStream) {
            imeView.requestFocus();
        }
        mode = Mode.NONE;
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            imeVisible = false;
        }
        updateDock();
    }

    @Override
    public String onSendText(String text, boolean enterAfter) {
        latch.releaseAll(); // 免得锁着的 Ctrl 等和文字搅在一起
        TextPlan plan = TextPlan.of(text, enterAfter);
        textSender.send(plan);
        AppLog.i("发送文字：" + plan.sentChars + " 个字，分 " + plan.steps.size() + " 步，跳过 " + plan.skipped + " 个");
        StringBuilder s = new StringBuilder("已发送 " + plan.sentChars + " 个字");
        if (enterAfter) {
            s.append("，并按了回车");
        }
        if (plan.skipped > 0) {
            s.append("。有 ").append(plan.skipped).append(" 个表情等特殊字符发不过去，已跳过");
        }
        return s.append("。").toString();
    }

    @Override
    public void onTextBarClose() {
        closeTextBar(true);
    }

    // ---- 辅助键排 ----

    @Override
    public void onKeyBarClose() {
        keyBarPinned = false;
        if (mode == Mode.KEYBOARD) {
            hideKeyboard();
        } else {
            updateDock();
        }
    }

    @Override
    public void onModifiersChanged() {
        VvGameHooks.setExtraKeyModifiers(latch.activeMask());
        keyBar.onModifiersChanged();
    }

    @Override
    public void onImeKeyDone() {
        latch.onExternalKeyDone();
    }

    private boolean keyBarShown() {
        return mode == Mode.KEYBOARD || keyBarPinned;
    }

    /** 摆放底部的输入条和键排：贴在屏幕键盘上面（Android 11 起）；更早的系统量不到键盘高度，键盘开着时放到屏幕顶上。 */
    private void updateDock() {
        textBar.setVisibility(mode == Mode.TEXT ? View.VISIBLE : View.GONE);
        boolean kb = keyBarShown();
        keyBar.setVisibility(kb ? View.VISIBLE : View.GONE);
        boolean any = mode == Mode.TEXT || kb;
        dock.setVisibility(any ? View.VISIBLE : View.GONE);
        if (!kb) {
            latch.releaseAll();
        }
        FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) dock.getLayoutParams();
        boolean top = Build.VERSION.SDK_INT < Build.VERSION_CODES.R && imeVisible;
        lp.gravity = top ? Gravity.TOP : Gravity.BOTTOM;
        lp.bottomMargin = top ? 0 : Math.max(imeBottom, navBottom);
        lp.topMargin = top ? Style.dp(activity, 6) : 0;
        dock.setLayoutParams(lp);
        dock.post(this::updateReserved);
    }

    private void updateReserved() {
        FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) dock.getLayoutParams();
        boolean bottom = (lp.gravity & Gravity.VERTICAL_GRAVITY_MASK) == Gravity.BOTTOM;
        reservedBottom = dock.getVisibility() == View.VISIBLE && bottom
                ? lp.bottomMargin + dock.getHeight() : imeBottom;
        fab.setBottomReserved(reservedBottom);
        // 旧系统上输入条、键排放在屏幕顶上时，提示条排在它们下面
        FrameLayout.LayoutParams nlp = (FrameLayout.LayoutParams) notice.getLayoutParams();
        int noticeTop = Style.dp(activity, NOTICE_TOP_DP)
                + (dock.getVisibility() == View.VISIBLE && !bottom ? lp.topMargin + dock.getHeight() : 0);
        if (nlp.topMargin != noticeTop) {
            nlp.topMargin = noticeTop;
            notice.setLayoutParams(nlp);
        }
        if (menuPanel.getVisibility() == View.VISIBLE) {
            positionMenu(); // 菜单开着时键盘弹出或收起：重新摆一次
        }
    }

    // ---- 悬浮按钮和菜单 ----

    @Override
    public void onButtonClick() {
        if (menuPanel.getVisibility() == View.VISIBLE) {
            closePopups();
        } else {
            openMenu();
        }
    }

    @Override
    public void onButtonMoved() {
        // 位置已经由按钮自己记住
    }

    private void openMenu() {
        menuConfirming = false;
        buildMenu();
        scrim.setBackgroundColor(0x00000000);
        scrim.setVisibility(View.VISIBLE);
        menuPanel.setVisibility(View.VISIBLE);
        fab.setActive(true);
        menuScroll.scrollTo(0, 0);
        menuPanel.bringToFront();
        positionMenu();
        debug("菜单已打开");
    }

    private void positionMenu() {
        menuPanel.post(() -> {
            int gap = Style.dp(activity, 8);
            int w = menuPanel.getWidth(), h = menu.getHeight() + menuFooter.getHeight();
            int avail = Math.max(Style.dp(activity, MENU_MIN_DP), root.getHeight() - reservedBottom - 2 * gap);
            FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) menuPanel.getLayoutParams();
            int wantH = h > avail ? avail : ViewGroup.LayoutParams.WRAP_CONTENT;
            if (lp.height != wantH) {
                lp.height = wantH;
                menuPanel.setLayoutParams(lp);
            }
            int realH = Math.min(h, avail);
            float x = fab.isOnRight() ? fab.getTranslationX() - w - gap : fab.getTranslationX() + fab.getWidth() + gap;
            x = Math.max(gap, Math.min(x, root.getWidth() - w - gap));
            float y = fab.getTranslationY();
            y = Math.max(gap, Math.min(y, root.getHeight() - reservedBottom - realH - gap));
            menuPanel.setTranslationX(x);
            menuPanel.setTranslationY(y);
        });
    }

    private void buildMenu() {
        menu.removeAllViews();
        menuFooter.removeAllViews();
        if (menuConfirming) {
            TextView q = Style.text(activity, "断开与对面电脑的连接？", 17, Style.TEXT);
            q.setTypeface(Typeface.DEFAULT_BOLD);
            int p = Style.dp(activity, 10);
            q.setPadding(p, p, p, Style.dp(activity, 4));
            menu.addView(q);
            TextView hint = Style.text(activity, "断开后要重新连接才能再控制。", 14, Style.TEXT_2);
            hint.setPadding(p, 0, p, p);
            menu.addView(hint);
            LinearLayout row = new LinearLayout(activity);
            row.setGravity(Gravity.END);
            row.setPadding(p, 0, p, p);
            TextView cancel = Style.button(activity, "取消", false);
            cancel.setOnClickListener(v -> {
                menuConfirming = false;
                buildMenu();
                positionMenu();
            });
            TextView ok = Style.button(activity, "断开", true);
            ok.setBackground(Style.pressable(activity, Style.DANGER, 0xFFFFB3AD, 10));
            ok.setOnClickListener(v -> {
                closePopups();
                AppLog.i("从悬浮菜单断开连接");
                releaseKeys();
                host.disconnect();
            });
            row.addView(cancel, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, Style.dp(activity, 44)));
            LinearLayout.LayoutParams olp = new LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, Style.dp(activity, 44));
            olp.leftMargin = Style.dp(activity, 8);
            row.addView(ok, olp);
            menuFooter.addView(row);
            return;
        }
        boolean trackpad = host.isTrackpadMode();
        item(mode == Mode.KEYBOARD ? "收起屏幕键盘" : "屏幕键盘", "打字、按回车、删除", Style.TEXT, v -> {
            closePopups();
            toggleKeyboard();
        });
        item(keyBarShown() ? "收起辅助键" : "辅助键", "Esc、Ctrl、Alt、Win、F1…，复制、粘贴等组合键", Style.TEXT, v -> {
            closePopups();
            if (keyBarShown()) {
                onKeyBarClose();
            } else {
                keyBarPinned = true;
                updateDock();
            }
        });
        item(mode == Mode.TEXT ? "关闭文字输入" : "打字（中文）", "用平板的输入法打好一段，再发过去", Style.TEXT, v -> {
            closePopups();
            if (mode == Mode.TEXT) {
                closeTextBar(true);
            } else {
                openTextBar();
            }
        });
        item("触摸方式：" + (trackpad ? "当触摸板用" : "点哪是哪"),
                "点一下改成：" + (trackpad ? "点哪是哪" : "当触摸板用"), Style.TEXT, v -> {
                    boolean now = !host.isTrackpadMode();
                    host.setTrackpadMode(now);
                    AppLog.i("触摸方式改为：" + (now ? "当触摸板用" : "点哪是哪"));
                    Toast.makeText(activity, "触摸方式：" + (now ? "当触摸板用" : "点哪是哪"), Toast.LENGTH_SHORT).show();
                    closePopups();
                });
        if (micDeniedPrompt) {
            micDeniedItems();
        } else {
            MicInfo m = host.mic();
            String title = "麦克风：" + (m.on ? (m.sending ? "开启中" : "正在打开…") : "关");
            int color = m.on ? Style.DANGER : (m.canToggle ? Style.TEXT : Style.TEXT_2);
            item(title, m.on ? "点一下关掉。" + m.text : m.text, color, v -> toggleMic());
        }
        item("操作说明", "单击、右键、滚动、拖动怎么做", Style.TEXT, v -> showGuide(false));
        // 固定在最下面，不跟着滚动：横屏开着键盘时地方小，也要一眼看得到
        item(menuFooter, "断开连接", null, Style.DANGER, v -> {
            menuConfirming = true;
            buildMenu();
            positionMenu();
        });
    }

    // ---- 麦克风 ----

    private void toggleMic() {
        MicInfo m = host.mic();
        if (m.on) {
            AppLog.i("从悬浮菜单关掉麦克风");
            host.setMic(false);
            closePopups();
            return;
        }
        if (!m.canToggle) {
            Toast.makeText(activity, m.text, Toast.LENGTH_LONG).show();
            return;
        }
        if (MicCapture.hasPermission(activity)) {
            AppLog.i("从悬浮菜单打开麦克风");
            host.setMic(true);
            closePopups();
            return;
        }
        // 没有录音权限：第一次（或者用户上次只是拒绝了一次）弹系统的对话框；已经被永久拒绝的，请用户去系统设置。
        boolean asked = prefs.getBoolean("mic_asked", false);
        if (asked && !canAskMicAgain()) {
            AppLog.i("麦克风权限之前被拒绝且不再询问，提示去系统设置");
            micDeniedPrompt = true;
            buildMenu();
            positionMenu();
            return;
        }
        prefs.edit().putBoolean("mic_asked", true).apply();
        micPermissionPending = true;
        closePopups();
        AppLog.i("申请麦克风权限");
        if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.M) {
            activity.requestPermissions(new String[] {Manifest.permission.RECORD_AUDIO}, REQ_MIC);
        }
        // 系统直接拒绝、没弹对话框时窗口焦点不会变：过一会儿也看一下结果。
        root.postDelayed(() -> {
            if (micPermissionPending && activity.hasWindowFocus()) {
                onWindowFocus(true);
            }
        }, 1500);
    }

    /** 系统还会不会再弹录音权限的对话框（Android 6 以前安装时就给了，不会走到要问的地方）。 */
    private boolean canAskMicAgain() {
        return Build.VERSION.SDK_INT >= Build.VERSION_CODES.M
                && activity.shouldShowRequestPermissionRationale(Manifest.permission.RECORD_AUDIO);
    }

    private void onWindowFocus(boolean hasFocus) {
        if (!hasFocus || !micPermissionPending) {
            return;
        }
        micPermissionPending = false;
        if (MicCapture.hasPermission(activity)) {
            AppLog.i("麦克风权限：允许");
            host.setMic(true);
        } else if (!canAskMicAgain()) {
            AppLog.i("麦克风权限：拒绝，且不再询问");
            micDeniedPrompt = true;
            openMenu();
        } else {
            AppLog.i("麦克风权限：拒绝");
            Toast.makeText(activity, "没有麦克风权限，麦克风没有打开。", Toast.LENGTH_LONG).show();
        }
    }

    /** 菜单里“权限被拒绝”的两项：说明，和去系统设置。 */
    private void micDeniedItems() {
        TextView q = Style.text(activity, "麦克风权限被拒绝了", 16, Style.TEXT);
        q.setTypeface(Typeface.DEFAULT_BOLD);
        int p = Style.dp(activity, 12);
        q.setPadding(p, Style.dp(activity, 8), p, Style.dp(activity, 2));
        menu.addView(q);
        TextView hint = Style.text(activity, "要使用麦克风，请在系统设置里允许 vv远程 使用麦克风。去设置会关掉远程画面（连接不会断），"
                + "回来后点“重新打开远程画面”。", 13, Style.TEXT_2);
        hint.setPadding(p, 0, p, Style.dp(activity, 6));
        menu.addView(hint);
        item("去系统设置", "打开 vv远程 的应用信息页 → 权限 → 麦克风", Style.ACCENT, v -> {
            micDeniedPrompt = false;
            closePopups();
            try {
                activity.startActivity(new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                        Uri.fromParts("package", activity.getPackageName(), null)));
            } catch (RuntimeException e) {
                Toast.makeText(activity, "打不开系统设置，请自己到系统设置的应用列表里找到 vv远程。", Toast.LENGTH_LONG).show();
            }
        });
        item("先不用麦克风", null, Style.TEXT_2, v -> {
            micDeniedPrompt = false;
            buildMenu();
            positionMenu();
        });
    }

    private void item(String title, String sub, int color, View.OnClickListener l) {
        item(menu, title, sub, color, l);
    }

    private void item(LinearLayout to, String title, String sub, int color, View.OnClickListener l) {
        LinearLayout it = new LinearLayout(activity);
        it.setOrientation(LinearLayout.VERTICAL);
        it.setGravity(Gravity.CENTER_VERTICAL);
        it.setMinimumHeight(Style.dp(activity, 50));
        int p = Style.dp(activity, 12);
        it.setPadding(p, Style.dp(activity, 6), p, Style.dp(activity, 6));
        it.setBackground(Style.pressable(activity, 0x00000000, Style.ITEM_PRESSED, 8));
        it.setClickable(true);
        it.setFocusable(false);
        it.setOnClickListener(l);
        TextView t = Style.text(activity, title, 16, color);
        it.addView(t);
        if (sub != null) {
            TextView s = Style.text(activity, sub, 13, Style.TEXT_2);
            it.addView(s);
        }
        it.setContentDescription(sub == null ? title : title + "，" + sub);
        to.addView(it, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT));
    }

    // ---- 操作说明 ----

    private void showGuide(boolean auto) {
        closePopups();
        guideAuto = auto;
        guide.fill(host.isTrackpadMode(), auto);
        scrim.setBackgroundColor(Style.SCRIM);
        scrim.setVisibility(View.VISIBLE);
        guide.setVisibility(View.VISIBLE);
        guide.bringToFront();
        sizeGuide();
        fab.setActive(true);
        debug("操作说明已显示" + (auto ? "（自动）" : ""));
    }

    private void sizeGuide() {
        int margin = Style.dp(activity, 16);
        int w = Math.min(root.getWidth() - 2 * margin, Style.dp(activity, 620));
        int h = Math.min(root.getHeight() - 2 * margin - reservedBottom, Style.dp(activity, 640));
        if (w <= 0 || h <= 0) {
            root.post(this::sizeGuide);
            return;
        }
        FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) guide.getLayoutParams();
        lp.width = w;
        lp.height = h;
        guide.setLayoutParams(lp);
    }

    @Override
    public void onGuideClosed(boolean dontAutoShow) {
        if (guideAuto && dontAutoShow) {
            prefs.edit().putBoolean("guide_auto", false).apply();
        }
        guide.setVisibility(View.GONE);
        scrim.setVisibility(View.GONE);
        fab.setActive(false);
    }

    private void closePopups() {
        if (guide.getVisibility() == View.VISIBLE) {
            // 点外面关掉说明：和点“知道了”一样
            onGuideClosed(guide.dontShowChecked());
        }
        menuPanel.setVisibility(View.GONE);
        scrim.setVisibility(View.GONE);
        menuConfirming = false;
        micDeniedPrompt = false;
        fab.setActive(false);
    }

    private void relayout() {
        fab.place();
        if (menuPanel.getVisibility() == View.VISIBLE) {
            positionMenu();
        }
        if (guide.getVisibility() == View.VISIBLE) {
            sizeGuide();
        }
    }

    private static void debug(String s) {
        if (com.vvremote.android.BuildConfig.DEBUG) {
            android.util.Log.i(TAG, s);
        }
    }
}
