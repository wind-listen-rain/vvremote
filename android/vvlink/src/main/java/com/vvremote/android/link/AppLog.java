package com.vvremote.android.link;

import android.util.Log;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.OutputStreamWriter;
import java.io.Writer;
import java.nio.charset.StandardCharsets;
import java.text.SimpleDateFormat;
import java.util.Date;
import java.util.Locale;

/**
 * 应用（Java 一侧）的日志：写到 logcat，同时追加到 数据目录/logs/app.log（超过 2 MB 轮转为 app.log.old），
 * 供“导出日志”带走。所有内容先经过 {@link Redactor}。不要往这里写配对码、PIN、访问密钥。
 */
public final class AppLog {
    private static final String TAG = "vv远程";
    private static final long MAX_BYTES = 2L * 1024 * 1024;
    private static File file;

    private AppLog() {}

    public static synchronized void init(File logsDir) {
        //noinspection ResultOfMethodCallIgnored
        logsDir.mkdirs();
        file = new File(logsDir, "app.log");
    }

    public static void i(String msg) {
        write('I', msg, null);
    }

    public static void w(String msg) {
        write('W', msg, null);
    }

    public static void w(String msg, Throwable t) {
        write('W', msg, t);
    }

    public static void e(String msg, Throwable t) {
        write('E', msg, t);
    }

    private static void write(char level, String msg, Throwable t) {
        String text = Redactor.redact(t == null ? msg : msg + "：" + Redactor.redact(String.valueOf(t)));
        switch (level) {
            case 'E': Log.e(TAG, text); break;
            case 'W': Log.w(TAG, text); break;
            default: Log.i(TAG, text); break;
        }
        synchronized (AppLog.class) {
            if (file == null) {
                return;
            }
            try {
                if (file.length() > MAX_BYTES) {
                    File old = new File(file.getParentFile(), "app.log.old");
                    //noinspection ResultOfMethodCallIgnored
                    old.delete();
                    //noinspection ResultOfMethodCallIgnored
                    file.renameTo(old);
                }
                String ts = new SimpleDateFormat("yyyy-MM-dd HH:mm:ss.SSS", Locale.ROOT).format(new Date());
                try (Writer w = new OutputStreamWriter(new FileOutputStream(file, true), StandardCharsets.UTF_8)) {
                    w.write(ts + " " + level + " " + text + "\n");
                }
            } catch (IOException ignored) {
                // 写不了日志不影响使用
            }
        }
    }
}
