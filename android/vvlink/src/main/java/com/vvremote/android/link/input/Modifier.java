package com.vvremote.android.link.input;

/** 辅助键排里能“锁住”的四个修饰键（都发左边那个键）。 */
public enum Modifier {
    CTRL("Ctrl", Keys.VK_LCONTROL, Keys.MOD_CTRL),
    ALT("Alt", Keys.VK_LMENU, Keys.MOD_ALT),
    WIN("Win", Keys.VK_LWIN, Keys.MOD_META),
    SHIFT("Shift", Keys.VK_LSHIFT, Keys.MOD_SHIFT);

    public final String label;
    public final int vk;
    public final int mask;

    Modifier(String label, int vk, int mask) {
        this.label = label;
        this.vk = vk;
        this.mask = mask;
    }
}
