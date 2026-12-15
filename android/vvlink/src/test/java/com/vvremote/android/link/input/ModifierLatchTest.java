package com.vvremote.android.link.input;

import static org.junit.Assert.assertEquals;

import org.junit.Before;
import org.junit.Test;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

/** 修饰键锁定的状态机，以及普通键、组合键发出的按键序列（按下抬起成对、顺序对）。 */
public class ModifierLatchTest {
    private final List<String> sent = new ArrayList<>();
    private ModifierLatch latch;

    private final KeySink sink = new KeySink() {
        @Override
        public void key(int vk, boolean down, int modifiers) {
            sent.add((down ? "+" : "-") + Keys.name(vk) + "/" + modifiers);
        }

        @Override
        public void text(String text) {
            sent.add("T" + text);
        }
    };

    @Before
    public void setUp() {
        latch = new ModifierLatch(sink);
    }

    private void expect(String... seq) {
        assertEquals(Arrays.asList(seq), sent);
        sent.clear();
    }

    @Test
    public void plainKeyTap() {
        latch.tapKey(Keys.VK_ESCAPE);
        expect("+Esc/0", "-Esc/0");
    }

    @Test
    public void onceModifierAppliesToNextKeyThenReleases() {
        latch.tap(Modifier.CTRL, 1000);
        expect("+Ctrl/2");
        assertEquals(ModifierLatch.State.ONCE, latch.state(Modifier.CTRL));
        assertEquals(Keys.MOD_CTRL, latch.activeMask());
        latch.tapKey(Keys.VK_C);
        expect("+C/2", "-C/2", "-Ctrl/0");
        assertEquals(ModifierLatch.State.OFF, latch.state(Modifier.CTRL));
        // 下一个键不再带 Ctrl
        latch.tapKey(Keys.VK_C);
        expect("+C/0", "-C/0");
    }

    @Test
    public void twoOnceModifiersStackAndReleaseInReverse() {
        latch.tap(Modifier.CTRL, 0);
        latch.tap(Modifier.SHIFT, 10);
        latch.tapKey(Keys.VK_LEFT);
        expect("+Ctrl/2", "+Shift/3", "+Left/3", "-Left/3", "-Shift/2", "-Ctrl/0");
    }

    @Test
    public void doubleTapLocksUntilTappedAgain() {
        latch.tap(Modifier.ALT, 1000);
        latch.tap(Modifier.ALT, 1000 + ModifierLatch.DOUBLE_TAP_MS);
        expect("+Alt/4");
        assertEquals(ModifierLatch.State.LOCKED, latch.state(Modifier.ALT));
        latch.tapKey(Keys.VK_TAB);
        latch.tapKey(Keys.VK_TAB);
        expect("+Tab/4", "-Tab/4", "+Tab/4", "-Tab/4");
        latch.tap(Modifier.ALT, 5000);
        expect("-Alt/0");
        assertEquals(0, latch.activeMask());
    }

    @Test
    public void slowSecondTapCancels() {
        latch.tap(Modifier.WIN, 0);
        latch.tap(Modifier.WIN, ModifierLatch.DOUBLE_TAP_MS + 1);
        expect("+Win/8", "-Win/0");
        assertEquals(ModifierLatch.State.OFF, latch.state(Modifier.WIN));
    }

    @Test
    public void imeKeyReleasesOnceButNotLocked() {
        latch.tap(Modifier.CTRL, 0);
        latch.tap(Modifier.SHIFT, 0);
        latch.tap(Modifier.SHIFT, 100); // 常锁 Shift
        sent.clear();
        latch.onExternalKeyDone();
        expect("-Ctrl/1");
        assertEquals(ModifierLatch.State.LOCKED, latch.state(Modifier.SHIFT));
        latch.onExternalKeyDone();
        expect();
    }

    @Test
    public void heldKeyIsReleasedBeforeAnother() {
        latch.keyDown(Keys.VK_DOWN);
        latch.keyDown(Keys.VK_DOWN); // 重复的按下不再发
        latch.keyDown(Keys.VK_UP);
        latch.keyUp(Keys.VK_DOWN); // 已经抬起过，不再发
        latch.keyUp(Keys.VK_UP);
        expect("+Down/0", "-Down/0", "+Up/0", "-Up/0");
    }

    @Test
    public void comboSequence() {
        latch.combo(Combo.DEFAULTS.get(0)); // 复制 Ctrl+C
        expect("+Ctrl/2", "+C/2", "-C/2", "-Ctrl/0");
        Combo cad = Combo.DEFAULTS.get(Combo.DEFAULTS.size() - 1); // Ctrl+Alt+Del
        latch.combo(cad);
        expect("+Ctrl/2", "+Alt/6", "+Del/6", "-Del/6", "-Alt/2", "-Ctrl/0");
    }

    @Test
    public void comboReleasesOnceFirstAndKeepsLocked() {
        latch.tap(Modifier.SHIFT, 0); // 锁一次
        latch.tap(Modifier.CTRL, 0);
        latch.tap(Modifier.CTRL, 50); // 常锁 Ctrl
        sent.clear();
        latch.combo(new Combo("复制", "Ctrl+C", Keys.VK_C, Modifier.CTRL));
        // 先抬起锁一次的 Shift；Ctrl 已常锁，不重复按也不抬起
        expect("-Shift/2", "+C/2", "-C/2");
        assertEquals(ModifierLatch.State.LOCKED, latch.state(Modifier.CTRL));
    }

    @Test
    public void releaseAllLeavesNothingPressed() {
        latch.tap(Modifier.CTRL, 0);
        latch.tap(Modifier.ALT, 0);
        latch.tap(Modifier.ALT, 10);
        latch.keyDown(Keys.VK_RIGHT);
        sent.clear();
        latch.releaseAll();
        expect("-Right/6", "-Alt/2", "-Ctrl/0");
        latch.releaseAll();
        expect();
        assertEquals(0, latch.activeMask());
    }

    @Test
    public void everyDownHasMatchingUp() {
        latch.tap(Modifier.CTRL, 0);
        latch.keyDown(Keys.VK_LEFT);
        latch.combo(Combo.DEFAULTS.get(5)); // Alt+Tab
        latch.tap(Modifier.WIN, 100);
        latch.tap(Modifier.WIN, 150);
        latch.tapKey(Keys.f(4));
        latch.releaseAll();
        java.util.Map<String, Integer> balance = new java.util.HashMap<>();
        for (String s : sent) {
            String k = s.substring(1, s.indexOf('/'));
            balance.merge(k, s.charAt(0) == '+' ? 1 : -1, Integer::sum);
        }
        for (java.util.Map.Entry<String, Integer> e : balance.entrySet()) {
            assertEquals("按下和抬起不成对：" + e.getKey() + " in " + sent, 0, (int) e.getValue());
        }
    }
}
