package com.vvremote.android.session;

import android.app.Activity;
import android.graphics.Point;
import android.os.Build;
import android.view.Display;

/** 屏幕原生分辨率和最高刷新率，交给 Rust 选画质。 */
public final class ScreenInfo {
    public final int width;
    public final int height;
    public final float refreshHz;

    private ScreenInfo(int width, int height, float refreshHz) {
        this.width = width;
        this.height = height;
        this.refreshHz = refreshHz;
    }

    @SuppressWarnings("deprecation")
    public static ScreenInfo of(Activity a) {
        try {
            Display d = a.getWindowManager().getDefaultDisplay();
            Point p = new Point();
            d.getRealSize(p);
            int w = p.x, h = p.y;
            float hz = d.getRefreshRate();
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                // 物理分辨率（Rust 不管横竖）；同一分辨率下取最高的刷新率（串流时上游会切到合适的模式）。
                Display.Mode cur = d.getMode();
                if (cur.getPhysicalWidth() > 0 && cur.getPhysicalHeight() > 0) {
                    w = cur.getPhysicalWidth();
                    h = cur.getPhysicalHeight();
                }
                for (Display.Mode m : d.getSupportedModes()) {
                    if (m.getPhysicalWidth() == cur.getPhysicalWidth() && m.getPhysicalHeight() == cur.getPhysicalHeight()) {
                        hz = Math.max(hz, m.getRefreshRate());
                    }
                }
            }
            return new ScreenInfo(w, h, hz);
        } catch (RuntimeException e) {
            return new ScreenInfo(0, 0, 0);
        }
    }

    @Override
    public String toString() {
        return width + "×" + height + " " + Math.round(refreshHz) + " Hz";
    }
}
