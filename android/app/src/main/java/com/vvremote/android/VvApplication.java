package com.vvremote.android;

import android.app.Activity;
import android.app.Application;
import android.os.Build;
import android.os.Bundle;

import com.limelight.Game;
import com.vvremote.android.glue.GameOverlay;
import com.vvremote.android.link.AppLog;
import com.vvremote.android.link.VvBridge;
import com.vvremote.android.link.VvGameHooks;
import com.vvremote.android.link.VvSettings;
import com.vvremote.android.session.ConnectionController;

/** 进程启动：初始化日志和 Rust，跟踪上游串流界面 Game 的生命周期。 */
public class VvApplication extends Application {
    /**
     * 只在安卓模拟器上：上游原生库里的 OpenSSL 加载时会读 CPU 的 MIDR 寄存器判断型号，
     * 在 Apple 芯片 Mac 的 arm64 模拟器里这一步触发 SIGILL，应用一打开串流界面就崩。
     * 设置 OPENSSL_armcap 后 OpenSSL 跳过探测（真机上不设，按原样探测）。
     */
    private static void workAroundEmulatorCpuProbe() {
        // 只认模拟器专有的硬件名：判断宁可漏、不可错（真机被误判会被强行指定 CPU 能力，缺少对应指令的芯片会崩）。
        boolean emulator = "ranchu".equals(Build.HARDWARE) || "goldfish".equals(Build.HARDWARE);
        if (!emulator) {
            return;
        }
        try {
            // NEON | AES | SHA1 | SHA256 | PMULL（OpenSSL 的 ARMV7_NEON、ARMV8_AES、ARMV8_SHA1、ARMV8_SHA256、ARMV8_PMULL）
            android.system.Os.setenv("OPENSSL_armcap", "0x3d", true);
        } catch (Exception ignored) {
            // 设不上就按原样
        }
    }

    /**
     * 上游串流设置里两项的默认值，改成适合“用平板控制电脑桌面”的（上游的默认值是为打游戏定的）。
     * 只在用户还没动过这两项时写入；之后在“高级串流设置”里改了就以用户的为准。上游文件不用改。
     * <ul>
     *   <li>触摸屏：上游默认当触控板用（相对移动）；改为直接点哪是哪（轻点 = 左键，长按 = 右键，双指拖动 = 滚动）。</li>
     *   <li>外接鼠标：上游默认按打游戏的方式发送相对移动；改为“适合远程桌面的鼠标模式”（与电脑版的做法一致）。</li>
     * </ul>
     */
    @SuppressWarnings("deprecation")
    private void applyRemoteDesktopDefaults() {
        android.content.SharedPreferences p = android.preference.PreferenceManager.getDefaultSharedPreferences(this);
        android.content.SharedPreferences.Editor e = p.edit();
        if (!p.contains("checkbox_touchscreen_trackpad")) {
            e.putBoolean("checkbox_touchscreen_trackpad", false);
        }
        if (!p.contains("checkbox_absolute_mouse_mode")) {
            e.putBoolean("checkbox_absolute_mouse_mode", true);
        }
        e.apply();
    }

    @Override
    public void onCreate() {
        super.onCreate();
        workAroundEmulatorCpuProbe();
        applyRemoteDesktopDefaults();
        AppLog.init(VvSettings.logsDir(this));
        AppLog.i("应用启动：vv远程 " + BuildConfig.VERSION_NAME + "（" + BuildConfig.VERSION_CODE
                + (BuildConfig.DEBUG ? "，调试版" : "") + "），Android " + Build.VERSION.RELEASE
                + "（API " + Build.VERSION.SDK_INT + "），" + Build.MANUFACTURER + " " + Build.MODEL);
        VvBridge.nativeInit(this, VvSettings.dataDir(this).getAbsolutePath());

        final ConnectionController controller = ConnectionController.get(this);
        // 串流画面上的悬浮按钮、屏幕键盘、辅助键、文字输入、操作说明
        final GameOverlay overlay = new GameOverlay();
        VvGameHooks.setOverlayHooks(overlay);
        VvGameHooks.setListener(g -> {
            controller.onStreamStarted(g);
            overlay.onStreamStarted(g);
        });
        registerActivityLifecycleCallbacks(new ActivityLifecycleCallbacks() {
            @Override
            public void onActivityCreated(Activity a, Bundle b) {
                if (a instanceof Game) {
                    controller.onGameCreated(a);
                }
            }

            @Override
            public void onActivityDestroyed(Activity a) {
                if (a instanceof Game) {
                    overlay.onGameDestroyed(a);
                    controller.onGameDestroyed(a);
                }
            }

            @Override
            public void onActivityPaused(Activity a) {
                // 在上游 Game.onPause 的 super.onPause() 里调用，早于它在 onStop 里断开串流：此时还能把按住的键抬起
                if (a instanceof Game) {
                    overlay.onGamePaused(a);
                }
            }

            @Override public void onActivityStarted(Activity a) {}
            @Override public void onActivityResumed(Activity a) {}
            @Override
            public void onActivityStopped(Activity a) {
                // 串流界面离开前台：关掉麦克风（只在串流界面在前台时录音）
                if (a instanceof Game) {
                    controller.onGameStopped(a);
                }
            }
            @Override public void onActivitySaveInstanceState(Activity a, Bundle b) {}
        });
    }
}
