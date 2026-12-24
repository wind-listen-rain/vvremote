package com.vvremote.android.session;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.os.Handler;
import android.os.Looper;

import com.vvremote.android.glue.GameLauncher;
import com.vvremote.android.glue.PicturePairing;
import com.vvremote.android.link.AppLog;
import com.vvremote.android.link.LinkService;
import com.vvremote.android.link.MicCapture;
import com.vvremote.android.link.RecentHosts;
import com.vvremote.android.link.Redactor;
import com.vvremote.android.link.VvSession;
import com.vvremote.android.link.VvSettings;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.lang.ref.WeakReference;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.CopyOnWriteArrayList;

/**
 * 一次连接的编排（只在界面线程上使用）：把 Rust 的事件、画面配对、上游串流界面 Game 串起来，
 * 维护界面要显示的状态。流程见 crates/vv-android/JAVA接口说明.md 第 6 节。
 *
 * <pre>
 * CONNECTING → (NEED_CODE) → PREPARING（tunnel_ready：画面配对与测速并行）
 *   → READY（画面配对完成且收到 quality_chosen）→ STREAMING（Game 打开）→ PAUSED（Game 关了，连接还在）
 *   → ENDED（收到 ended）
 * </pre>
 */
public final class ConnectionController implements PicturePairing.Listener {
    public enum Phase { IDLE, CONNECTING, NEED_CODE, PREPARING, READY, STREAMING, PAUSED, ENDED }

    public interface Observer {
        void onChanged();
    }

    private static ConnectionController instance;

    public static ConnectionController get(Context c) {
        if (instance == null) {
            instance = new ConnectionController(c.getApplicationContext());
        }
        return instance;
    }

    private final Context app;
    private final VvSettings settings;
    private final RecentHosts recent;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final CopyOnWriteArrayList<Observer> observers = new CopyOnWriteArrayList<>();

    private VvSession session;
    /** 这次连接用的候选地址（收到 server 事件时，用来判断用户这期间有没有改过服务器设置）。 */
    private List<String> sessionServers;
    /** 旧会话还在收尾时，新的连接请求先放在这里，等旧会话的 ended 再开始（本机端口只能有一份）。 */
    private final StartQueue startQueue = new StartQueue();

    // ---- 界面读取的状态 ----
    public Phase phase = Phase.IDLE;
    public String deviceCode = "";
    public String hostName;
    public String stageText;
    /** 需要配对码时的提示（null 表示不需要）。 */
    public String pairingPrompt;
    public boolean pairingWrong;
    public String hostId;
    public String listenIp = "127.0.0.1";
    public int httpPort;
    public int httpsPort;
    public String path;
    public Double rttMs;
    public boolean qualityKnown;
    public int width, height, fps, bitrateKbps;
    public String qualitySummary;
    public String qualityReason;
    public String qualityNotice;
    public String pictureStatus;
    public String pictureError;
    public String statsText;
    public String linkAdvice;
    public String hostInputNotice;
    public String paceNotice;
    public String reconnectText;
    public String hostQuitMessage;
    public String endCode;
    public String endMessage;
    public boolean endOk;
    public boolean holdStream;

    // 麦克风（见 crates/vv-android/JAVA接口说明.md 第 12 节）。每次连接默认关着。
    /** 对方支持麦克风（新版本）。 */
    public boolean micSupported;
    /** 本机的麦克风开着（Rust 说的）。 */
    public boolean micOn;
    /** 声音正在发过去。 */
    public boolean micSending;
    /** 对方说的状态：ready、no_device、busy、off、unknown；还没说时为 null。 */
    public String micState;
    /** 对方用的虚拟麦克风设备名。 */
    public String micDevice;
    /** 不能用、或打开失败时给用户看的原因（没有时为 null）。 */
    public String micMessage;
    private final MicCapture mic = new MicCapture();
    /** 调试版：隧道就绪后自动开麦克风录这么多秒再关（0 不做）。 */
    public static int debugMicTestSecs;
    private boolean debugMicTestDone;

    // 副屏（见 crates/vv-android/JAVA接口说明.md 第 13 节）。只影响这一次连接。
    /** 这次连接要当对方的副屏。 */
    public boolean extendRequested;
    /** 对方说的结果：ready、driver_missing、busy、unsupported、failed、ended；还没说时为 null。 */
    public String extendState;
    /** 对方的副屏准备好了：模式，例如“1920×1080 · 60 帧”。 */
    public String extendMode;
    /** 没能当副屏时给用户看的原因（没有时为 null）。 */
    public String extendMessage;
    /** 没能当副屏之后，用户选了“改为普通控制”。 */
    public boolean extendFallback;
    /** 串流中网络断过、对方已经结束了副屏：结束页显示这句话。 */
    private String extendLostMessage;

    /** 要当副屏，但对方没能准备好，用户还没选“改为普通控制”：不能打开画面。 */
    public boolean extendRefused() {
        return extendRequested && extendState != null && !"ready".equals(extendState) && !extendFallback;
    }

    /** 副屏准备好了（这次连接的画面是对方的虚拟屏）。 */
    public boolean extendActive() {
        return extendRequested && "ready".equals(extendState);
    }

    /** 用户在“没能当副屏”之后选了“改为普通控制”：照常打开画面（对方的画面服务没有改动）。 */
    public void useNormalControl() {
        if (!extendRefused()) {
            return;
        }
        AppLog.i("[副屏] 改为普通控制");
        extendFallback = true;
        changed();
    }

    private void onExtendEvent(JSONObject ev) {
        String st = ev.optString("state");
        String m = str(ev, "message", null);
        if ("ended".equals(st)) {
            // 网络断过，对方已经结束了副屏：关掉画面，结束这次连接，提示重新连接。
            extendLostMessage = m != null ? m : "网络中断过，对方已经结束了副屏。请重新连接。";
            AppLog.i("[副屏] " + extendLostMessage);
            finishGame();
            if (isActive()) {
                session.close();
            }
            return;
        }
        extendState = st;
        if ("ready".equals(st)) {
            extendMode = ev.optInt("width") + "×" + ev.optInt("height") + " · " + ev.optInt("fps") + " 帧";
            extendMessage = null;
            AppLog.i("[副屏] 对方的副屏已就绪：" + extendMode);
        } else {
            extendMode = null;
            extendMessage = m != null ? m : "对方没能准备好副屏。";
            AppLog.i("[副屏] 对方没能准备副屏（" + st + "）：" + extendMessage);
        }
    }

    private PicturePairing picture;
    private PicturePairing.Result pictureResult;
    private boolean autoLaunched;
    private boolean gameStarting;
    private boolean streamStarted;
    private WeakReference<Activity> game = new WeakReference<>(null);

    // ---- 麦克风 ----

    /** 麦克风开关能不能点：对方支持，并且对方说可以用（或者本机开着，可以关）。 */
    public boolean micCanToggle() {
        return isActive() && micSupported && (micOn || "ready".equals(micState));
    }

    /** 菜单里麦克风那一项的说明。 */
    public String micStatusText() {
        if (!micSupported) {
            return "对方的 vv远程 版本较旧，不能用麦克风";
        }
        if (micOn && micSending) {
            return "开启中：对方电脑能听到你的声音";
        }
        if (micOn) {
            return "正在打开…";
        }
        if (micMessage != null) {
            return micMessage;
        }
        if (micState == null) {
            return "正在询问对方…";
        }
        return "把你的声音送到对方电脑的麦克风里";
    }

    /**
     * 打开或关闭麦克风。打开前调用方要先确认有录音权限（{@link MicCapture#hasPermission}）。
     * 先开始录音（打不开时说明原因、不请对方打开），再请对方打开；关闭时同时停止录音。
     */
    public void setMic(boolean on) {
        if (!isActive()) {
            return;
        }
        if (on) {
            micMessage = null;
            final VvSession s = session;
            if (!mic.start(app, s::micPcm)) {
                micMessage = "打不开平板的麦克风：" + mic.lastError();
                AppLog.w("[麦克风] " + micMessage);
                changed();
                return;
            }
            AppLog.i("[麦克风] 打开麦克风");
        } else {
            stopMic("用户关掉了麦克风");
        }
        micCommand(on);
        changed();
    }

    private void micCommand(boolean on) {
        try {
            session.command(new JSONObject().put("cmd", "mic").put("on", on));
        } catch (JSONException ignored) {
            // 不会发生
        }
    }

    /** 停止录音（不发命令）。 */
    private void stopMic(String why) {
        if (mic.isRunning()) {
            AppLog.i("[麦克风] 停止录音：" + why);
        }
        mic.stop();
    }

    /** 串流界面离开前台、关闭、连接结束时：关掉麦克风（隐私：只在串流界面在前台时录音）。 */
    private void micOffBecause(String why) {
        if (!mic.isRunning() && !micOn) {
            return;
        }
        stopMic(why);
        if (isActive()) {
            micCommand(false);
        }
    }

    /** 上游 Game 停止（离开前台）：关掉麦克风。由 VvApplication 的生命周期回调转来。 */
    public void onGameStopped(Activity g) {
        if (game.get() == g) {
            micOffBecause("串流界面离开了前台");
        }
    }

    private void onMicEvent(JSONObject ev) {
        boolean wasOn = micOn;
        micSupported = ev.optBoolean("supported");
        micOn = ev.optBoolean("on");
        micSending = ev.optBoolean("sending");
        micState = str(ev, "state", null);
        micDevice = str(ev, "device", null);
        String m = str(ev, "message", null);
        if (m != null || !micOn) {
            micMessage = m;
        }
        if (!micOn && mic.isRunning()) {
            stopMic(m != null ? "对方说不能用（" + micState + "）" : "已关闭");
        }
        if (wasOn != micOn || m != null) {
            AppLog.i("[麦克风] " + (micOn ? (micSending ? "开启中" : "正在打开") : "关着")
                    + "；对方：" + (micState == null ? "未知" : micState)
                    + (micDevice != null ? "（" + micDevice + "）" : ""));
        }
        maybeDebugMicTest();
    }

    /** 调试版：隧道就绪、对方说可以用之后，自动开麦克风录 debugMicTestSecs 秒再关（不用打开画面就能测）。 */
    private void maybeDebugMicTest() {
        if (!com.vvremote.android.BuildConfig.DEBUG || debugMicTestSecs <= 0 || debugMicTestDone
                || !"ready".equals(micState) || micOn) {
            return;
        }
        debugMicTestDone = true;
        final int secs = debugMicTestSecs;
        AppLog.i("[调试] 自动打开麦克风 " + secs + " 秒");
        setMic(true);
        main.postDelayed(() -> {
            long n = mic.samples();
            setMic(false);
            AppLog.i("[调试] 麦克风测试结束：录了 " + n + " 个采样（"
                    + String.format(Locale.ROOT, "%.1f", n / (double) MicCapture.SAMPLE_RATE) + " 秒）");
        }, secs * 1000L);
    }

    private ConnectionController(Context app) {
        this.app = app;
        this.settings = new VvSettings(app);
        this.recent = new RecentHosts(app);
    }

    public void addObserver(Observer o) {
        observers.addIfAbsent(o);
    }

    public void removeObserver(Observer o) {
        observers.remove(o);
    }

    private void changed() {
        for (Observer o : observers) {
            o.onChanged();
        }
    }

    /** 有没有正在进行（没结束）的连接。 */
    public boolean isActive() {
        return session != null && !session.isEnded();
    }

    /** 当前连接正在断开、还没收尾完（用户点了断开，或在给新的连接让路）。 */
    public boolean isClosing() {
        return isActive() && session.isClosing();
    }

    /** 正在结束上一个连接，结束后会自动开始新的。 */
    public boolean isSwitching() {
        return isActive() && startQueue.waiting();
    }

    // ---- 用户操作 ----

    /**
     * 开始连接。{@code pairingCode} 可为 null（需要时会收到 pairing_code_required）。
     * {@code hold} 为 true 时画面配对和测速完成后不自动打开串流界面（调试用）。
     */
    public void connect(Activity from, String code, String pairingCode, boolean hold) {
        connect(from, code, pairingCode, hold, false);
    }

    /** 开始连接；{@code extend} 为 true 时“当作对方的副屏”（只影响这一次连接）。 */
    public void connect(Activity from, String code, String pairingCode, boolean hold, boolean extend) {
        final ScreenInfo screen = ScreenInfo.of(from);
        final String normalized = VvSettings.normalizeDeviceCode(code);
        Runnable start = () -> doConnect(normalized, pairingCode, hold, extend, screen);
        switch (startQueue.request(isActive(), isClosing(), phase, deviceCode, extendRequested,
                normalized, extend, pairingCode != null, start)) {
            case IGNORE:
                AppLog.i("已经在连接这台电脑，忽略重复的请求");
                break;
            case WAIT:
                AppLog.i("先结束当前连接，再连接新的");
                session.close();
                changed();
                break;
            default:
                start.run();
                break;
        }
    }

    private void doConnect(String code, String pairingCode, boolean hold, boolean extend, ScreenInfo screen) {
        reset();
        deviceCode = code;
        holdStream = hold;
        extendRequested = extend;
        phase = Phase.CONNECTING;
        stageText = "正在连接…";
        RecentHosts.Entry known = findRecent(code);
        hostName = known != null && !known.hostName.isEmpty() ? known.hostName : null;

        JSONObject cfg = new JSONObject();
        try {
            // 候选地址：非空时取代 server（server 填第一个，旧版 Rust 也能用）。
            List<String> servers = settings.servers();
            sessionServers = servers;
            cfg.put("server", servers.isEmpty() ? "" : servers.get(0));
            if (servers.size() > 0) {
                cfg.put("servers", new JSONArray(servers));
            }
            String key = settings.accessKey();
            if (!key.isEmpty()) {
                cfg.put("access_key", key);
            }
            cfg.put("data_dir", VvSettings.dataDir(app).getAbsolutePath());
            cfg.put("device_name", settings.deviceName());
            cfg.put("device_code", code);
            if (pairingCode != null && !pairingCode.trim().isEmpty()) {
                Redactor.add(pairingCode);
                cfg.put("pairing_code", pairingCode.trim());
            }
            JSONObject q = new JSONObject();
            q.put("bitrate", new JSONObject().put("mode", "auto").put("max_mbps", settings.maxMbps()));
            q.put("max_resolution", JSONObject.NULL);
            // 默认最高 60 帧（设置里可改 120）；Rust 还会再按屏幕刷新率取较小的。
            q.put("max_fps", settings.maxFps());
            q.put("screen_width", screen.width);
            q.put("screen_height", screen.height);
            q.put("screen_refresh_hz", (double) screen.refreshHz);
            cfg.put("quality", q);
            if (extend) {
                cfg.put("extend_display", true);
            }
        } catch (JSONException e) {
            throw new IllegalStateException(e);
        }
        AppLog.i("屏幕 " + screen + "，最高码率 " + settings.maxMbps() + " Mbps，最高帧率 " + settings.maxFps()
                + (extend ? "，当作对方的副屏" : ""));
        final VvSession[] holder = new VvSession[1];
        holder[0] = VvSession.start(app, cfg, (type, ev) -> onSessionEvent(holder[0], type, ev));
        session = holder[0];
        changed();
    }

    /** 用户输入了配对码。 */
    public void submitPairingCode(String code) {
        if (session == null) {
            return;
        }
        Redactor.add(code);
        pairingPrompt = null;
        phase = Phase.CONNECTING;
        stageText = "正在用配对码配对…";
        try {
            session.command(new JSONObject().put("cmd", "pairing_code").put("code", code.trim()));
        } catch (JSONException ignored) {
            // 不会发生
        }
        changed();
    }

    /** 断开（会话在后台收尾，之后收到 ended）。 */
    public void disconnect() {
        startQueue.cancel();
        if (isActive()) {
            session.close();
            stageText = "正在断开…";
            changed();
        } else if (phase != Phase.IDLE) {
            phase = Phase.IDLE;
            changed();
        }
    }

    /** 结束页看完了，回到空闲。 */
    public void acknowledgeEnded() {
        if (phase == Phase.ENDED) {
            phase = Phase.IDLE;
        }
    }

    /** 画面配对完成并选定画质、还没自动打开过串流界面时为 true。 */
    public boolean shouldAutoLaunch() {
        return phase == Phase.READY && !holdStream && !autoLaunched && !gameStarting && !extendRefused() && !isClosing();
    }

    /** 可以（重新）打开串流界面。 */
    public boolean canOpenStream() {
        return (phase == Phase.READY || phase == Phase.PAUSED) && pictureResult != null && qualityKnown && !gameStarting
                && !extendRefused() && !isClosing();
    }

    /** 打开上游的串流界面 Game。 */
    public void openStream(Activity from) {
        if (!canOpenStream()) {
            return;
        }
        autoLaunched = true;
        gameStarting = true;
        Intent i = GameLauncher.intent(from, listenIp, httpPort, httpsPort, displayName(), hostId, pictureResult,
                width, height, fps, bitrateKbps);
        AppLog.i("打开串流界面：" + listenIp + ":" + httpPort + "，" + width + "×" + height + " " + fps + " 帧 "
                + bitrateKbps + " kbps");
        from.startActivity(i);
        changed();
    }

    // ---- 上游 Game 的生命周期（由 VvApplication 转来） ----

    public void onGameCreated(Activity g) {
        game = new WeakReference<>(g);
        gameStarting = false;
        if (isActive() && (phase == Phase.READY || phase == Phase.PAUSED || phase == Phase.STREAMING)) {
            phase = Phase.STREAMING;
        } else {
            // 会话已经没了（例如刚好断开），或者已经换成了另一次连接：不该再串流
            g.finish();
        }
        changed();
    }

    public void onStreamStarted(Activity g) {
        if (!isActive()) {
            return;
        }
        streamStarted = true;
        AppLog.i("串流已开始");
        try {
            session.command(new JSONObject().put("cmd", "stream_started").put("bitrate_kbps", bitrateKbps));
        } catch (JSONException ignored) {
            // 不会发生
        }
        LinkService.update(app, "正在控制 " + displayName());
        changed();
    }

    public void onGameDestroyed(Activity g) {
        if (game.get() != g) {
            return;
        }
        game = new WeakReference<>(null);
        gameStarting = false;
        micOffBecause("串流界面关闭了");
        if (streamStarted) {
            streamStarted = false;
            AppLog.i("串流界面已关闭");
            if (isActive()) {
                session.command("stream_stopped");
            }
        }
        if (phase == Phase.STREAMING && isActive()) {
            phase = Phase.PAUSED;
            LinkService.update(app, "已连接 " + displayName() + "（画面已关闭）");
        }
        changed();
    }

    private void finishGame() {
        Activity g = game.get();
        if (g != null && !g.isFinishing()) {
            AppLog.i("关闭串流界面");
            g.finish();
        }
    }

    // ---- 画面配对的结果 ----

    @Override
    public void submitPin(String pin) {
        if (!isActive()) {
            return;
        }
        AppLog.i("[画面配对] 把 PIN 交给对方");
        try {
            session.command(new JSONObject().put("cmd", "submit_pin").put("pin", pin)
                    .put("client_name", settings.deviceName()));
        } catch (JSONException ignored) {
            // 不会发生
        }
    }

    @Override
    public void onDone(PicturePairing.Result result) {
        pictureResult = result;
        pictureStatus = result.pairedNow ? "画面配对已完成" : "画面已配对过";
        pictureError = null;
        maybeReady();
        changed();
    }

    @Override
    public void onFailed(String message) {
        pictureError = message;
        pictureStatus = null;
        changed();
    }

    /** 画面配对失败后重试（连接本身还在）。 */
    public void retryPicturePairing() {
        if (isActive() && httpPort != 0) {
            startPicturePairing();
            changed();
        }
    }

    private void startPicturePairing() {
        if (picture != null) {
            picture.cancel();
        }
        pictureError = null;
        pictureStatus = "正在和对方的画面服务配对…";
        picture = new PicturePairing(app, hostId == null ? deviceCode : hostId, listenIp, httpPort, httpsPort, this);
        picture.start();
    }

    private void maybeReady() {
        if (phase == Phase.PREPARING && pictureResult != null && qualityKnown) {
            phase = Phase.READY;
            LinkService.update(app, "已连接 " + displayName());
        }
    }

    // ---- Rust 的事件 ----

    private void onSessionEvent(VvSession s, String type, JSONObject ev) {
        if (s != session) {
            // 旧会话的事件：只关心它结束了没有（之后才能开始新的）
            if ("ended".equals(type) && startQueue.waiting() && !isActive()) {
                startQueue.takeOnEnded().run();
            }
            return;
        }
        switch (type) {
            case "stage":
                if (phase == Phase.CONNECTING || phase == Phase.NEED_CODE || phase == Phase.PREPARING) {
                    stageText = ev.optString("text");
                    LinkService.update(app, stageText);
                }
                break;
            case "pairing_code_required":
                phase = Phase.NEED_CODE;
                pairingWrong = ev.optBoolean("wrong_code");
                pairingPrompt = ev.optString("message");
                stageText = "等待输入配对码";
                break;
            case "paired":
                hostName = str(ev, "host_name", hostName);
                recent.touch(deviceCode, hostName);
                break;
            case "tunnel_ready":
                hostName = str(ev, "host_name", hostName);
                hostId = str(ev, "host_id", null);
                listenIp = str(ev, "listen_ip", "127.0.0.1");
                httpPort = ev.optInt("http_port");
                httpsPort = ev.optInt("https_port");
                path = str(ev, "path", null);
                rttMs = optDouble(ev, "rtt_ms");
                recent.touch(deviceCode, hostName);
                AppLog.i("隧道就绪：" + listenIp + ":" + httpPort + "（HTTPS " + httpsPort + "），" + pathText());
                phase = Phase.PREPARING;
                stageText = "已连上，正在准备画面…";
                LinkService.update(app, "已连接 " + displayName());
                startPicturePairing();
                break;
            case "quality_chosen":
                qualityKnown = true;
                width = ev.optInt("width");
                height = ev.optInt("height");
                fps = ev.optInt("fps");
                bitrateKbps = ev.optInt("bitrate_kbps");
                qualitySummary = str(ev, "summary", null);
                qualityReason = str(ev, "reason", null);
                qualityNotice = str(ev, "notice", null);
                AppLog.i("选定画质：" + qualitySummary + "（" + qualityReason + "）");
                maybeReady();
                break;
            case "pace":
                if ("unsupported".equals(ev.optString("status"))) {
                    paceNotice = str(ev, "message", null);
                }
                break;
            case "pin_result":
                if (!ev.optBoolean("ok") && picture != null) {
                    picture.pinRejected(str(ev, "message", null));
                }
                break;
            case "link_stats":
                path = str(ev, "path", path);
                rttMs = optDouble(ev, "rtt_ms");
                statsText = formatStats(ev);
                linkAdvice = str(ev, "advice", null);
                break;
            case "path_changed":
                path = str(ev, "path", path);
                rttMs = optDouble(ev, "rtt_ms");
                break;
            case "host_input":
                hostInputNotice = ev.optBoolean("blocked") ? str(ev, "message", null) : null;
                break;
            case "mic":
                onMicEvent(ev);
                break;
            case "extend":
                onExtendEvent(ev);
                break;
            case "reconnecting":
                reconnectText = str(ev, "message", "网络不稳定，正在重新连接…");
                LinkService.update(app, reconnectText);
                break;
            case "reconnected":
                reconnectText = null;
                path = str(ev, "path", path);
                rttMs = optDouble(ev, "rtt_ms");
                LinkService.update(app, "已连接 " + displayName());
                break;
            case "host_quit":
                hostQuitMessage = str(ev, "message", "对方结束了连接。");
                AppLog.i("对方退出：" + hostQuitMessage);
                finishGame();
                break;
            case "server":
                onServerEvent(ev);
                return; // 界面上不显示
            case "warning":
                AppLog.w("[连接层提示] " + ev.optString("message"));
                break;
            case "ended":
                onEnded(ev);
                break;
            default:
                // 不认识的事件忽略
                return;
        }
        changed();
    }

    /**
     * 选定了（或换了）服务器地址。{@code changed} 为 true 时把服务器给的候选地址存起来，下次连接用
     * （本机当服务器的电脑，家里宽带的地址过几天会变）。连接期间用户改过服务器设置的话不覆盖。
     */
    private void onServerEvent(JSONObject ev) {
        JSONArray a = ev.optJSONArray("servers");
        if (!ev.optBoolean("changed") || a == null || a.length() == 0) {
            return;
        }
        List<String> list = new ArrayList<>();
        for (int i = 0; i < a.length(); i++) {
            String u = a.optString(i, "").trim();
            if (!u.isEmpty()) {
                list.add(u);
            }
        }
        if (list.isEmpty()) {
            return;
        }
        if (sessionServers == null || !sessionServers.equals(settings.servers())) {
            AppLog.i("服务器告诉了新的地址，但连接期间服务器设置被改过，不更新");
            return;
        }
        settings.updateServers(list);
        sessionServers = settings.servers();
        AppLog.i("服务器地址列表已更新（共 " + list.size() + " 个）：" + android.text.TextUtils.join("、", list));
    }

    private void onEnded(JSONObject ev) {
        endOk = ev.optBoolean("ok");
        endCode = ev.optString("code");
        endMessage = ev.optString("message");
        if (hostQuitMessage != null && ev.optBoolean("by_peer")) {
            endMessage = hostQuitMessage;
        }
        if (extendLostMessage != null) {
            endOk = false;
            endMessage = extendLostMessage;
        }
        AppLog.i("连接结束：" + endCode + "（" + endMessage + "）");
        stopMic("连接结束");
        micOn = micSending = false;
        if (picture != null) {
            picture.cancel();
            picture = null;
        }
        finishGame();
        Runnable next = startQueue.takeOnEnded();
        if (next != null) {
            // 是为了连新的才结束的：直接开始新的，不进入“已结束”（否则连接页会以为用户断开了，把自己关掉）
            next.run();
            return;
        }
        phase = Phase.ENDED;
        pairingPrompt = null;
    }

    // ---- 文字 ----

    public String displayName() {
        if (hostName != null && !hostName.isEmpty()) {
            return hostName;
        }
        return "设备码 " + VvSettings.formatDeviceCode(deviceCode);
    }

    public String pathText() {
        String p;
        if ("direct".equals(path)) {
            p = "直连";
        } else if ("relay".equals(path) || "iroh_relay".equals(path)) {
            p = "经服务器中转";
        } else {
            p = "路径未知";
        }
        if (rttMs != null) {
            p += String.format(Locale.ROOT, " · 往返 %.0f 毫秒", rttMs);
        }
        return p;
    }

    private String formatStats(JSONObject ev) {
        StringBuilder sb = new StringBuilder();
        Double down = optDouble(ev, "down_mbps");
        Double loss = optDouble(ev, "loss_pct");
        String level = str(ev, "level_text", null);
        if (down != null) {
            sb.append(String.format(Locale.ROOT, "画面 %.1f Mbps", down));
        }
        if (loss != null) {
            sb.append(sb.length() > 0 ? " · " : "").append(String.format(Locale.ROOT, "丢包 %.1f%%", loss));
        }
        if (level != null) {
            sb.append(sb.length() > 0 ? " · " : "").append(level);
        }
        return sb.length() == 0 ? null : sb.toString();
    }

    private static String str(JSONObject o, String k, String def) {
        if (!o.has(k) || o.isNull(k)) {
            return def;
        }
        return o.optString(k, def);
    }

    private static Double optDouble(JSONObject o, String k) {
        if (!o.has(k) || o.isNull(k)) {
            return null;
        }
        double d = o.optDouble(k, Double.NaN);
        return Double.isNaN(d) ? null : d;
    }

    private RecentHosts.Entry findRecent(String code) {
        for (RecentHosts.Entry e : recent.list()) {
            if (e.deviceCode.equals(code)) {
                return e;
            }
        }
        return null;
    }

    private void reset() {
        if (picture != null) {
            picture.cancel();
        }
        picture = null;
        pictureResult = null;
        hostName = null;
        stageText = null;
        pairingPrompt = null;
        pairingWrong = false;
        hostId = null;
        listenIp = "127.0.0.1";
        httpPort = httpsPort = 0;
        path = null;
        rttMs = null;
        qualityKnown = false;
        width = height = fps = bitrateKbps = 0;
        qualitySummary = qualityReason = qualityNotice = null;
        pictureStatus = pictureError = null;
        statsText = linkAdvice = hostInputNotice = paceNotice = reconnectText = null;
        hostQuitMessage = null;
        endCode = endMessage = null;
        endOk = false;
        autoLaunched = false;
        gameStarting = false;
        streamStarted = false;
        stopMic("开始新的连接");
        micSupported = micOn = micSending = false;
        micState = micDevice = micMessage = null;
        debugMicTestDone = false;
        extendRequested = false;
        extendState = extendMode = extendMessage = extendLostMessage = null;
        extendFallback = false;
    }
}
