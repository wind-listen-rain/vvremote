package com.vvremote.android.link;

import android.Manifest;
import android.annotation.SuppressLint;
import android.content.Context;
import android.content.pm.PackageManager;
import android.media.AudioFormat;
import android.media.AudioRecord;
import android.media.MediaRecorder;
import android.os.Build;
import android.os.Process;

/**
 * 平板的麦克风：用 {@link AudioRecord} 录音（音源 VOICE_COMMUNICATION，多数机器会打开系统的回声消除），
 * 48 kHz 单声道 16 位，在一个专门的线程上每 10 毫秒读一段交给 {@link Sink}（一般是 {@link VvSession#micPcm}，
 * 由 Rust 编码发出）。声音内容不写日志。
 *
 * <p>只在串流界面在前台、用户打开了麦克风时录音；关掉、离开前台、断开时立即 {@link #stop()}。
 * 线程安全：start / stop 可以在任何线程调用（一般在界面线程）。
 */
public final class MicCapture {
    /** 录到的声音交给谁（在录音线程上调用，不能做耗时的事）。 */
    public interface Sink {
        void pcm(short[] buf, int n);
    }

    public static final int SAMPLE_RATE = 48000;
    /** 每次读 10 毫秒。 */
    private static final int CHUNK = SAMPLE_RATE / 100;

    private final Object lock = new Object();
    private AudioRecord rec;
    private Thread thread;
    private volatile boolean running;
    /** 本次录了多少个采样（调试和日志用）。 */
    private volatile long samples;
    private String lastError;

    /** 有没有录音权限（Android 6 以下装应用时就给了）。 */
    public static boolean hasPermission(Context c) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.M) {
            return true;
        }
        return c.checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED;
    }

    public boolean isRunning() {
        return running;
    }

    public long samples() {
        return samples;
    }

    /** 上一次 {@link #start} 失败的原因（给用户看的中文）。 */
    public String lastError() {
        synchronized (lock) {
            return lastError;
        }
    }

    /** 开始录音。已经在录时什么也不做，返回 true；打不开麦克风时返回 false（原因见 {@link #lastError()}）。 */
    @SuppressLint("MissingPermission") // 调用方先查过权限；没权限时 AudioRecord 初始化失败，下面按失败处理
    public boolean start(Context c, final Sink sink) {
        synchronized (lock) {
            if (running) {
                return true;
            }
            lastError = null;
            if (!hasPermission(c)) {
                lastError = "没有使用麦克风的权限。";
                return false;
            }
            int min = AudioRecord.getMinBufferSize(SAMPLE_RATE, AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT);
            if (min <= 0) {
                lastError = "这台设备的麦克风不支持 48 kHz 录音。";
                AppLog.w("[麦克风] getMinBufferSize 返回 " + min);
                return false;
            }
            int size = Math.max(min, CHUNK * 2 * 8); // 至少 80 毫秒的缓冲
            AudioRecord r;
            try {
                r = new AudioRecord(MediaRecorder.AudioSource.VOICE_COMMUNICATION, SAMPLE_RATE,
                        AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT, size);
            } catch (RuntimeException e) {
                lastError = "打不开麦克风。";
                AppLog.w("[麦克风] 创建 AudioRecord 失败", e);
                return false;
            }
            if (r.getState() != AudioRecord.STATE_INITIALIZED) {
                r.release();
                lastError = "打不开麦克风（可能被别的应用占用了）。";
                AppLog.w("[麦克风] AudioRecord 没有初始化成功");
                return false;
            }
            try {
                r.startRecording();
            } catch (RuntimeException e) {
                r.release();
                lastError = "麦克风没能开始录音。";
                AppLog.w("[麦克风] startRecording 失败", e);
                return false;
            }
            rec = r;
            running = true;
            samples = 0;
            final AudioRecord ar = r;
            thread = new Thread(() -> loop(ar, sink), "vv-mic");
            thread.start();
            AppLog.i("[麦克风] 开始录音（48 kHz 单声道，缓冲 " + size + " 字节）");
            return true;
        }
    }

    private void loop(AudioRecord r, Sink sink) {
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO);
        short[] buf = new short[CHUNK];
        int errors = 0;
        while (running) {
            int n;
            try {
                n = r.read(buf, 0, buf.length);
            } catch (RuntimeException e) {
                AppLog.w("[麦克风] 读录音数据出错", e);
                break;
            }
            if (n > 0) {
                errors = 0;
                samples += n;
                try {
                    sink.pcm(buf, n);
                } catch (RuntimeException e) {
                    AppLog.w("[麦克风] 交出录音数据出错", e);
                }
            } else if (n < 0) {
                if (++errors > 50) {
                    AppLog.w("[麦克风] 连续读不到录音数据（" + n + "），停止");
                    break;
                }
                try {
                    Thread.sleep(10);
                } catch (InterruptedException e) {
                    break;
                }
            }
        }
        running = false;
    }

    /** 停止录音、释放麦克风。没在录时什么也不做。 */
    public void stop() {
        Thread t;
        AudioRecord r;
        synchronized (lock) {
            running = false;
            t = thread;
            r = rec;
            thread = null;
            rec = null;
        }
        if (r == null) {
            return;
        }
        try {
            r.stop();
        } catch (RuntimeException ignored) {
            // 已经停了
        }
        if (t != null) {
            try {
                t.join(500);
            } catch (InterruptedException ignored) {
                Thread.currentThread().interrupt();
            }
        }
        r.release();
        AppLog.i("[麦克风] 停止录音（这次录了 " + String.format(java.util.Locale.ROOT, "%.1f", samples / (double) SAMPLE_RATE)
                + " 秒）");
    }
}
