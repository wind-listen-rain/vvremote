package com.vvremote.android.link.input;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.nio.charset.StandardCharsets;

/** 文字分段：按 UTF-8 字节数分段、不拆开一个字、换行变回车、表情和控制字符跳过。 */
public class TextPlanTest {
    @Test
    public void simple() {
        TextPlan p = TextPlan.of("你好，world", false);
        assertEquals("[「你好，world」]", p.steps.toString());
        assertEquals(8, p.sentChars);
        assertEquals(0, p.skipped);
    }

    @Test
    public void enterAfter() {
        assertEquals("[「ok」, ⏎]", TextPlan.of("ok", true).steps.toString());
        assertEquals("[]", TextPlan.of("", true).steps.toString());
    }

    @Test
    public void newlinesBecomeEnter() {
        assertEquals("[「第一行」, ⏎, 「第二行」, ⏎, ⏎, 「三」]",
                TextPlan.of("第一行\r\n第二行\n\r三", false).steps.toString());
        assertEquals("[⏎]", TextPlan.of("\n", false).steps.toString());
    }

    @Test
    public void emojiAndControlCharsSkipped() {
        TextPlan p = TextPlan.of("好😀\u0000a\u0007\tb", false);
        assertEquals("[「好a\tb」]", p.steps.toString());
        assertEquals(3, p.skipped);
        // 单独的代理项（坏数据）也跳过
        assertEquals(1, TextPlan.of("x\uD83Dy", false).skipped);
    }

    @Test
    public void longTextChunkedOnCharBoundaries() {
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < TextPlan.MAX_INPUT_CHARS; i++) {
            sb.append(i % 3 == 0 ? '中' : i % 3 == 1 ? 'é' : 'a');
        }
        TextPlan p = TextPlan.of(sb.toString(), false);
        StringBuilder joined = new StringBuilder();
        for (TextPlan.Step s : p.steps) {
            int bytes = s.text.getBytes(StandardCharsets.UTF_8).length;
            assertTrue("段太长：" + bytes, bytes <= TextPlan.MAX_CHUNK_BYTES);
            assertTrue("段太短：" + bytes, bytes > TextPlan.MAX_CHUNK_BYTES - 3 || s == p.steps.get(p.steps.size() - 1));
            joined.append(s.text);
        }
        assertEquals(sb.toString(), joined.toString());
        // 上游输入队列只有 150 格：最长的输入也远小于它
        assertTrue(p.steps.size() < 20);
    }
}
