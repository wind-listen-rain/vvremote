package com.vvremote.android.stream;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNull;

import org.junit.Test;

/** 串流画面上的提示条：内容变了才显示、到时间收起、重连期间常驻。 */
public class NoticeBoardTest {
    private static final long T = 1_000_000;
    private final NoticeBoard b = new NoticeBoard();

    @Test
    public void nothingToShow() {
        b.update(T, null, "", " ");
        assertNull(b.text(T));
        assertEquals(-1, b.nextIn(T));
    }

    @Test
    public void inputShownOncePerText() {
        for (int s = 0; s < 30; s++) {
            long now = T + s * 1000;
            b.update(now, null, "被拦住", null);
            assertEquals("第 " + s + " 秒", s < 10 ? "被拦住" : null, b.text(now));
        }
        long now = T + 30_000;
        b.update(now, null, "锁屏了", null);
        assertEquals("锁屏了", b.text(now));
        assertEquals(NoticeBoard.BRIEF_MS, b.nextIn(now));
    }

    @Test
    public void inputHiddenWhenResolvedAndShownAgain() {
        b.update(T, null, "被拦住", null);
        b.update(T + 1000, null, null, null);
        assertNull(b.text(T + 1000));
        b.update(T + 2000, null, "被拦住", null);
        assertEquals("被拦住", b.text(T + 2000));
    }

    /** 拥堵提示里的数字每秒都变：只算一次。 */
    @Test
    public void adviceIgnoresChangingNumbers() {
        for (int s = 0; s < 120; s++) {
            long now = T + s * 1000;
            b.update(now, null, null, "丢包 " + s + "%");
            assertEquals(s < 10, b.text(now) != null);
        }
    }

    /** 线路忽好忽坏：一分钟内只提示一次。 */
    @Test
    public void adviceIsRateLimited() {
        b.update(T, null, null, "拥堵");
        b.update(T + 20_000, null, null, null);
        b.update(T + 30_000, null, null, "拥堵");
        assertNull(b.text(T + 30_000));
        b.update(T + 40_000, null, null, null);
        b.update(T + 61_000, null, null, "拥堵");
        assertEquals("拥堵", b.text(T + 61_000));
    }

    @Test
    public void bothTogether() {
        b.update(T, null, "被拦住", "拥堵");
        assertEquals("被拦住\n拥堵", b.text(T));
    }

    @Test
    public void reconnectStaysUntilRecovered() {
        b.update(T, "正在重连", null, null);
        assertEquals("正在重连", b.text(T + 600_000));
        assertEquals(-1, b.nextIn(T));
        b.update(T + 600_000, null, null, null);
        assertNull(b.text(T + 600_000));
    }

    /** 重连压住了还没显示完的、期间新出现的提示：恢复后还成立就显示。 */
    @Test
    public void heldNoticesComeBackAfterReconnect() {
        b.update(T, null, "被拦住", null);
        b.update(T + 3000, "正在重连", "被拦住", "拥堵");
        assertEquals("正在重连", b.text(T + 3000));
        b.update(T + 60_000, null, "被拦住", "拥堵");
        assertEquals("被拦住\n拥堵", b.text(T + 60_000));
        assertNull(b.text(T + 70_000));
    }

    /** 已经显示完的，重连之后不再重复；重连期间解除了的也不显示。 */
    @Test
    public void finishedOrResolvedNoticesStayHidden() {
        b.update(T, null, "被拦住", "拥堵");
        b.update(T + 20_000, "正在重连", "被拦住", null);
        b.update(T + 25_000, null, "被拦住", null);
        assertNull(b.text(T + 25_000));
    }
}
