package com.vvremote.android.glue;

import android.app.Activity;
import android.content.SharedPreferences;
import android.view.View;

import com.limelight.Game;
import com.limelight.nvstream.NvConnection;
import com.limelight.nvstream.input.KeyboardPacket;
import com.vvremote.android.link.VvGameHooks;
import com.vvremote.android.link.input.KeySink;
import com.vvremote.android.session.ConnectionController;
import com.vvremote.android.stream.StreamOverlay;

import java.util.WeakHashMap;

/**
 * 把 vv远程 的悬浮层（{@link StreamOverlay}）接到上游串流界面 Game 上：
 * 发按键和文字用上游的 NvConnection，切换触摸方式调 Game 里我们加的 {@code vvSetTouchscreenTrackpad}，
 * 断开走 {@link ConnectionController}。由 VvApplication 设为 {@link VvGameHooks} 的悬浮层钩子。
 */
public final class GameOverlay implements VvGameHooks.OverlayHooks {
    /** 上游 Game 用的触摸方式设置项（true = 当触摸板用）。 */
    private static final String PREF_TRACKPAD = "checkbox_touchscreen_trackpad";

    private final WeakHashMap<Activity, StreamOverlay> overlays = new WeakHashMap<>();
    /** 每个串流界面一个：连接状态变了时请悬浮层更新麦克风的标记和画面上方的提示条。 */
    private final WeakHashMap<Activity, ConnectionController.Observer> observers = new WeakHashMap<>();

    @Override
    public void onGameViewsReady(final Activity game, View streamView, Object connection) {
        final NvConnection conn = (NvConnection) connection;
        // 副屏方式下默认用“点哪是哪”：绝对坐标落在副屏上；触摸板模式移的是对方电脑唯一的那个指针，
        // 可能跑到主屏上去、在平板上看不见。只对这一次串流生效，不改用户的设置。
        @SuppressWarnings("deprecation")
        SharedPreferences sp = android.preference.PreferenceManager.getDefaultSharedPreferences(game);
        final boolean[] trackpadNow = {sp.getBoolean(PREF_TRACKPAD, true)};
        if (ConnectionController.get(game).extendActive() && trackpadNow[0] && game instanceof Game) {
            ((Game) game).vvSetTouchscreenTrackpad(false);
            trackpadNow[0] = false;
            com.vvremote.android.link.AppLog.i("[副屏] 这次串流用“点哪是哪”");
        }
        StreamOverlay o = StreamOverlay.attach(game, streamView, new NvKeySink(conn), new StreamOverlay.Host() {
            @SuppressWarnings("deprecation")
            private SharedPreferences prefs() {
                return android.preference.PreferenceManager.getDefaultSharedPreferences(game);
            }

            @Override
            public boolean isTrackpadMode() {
                return trackpadNow[0];
            }

            @Override
            public void setTrackpadMode(boolean trackpad) {
                trackpadNow[0] = trackpad;
                prefs().edit().putBoolean(PREF_TRACKPAD, trackpad).apply();
                if (game instanceof Game) {
                    ((Game) game).vvSetTouchscreenTrackpad(trackpad);
                }
            }

            @Override
            public void disconnect() {
                ConnectionController c = ConnectionController.get(game);
                c.disconnect(); // 连接结束后会自己关掉串流界面
                if (!c.isActive()) {
                    game.finish();
                }
            }

            @Override
            public StreamOverlay.MicInfo mic() {
                ConnectionController c = ConnectionController.get(game);
                StreamOverlay.MicInfo m = new StreamOverlay.MicInfo();
                m.supported = c.micSupported;
                m.on = c.micOn;
                m.sending = c.micSending;
                m.canToggle = c.micCanToggle();
                m.text = c.micStatusText();
                m.message = c.micMessage;
                return m;
            }

            @Override
            public void setMic(boolean on) {
                ConnectionController.get(game).setMic(on);
            }
        });
        overlays.put(game, o);
        ConnectionController.Observer obs = () -> {
            o.onMicChanged();
            updateNotices(game, o);
        };
        observers.put(game, obs);
        ConnectionController.get(game).addObserver(obs);
        updateNotices(game, o); // 打开画面之前就受阻的，也要说
    }

    /** 串流时连接页被画面完全盖住：重连、对方键鼠被拦住、线路拥堵要在画面上说。 */
    private static void updateNotices(Activity game, StreamOverlay o) {
        ConnectionController c = ConnectionController.get(game);
        o.setNotices(c.reconnectText, c.hostInputNotice, c.linkAdvice);
    }

    @Override
    public boolean toggleKeyboard(Activity game) {
        StreamOverlay o = overlays.get(game);
        if (o == null) {
            return false;
        }
        o.toggleKeyboard();
        return true;
    }

    public void onStreamStarted(Activity game) {
        StreamOverlay o = overlays.get(game);
        if (o != null) {
            o.onStreamStarted();
        }
    }

    /** 串流界面暂停（切到后台、关闭前）：抬起所有按住的键，免得对面留下按住的 Ctrl 等。 */
    public void onGamePaused(Activity game) {
        StreamOverlay o = overlays.get(game);
        if (o != null) {
            o.releaseKeys();
        }
    }

    public void onGameDestroyed(Activity game) {
        ConnectionController.Observer obs = observers.remove(game);
        if (obs != null) {
            ConnectionController.get(game).removeObserver(obs);
        }
        StreamOverlay o = overlays.remove(game);
        if (o != null) {
            o.destroy();
        }
    }

    /** 用上游 NvConnection 发按键（Windows 虚拟键码，和上游 KeyboardTranslator 的编码方式一样）和文字。 */
    static final class NvKeySink implements KeySink {
        /** 上游 KeyboardTranslator 的 KEY_PREFIX（0x80）放在高字节。 */
        private static final int KEY_PREFIX = 0x80 << 8;
        private final NvConnection conn;

        NvKeySink(NvConnection conn) {
            this.conn = conn;
        }

        @Override
        public void key(int vk, boolean down, int modifiers) {
            conn.sendKeyboardInput((short) (KEY_PREFIX | (vk & 0xFF)),
                    down ? KeyboardPacket.KEY_DOWN : KeyboardPacket.KEY_UP, (byte) modifiers, (byte) 0);
        }

        @Override
        public void text(String text) {
            conn.sendUtf8Text(text);
        }
    }
}
