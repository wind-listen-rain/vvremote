package com.vvremote.android.session;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;

import com.vvremote.android.session.ConnectionController.Phase;
import com.vvremote.android.session.StartQueue.Decision;

import org.junit.Test;

import java.util.ArrayList;
import java.util.List;

/** 已有连接时再点“连接”：连点两下、换一台、断开、对方退出、重新连接、等配对码。 */
public class StartQueueTest {
    private static final String A = "111222333";
    private static final String B = "444555666";

    private final StartQueue q = new StartQueue();
    private final List<String> started = new ArrayList<>();
    // 模拟 ConnectionController 里和排队有关的那几个状态
    private boolean active;
    private boolean closing;
    private Phase phase = Phase.IDLE;
    private String code = "";
    private boolean extend;
    private boolean sawEnded;

    private Decision tap(String c, boolean ext, boolean pairing) {
        Decision d = q.request(active, closing, phase, code, extend, c, ext, pairing, () -> start(c, ext));
        if (d == Decision.START) {
            start(c, ext);
        } else if (d == Decision.WAIT) {
            closing = true;
        }
        return d;
    }

    private Decision tap(String c) {
        return tap(c, false, false);
    }

    private void start(String c, boolean ext) {
        active = true;
        closing = false;
        phase = Phase.CONNECTING;
        code = c;
        extend = ext;
        started.add(c + (ext ? "+副屏" : ""));
    }

    private void disconnect() {
        q.cancel();
        closing = true;
    }

    /** 和 ConnectionController.onEnded 一样：有排着的就直接开始，不进入 ENDED。 */
    private void ended() {
        active = false;
        closing = false;
        Runnable next = q.takeOnEnded();
        if (next != null) {
            next.run();
            return;
        }
        phase = Phase.ENDED;
        sawEnded = true;
    }

    @Test
    public void doubleTapIsOneConnection() {
        assertEquals(Decision.START, tap(A));
        assertEquals(Decision.IGNORE, tap(A));
        assertFalse(closing);
        assertFalse(q.waiting());
        assertEquals(1, started.size());
    }

    /** 勾了副屏后连点两下：第二下读到的勾选已经清掉了，不能把副屏换成普通控制。 */
    @Test
    public void doubleTapKeepsExtend() {
        tap(A, true, false);
        assertEquals(Decision.IGNORE, tap(A, false, false));
        assertEquals(1, started.size());
        assertTrue(extend);
    }

    /** 正在普通连接时又勾了副屏来连：是改主意，不是重复。 */
    @Test
    public void askingForExtendIsANewRequest() {
        tap(A);
        assertEquals(Decision.WAIT, tap(A, true, false));
        ended();
        assertEquals("[111222333, 111222333+副屏]", started.toString());
    }

    @Test
    public void newPairingCodeIsANewRequest() {
        tap(A);
        assertEquals(Decision.WAIT, tap(A, false, true));
    }

    @Test
    public void switchToAnotherNeverShowsEnded() {
        tap(A);
        phase = Phase.STREAMING;
        assertEquals(Decision.WAIT, tap(B));
        assertTrue(q.waiting());
        ended();
        assertFalse(sawEnded);
        assertEquals(Phase.CONNECTING, phase);
        assertEquals(B, code);
        assertFalse(q.waiting());
    }

    /** 换一台时也连点了两下（第一下带副屏）：只开始一次，副屏还在。 */
    @Test
    public void doubleTapOnAnother() {
        tap(A);
        phase = Phase.PAUSED;
        assertEquals(Decision.WAIT, tap(B, true, false));
        assertEquals(Decision.IGNORE, tap(B, false, false));
        ended();
        assertEquals("[111222333, 444555666+副屏]", started.toString());
        ended();
        assertTrue(sawEnded);
    }

    @Test
    public void lastOneWinsWhenTappingDifferentHosts() {
        tap(A);
        tap(B);
        assertEquals(Decision.WAIT, tap("777888999"));
        ended();
        assertEquals("[111222333, 777888999]", started.toString());
    }

    @Test
    public void disconnectDropsWaitingRequest() {
        tap(A);
        phase = Phase.READY;
        tap(B);
        disconnect();
        ended();
        assertTrue(sawEnded);
        assertEquals(1, started.size());
    }

    /** 刚点了取消、旧会话还在收尾时又点同一台：不是重复，要重新连。 */
    @Test
    public void reconnectWhileClosing() {
        tap(A);
        disconnect();
        assertEquals(Decision.WAIT, tap(A));
        ended();
        assertFalse(sawEnded);
        assertEquals(2, started.size());
    }

    /** 等配对码、已就绪、已暂停时点同一台：按重新连接处理。 */
    @Test
    public void sameHostAfterConnectingRestarts() {
        for (Phase p : new Phase[]{Phase.NEED_CODE, Phase.PREPARING, Phase.READY, Phase.PAUSED}) {
            active = closing = false;
            tap(A);
            phase = p;
            assertEquals(Decision.WAIT, tap(A));
            ended();
            assertEquals(Phase.CONNECTING, phase);
        }
    }

    /** 对方退出（没有排着的）照常结束；之后“重新连接”马上开始。 */
    @Test
    public void hostQuitThenReconnect() {
        tap(A);
        phase = Phase.STREAMING;
        ended();
        assertTrue(sawEnded);
        assertEquals(Decision.START, tap(A));
        assertEquals(2, started.size());
        assertNull(q.takeOnEnded());
    }
}
