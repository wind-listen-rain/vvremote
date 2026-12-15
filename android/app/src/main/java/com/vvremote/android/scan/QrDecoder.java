package com.vvremote.android.scan;

import com.google.zxing.BarcodeFormat;
import com.google.zxing.BinaryBitmap;
import com.google.zxing.ChecksumException;
import com.google.zxing.DecodeHintType;
import com.google.zxing.FormatException;
import com.google.zxing.LuminanceSource;
import com.google.zxing.NotFoundException;
import com.google.zxing.PlanarYUVLuminanceSource;
import com.google.zxing.RGBLuminanceSource;
import com.google.zxing.Result;
import com.google.zxing.common.HybridBinarizer;
import com.google.zxing.qrcode.QRCodeReader;

import java.util.Collections;
import java.util.EnumMap;
import java.util.Map;

/**
 * 从图像里认出二维码的文字（用 ZXing core，Apache-2.0，不依赖谷歌服务）。只认二维码，不判断内容：
 * 是不是连接码由调用方交给 Rust 判断。不依赖安卓类，所以能在电脑上跑单元测试。
 */
public final class QrDecoder {
    private final QRCodeReader reader = new QRCodeReader();
    private final Map<DecodeHintType, Object> fastHints = new EnumMap<>(DecodeHintType.class);
    private final Map<DecodeHintType, Object> hardHints = new EnumMap<>(DecodeHintType.class);
    private int frames;

    public QrDecoder() {
        fastHints.put(DecodeHintType.POSSIBLE_FORMATS, Collections.singletonList(BarcodeFormat.QR_CODE));
        hardHints.putAll(fastHints);
        hardHints.put(DecodeHintType.TRY_HARDER, Boolean.TRUE);
    }

    /**
     * 认摄像头的一帧（NV21 / YUV420 等，前 {@code width × height} 个字节是亮度）。认不出时返回 null。
     * 每隔几帧多试一次“深色底浅色码”（有人把二维码截图成了反色）。
     */
    public String decodeFrame(byte[] data, int width, int height) {
        if (data == null || data.length < width * height) {
            return null;
        }
        LuminanceSource src = new PlanarYUVLuminanceSource(data, width, height, 0, 0, width, height, false);
        frames++;
        String text = decode(src, fastHints);
        if (text == null && frames % 3 == 0) {
            text = decode(src.invert(), fastHints);
        }
        // 每隔几帧用“仔细找”的方式再试一次（慢一些，但码在画面里比较小、比较糊时更容易认出）。
        if (text == null && frames % 4 == 0) {
            text = decode(src, hardHints);
        }
        return text;
    }

    /** 认一张静态图片（ARGB 像素）。比摄像头帧多花点时间，试得更仔细。认不出时返回 null。 */
    public String decodeArgb(int[] pixels, int width, int height) {
        LuminanceSource src = new RGBLuminanceSource(width, height, pixels);
        String text = decode(src, hardHints);
        if (text == null) {
            text = decode(src.invert(), hardHints);
        }
        return text;
    }

    private String decode(LuminanceSource src, Map<DecodeHintType, Object> hints) {
        try {
            Result r = reader.decode(new BinaryBitmap(new HybridBinarizer(src)), hints);
            return r.getText();
        } catch (NotFoundException | ChecksumException | FormatException e) {
            return null;
        } catch (RuntimeException e) {
            // ZXing 遇到奇怪的图像偶尔抛别的运行时异常：当作没认出来
            return null;
        } finally {
            reader.reset();
        }
    }
}
