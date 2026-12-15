package com.vvremote.android.link.input;

/**
 * 把按键和文字发给对面电脑的出口。串流时由 :app 用上游 NvConnection 实现；调试版的预览界面用只打日志的假实现。
 */
public interface KeySink {
    /**
     * 一个按键按下或抬起。
     *
     * @param vk        Windows 虚拟键码（见 {@link Keys}）
     * @param down      true = 按下，false = 抬起
     * @param modifiers 这一刻按住的修饰键位（{@link Keys#MOD_CTRL} 等）
     */
    void key(int vk, boolean down, int modifiers);

    /** 一段文字（对面按文字收下，不经过键盘布局）。调用方负责分段，见 {@link TextPlan}。 */
    void text(String text);
}
