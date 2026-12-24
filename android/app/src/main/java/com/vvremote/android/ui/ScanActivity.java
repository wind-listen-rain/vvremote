package com.vvremote.android.ui;

import android.app.Activity;
import android.content.Intent;
import android.content.res.Configuration;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.ImageFormat;
import android.graphics.Matrix;
import android.graphics.SurfaceTexture;
import android.hardware.Camera;
import android.hardware.display.DisplayManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Looper;
import android.os.SystemClock;
import android.graphics.Rect;
import android.view.Display;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.TextureView;
import android.view.View;
import android.view.WindowManager;
import android.widget.TextView;

import com.vvremote.android.BuildConfig;
import com.vvremote.android.R;
import com.vvremote.android.link.AppLog;
import com.vvremote.android.link.JoinCode;
import com.vvremote.android.scan.QrDecoder;

import java.io.File;
import java.io.IOException;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/**
 * 扫二维码（只认 vv远程 的连接码）。用系统自带的相机接口（android.hardware.Camera，所有安卓版本都有）
 * 加 ZXing core 认码，不依赖谷歌服务。摄像头权限由打开它的 {@link ServerActivity} 先申请好。
 *
 * <p>扫到连接码：交给 Rust 认（{@link JoinCode#parse}），认出来就带着原文返回，由设置页让用户确认；
 * 扫到的不是连接码：提示一句，继续扫。横竖屏切换时只调整画面方向，不重新打开摄像头。</p>
 *
 * <p>摄像头打开 10 秒还没扫上：提示怎么扫更容易，并给一个直接转到“粘贴连接码”的按钮（用户在真机上
 * 遇到过对着屏幕几分钟都扫不上）。摄像头能自动对焦时，点一下画面重新对焦。日志里记下对焦模式和预览尺寸。</p>
 *
 * <p>（android.hardware.Camera 已标为过时，但最简单、在所有设备上都能用；camera2 要多写几倍的代码。）</p>
 */
@SuppressWarnings("deprecation")
public class ScanActivity extends Activity implements TextureView.SurfaceTextureListener {
    /** 返回的扫码结果（连接码原文）。 */
    public static final String RESULT_TEXT = "text";
    /** 用户点了“改用粘贴连接码”。 */
    public static final int RESULT_USE_PASTE = RESULT_FIRST_USER + 1;
    /** 调试版：不用摄像头的画面，改为识别应用私有目录（files/）下的这张图片，验证识别和提示的流程。 */
    public static final String EXTRA_DEBUG_IMAGE = "vv_scan_image";

    private final Handler main = new Handler(Looper.getMainLooper());
    private TextureView preview;
    private TextView status;
    private HandlerThread camThread;
    private Handler cam;
    /** 正在释放摄像头、马上要退出的线程（见 {@link #onDestroy}）。 */
    private HandlerThread closingThread;
    /** 只在摄像头线程上读写。 */
    private Camera camera;
    private QrDecoder decoder;
    private volatile boolean active;
    private boolean cameraRequested;
    // 摄像头参数（打开后在界面线程上用来算画面变换）
    private volatile int sensorOrientation;
    private volatile boolean frontFacing;
    private volatile int previewW, previewH;
    private int lastRotation = -1;
    private String lastRejected;
    private long lastRejectedAt;
    private DisplayManager.DisplayListener displayListener;
    /** 摄像头能不能按要求对一次焦（点画面重新对焦用）；在摄像头线程上写。 */
    private volatile boolean canTapFocus;
    /** 点画面对焦之前的对焦模式（对完焦过一会儿换回去）。只在摄像头线程上读写。 */
    private String focusModeBeforeTap;

    /** 摄像头打开后多久还没扫上就给提示。 */
    private static final long SLOW_HINT_MS = 10_000;
    private final Runnable slowHint = this::showSlowHint;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setContentView(R.layout.activity_scan);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        Ui.applyInsets(findViewById(R.id.root));
        preview = findViewById(R.id.preview);
        status = findViewById(R.id.scan_status);
        preview.setSurfaceTextureListener(this);
        findViewById(R.id.scan_back).setOnClickListener(v -> finish());
        findViewById(R.id.scan_use_paste).setOnClickListener(v -> usePaste());
        findViewById(R.id.scan_paste_now).setOnClickListener(v -> usePaste());
        preview.setOnTouchListener((v, ev) -> {
            if (ev.getActionMasked() == MotionEvent.ACTION_UP) {
                v.performClick();
                tapFocus();
            }
            return true;
        });
        String debugImage = getIntent().getStringExtra(EXTRA_DEBUG_IMAGE);
        if (BuildConfig.DEBUG && debugImage != null) {
            decodeDebugImage(debugImage);
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        active = true;
        camThread = new HandlerThread("vv-camera");
        camThread.start();
        cam = new Handler(camThread.getLooper());
        if (preview.isAvailable()) {
            openCamera(preview.getSurfaceTexture());
        }
        DisplayManager dm = (DisplayManager) getSystemService(DISPLAY_SERVICE);
        displayListener = new DisplayManager.DisplayListener() {
            @Override public void onDisplayAdded(int id) {}
            @Override public void onDisplayRemoved(int id) {}

            @Override
            public void onDisplayChanged(int id) {
                // 横屏转 180 度（左横屏 ↔ 右横屏）时不会有 onConfigurationChanged，要靠这里
                if (displayRotation() != lastRotation) {
                    applyOrientation();
                }
            }
        };
        dm.registerDisplayListener(displayListener, main);
    }

    /**
     * 因系统设置变化（例如切换深色）重建时：等旧界面把摄像头放掉再让新界面打开，免得新的打不开。
     * 平时离开这一页不等。
     */
    @Override
    protected void onDestroy() {
        HandlerThread t = closingThread;
        if (isChangingConfigurations() && t != null) {
            try {
                t.join(1500);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }
        super.onDestroy();
    }

    private void usePaste() {
        AppLog.i("扫码：改用粘贴连接码");
        setResult(RESULT_USE_PASTE);
        finish();
    }

    @Override
    protected void onPause() {
        super.onPause();
        active = false;
        main.removeCallbacks(slowHint);
        ((DisplayManager) getSystemService(DISPLAY_SERVICE)).unregisterDisplayListener(displayListener);
        closeCamera();
    }

    @Override
    public void onConfigurationChanged(Configuration newConfig) {
        super.onConfigurationChanged(newConfig);
        applyOrientation();
    }

    // ---- 画面 ----

    @Override
    public void onSurfaceTextureAvailable(SurfaceTexture st, int w, int h) {
        if (active) {
            openCamera(st);
        }
    }

    @Override
    public void onSurfaceTextureSizeChanged(SurfaceTexture st, int w, int h) {
        updateTransform();
    }

    @Override
    public boolean onSurfaceTextureDestroyed(SurfaceTexture st) {
        closeCamera();
        return true;
    }

    @Override
    public void onSurfaceTextureUpdated(SurfaceTexture st) {}

    @SuppressWarnings("deprecation")
    private int displayRotation() {
        Display d = Build.VERSION.SDK_INT >= 30 ? getDisplay() : getWindowManager().getDefaultDisplay();
        int r = d == null ? Surface.ROTATION_0 : d.getRotation();
        switch (r) {
            case Surface.ROTATION_90: return 90;
            case Surface.ROTATION_180: return 180;
            case Surface.ROTATION_270: return 270;
            default: return 0;
        }
    }

    /** 摄像头画面要转多少度才是正的（安卓文档里 setDisplayOrientation 的标准算法）。 */
    private int displayOrientation(int rotation) {
        if (frontFacing) {
            return (360 - (sensorOrientation + rotation) % 360) % 360;
        }
        return (sensorOrientation - rotation + 360) % 360;
    }

    private void applyOrientation() {
        final int rotation = displayRotation();
        lastRotation = rotation;
        final int o = displayOrientation(rotation);
        Handler h = cam;
        if (h != null) {
            h.post(() -> {
                if (camera != null) {
                    try {
                        camera.setDisplayOrientation(o);
                    } catch (RuntimeException e) {
                        AppLog.w("调整摄像头画面方向失败", e);
                    }
                }
            });
        }
        updateTransform();
    }

    /** 画面按比例铺满（多出来的裁掉），不拉伸变形。 */
    private void updateTransform() {
        int vw = preview.getWidth(), vh = preview.getHeight();
        int pw = previewW, ph = previewH;
        if (vw == 0 || vh == 0 || pw == 0 || ph == 0) {
            return;
        }
        int o = displayOrientation(displayRotation());
        float cw = (o == 90 || o == 270) ? ph : pw;
        float ch = (o == 90 || o == 270) ? pw : ph;
        float scale = Math.max(vw / cw, vh / ch);
        Matrix m = new Matrix();
        m.setScale(cw * scale / vw, ch * scale / vh, vw / 2f, vh / 2f);
        preview.setTransform(m);
    }

    // ---- 摄像头（在 vv-camera 线程上） ----

    private void openCamera(final SurfaceTexture st) {
        if (cameraRequested) {
            return;
        }
        cameraRequested = true;
        final int rotation = displayRotation();
        lastRotation = rotation;
        cam.post(() -> {
            if (!active || camera != null) {
                return;
            }
            try {
                int n = Camera.getNumberOfCameras();
                if (n == 0) {
                    main.post(() -> showStatus("这台设备没有能用的摄像头。请点下面的“改用粘贴连接码”。"));
                    return;
                }
                int id = 0;
                Camera.CameraInfo info = new Camera.CameraInfo();
                for (int i = 0; i < n; i++) {
                    Camera.getCameraInfo(i, info);
                    if (info.facing == Camera.CameraInfo.CAMERA_FACING_BACK) {
                        id = i;
                        break;
                    }
                }
                Camera.getCameraInfo(id, info);
                sensorOrientation = info.orientation;
                frontFacing = info.facing == Camera.CameraInfo.CAMERA_FACING_FRONT;
                Camera c = Camera.open(id);
                camera = c;
                Camera.Parameters p = c.getParameters();
                Camera.Size size = choosePreviewSize(p.getSupportedPreviewSizes());
                p.setPreviewSize(size.width, size.height);
                p.setPreviewFormat(ImageFormat.NV21);
                List<String> focus = p.getSupportedFocusModes();
                boolean autoFocus = false;
                if (focus != null && focus.contains(Camera.Parameters.FOCUS_MODE_CONTINUOUS_PICTURE)) {
                    p.setFocusMode(Camera.Parameters.FOCUS_MODE_CONTINUOUS_PICTURE);
                } else if (focus != null && focus.contains(Camera.Parameters.FOCUS_MODE_CONTINUOUS_VIDEO)) {
                    p.setFocusMode(Camera.Parameters.FOCUS_MODE_CONTINUOUS_VIDEO);
                } else if (focus != null && focus.contains(Camera.Parameters.FOCUS_MODE_AUTO)) {
                    p.setFocusMode(Camera.Parameters.FOCUS_MODE_AUTO);
                    autoFocus = true;
                }
                try {
                    c.setParameters(p);
                } catch (RuntimeException e) {
                    // 个别设备不接受对焦模式：只设预览尺寸再试
                    Camera.Parameters q = c.getParameters();
                    q.setPreviewSize(size.width, size.height);
                    c.setParameters(q);
                }
                Camera.Size actual = c.getParameters().getPreviewSize();
                previewW = actual.width;
                previewH = actual.height;
                c.setDisplayOrientation(displayOrientation(rotation));
                c.setPreviewTexture(st);
                int bufSize = previewW * previewH * ImageFormat.getBitsPerPixel(ImageFormat.NV21) / 8;
                c.addCallbackBuffer(new byte[bufSize]);
                c.addCallbackBuffer(new byte[bufSize]);
                decoder = new QrDecoder();
                c.setPreviewCallbackWithBuffer(this::onFrame);
                c.startPreview();
                if (autoFocus) {
                    scheduleAutoFocus(c);
                }
                Camera.Parameters now = c.getParameters();
                canTapFocus = focus != null && focus.contains(Camera.Parameters.FOCUS_MODE_AUTO);
                AppLog.i("扫码：摄像头已打开（预览 " + previewW + "×" + previewH + "，传感器方向 " + sensorOrientation
                        + "，对焦模式 " + now.getFocusMode() + "，支持的对焦模式 " + focus
                        + "，可选的预览尺寸 " + describeSizes(p.getSupportedPreviewSizes())
                        + "，对焦区域最多 " + now.getMaxNumFocusAreas() + " 个）");
                main.post(() -> {
                    updateTransform();
                    if (canTapFocus) {
                        TextView hint = findViewById(R.id.scan_hint);
                        hint.setText("把电脑上 vv远程“添加设备”里显示的二维码放进框里。看不清时点一下画面重新对焦。");
                    }
                    main.removeCallbacks(slowHint);
                    main.postDelayed(slowHint, SLOW_HINT_MS);
                });
            } catch (RuntimeException | IOException e) {
                AppLog.w("扫码：打不开摄像头", e);
                releaseOnCameraThread();
                main.post(() -> showStatus("打不开摄像头，可能正被别的应用占用。可以关掉别的应用再试，"
                        + "或者点下面的“改用粘贴连接码”。"));
            }
        });
    }

    /** 预览尺寸列表写成“1920×1080、1280×720…”（日志用，从大到小）。 */
    private static String describeSizes(List<Camera.Size> sizes) {
        if (sizes == null) {
            return "（未知）";
        }
        List<Camera.Size> l = new ArrayList<>(sizes);
        Collections.sort(l, (a, b) -> Long.compare((long) b.width * b.height, (long) a.width * a.height));
        StringBuilder sb = new StringBuilder();
        for (Camera.Size z : l) {
            if (sb.length() > 0) {
                sb.append('、');
            }
            sb.append(z.width).append('×').append(z.height);
        }
        return sb.toString();
    }

    /** 10 秒还没扫上：提示怎么扫，给“改用粘贴连接码”的大按钮。 */
    private void showSlowHint() {
        if (!active || isFinishing()) {
            return;
        }
        AppLog.i("扫码：摄像头打开 " + SLOW_HINT_MS / 1000 + " 秒还没扫上，显示提示");
        // 提示卡片已经说了怎么扫、也有“粘贴”按钮：原来那句提示和小字链接收起来，少挡住取景框。
        findViewById(R.id.scan_hint).setVisibility(View.GONE);
        findViewById(R.id.scan_use_paste).setVisibility(View.GONE);
        findViewById(R.id.scan_slow).setVisibility(View.VISIBLE);
    }

    /** 点一下画面：对一次焦（对准画面中间，取景框就在那里），过 3 秒换回原来的连续对焦。 */
    private void tapFocus() {
        Handler h = cam;
        if (h == null || !canTapFocus) {
            return;
        }
        h.post(() -> {
            final Camera c = camera;
            if (c == null || !active) {
                return;
            }
            try {
                c.cancelAutoFocus();
                Camera.Parameters p = c.getParameters();
                String mode = p.getFocusMode();
                if (!Camera.Parameters.FOCUS_MODE_AUTO.equals(mode)) {
                    if (focusModeBeforeTap == null) {
                        focusModeBeforeTap = mode;
                    }
                    p.setFocusMode(Camera.Parameters.FOCUS_MODE_AUTO);
                }
                if (p.getMaxNumFocusAreas() > 0) {
                    p.setFocusAreas(Collections.singletonList(new Camera.Area(new Rect(-250, -250, 250, 250), 1000)));
                }
                c.setParameters(p);
                c.autoFocus((ok, x) -> {
                    AppLog.i("扫码：点画面对焦" + (ok ? "成功" : "没对上"));
                    Handler hh = cam;
                    if (hh != null) {
                        hh.postDelayed(() -> restoreFocusMode(c), 3000);
                    }
                });
            } catch (RuntimeException e) {
                AppLog.w("扫码：点画面对焦失败", e);
            }
        });
    }

    private void restoreFocusMode(Camera c) {
        String before = focusModeBeforeTap;
        if (camera != c || before == null) {
            return;
        }
        focusModeBeforeTap = null;
        try {
            c.cancelAutoFocus();
            Camera.Parameters p = c.getParameters();
            p.setFocusMode(before);
            c.setParameters(p);
        } catch (RuntimeException e) {
            AppLog.w("扫码：换回连续对焦失败", e);
        }
    }

    /** 不支持连续对焦的摄像头：每 2 秒对一次焦。 */
    private void scheduleAutoFocus(final Camera c) {
        // 对焦完成的回调可能排在“界面线程已经把 cam 置空”之后、“摄像头线程释放摄像头”之前
        Handler h = cam;
        if (h == null) {
            return;
        }
        h.postDelayed(() -> {
            if (camera != c || !active) {
                return;
            }
            try {
                c.autoFocus((ok, x) -> scheduleAutoFocus(c));
            } catch (RuntimeException e) {
                scheduleAutoFocus(c);
            }
        }, 2000);
    }

    /** 选一个适中的预览尺寸：不超过 1920×1080，越接近 1280×720 越好（够认码，又不太费电）。 */
    private static Camera.Size choosePreviewSize(List<Camera.Size> sizes) {
        Camera.Size best = sizes.get(0);
        // 取接近 1080P 的预览：平板摄像头多半定焦，要离远些才清楚，画面分辨率低了码就认不出。
        long target = 1920L * 1080;
        long bestDiff = Long.MAX_VALUE;
        for (Camera.Size s : sizes) {
            // 上限放到 2560×1440：有的摄像头只有 4:3 的高分辨率档（比如 1856×1392），按 1080P 的面积卡会把它们都排除掉。
            if ((long) s.width * s.height > 2560L * 1440 || s.width < 480 || s.height < 360) {
                continue;
            }
            long diff = Math.abs((long) s.width * s.height - target);
            if (diff < bestDiff) {
                bestDiff = diff;
                best = s;
            }
        }
        return best;
    }

    private void onFrame(byte[] data, Camera c) {
        if (!active || camera != c) {
            return;
        }
        String text = decoder.decodeFrame(data, previewW, previewH);
        c.addCallbackBuffer(data);
        if (text != null) {
            main.post(() -> onScanned(text));
        }
    }

    private void closeCamera() {
        cameraRequested = false;
        HandlerThread t = camThread;
        Handler h = cam;
        if (h != null) {
            h.post(this::releaseOnCameraThread);
        }
        if (t != null) {
            t.quitSafely();
            closingThread = t;
        }
        camThread = null;
        cam = null;
    }

    private void releaseOnCameraThread() {
        Camera c = camera;
        camera = null;
        if (c != null) {
            try {
                c.setPreviewCallbackWithBuffer(null);
                c.stopPreview();
            } catch (RuntimeException ignored) {
                // 已经停了
            }
            c.release();
        }
    }

    // ---- 结果 ----

    private void onScanned(String text) {
        if (isFinishing()) {
            return;
        }
        long now = SystemClock.elapsedRealtime();
        if (text.equals(lastRejected) && now - lastRejectedAt < 3000) {
            return; // 同一个不对的码一直对着镜头：不用反复认
        }
        JoinCode.Result r = JoinCode.parse(text);
        if (r.ok) {
            AppLog.i("扫码：扫到了连接码（" + r.servers.size() + " 个地址）");
            setResult(RESULT_OK, new Intent().putExtra(RESULT_TEXT, text));
            finish();
            return;
        }
        lastRejected = text;
        lastRejectedAt = now;
        AppLog.i("扫码：扫到的二维码不是能用的连接码（" + r.code + "），继续扫");
        showStatus(r.isNotJoinCode()
                ? "扫到的不是 vv远程 的连接码。请扫电脑上 vv远程“添加设备”里显示的二维码。"
                : r.message);
    }

    private void showStatus(String text) {
        status.setText(text);
        status.setVisibility(View.VISIBLE);
    }

    /** 调试版：识别一张图片（应用私有目录 files/ 下），走与摄像头相同的结果处理。 */
    private void decodeDebugImage(String name) {
        new Thread(() -> {
            File f = new File(getFilesDir(), name);
            Bitmap b = BitmapFactory.decodeFile(f.getAbsolutePath());
            String text = null;
            if (b != null) {
                int[] px = new int[b.getWidth() * b.getHeight()];
                b.getPixels(px, 0, b.getWidth(), 0, 0, b.getWidth(), b.getHeight());
                text = new QrDecoder().decodeArgb(px, b.getWidth(), b.getHeight());
            }
            final String result = text;
            AppLog.i("[调试] 识别图片 " + name + "：" + (b == null ? "读不了" : result == null ? "没有二维码" : "认出了二维码"));
            main.postDelayed(() -> {
                if (result != null) {
                    onScanned(result);
                } else {
                    showStatus("[调试] 这张图片里没有找到二维码。");
                }
            }, 1500);
        }, "vv-scan-debug").start();
    }
}
