package com.vvremote.android.link;

import android.app.Activity;
import android.view.View;

/**
 * 上游 Game.java（和 StreamView.java）里的接线钩子（那几处都用“// vv远程：”标出）。应用启动时由 :app 设置监听者。
 * 这样上游代码只依赖这个小类，不依赖我们的界面和会话编排。
 */
public final class VvGameHooks {
    /** 串流画面的意图里，由我们放入的画质参数（覆盖上游串流设置里的分辨率、帧率、码率）。 */
    public static final String EXTRA_WIDTH = "vv.width";
    public static final String EXTRA_HEIGHT = "vv.height";
    public static final String EXTRA_FPS = "vv.fps";
    public static final String EXTRA_BITRATE_KBPS = "vv.bitrate_kbps";

    public interface Listener {
        /** 串流已经开始（上游 Game.connectionStarted），在界面线程上调用。 */
        void onStreamStarted(Activity game);
    }

    /** 串流画面上的悬浮按钮、辅助键、文字输入等（由 :app 实现）。 */
    public interface OverlayHooks {
        /**
         * 上游 Game.onCreate 里画面视图和连接对象都建好了。{@code connection} 是上游的 NvConnection
         * （这个模块不依赖上游类，所以用 Object 传过去，由 :app 转换）。
         */
        void onGameViewsReady(Activity game, View streamView, Object connection);

        /** 要呼出 / 收起屏幕键盘（上游三指轻点走这里）。返回 true 表示已处理。 */
        boolean toggleKeyboard(Activity game);
    }

    private static volatile Listener listener;
    private static volatile OverlayHooks overlayHooks;
    private static volatile int extraKeyModifiers;

    private VvGameHooks() {}

    public static void setListener(Listener l) {
        listener = l;
    }

    public static void setOverlayHooks(OverlayHooks h) {
        overlayHooks = h;
    }

    public static void streamStarted(Activity game) {
        Listener l = listener;
        if (l != null) {
            try {
                l.onStreamStarted(game);
            } catch (RuntimeException e) {
                AppLog.e("处理“串流已开始”时出错", e);
            }
        }
    }

    public static void gameViewsReady(Activity game, View streamView, Object connection) {
        OverlayHooks h = overlayHooks;
        if (h != null) {
            try {
                h.onGameViewsReady(game, streamView, connection);
            } catch (RuntimeException e) {
                AppLog.e("加载串流画面上的按钮时出错", e);
            }
        }
    }

    public static boolean toggleKeyboard(Activity game) {
        OverlayHooks h = overlayHooks;
        if (h != null) {
            try {
                return h.toggleKeyboard(game);
            } catch (RuntimeException e) {
                AppLog.e("呼出屏幕键盘时出错", e);
            }
        }
        return false;
    }

    /**
     * 辅助键排里锁住的修饰键位（Ctrl、Alt 等）。上游 Game 发按键时把它并进修饰键位，
     * 这样屏幕键盘打出的键和锁住的修饰键一起生效。
     */
    public static int extraKeyModifiers() {
        return extraKeyModifiers;
    }

    public static void setExtraKeyModifiers(int mask) {
        extraKeyModifiers = mask;
    }
}
