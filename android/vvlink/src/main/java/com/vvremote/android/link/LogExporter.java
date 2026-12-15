package com.vvremote.android.link;

import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.os.Build;
import android.os.Process;

import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;
import java.text.SimpleDateFormat;
import java.util.Arrays;
import java.util.Date;
import java.util.Locale;
import java.util.zip.ZipEntry;
import java.util.zip.ZipOutputStream;

/**
 * “导出日志”：把 Rust 的日志（vvremote.log）、应用日志（app.log）、本应用的系统日志（logcat，含上游 Moonlight 的输出）
 * 和一份说明打成 zip，交给系统分享面板。所有文字都先经过 {@link Redactor}；
 * 只按名字收这几种文件，不收数据目录里的身份密钥、已配对电脑、证书等文件。
 */
public final class LogExporter {
    /** 单个文件最多取末尾这么多字节。 */
    private static final int MAX_FILE_BYTES = 8 * 1024 * 1024;
    private static final String[] LOG_FILES = {"vvremote.log", "vvremote.log.old", "app.log", "app.log.old"};

    private LogExporter() {}

    /** 生成压缩包（在调用线程上做，可能要一两秒），返回文件。 */
    public static File export(Context context, String appVersion) throws IOException {
        File dir = new File(context.getCacheDir(), "exports");
        //noinspection ResultOfMethodCallIgnored
        dir.mkdirs();
        // 旧的只留最近 3 个
        File[] old = dir.listFiles();
        if (old != null && old.length >= 3) {
            Arrays.sort(old, (a, b) -> Long.compare(a.lastModified(), b.lastModified()));
            for (int i = 0; i <= old.length - 3; i++) {
                //noinspection ResultOfMethodCallIgnored
                old[i].delete();
            }
        }
        String ts = new SimpleDateFormat("yyyyMMdd-HHmmss", Locale.ROOT).format(new Date());
        File out = new File(dir, "vv远程-安卓-日志-" + ts + ".zip");
        File logs = VvSettings.logsDir(context);
        try (ZipOutputStream zip = new ZipOutputStream(new java.io.FileOutputStream(out))) {
            put(zip, "说明.txt", readme(context, appVersion));
            for (String name : LOG_FILES) {
                File f = new File(logs, name);
                if (f.isFile()) {
                    put(zip, name, Redactor.redact(readTail(f)));
                }
            }
            put(zip, "logcat.txt", Redactor.redact(logcat()));
        }
        AppLog.i("已导出日志：" + out.getName() + "（" + out.length() / 1024 + " KB）");
        return out;
    }

    /** 打开系统分享面板。 */
    public static void share(Context context, File zip) {
        Uri uri = ExportProvider.uriFor(context, zip);
        Intent send = new Intent(Intent.ACTION_SEND)
                .setType("application/zip")
                .putExtra(Intent.EXTRA_STREAM, uri)
                .putExtra(Intent.EXTRA_SUBJECT, zip.getName())
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        Intent chooser = Intent.createChooser(send, "发送日志");
        if (!(context instanceof android.app.Activity)) {
            chooser.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        }
        context.startActivity(chooser);
    }

    private static String readme(Context context, String appVersion) {
        return "vv远程 安卓版日志\n"
                + "导出时间：" + new SimpleDateFormat("yyyy-MM-dd HH:mm:ss Z", Locale.ROOT).format(new Date()) + "\n"
                + "应用版本：" + appVersion + "\n"
                + "系统：Android " + Build.VERSION.RELEASE + "（API " + Build.VERSION.SDK_INT + "）\n"
                + "设备：" + Build.MANUFACTURER + " " + Build.MODEL + "\n"
                + "处理器架构：" + Arrays.toString(Build.SUPPORTED_ABIS) + "\n"
                + "\n文件：\n"
                + "  vvremote.log(.old)：连接层（Rust）的日志：查找对方、配对、隧道、测速、画质\n"
                + "  app.log(.old)：应用界面和画面配对的日志\n"
                + "  logcat.txt：本应用的系统日志（含串流画面部分 Moonlight 的输出）\n"
                + "\n日志里不含配对码、画面配对 PIN 和服务器访问密钥。\n";
    }

    private static String readTail(File f) throws IOException {
        long len = f.length();
        try (InputStream in = new FileInputStream(f)) {
            if (len > MAX_FILE_BYTES) {
                long skip = len - MAX_FILE_BYTES;
                while (skip > 0) {
                    long n = in.skip(skip);
                    if (n <= 0) {
                        break;
                    }
                    skip -= n;
                }
            }
            ByteArrayOutputStream bo = new ByteArrayOutputStream();
            byte[] buf = new byte[64 * 1024];
            int n;
            while ((n = in.read(buf)) > 0) {
                bo.write(buf, 0, n);
            }
            return new String(bo.toByteArray(), StandardCharsets.UTF_8);
        }
    }

    /** 本进程的系统日志（Android 7 起按进程号过滤；更老的系统里应用本来就只能读到自己的）。 */
    private static String logcat() {
        StringBuilder sb = new StringBuilder();
        java.lang.Process p = null;
        try {
            String[] cmd = Build.VERSION.SDK_INT >= Build.VERSION_CODES.N
                    ? new String[]{"logcat", "-d", "-v", "threadtime", "--pid=" + Process.myPid()}
                    : new String[]{"logcat", "-d", "-v", "threadtime"};
            p = Runtime.getRuntime().exec(cmd);
            try (BufferedReader r = new BufferedReader(new InputStreamReader(p.getInputStream(), StandardCharsets.UTF_8))) {
                String line;
                while ((line = r.readLine()) != null) {
                    sb.append(line).append('\n');
                    if (sb.length() > MAX_FILE_BYTES) {
                        sb.delete(0, sb.length() - MAX_FILE_BYTES / 2);
                    }
                }
            }
        } catch (IOException e) {
            sb.append("（读取系统日志失败：").append(e).append("）\n");
        } finally {
            if (p != null) {
                p.destroy();
            }
        }
        return sb.toString();
    }

    private static void put(ZipOutputStream zip, String name, String text) throws IOException {
        zip.putNextEntry(new ZipEntry(name));
        zip.write(text.getBytes(StandardCharsets.UTF_8));
        zip.closeEntry();
    }
}
