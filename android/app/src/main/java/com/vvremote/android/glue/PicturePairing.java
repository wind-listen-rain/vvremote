package com.vvremote.android.glue;

import android.content.Context;
import android.os.Handler;
import android.os.Looper;

import com.limelight.binding.PlatformBinding;
import com.limelight.computers.IdentityManager;
import com.limelight.nvstream.http.ComputerDetails;
import com.limelight.nvstream.http.LimelightCryptoProvider;
import com.limelight.nvstream.http.NvApp;
import com.limelight.nvstream.http.NvHTTP;
import com.limelight.nvstream.http.PairingManager;
import com.vvremote.android.link.AppLog;

import java.security.cert.X509Certificate;
import java.util.List;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/**
 * 画面配对（Moonlight 与对方 Sunshine 之间的 PIN 配对），经 127.0.0.1 上的隧道自动完成，用户看不到 PIN：
 * <ol>
 *   <li>用记住的证书查 serverinfo，已配对就跳过；</li>
 *   <li>否则生成 PIN，在另一个线程里调用会阻塞的 {@link PairingManager#pair}，约 1 秒后经 Rust 把 PIN 交给对方（只发一次）；</li>
 *   <li>取对方的应用列表，找到“Desktop”。</li>
 * </ol>
 * 在后台线程上运行，结果在界面线程上交给 {@link Listener}。
 */
public final class PicturePairing {
    /** 电脑版等 Moonlight 配对的时间。 */
    private static final long PAIR_TIMEOUT_MS = 45_000;
    /** 让 pair 先把请求发到对方，再交 PIN（电脑版等 0.5 秒）。 */
    private static final long PIN_DELAY_MS = 1_000;
    /** 串流的应用：Sunshine 的“Desktop”。 */
    public static final String DESKTOP_APP = "Desktop";

    public interface Listener {
        /** 要把 PIN 交给对方（在界面线程上调用，每次配对一次）。 */
        void submitPin(String pin);

        void onDone(Result result);

        void onFailed(String message);
    }

    public static final class Result {
        public final int appId;
        public final String appName;
        public final boolean hdrSupported;
        public final X509Certificate serverCert;
        public final String uniqueId;
        public final boolean pairedNow;

        Result(NvApp app, X509Certificate cert, String uniqueId, boolean pairedNow) {
            this.appId = app.getAppId();
            this.appName = app.getAppName();
            this.hdrSupported = app.isHdrSupported();
            this.serverCert = cert;
            this.uniqueId = uniqueId;
            this.pairedNow = pairedNow;
        }
    }

    private final Context context;
    private final String hostId;
    private final String host;
    private final int httpPort;
    private final int httpsPort;
    private final Listener listener;
    private final Handler main = new Handler(Looper.getMainLooper());
    private volatile boolean cancelled;
    private volatile String pinRejectedMessage;
    private volatile Thread worker;
    private volatile FutureTask<PairingManager.PairState> pairTask;

    public PicturePairing(Context context, String hostId, String host, int httpPort, int httpsPort, Listener listener) {
        this.context = context.getApplicationContext();
        this.hostId = hostId;
        this.host = host;
        this.httpPort = httpPort;
        this.httpsPort = httpsPort;
        this.listener = listener;
    }

    public void start() {
        Thread t = new Thread(this::run, "vv-picture-pairing");
        worker = t;
        t.start();
    }

    /** 不再需要结果（会话结束等）。阻塞中的 pair 无法立刻中断，结果会被丢弃。 */
    public void cancel() {
        cancelled = true;
        FutureTask<PairingManager.PairState> f = pairTask;
        if (f != null) {
            f.cancel(true);
        }
        Thread t = worker;
        if (t != null) {
            t.interrupt();
        }
    }

    /** Rust 报告对方没能收下 PIN（pin_result ok=false）：不再等 pair。 */
    public void pinRejected(String message) {
        pinRejectedMessage = message == null ? "对方电脑没能完成画面配对。" : message;
        FutureTask<PairingManager.PairState> f = pairTask;
        if (f != null) {
            f.cancel(true);
        }
    }

    private void run() {
        long t0 = System.currentTimeMillis();
        try {
            LimelightCryptoProvider crypto = PlatformBinding.getCryptoProvider(context);
            String uniqueId = new IdentityManager(context).getUniqueId();
            ComputerDetails.AddressTuple addr = new ComputerDetails.AddressTuple(host, httpPort);
            X509Certificate cert = CertStore.load(context, hostId);

            NvHTTP http = new NvHTTP(addr, httpsPort, uniqueId, cert, crypto);
            String info = http.getServerInfo(true);
            PairingManager.PairState state = http.getPairState(info);
            boolean pairedNow = false;
            if (state != PairingManager.PairState.PAIRED || cert == null) {
                AppLog.i("[画面配对] 需要配对（状态 " + state + "，" + (cert == null ? "没有" : "有") + "记住的证书）");
                // 记住的证书对不上（对方重装过 Sunshine 等）时，NvHTTP 已经退回明文 HTTP 查到了 serverinfo；按新配对处理。
                http = new NvHTTP(addr, httpsPort, uniqueId, null, crypto);
                info = http.getServerInfo(true);
                cert = pair(http, info);
                if (cert == null) {
                    return; // 已报告失败
                }
                CertStore.save(context, hostId, cert);
                pairedNow = true;
                http = new NvHTTP(addr, httpsPort, uniqueId, cert, crypto);
            } else {
                AppLog.i("[画面配对] 已配对过，跳过");
            }
            if (cancelled) {
                return;
            }
            NvApp app = findDesktop(http.getAppList());
            if (app == null) {
                fail("对方电脑的画面服务里没有可以串流的桌面（Desktop）。");
                return;
            }
            AppLog.i("[画面配对] 完成，用时 " + (System.currentTimeMillis() - t0) + " 毫秒，应用 “" + app.getAppName()
                    + "”（编号 " + app.getAppId() + "）");
            Result r = new Result(app, cert, uniqueId, pairedNow);
            main.post(() -> {
                if (!cancelled) {
                    listener.onDone(r);
                }
            });
        } catch (Exception e) {
            if (!cancelled) {
                AppLog.w("[画面配对] 出错", e);
                fail("没能和对方电脑的画面服务完成配对：" + e.getMessage());
            }
        }
    }

    /** 返回对方证书；失败时已报告并返回 null。 */
    private X509Certificate pair(NvHTTP http, String info) throws Exception {
        final String pin = PairingManager.generatePinString();
        final PairingManager pm = http.getPairingManager();
        final String serverInfo = info;
        FutureTask<PairingManager.PairState> task = new FutureTask<>(() -> pm.pair(serverInfo, pin));
        pairTask = task;
        Thread t = new Thread(task, "vv-moonlight-pair");
        t.start();
        // PIN 只发一次
        main.postDelayed(() -> {
            if (!cancelled && !task.isDone()) {
                listener.submitPin(pin);
            }
        }, PIN_DELAY_MS);

        PairingManager.PairState r;
        try {
            r = task.get(PAIR_TIMEOUT_MS, TimeUnit.MILLISECONDS);
        } catch (TimeoutException e) {
            task.cancel(true);
            fail("对方电脑的画面服务没有回应（等了 45 秒）。可以断开后重试。");
            return null;
        } catch (java.util.concurrent.CancellationException e) {
            if (!cancelled) {
                String m = pinRejectedMessage;
                fail(m != null ? m : "画面配对被取消。");
            }
            return null;
        } catch (ExecutionException e) {
            Throwable c = e.getCause() != null ? e.getCause() : e;
            AppLog.w("[画面配对] pair 出错", c);
            fail("画面配对出错：" + c.getMessage());
            return null;
        }
        if (r == PairingManager.PairState.PAIRED) {
            AppLog.i("[画面配对] 配对成功");
            return pm.getPairedCert();
        }
        String why;
        switch (r) {
            case PIN_WRONG:
                why = "画面配对的 PIN 没对上（这是程序自动生成的，请重试；反复出现请导出日志）。";
                break;
            case ALREADY_IN_PROGRESS:
                why = "对方电脑正在和别的设备做画面配对，请稍后再试。";
                break;
            default:
                why = "对方电脑拒绝了画面配对（" + r + "）。";
                break;
        }
        String m = pinRejectedMessage;
        fail(m != null ? m : why);
        return null;
    }

    private static NvApp findDesktop(List<NvApp> apps) {
        if (apps == null || apps.isEmpty()) {
            return null;
        }
        for (NvApp a : apps) {
            if (DESKTOP_APP.equalsIgnoreCase(a.getAppName())) {
                return a;
            }
        }
        AppLog.w("[画面配对] 对方没有名为 Desktop 的应用，改用第一个：" + apps.get(0).getAppName());
        return apps.get(0);
    }

    private void fail(String message) {
        AppLog.w("[画面配对] 失败：" + message);
        main.post(() -> {
            if (!cancelled) {
                listener.onFailed(message);
            }
        });
    }
}
