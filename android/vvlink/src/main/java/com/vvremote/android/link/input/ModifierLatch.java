package com.vvremote.android.link.input;

/**
 * 辅助键排里 Ctrl/Alt/Win/Shift 的“锁住”状态，以及经过它发出的普通键和组合键。纯 Java，单线程使用（界面线程）。
 *
 * <p>规则：
 * <ul>
 *   <li>点一下修饰键：锁住一次（{@link State#ONCE}），立刻给对面发“按下”（这样锁着 Ctrl 再点画面就是 Ctrl+单击）。</li>
 *   <li>锁住一次之后 {@link #DOUBLE_TAP_MS} 毫秒内再点一下：常锁（{@link State#LOCKED}）。</li>
 *   <li>锁住一次时隔一会儿再点、或常锁时再点：解除，给对面发“抬起”。</li>
 *   <li>按完一个普通键（辅助键排里的、或屏幕键盘打出来的）：所有“锁住一次”的修饰键自动抬起；常锁的不动。</li>
 *   <li>组合键：先抬起“锁住一次”的，再按组合；组合里已经常锁的修饰键不重复按。</li>
 *   <li>{@link #releaseAll()}：全部抬起（断开、界面关闭、切到后台时调用，免得对面留下按住的键）。</li>
 * </ul>
 * 每个发出去的“按下”都有对应的“抬起”，顺序是：修饰键按下 → 主键按下 → 主键抬起 → 修饰键倒序抬起。
 */
public final class ModifierLatch {
    public enum State { OFF, ONCE, LOCKED }

    /** 连点两下判定为“常锁”的时间窗。 */
    public static final long DOUBLE_TAP_MS = 400;

    public interface Listener {
        /** 修饰键状态变了（界面刷新高亮用）。 */
        void onModifiersChanged();
    }

    private final KeySink sink;
    private final Modifier[] all = Modifier.values();
    private final State[] states = new State[all.length];
    private final long[] onceAt = new long[all.length];
    /** 主键正按着（按下已发、抬起未发）的键码，-1 表示没有。 */
    private int heldKey = -1;
    private Listener listener;

    public ModifierLatch(KeySink sink) {
        this.sink = sink;
        java.util.Arrays.fill(states, State.OFF);
    }

    public void setListener(Listener l) {
        listener = l;
    }

    public State state(Modifier m) {
        return states[m.ordinal()];
    }

    /** 现在给对面按住的修饰键位。 */
    public int activeMask() {
        int mask = 0;
        for (Modifier m : all) {
            if (states[m.ordinal()] != State.OFF) {
                mask |= m.mask;
            }
        }
        return mask;
    }

    /** 点了一下修饰键。{@code now} 为毫秒时间（单调时钟即可）。 */
    public void tap(Modifier m, long now) {
        int i = m.ordinal();
        switch (states[i]) {
            case OFF:
                states[i] = State.ONCE;
                onceAt[i] = now;
                sink.key(m.vk, true, activeMask());
                break;
            case ONCE:
                if (now - onceAt[i] <= DOUBLE_TAP_MS) {
                    states[i] = State.LOCKED; // 已经按着，不再发
                } else {
                    states[i] = State.OFF;
                    sink.key(m.vk, false, activeMask());
                }
                break;
            case LOCKED:
                states[i] = State.OFF;
                sink.key(m.vk, false, activeMask());
                break;
        }
        changed();
    }

    /** 普通键按下（按住不放时对面会自己连发）。 */
    public void keyDown(int vk) {
        if (heldKey != -1 && heldKey != vk) {
            keyUp(heldKey);
        }
        if (heldKey == vk) {
            return;
        }
        heldKey = vk;
        sink.key(vk, true, activeMask());
    }

    /** 普通键抬起；之后“锁住一次”的修饰键自动抬起。 */
    public void keyUp(int vk) {
        if (heldKey != vk) {
            return;
        }
        heldKey = -1;
        sink.key(vk, false, activeMask());
        releaseOnce();
    }

    /** 点一下普通键（按下再抬起）。 */
    public void tapKey(int vk) {
        keyDown(vk);
        keyUp(vk);
    }

    /** 按一组组合键。 */
    public void combo(Combo c) {
        if (heldKey != -1) {
            keyUp(heldKey);
        }
        releaseOnce();
        int mask = activeMask();
        java.util.List<Modifier> pressed = new java.util.ArrayList<>();
        for (Modifier m : c.modifiers) {
            if (states[m.ordinal()] == State.LOCKED) {
                continue;
            }
            mask |= m.mask;
            sink.key(m.vk, true, mask);
            pressed.add(m);
        }
        sink.key(c.vk, true, mask);
        sink.key(c.vk, false, mask);
        for (int k = pressed.size() - 1; k >= 0; k--) {
            Modifier m = pressed.get(k);
            mask &= ~m.mask;
            sink.key(m.vk, false, mask);
        }
    }

    /** 屏幕键盘打出的一个普通键已经发完（由输入法那一侧通知）：抬起“锁住一次”的修饰键。 */
    public void onExternalKeyDone() {
        releaseOnce();
    }

    /** 全部抬起（包括常锁的和正按着的普通键）。 */
    public void releaseAll() {
        boolean any = false;
        if (heldKey != -1) {
            int vk = heldKey;
            heldKey = -1;
            sink.key(vk, false, activeMask());
        }
        for (int k = all.length - 1; k >= 0; k--) {
            if (states[k] != State.OFF) {
                states[k] = State.OFF;
                sink.key(all[k].vk, false, activeMask());
                any = true;
            }
        }
        if (any) {
            changed();
        }
    }

    private void releaseOnce() {
        boolean any = false;
        for (int k = all.length - 1; k >= 0; k--) {
            if (states[k] == State.ONCE) {
                states[k] = State.OFF;
                sink.key(all[k].vk, false, activeMask());
                any = true;
            }
        }
        if (any) {
            changed();
        }
    }

    private void changed() {
        if (listener != null) {
            listener.onModifiersChanged();
        }
    }
}
