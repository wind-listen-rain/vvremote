package com.vvremote.android.link.input;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/**
 * 把输入框里的一段文字排成“发文字 / 按回车”的步骤。纯 Java。
 *
 * <p>为什么这样分：
 * <ul>
 *   <li>上游 moonlight-common-c 的 {@code LiSendUtf8TextEvent} 本身不限长度（长文字用单独分配的包，发送线程再按一个个字符拆开发），
 *       但每次调用占输入队列的一格（{@code MAX_QUEUED_INPUT_PACKETS} = 150，满了会<b>直接丢弃</b>），而且每次调用前要等之前的输入发完、
 *       再等 50 毫秒。所以按 {@link #MAX_CHUNK_BYTES} 字节一段，既不会塞满队列，也不会太慢。</li>
 *   <li>上游 JNI 用 {@code GetStringUTFChars} 取字符串，得到的是 Java 的“改良 UTF-8”：基本平面以外的字符（大多数表情符号）
 *       会被编成两个代理项，到对面是乱码。所以这些字符先跳过，并告诉用户跳过了几个。空字符和其他控制字符也跳过。</li>
 *   <li>换行不当文字发（各程序对“换行字符”的处理不一），改成按一下回车键。</li>
 * </ul>
 */
public final class TextPlan {
    /** 每段最多多少字节（UTF-8）。中文每字 3 字节，一段约 340 个字。 */
    public static final int MAX_CHUNK_BYTES = 1024;
    /** 输入框一次最多发多少个字符（2000 个中文约 6000 字节 = 6 段，远低于输入队列的 150 格）。 */
    public static final int MAX_INPUT_CHARS = 2000;

    /** 一步：{@link #text} 不为 null 时发这段文字，为 null 时按一下回车。 */
    public static final class Step {
        public final String text;

        private Step(String text) {
            this.text = text;
        }

        public boolean isEnter() {
            return text == null;
        }

        @Override
        public String toString() {
            return text == null ? "⏎" : "「" + text + "」";
        }
    }

    public final List<Step> steps;
    /** 跳过了几个发不过去的字符（表情符号、控制字符）。 */
    public final int skipped;
    /** 实际会发出的字符数（不含回车）。 */
    public final int sentChars;

    private TextPlan(List<Step> steps, int skipped, int sentChars) {
        this.steps = Collections.unmodifiableList(steps);
        this.skipped = skipped;
        this.sentChars = sentChars;
    }

    public static TextPlan of(String input, boolean enterAfter) {
        List<Step> steps = new ArrayList<>();
        int skipped = 0;
        int sent = 0;
        if (input == null) {
            input = "";
        }
        StringBuilder chunk = new StringBuilder();
        int chunkBytes = 0;
        boolean anything = false;
        for (int i = 0; i < input.length(); ) {
            int cp = input.codePointAt(i);
            i += Character.charCount(cp);
            if (cp == '\r') {
                // \r\n 或单独的 \r 都当一个换行
                if (i < input.length() && input.charAt(i) == '\n') {
                    i++;
                }
                cp = '\n';
            }
            if (cp == '\n') {
                if (chunk.length() > 0) {
                    steps.add(new Step(chunk.toString()));
                    chunk.setLength(0);
                    chunkBytes = 0;
                }
                steps.add(new Step(null));
                anything = true;
                continue;
            }
            if (cp > 0xFFFF || (cp < 0x20 && cp != '\t') || cp == 0x7F || Character.isSurrogate((char) cp)) {
                skipped++;
                continue;
            }
            int bytes = cp < 0x80 ? 1 : cp < 0x800 ? 2 : 3;
            if (chunkBytes + bytes > MAX_CHUNK_BYTES) {
                steps.add(new Step(chunk.toString()));
                chunk.setLength(0);
                chunkBytes = 0;
            }
            chunk.appendCodePoint(cp);
            chunkBytes += bytes;
            sent++;
            anything = true;
        }
        if (chunk.length() > 0) {
            steps.add(new Step(chunk.toString()));
        }
        if (enterAfter && anything) {
            steps.add(new Step(null));
        }
        return new TextPlan(steps, skipped, sent);
    }
}
