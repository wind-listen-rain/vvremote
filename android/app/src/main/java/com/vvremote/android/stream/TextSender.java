package com.vvremote.android.stream;

import android.os.Handler;
import android.os.Looper;

import com.vvremote.android.link.input.KeySink;
import com.vvremote.android.link.input.Keys;
import com.vvremote.android.link.input.TextPlan;

import java.util.ArrayDeque;

/**
 * 按 {@link TextPlan} 的步骤依次发出文字和回车。
 *
 * <p>文字和按键在上游走两条不同的通道（对面不保证两者的先后），上游只在“发文字之前”等之前的按键发完，
 * 文字之后的按键不等。所以文字后面的回车要晚一点发：等 150 毫秒，再按字数每个字多等 3 毫秒，最多 1.5 秒（经验值，丢包严重时仍可能提前）。
 */
final class TextSender {
    private final KeySink sink;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final ArrayDeque<TextPlan.Step> queue = new ArrayDeque<>();
    private boolean running;
    private int lastTextChars;

    TextSender(KeySink sink) {
        this.sink = sink;
    }

    void send(TextPlan plan) {
        queue.addAll(plan.steps);
        if (!running) {
            running = true;
            next();
        }
    }

    void cancel() {
        queue.clear();
        main.removeCallbacksAndMessages(null);
        running = false;
    }

    private void next() {
        TextPlan.Step s = queue.poll();
        if (s == null) {
            running = false;
            return;
        }
        if (s.isEnter()) {
            long wait = lastTextChars > 0 ? Math.min(1500, 150 + 3L * lastTextChars) : 0;
            lastTextChars = 0;
            main.postDelayed(() -> {
                sink.key(Keys.VK_RETURN, true, 0);
                sink.key(Keys.VK_RETURN, false, 0);
                // 回车之后的文字稍等一下（上游发文字前也会等按键发完）
                main.postDelayed(this::next, 30);
            }, wait);
        } else {
            sink.text(s.text);
            lastTextChars += s.text.codePointCount(0, s.text.length());
            main.post(this::next);
        }
    }
}
