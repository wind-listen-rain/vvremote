package com.vvremote.android.scan;

import android.graphics.Bitmap;
import android.graphics.Color;

import com.google.zxing.BarcodeFormat;
import com.google.zxing.EncodeHintType;
import com.google.zxing.WriterException;
import com.google.zxing.common.BitMatrix;
import com.google.zxing.qrcode.QRCodeWriter;
import com.google.zxing.qrcode.decoder.ErrorCorrectionLevel;

import java.util.EnumMap;
import java.util.Map;

/**
 * 生成二维码图片（“添加设备”用）。与电脑版一样：纠错等级 M，四周留 4 格白边。
 * 连接码只有大写字母和数字，ZXing 会自动用字母数字模式，码更小。
 */
public final class QrImage {
    private QrImage() {}

    /** 二维码的黑白格（含白边）；生成失败时返回 null。 */
    public static BitMatrix matrix(String text) {
        Map<EncodeHintType, Object> hints = new EnumMap<>(EncodeHintType.class);
        hints.put(EncodeHintType.ERROR_CORRECTION, ErrorCorrectionLevel.M);
        hints.put(EncodeHintType.MARGIN, 4);
        try {
            // 宽高给 0：按最小尺寸生成（每格 1 个点），放大由下面按整数倍做，边缘清楚。
            return new QRCodeWriter().encode(text, BarcodeFormat.QR_CODE, 0, 0, hints);
        } catch (WriterException | IllegalArgumentException e) {
            return null;
        }
    }

    /** 边长不超过 {@code maxSidePx}（至少每格 1 个像素）的二维码图片；生成失败时返回 null。 */
    public static Bitmap bitmap(String text, int maxSidePx) {
        BitMatrix m = matrix(text);
        if (m == null) {
            return null;
        }
        int n = m.getWidth();
        int scale = Math.max(1, maxSidePx / n);
        int side = n * scale;
        int[] px = new int[side * side];
        for (int y = 0; y < side; y++) {
            int my = y / scale;
            for (int x = 0; x < side; x++) {
                px[y * side + x] = m.get(x / scale, my) ? Color.BLACK : Color.WHITE;
            }
        }
        return Bitmap.createBitmap(px, side, side, Bitmap.Config.ARGB_8888);
    }
}
