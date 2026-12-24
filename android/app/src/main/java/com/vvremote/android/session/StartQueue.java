package com.vvremote.android.session;

import com.vvremote.android.session.ConnectionController.Phase;

/**
 * “再连一次”时怎么办（只在界面线程上使用，不依赖安卓，便于单元测试）。
 *
 * <p>本机端口与对方相同，同一时间只能有一个会话：已有会话时，新的请求先排在这里，等旧会话收尾完（ended）再开始。
 * 旧会话的 ended 到达时如果有排着的请求，{@link ConnectionController} 直接开始它，不进入“已结束”、也不通知界面——
 * 否则连接页会以为是用户自己断开的，关掉自己，而新的连接在没有连接页的情况下继续跑。
 */
final class StartQueue {
    enum Decision {
        /** 没有会话：马上开始。 */
        START,
        /** 有会话：排上了，调用方去结束旧会话。 */
        WAIT,
        /** 和正在进行的那次是同一个请求（连点两下）：不用管。 */
        IGNORE
    }

    private Runnable pending;
    private String pendingCode;
    private boolean pendingExtend;

    /**
     * 来了一个连接请求。
     *
     * @param active      现在有没有没结束的会话
     * @param closing     那个会话是不是已经在收尾（用户点了断开、或在给别的请求让路）
     * @param phase       现在的阶段
     * @param curCode     现在这次连接的设备码
     * @param curExtend   现在这次连接是不是要当副屏
     * @param code        新请求的设备码
     * @param extend      新请求要不要当副屏。连点两下时第二下读到的一定是 false（勾选读一次就取消了），
     *                    所以“原来要当、新的没说要当”仍算同一个请求；反过来则是用户改了主意。
     * @param withPairing 新请求带着配对码（调试用）：不当作重复
     * @param start       开始这次连接
     */
    Decision request(boolean active, boolean closing, Phase phase, String curCode, boolean curExtend,
                     String code, boolean extend, boolean withPairing, Runnable start) {
        if (!active) {
            cancel();
            return Decision.START;
        }
        if (!withPairing) {
            if (pending != null && code.equals(pendingCode) && (pendingExtend || !extend)) {
                return Decision.IGNORE;
            }
            if (pending == null && !closing && phase == Phase.CONNECTING && code.equals(curCode)
                    && (curExtend || !extend)) {
                return Decision.IGNORE;
            }
        }
        pending = start;
        pendingCode = code;
        pendingExtend = extend;
        return Decision.WAIT;
    }

    /** 有排着的请求。 */
    boolean waiting() {
        return pending != null;
    }

    /** 旧会话结束了：取出排着的请求（没有时为 null），取出后队列就空了。 */
    Runnable takeOnEnded() {
        Runnable r = pending;
        cancel();
        return r;
    }

    /** 用户点了断开 / 取消：不再开始排着的请求。 */
    void cancel() {
        pending = null;
        pendingCode = null;
        pendingExtend = false;
    }
}
