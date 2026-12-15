package com.vvremote.android.link;

import static org.junit.Assert.assertEquals;

import org.junit.Test;

import java.util.Arrays;
import java.util.Collections;

/** 候选地址的读取规则：旧版本只存了单个地址时照常能用；被旧版本改过时以单个地址为准。 */
public class VvSettingsTest {
    @Test
    public void legacySingleAddress() {
        // 旧版本（只有 server，没有 servers）：升级后就当只有这一个地址
        assertEquals(Collections.singletonList("203.0.113.10:7843"),
                VvSettings.effectiveServers("203.0.113.10:7843", null));
        assertEquals(Collections.singletonList("203.0.113.10"),
                VvSettings.effectiveServers(" 203.0.113.10 ", ""));
    }

    @Test
    public void nothingSaved() {
        assertEquals(Collections.emptyList(), VvSettings.effectiveServers("", null));
        assertEquals(Collections.emptyList(), VvSettings.effectiveServers(null, ""));
    }

    @Test
    public void candidateList() {
        String joined = "http://192.168.1.23:7843\nhttp://[2001:db8::23]:7843\n";
        assertEquals(Arrays.asList("http://192.168.1.23:7843", "http://[2001:db8::23]:7843"),
                VvSettings.effectiveServers("http://192.168.1.23:7843", joined));
        // server 为空（不该出现，但别出错）：用列表
        assertEquals(Arrays.asList("http://192.168.1.23:7843", "http://[2001:db8::23]:7843"),
                VvSettings.effectiveServers("", joined));
        // 重复的、空行去掉
        assertEquals(Arrays.asList("http://192.168.1.23:7843"),
                VvSettings.effectiveServers("http://192.168.1.23:7843",
                        "http://192.168.1.23:7843\n\n http://192.168.1.23:7843 "));
    }

    @Test
    public void changedByOldVersion() {
        // 降级到旧版本后手动改了地址（server 不在列表里）：以 server 为准
        assertEquals(Collections.singletonList("203.0.113.10"),
                VvSettings.effectiveServers("203.0.113.10", "http://192.168.1.23:7843\nhttp://[2001:db8::23]:7843"));
    }

    @Test
    public void serverMovedToFront() {
        assertEquals(Arrays.asList("http://[2001:db8::23]:7843", "http://192.168.1.23:7843"),
                VvSettings.effectiveServers("http://[2001:db8::23]:7843",
                        "http://192.168.1.23:7843\nhttp://[2001:db8::23]:7843"));
    }

    @Test
    public void maxFpsChoices() {
        // 只有 60、120 两档，默认 60
        assertEquals(60, VvSettings.DEFAULT_MAX_FPS);
        assertEquals(120, VvSettings.normalizeMaxFps(120));
        assertEquals(60, VvSettings.normalizeMaxFps(60));
        assertEquals(60, VvSettings.normalizeMaxFps(144));
        assertEquals(60, VvSettings.normalizeMaxFps(0));
        // 120 帧要屏幕刷新率够（119.88 Hz 也算）
        org.junit.Assert.assertTrue(VvSettings.screenAllows120(144f));
        org.junit.Assert.assertTrue(VvSettings.screenAllows120(119.88f));
        org.junit.Assert.assertFalse(VvSettings.screenAllows120(90f));
        org.junit.Assert.assertFalse(VvSettings.screenAllows120(60f));
        org.junit.Assert.assertFalse(VvSettings.screenAllows120(0f));
    }
}
