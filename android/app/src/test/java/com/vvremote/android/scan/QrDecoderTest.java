package com.vvremote.android.scan;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNull;

import com.google.zxing.common.BitMatrix;

import org.junit.Test;

import java.io.InputStream;
import java.util.Random;

/**
 * 认二维码（{@link QrDecoder}）和生成二维码（{@link QrImage#matrix}）。在电脑上跑，不需要安卓设备。
 * 连接码本身的格式由 Rust 判断，这里只管“图里的二维码文字能原样读出来”。
 */
public class QrDecoderTest {
    /** 电脑版“添加设备”截图（dist/screenshots/33，示例数据）里显示的连接码。 */
    private static final String DESKTOP_SAMPLE =
            "VV1042G9G5804BG2486400GVE0004004000000000004C1H03STKGNQT7JFC2JVHJEGW7SA7D041KJBK9Q6H2ZYF55NX2292TB59DN0";

    /** 电脑版（Rust 的 qrcodegen）画出来的二维码：用电脑版截图原样识别。 */
    @Test
    public void readsDesktopQrCode() throws Exception {
        // 安卓单元测试的编译类路径里没有 javax.imageio（运行时的 JDK 有），所以经反射调用。
        Object img;
        try (InputStream in = getClass().getResourceAsStream("/desktop-add-device-sample.png")) {
            assertNotNull("缺少测试图片", in);
            img = Class.forName("javax.imageio.ImageIO").getMethod("read", InputStream.class).invoke(null, in);
        }
        int w = (Integer) img.getClass().getMethod("getWidth").invoke(img);
        int h = (Integer) img.getClass().getMethod("getHeight").invoke(img);
        int[] px = (int[]) img.getClass().getMethod("getRGB", int.class, int.class, int.class, int.class,
                int[].class, int.class, int.class).invoke(img, 0, 0, w, h, null, 0, w);
        assertEquals(DESKTOP_SAMPLE, new QrDecoder().decodeArgb(px, w, h));
    }

    /**
     * 模拟摄像头的一帧：自己生成的二维码（与“添加设备”同样的生成方式），放大、转 90 度（摄像头传感器通常是横着装的）、
     * 偏到一边、灰色背景、带噪点，放进 1280×720 的亮度平面（NV21 的前半部分）。
     */
    @Test
    public void readsCameraLikeFrame() {
        for (int rotation = 0; rotation < 4; rotation++) {
            byte[] frame = cameraFrame(DESKTOP_SAMPLE, 1280, 720, rotation, 5, 7);
            assertEquals("旋转 " + rotation * 90 + " 度", DESKTOP_SAMPLE,
                    new QrDecoder().decodeFrame(frame, 1280, 720));
        }
    }

    /** 不是连接码的二维码照样读出原文（由调用方交给 Rust 判断“这不是连接码”）。 */
    @Test
    public void readsOtherQrCodes() {
        byte[] frame = cameraFrame("https://example.com/", 1280, 720, 1, 6, 11);
        assertEquals("https://example.com/", new QrDecoder().decodeFrame(frame, 1280, 720));
    }

    /** 画面里没有二维码：返回 null，不抛异常。 */
    @Test
    public void emptyFrame() {
        byte[] frame = new byte[1280 * 720 * 3 / 2];
        Random r = new Random(1);
        r.nextBytes(frame);
        assertNull(new QrDecoder().decodeFrame(frame, 1280, 720));
        assertNull(new QrDecoder().decodeFrame(new byte[10], 1280, 720));
    }

    /** 生成的二维码：白边 4 格；大小合理（一个地址加密钥的连接码是 version 4 左右）。 */
    @Test
    public void generatedMatrix() {
        BitMatrix m = QrImage.matrix(DESKTOP_SAMPLE);
        assertNotNull(m);
        int n = m.getWidth();
        assertEquals(n, m.getHeight());
        // 每边 4 格白边
        for (int i = 0; i < n; i++) {
            for (int b = 0; b < 4; b++) {
                assertEquals(false, m.get(i, b));
                assertEquals(false, m.get(b, i));
            }
        }
        // version v 的边长是 17 + 4v，加 8 格白边；字母数字模式下 100 字的连接码应在 version 5 以内
        int version = (n - 8 - 17) / 4;
        assertEquals(0, (n - 8 - 17) % 4);
        if (version > 5) {
            throw new AssertionError("二维码太大（version " + version + "），可能没有用字母数字模式");
        }
    }

    private static byte[] cameraFrame(String text, int w, int h, int rotation, int scale, long seed) {
        BitMatrix m = QrImage.matrix(text);
        assertNotNull(m);
        int n = m.getWidth();
        byte[] frame = new byte[w * h * 3 / 2];
        Random r = new Random(seed);
        for (int i = 0; i < w * h; i++) {
            frame[i] = (byte) (110 + r.nextInt(30)); // 灰色背景
        }
        int side = n * scale;
        int ox = (w - side) / 3, oy = (h - side) / 2;
        for (int y = 0; y < side; y++) {
            for (int x = 0; x < side; x++) {
                int mx = x / scale, my = y / scale;
                int sx, sy;
                switch (rotation) {
                    case 1: sx = my; sy = n - 1 - mx; break;
                    case 2: sx = n - 1 - mx; sy = n - 1 - my; break;
                    case 3: sx = n - 1 - my; sy = mx; break;
                    default: sx = mx; sy = my; break;
                }
                int v = m.get(sx, sy) ? 30 : 225;
                v += r.nextInt(31) - 15; // 噪点
                frame[(oy + y) * w + ox + x] = (byte) Math.max(0, Math.min(255, v));
            }
        }
        return frame;
    }
}
