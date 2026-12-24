package com.vvremote.android.link;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.IBinder;

/**
 * 连接期间的前台服务：让系统知道应用在后台也有正在进行的连接（切到别的应用、锁屏时不被冻结），
 * 并在通知栏给出“断开”。会话本身在 {@link VvSession} 里，这个服务只负责保活和通知。
 * 用户从最近任务里划掉应用时，在这里结束会话（让 Rust 告诉对方并收尾）。
 */
public final class LinkService extends Service {
    private static final String CHANNEL = "vv_link";
    private static final int NOTIFICATION_ID = 1;
    private static final String ACTION_UPDATE = "com.vvremote.android.link.UPDATE";
    private static final String ACTION_DISCONNECT = "com.vvremote.android.link.DISCONNECT";
    private static final String EXTRA_TEXT = "text";

    private static volatile String lastText = "正在连接…";
    /** 已经进入前台。没进入前台就 stopService 会被系统判为“没有及时调用 startForeground”而崩溃。 */
    private static volatile boolean running;

    public static void start(Context context, String text) {
        lastText = text;
        Intent i = new Intent(context, LinkService.class).setAction(ACTION_UPDATE).putExtra(EXTRA_TEXT, text);
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.startForegroundService(i);
            } else {
                context.startService(i);
            }
        } catch (RuntimeException e) {
            // 例如应用已在后台时不允许启动前台服务：连接照常，只是没有保活
            AppLog.w("启动前台服务失败", e);
        }
    }

    /** 更新通知文字（服务没在运行时什么也不做）。 */
    public static void update(Context context, String text) {
        lastText = text;
        NotificationManager nm = notificationManager(context);
        if (nm != null && VvSession.current() != null) {
            try {
                nm.notify(NOTIFICATION_ID, build(context, text));
            } catch (RuntimeException ignored) {
                // 没有通知权限等
            }
        }
    }

    /** 会话结束时调用。服务还没进入前台时不停它：它进入前台后发现没有会话会自己停。 */
    public static void stop(Context context) {
        if (running) {
            context.stopService(new Intent(context, LinkService.class));
        }
    }

    @Override
    public void onDestroy() {
        running = false;
        super.onDestroy();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && ACTION_DISCONNECT.equals(intent.getAction())) {
            VvSession s = VvSession.current();
            if (s != null) {
                AppLog.i("用户在通知栏点了断开");
                s.close();
            }
            // 仍要满足 startForeground 的要求（这个意图也可能是用 startForegroundService 发来的）
        }
        String text = intent != null && intent.hasExtra(EXTRA_TEXT) ? intent.getStringExtra(EXTRA_TEXT) : lastText;
        Notification n = build(this, text);
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                startForeground(NOTIFICATION_ID, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE);
            } else {
                startForeground(NOTIFICATION_ID, n);
            }
            running = true;
        } catch (RuntimeException e) {
            AppLog.w("进入前台服务失败", e);
        }
        if (VvSession.current() == null) {
            stopSelf();
        }
        return START_NOT_STICKY;
    }

    @Override
    public void onTaskRemoved(Intent rootIntent) {
        // 用户从最近任务里划掉了应用：结束会话，给 Rust 一点时间告诉对方。
        VvSession s = VvSession.current();
        if (s != null) {
            AppLog.i("应用被划掉，结束连接");
            s.close();
            boolean done = s.awaitNativeEnd(1500);
            AppLog.i(done ? "连接已收尾" : "等连接收尾超时（对方会在超时后发现）");
        }
        stopSelf();
        super.onTaskRemoved(rootIntent);
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    /** 按名字取（minSdk 21：getSystemService(Class) 要 API 23）。 */
    private static NotificationManager notificationManager(Context context) {
        return (NotificationManager) context.getSystemService(Context.NOTIFICATION_SERVICE);
    }

    private static Notification build(Context context, String text) {
        NotificationManager nm = notificationManager(context);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && nm != null) {
            NotificationChannel ch = new NotificationChannel(CHANNEL, "连接状态", NotificationManager.IMPORTANCE_LOW);
            ch.setDescription("与电脑保持连接时显示");
            ch.setShowBadge(false);
            nm.createNotificationChannel(ch);
        }
        int piFlags = PendingIntent.FLAG_UPDATE_CURRENT
                | (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M ? PendingIntent.FLAG_IMMUTABLE : 0);
        Intent open = context.getPackageManager().getLaunchIntentForPackage(context.getPackageName());
        PendingIntent openPi = open == null ? null : PendingIntent.getActivity(context, 0,
                open.setFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_RESET_TASK_IF_NEEDED), piFlags);
        PendingIntent disconnectPi = PendingIntent.getService(context, 1,
                new Intent(context, LinkService.class).setAction(ACTION_DISCONNECT), piFlags);

        Notification.Builder b = Build.VERSION.SDK_INT >= Build.VERSION_CODES.O
                ? new Notification.Builder(context, CHANNEL)
                : new Notification.Builder(context);
        b.setSmallIcon(R.drawable.vv_ic_notification)
                .setContentTitle("vv远程")
                .setContentText(text)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setShowWhen(false)
                .addAction(new Notification.Action.Builder(0, "断开", disconnectPi).build());
        if (openPi != null) {
            b.setContentIntent(openPi);
        }
        return b.build();
    }
}
