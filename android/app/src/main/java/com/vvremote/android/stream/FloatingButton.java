package com.vvremote.android.stream;

import android.annotation.SuppressLint;
import android.content.Context;
import android.content.SharedPreferences;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.RectF;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewConfiguration;
import android.view.ViewGroup;

/**
 * 画面边上的圆形小按钮：点一下打开菜单；按住可以拖到任意高度，松手后贴到最近的左边或右边，位置记住。
 * 它自己吃掉所有落在它上面的触摸，不会漏给远程画面（点它不会在对面电脑上点一下）。
 */
@SuppressLint("ViewConstructor")
final class FloatingButton extends View {
    interface Callbacks {
        void onButtonClick();

        void onButtonMoved();
    }

    static final float SIZE_DP = 52;
    private static final int MIC_RED = 0xFFFF5A4F;
    private static final float MARGIN_DP = 6;
    private static final float IDLE_ALPHA = 0.6f;

    private final Paint bg = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint ring = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint icon = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final RectF r = new RectF();
    private final SharedPreferences prefs;
    private final Callbacks callbacks;
    private final int slop;

    /** 贴在右边（false = 左边）。 */
    private boolean right;
    /** 竖直位置：可用高度的比例 0..1。 */
    private float yFraction;
    /** 键盘等占住的底部高度：按钮暂时让开，不改记住的位置。 */
    private int bottomReserved;

    private float downRawX, downRawY, downTx, downTy;
    private boolean dragging;
    /** 麦克风开着：按钮上加红圈和红点，并且不变淡（一眼能看出“对方能听到你”）。 */
    private boolean micOn;
    private final Paint micRing = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint micDot = new Paint(Paint.ANTI_ALIAS_FLAG);

    FloatingButton(Context c, SharedPreferences prefs, Callbacks callbacks) {
        super(c);
        this.prefs = prefs;
        this.callbacks = callbacks;
        this.slop = ViewConfiguration.get(c).getScaledTouchSlop();
        right = prefs.getBoolean("fab_right", true);
        yFraction = prefs.getFloat("fab_y", 0.3f);
        bg.setColor(0xE6202329);
        ring.setStyle(Paint.Style.STROKE);
        ring.setStrokeWidth(Style.dp(c, 1.2f));
        ring.setColor(0x66FFFFFF);
        icon.setColor(Style.TEXT);
        icon.setStyle(Paint.Style.STROKE);
        icon.setStrokeWidth(Style.dp(c, 1.6f));
        icon.setStrokeCap(Paint.Cap.ROUND);
        micRing.setStyle(Paint.Style.STROKE);
        micRing.setStrokeWidth(Style.dp(c, 2.5f));
        micRing.setColor(MIC_RED);
        micDot.setColor(MIC_RED);
        setAlpha(IDLE_ALPHA);
        setFocusable(false);
        setContentDescription("vv远程 菜单（键盘、打字、操作说明、断开）");
        setLayoutParams(new ViewGroup.LayoutParams(Style.dp(c, SIZE_DP), Style.dp(c, SIZE_DP)));
    }

    boolean isOnRight() {
        return right;
    }

    void setBottomReserved(int px) {
        if (bottomReserved != px) {
            bottomReserved = px;
            place();
        }
    }

    /** 按记住的位置摆好（父视图尺寸变了也调用）。 */
    void place() {
        View p = (View) getParent();
        if (p == null || p.getWidth() == 0) {
            return;
        }
        int size = getWidth() > 0 ? getWidth() : Style.dp(getContext(), SIZE_DP);
        int margin = Style.dp(getContext(), MARGIN_DP);
        float x = right ? p.getWidth() - size - margin : margin;
        float range = Math.max(0, p.getHeight() - size - 2 * margin);
        float y = margin + yFraction * range;
        float maxY = p.getHeight() - size - margin - bottomReserved;
        if (bottomReserved > 0 && y > maxY) {
            y = Math.max(margin, maxY);
        }
        setTranslationX(x);
        setTranslationY(y);
    }

    void setActive(boolean active) {
        animate().alpha(active ? 0.95f : idleAlpha()).setDuration(150).start();
    }

    private float idleAlpha() {
        return micOn ? 0.95f : IDLE_ALPHA;
    }

    void setMicOn(boolean on) {
        if (micOn == on) {
            return;
        }
        micOn = on;
        setContentDescription(on ? "vv远程 菜单（麦克风开启中）" : "vv远程 菜单（键盘、打字、操作说明、断开）");
        animate().alpha(idleAlpha()).setDuration(150).start();
        invalidate();
    }

    boolean isMicOn() {
        return micOn;
    }

    @SuppressLint("ClickableViewAccessibility")
    @Override
    public boolean onTouchEvent(MotionEvent e) {
        View p = (View) getParent();
        switch (e.getActionMasked()) {
            case MotionEvent.ACTION_DOWN:
                downRawX = e.getRawX();
                downRawY = e.getRawY();
                downTx = getTranslationX();
                downTy = getTranslationY();
                dragging = false;
                animate().cancel();
                setAlpha(0.95f);
                if (getParent() != null) {
                    getParent().requestDisallowInterceptTouchEvent(true);
                }
                return true;
            case MotionEvent.ACTION_MOVE: {
                float dx = e.getRawX() - downRawX, dy = e.getRawY() - downRawY;
                if (!dragging && Math.hypot(dx, dy) > slop) {
                    dragging = true;
                }
                if (dragging && p != null) {
                    setTranslationX(clamp(downTx + dx, 0, p.getWidth() - getWidth()));
                    setTranslationY(clamp(downTy + dy, 0, p.getHeight() - getHeight()));
                }
                return true;
            }
            case MotionEvent.ACTION_UP:
                if (dragging) {
                    snap();
                } else {
                    setActive(false);
                    callbacks.onButtonClick();
                }
                return true;
            case MotionEvent.ACTION_CANCEL:
                if (dragging) {
                    snap();
                } else {
                    setActive(false);
                }
                return true;
            default:
                return true; // 多指等其他事件也吃掉
        }
    }

    private void snap() {
        View p = (View) getParent();
        if (p == null) {
            return;
        }
        int size = getWidth();
        int margin = Style.dp(getContext(), MARGIN_DP);
        right = getTranslationX() + size / 2f > p.getWidth() / 2f;
        float range = Math.max(1, p.getHeight() - size - 2 * margin);
        yFraction = clamp((getTranslationY() - margin) / range, 0, 1);
        prefs.edit().putBoolean("fab_right", right).putFloat("fab_y", yFraction).apply();
        float x = right ? p.getWidth() - size - margin : margin;
        animate().translationX(x).translationY(margin + yFraction * range).alpha(idleAlpha()).setDuration(180).start();
        callbacks.onButtonMoved();
    }

    private static float clamp(float v, float lo, float hi) {
        return Math.max(lo, Math.min(hi, v));
    }

    @Override
    protected void onDraw(Canvas c) {
        float w = getWidth(), h = getHeight();
        float rad = Math.min(w, h) / 2f;
        c.drawCircle(w / 2f, h / 2f, rad - ring.getStrokeWidth(), bg);
        c.drawCircle(w / 2f, h / 2f, rad - ring.getStrokeWidth(), ring);
        // 键盘图样：外框 + 两排键 + 空格键
        float kw = w * 0.46f, kh = h * 0.30f;
        float l = (w - kw) / 2f, t = (h - kh) / 2f;
        r.set(l, t, l + kw, t + kh);
        float cr = Style.dp(getContext(), 2.5f);
        c.drawRoundRect(r, cr, cr, icon);
        Paint dot = new Paint(icon);
        dot.setStyle(Paint.Style.FILL);
        float d = Math.max(1.5f, icon.getStrokeWidth() * 0.75f);
        for (int row = 0; row < 2; row++) {
            float y = t + kh * (0.32f + row * 0.26f);
            for (int i = 0; i < 4; i++) {
                float x = l + kw * (0.2f + i * 0.2f);
                c.drawCircle(x, y, d, dot);
            }
        }
        float sy = t + kh * 0.78f;
        c.drawLine(l + kw * 0.32f, sy, l + kw * 0.68f, sy, icon);
        if (micOn) {
            // 红圈 + 右上角的红点：麦克风开启中
            float rr = rad - micRing.getStrokeWidth() / 2f;
            c.drawCircle(w / 2f, h / 2f, rr, micRing);
            float dr = Style.dp(getContext(), 6);
            c.drawCircle(w - dr - Style.dp(getContext(), 1), dr + Style.dp(getContext(), 1), dr, micDot);
        }
    }
}
