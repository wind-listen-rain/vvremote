package com.vvremote.android.link.input;

import java.util.Arrays;
import java.util.Collections;
import java.util.List;

/** 一键组合：按顺序按下修饰键，再点一下主键，然后倒序松开修饰键。 */
public final class Combo {
    /** 按钮上的名字（给不懂快捷键的人看）。 */
    public final String label;
    /** 按钮上的第二行：实际按的键。 */
    public final String keys;
    public final int vk;
    public final List<Modifier> modifiers;

    public Combo(String label, String keys, int vk, Modifier... modifiers) {
        this.label = label;
        this.keys = keys;
        this.vk = vk;
        this.modifiers = Collections.unmodifiableList(Arrays.asList(modifiers));
    }

    /**
     * 辅助键排里的组合键（按 Windows 的习惯；对面是 Mac 时 Sunshine 把 Win 当作 Command，
     * 所以“复制”等要用 Win+C，这一批没有按对面系统切换）。
     */
    public static final List<Combo> DEFAULTS = Collections.unmodifiableList(Arrays.asList(
            new Combo("复制", "Ctrl+C", Keys.VK_C, Modifier.CTRL),
            new Combo("粘贴", "Ctrl+V", Keys.VK_V, Modifier.CTRL),
            new Combo("剪切", "Ctrl+X", Keys.VK_X, Modifier.CTRL),
            new Combo("全选", "Ctrl+A", Keys.VK_A, Modifier.CTRL),
            new Combo("撤销", "Ctrl+Z", Keys.VK_Z, Modifier.CTRL),
            new Combo("切换窗口", "Alt+Tab", Keys.VK_TAB, Modifier.ALT),
            new Combo("显示桌面", "Win+D", Keys.VK_D, Modifier.WIN),
            new Combo("切换输入法", "Win+空格", Keys.VK_SPACE, Modifier.WIN),
            new Combo("中/英切换", "Ctrl+空格", Keys.VK_SPACE, Modifier.CTRL),
            new Combo("安全选项", "Ctrl+Alt+Del", Keys.VK_DELETE, Modifier.CTRL, Modifier.ALT)));
}
