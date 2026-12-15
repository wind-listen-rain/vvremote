package com.vvremote.android.stream;

import android.content.Context;
import android.content.res.ColorStateList;
import android.graphics.Color;
import android.graphics.drawable.Drawable;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.StateListDrawable;
import android.util.TypedValue;
import android.view.Gravity;
import android.widget.TextView;

/**
 * 串流画面上的悬浮层用的颜色和形状。画面上盖的东西统一用深色半透明（不跟随系统深浅色：底下是对面电脑的画面，
 * 深色在任何画面上都看得清，浅色模式和深色模式下一个样）。
 */
final class Style {
    private Style() {}

    static final int PANEL = 0xF7202329;
    static final int PANEL_BORDER = 0x33FFFFFF;
    static final int TEXT = 0xFFF2F4F7;
    static final int TEXT_2 = 0xFFA9B0BC;
    static final int ACCENT = 0xFF6FA6FF;
    static final int ACCENT_TEXT = 0xFF0B1A33;
    static final int DANGER = 0xFFFF8A80;
    static final int KEY = 0x24FFFFFF;
    static final int KEY_PRESSED = 0x55FFFFFF;
    static final int ITEM_PRESSED = 0x22FFFFFF;
    static final int SCRIM = 0x66000000;

    static int dp(Context c, float v) {
        return Math.round(TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_DIP, v, c.getResources().getDisplayMetrics()));
    }

    static GradientDrawable round(Context c, int color, float radiusDp) {
        GradientDrawable g = new GradientDrawable();
        g.setColor(color);
        g.setCornerRadius(dp(c, radiusDp));
        return g;
    }

    static GradientDrawable panel(Context c) {
        GradientDrawable g = round(c, PANEL, 14);
        g.setStroke(Math.max(1, dp(c, 0.7f)), PANEL_BORDER);
        return g;
    }

    /** 按下时变亮的背景。 */
    static Drawable pressable(Context c, int normal, int pressed, float radiusDp) {
        StateListDrawable s = new StateListDrawable();
        s.addState(new int[]{android.R.attr.state_pressed}, round(c, pressed, radiusDp));
        s.addState(new int[]{}, round(c, normal, radiusDp));
        return s;
    }

    static TextView text(Context c, CharSequence s, float sp, int color) {
        TextView t = new TextView(c);
        t.setText(s);
        t.setTextSize(TypedValue.COMPLEX_UNIT_SP, sp);
        t.setTextColor(color);
        return t;
    }

    /** 深色面板上的文字按钮。 */
    static TextView button(Context c, CharSequence s, boolean primary) {
        TextView b = text(c, s, 16, primary ? ACCENT_TEXT : TEXT);
        b.setGravity(Gravity.CENTER);
        b.setMinHeight(dp(c, 44));
        b.setMinWidth(dp(c, 64));
        b.setPadding(dp(c, 16), 0, dp(c, 16), 0);
        b.setBackground(primary ? pressable(c, ACCENT, 0xFF9CC2FF, 10) : pressable(c, KEY, KEY_PRESSED, 10));
        b.setClickable(true);
        b.setFocusable(false);
        return b;
    }

    static ColorStateList tint(int color) {
        return ColorStateList.valueOf(color);
    }

    static int alpha(int color, float a) {
        return Color.argb(Math.round(255 * a), Color.red(color), Color.green(color), Color.blue(color));
    }
}
