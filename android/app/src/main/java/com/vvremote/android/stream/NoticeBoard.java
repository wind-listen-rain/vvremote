package com.vvremote.android.stream;

/**
 * 串流画面上那条提示该显示什么（不依赖安卓，便于单元测试）。只在界面线程上使用。
 *
 * <p>连接状态每秒都会通知一次，这里负责“内容变了才显示”：
 * <ul>
 *   <li>正在重连：一直显示，恢复后收起；期间不显示别的，恢复后别的提示如果还成立再显示；</li>
 *   <li>对方键鼠被拦住：文字变了显示 {@link #BRIEF_MS}，解除了马上收起；</li>
 *   <li>线路拥堵：文字里可能带数字，只看“有 / 没有”；一分钟内反复出现只显示一次。</li>
 * </ul>
 */
final class NoticeBoard {
    /** 一条提示显示多久（毫秒）。 */
    static final long BRIEF_MS = 10_000;
    /** 线路提示两次之间至少隔多久。 */
    static final long ADVICE_GAP_MS = 60_000;

    private static final class Item {
        String text;
        /** 显示到什么时候；0 = 不显示。 */
        long until;
        /** 重连期间压着，恢复后再显示。 */
        boolean held;
    }

    private String reconnect;
    private final Item input = new Item();
    private final Item advice = new Item();
    private boolean adviceShown;
    private long adviceShownAt;

    /** 现在的情况（没有的为 null 或空）。 */
    void update(long now, String reconnectText, String inputText, String adviceText) {
        reconnectText = norm(reconnectText);
        inputText = norm(inputText);
        adviceText = norm(adviceText);
        boolean reconnecting = reconnectText != null;
        if (reconnecting && reconnect == null) {
            hold(input, now);
            hold(advice, now);
        }
        boolean back = !reconnecting && reconnect != null;
        reconnect = reconnectText;

        if (inputText == null) {
            clear(input);
        } else if (!inputText.equals(input.text)) {
            show(input, now, reconnecting);
            input.text = inputText;
        }
        if (adviceText == null) {
            clear(advice);
        } else {
            if (advice.text == null && (!adviceShown || now - adviceShownAt >= ADVICE_GAP_MS)) {
                show(advice, now, reconnecting);
                adviceShown = true;
                adviceShownAt = now;
            }
            advice.text = adviceText;
        }
        if (back) {
            release(input, now);
            release(advice, now);
        }
    }

    /** 现在该显示的文字；null = 收起。 */
    String text(long now) {
        if (reconnect != null) {
            return reconnect;
        }
        boolean i = now < input.until, a = now < advice.until;
        if (i && a) {
            return input.text + "\n" + advice.text;
        }
        return i ? input.text : a ? advice.text : null;
    }

    /** 再过多少毫秒要重新看一次（有提示到时间收起）；-1 = 不用。 */
    long nextIn(long now) {
        if (reconnect != null) {
            return -1;
        }
        long t = Long.MAX_VALUE;
        for (Item i : new Item[]{input, advice}) {
            if (i.until > now) {
                t = Math.min(t, i.until - now);
            }
        }
        return t == Long.MAX_VALUE ? -1 : t;
    }

    private static void show(Item i, long now, boolean reconnecting) {
        i.held = reconnecting;
        i.until = reconnecting ? 0 : now + BRIEF_MS;
    }

    private static void hold(Item i, long now) {
        if (i.until > now) {
            i.held = true;
        }
        i.until = 0;
    }

    private static void release(Item i, long now) {
        if (i.held) {
            i.held = false;
            i.until = now + BRIEF_MS;
        }
    }

    private static void clear(Item i) {
        i.text = null;
        i.until = 0;
        i.held = false;
    }

    private static String norm(String s) {
        return s == null || s.trim().isEmpty() ? null : s;
    }
}
