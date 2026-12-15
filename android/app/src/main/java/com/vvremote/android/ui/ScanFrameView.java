package com.vvremote.android.ui;

import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.RectF;
import android.util.AttributeSet;
import android.view.View;

/** 扫码界面的取景框：框外压暗，框的四角画白色折线。只是提示用，识别时整个画面都会看。 */
public class ScanFrameView extends View {
    private final Paint dim = new Paint();
    private final Paint corner = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final RectF box = new RectF();
    private final Path path = new Path();

    public ScanFrameView(Context c, AttributeSet a) {
        super(c, a);
        dim.setColor(0x88000000);
        corner.setColor(0xFFFFFFFF);
        corner.setStyle(Paint.Style.STROKE);
        corner.setStrokeCap(Paint.Cap.ROUND);
        corner.setStrokeWidth(4 * getResources().getDisplayMetrics().density);
    }

    @Override
    protected void onDraw(Canvas canvas) {
        int w = getWidth(), h = getHeight();
        // 框放在偏上的位置，下面留给提示文字和按钮（横屏时高度紧）
        float side = Math.min(w, h) * 0.5f;
        float left = (w - side) / 2f, top = h * 0.44f - side / 2f;
        box.set(left, top, left + side, top + side);
        canvas.drawRect(0, 0, w, box.top, dim);
        canvas.drawRect(0, box.bottom, w, h, dim);
        canvas.drawRect(0, box.top, box.left, box.bottom, dim);
        canvas.drawRect(box.right, box.top, w, box.bottom, dim);
        float len = side * 0.12f;
        path.reset();
        path.moveTo(box.left, box.top + len);
        path.lineTo(box.left, box.top);
        path.lineTo(box.left + len, box.top);
        path.moveTo(box.right - len, box.top);
        path.lineTo(box.right, box.top);
        path.lineTo(box.right, box.top + len);
        path.moveTo(box.right, box.bottom - len);
        path.lineTo(box.right, box.bottom);
        path.lineTo(box.right - len, box.bottom);
        path.moveTo(box.left + len, box.bottom);
        path.lineTo(box.left, box.bottom);
        path.lineTo(box.left, box.bottom - len);
        canvas.drawPath(path, corner);
    }
}
