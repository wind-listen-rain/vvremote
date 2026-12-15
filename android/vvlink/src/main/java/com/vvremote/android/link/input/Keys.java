package com.vvremote.android.link.input;

/**
 * 发给对面电脑的按键编号：用 Windows 的虚拟键码（VK_*），和上游 Moonlight 的 KeyboardTranslator 一致
 * （Sunshine 在 Mac 上也按这套编号换算成 Mac 的键）。修饰键位与上游 KeyboardPacket.MODIFIER_* 相同。
 * 纯 Java，不依赖安卓和上游类，方便在电脑上做单元测试。
 */
public final class Keys {
    private Keys() {}

    public static final int VK_BACK = 0x08;
    public static final int VK_TAB = 0x09;
    public static final int VK_RETURN = 0x0D;
    public static final int VK_ESCAPE = 0x1B;
    public static final int VK_SPACE = 0x20;
    public static final int VK_PRIOR = 0x21; // PgUp
    public static final int VK_NEXT = 0x22; // PgDn
    public static final int VK_END = 0x23;
    public static final int VK_HOME = 0x24;
    public static final int VK_LEFT = 0x25;
    public static final int VK_UP = 0x26;
    public static final int VK_RIGHT = 0x27;
    public static final int VK_DOWN = 0x28;
    public static final int VK_DELETE = 0x2E;
    public static final int VK_A = 0x41;
    public static final int VK_C = 0x43;
    public static final int VK_D = 0x44;
    public static final int VK_V = 0x56;
    public static final int VK_X = 0x58;
    public static final int VK_Z = 0x5A;
    public static final int VK_LWIN = 0x5B;
    public static final int VK_F1 = 0x70; // F1..F12 = 0x70..0x7B
    public static final int VK_LSHIFT = 0xA0;
    public static final int VK_LCONTROL = 0xA2;
    public static final int VK_LMENU = 0xA4; // 左 Alt

    /** 修饰键位（与上游 KeyboardPacket.MODIFIER_* 相同）。 */
    public static final int MOD_SHIFT = 0x01;
    public static final int MOD_CTRL = 0x02;
    public static final int MOD_ALT = 0x04;
    public static final int MOD_META = 0x08;

    /** F1..F12 的键码。 */
    public static int f(int n) {
        if (n < 1 || n > 12) {
            throw new IllegalArgumentException("F" + n);
        }
        return VK_F1 + n - 1;
    }

    /** 调试和日志用的键名。 */
    public static String name(int vk) {
        if (vk >= VK_F1 && vk <= VK_F1 + 11) {
            return "F" + (vk - VK_F1 + 1);
        }
        if (vk >= VK_A && vk <= VK_Z) {
            return String.valueOf((char) vk);
        }
        switch (vk) {
            case VK_BACK: return "Backspace";
            case VK_TAB: return "Tab";
            case VK_RETURN: return "Enter";
            case VK_ESCAPE: return "Esc";
            case VK_SPACE: return "Space";
            case VK_PRIOR: return "PgUp";
            case VK_NEXT: return "PgDn";
            case VK_END: return "End";
            case VK_HOME: return "Home";
            case VK_LEFT: return "Left";
            case VK_UP: return "Up";
            case VK_RIGHT: return "Right";
            case VK_DOWN: return "Down";
            case VK_DELETE: return "Del";
            case VK_LWIN: return "Win";
            case VK_LSHIFT: return "Shift";
            case VK_LCONTROL: return "Ctrl";
            case VK_LMENU: return "Alt";
            default: return String.format("0x%02X", vk);
        }
    }
}
