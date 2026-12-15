package com.vvremote.android.ui;

import android.app.Activity;
import android.os.Build;
import android.view.View;
import android.view.WindowInsets;
import android.widget.ImageButton;
import android.widget.TextView;

import com.vvremote.android.R;

/** 界面上的小工具。 */
final class Ui {
    private Ui() {}

    /**
     * 根布局按系统栏、刘海和键盘留出边距（targetSdk 36 在 Android 15 起强制全屏绘制，不处理会被状态栏盖住）。
     */
    static void applyInsets(View root) {
        final int l = root.getPaddingLeft(), t = root.getPaddingTop(), r = root.getPaddingRight(), b = root.getPaddingBottom();
        root.setOnApplyWindowInsetsListener((v, insets) -> {
            int il, it, ir, ib;
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                android.graphics.Insets s = insets.getInsets(WindowInsets.Type.systemBars()
                        | WindowInsets.Type.displayCutout() | WindowInsets.Type.ime());
                il = s.left;
                it = s.top;
                ir = s.right;
                ib = s.bottom;
            } else {
                il = insets.getSystemWindowInsetLeft();
                it = insets.getSystemWindowInsetTop();
                ir = insets.getSystemWindowInsetRight();
                ib = insets.getSystemWindowInsetBottom();
            }
            v.setPadding(l + il, t + it, r + ir, b + ib);
            return insets;
        });
        root.requestApplyInsets();
    }

    /** 颜色资源（minSdk 21：Context.getColor 要 API 23）。 */
    @SuppressWarnings("deprecation")
    static int color(android.content.Context c, int id) {
        return c.getResources().getColor(id);
    }

    /** 标题栏：标题、是否显示返回键。 */
    static void header(Activity a, CharSequence title, boolean back) {
        ((TextView) a.findViewById(R.id.header_title)).setText(title);
        ImageButton b = a.findViewById(R.id.header_back);
        if (back) {
            b.setVisibility(View.VISIBLE);
            b.setOnClickListener(v -> a.onBackPressed());
        }
    }
}
