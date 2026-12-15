package com.vvremote.android.ui;

import android.content.Context;
import android.content.res.TypedArray;
import android.util.AttributeSet;
import android.view.View;
import android.widget.LinearLayout;

/** 有最大宽度的 LinearLayout（读 android:maxWidth）：大屏上内容不被拉宽，由父布局居中。 */
public class MaxWidthLayout extends LinearLayout {
    private int maxWidth;

    public MaxWidthLayout(Context context, AttributeSet attrs) {
        super(context, attrs);
        TypedArray a = context.obtainStyledAttributes(attrs, new int[]{android.R.attr.maxWidth});
        maxWidth = a.getDimensionPixelSize(0, 0);
        a.recycle();
    }

    @Override
    protected void onMeasure(int widthMeasureSpec, int heightMeasureSpec) {
        int w = View.MeasureSpec.getSize(widthMeasureSpec);
        if (maxWidth > 0 && w > maxWidth) {
            widthMeasureSpec = View.MeasureSpec.makeMeasureSpec(maxWidth, View.MeasureSpec.EXACTLY);
        }
        super.onMeasure(widthMeasureSpec, heightMeasureSpec);
    }
}
