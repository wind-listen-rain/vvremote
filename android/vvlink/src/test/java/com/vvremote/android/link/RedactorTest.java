package com.vvremote.android.link;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

/** 日志遮盖：连接码按样子遮（与电脑版 vv_proto::joincode::redact 的规则相同），登记过的秘密按原文遮。 */
public class RedactorTest {
    private static final String CODE =
            "VV1042G9G5804BG2486400GVE0004004000000000004C1H03STKGNQT7JFC2JVHJEGW7SA7D041KJBK9Q6H2ZYF55NX2292TB59DN0";

    @Test
    public void hidesJoinCodes() {
        String out = Redactor.redact("扫到 " + CODE + "，以及小写的 " + CODE.toLowerCase() + "。");
        assertFalse(out, out.contains("042G9G58"));
        assertFalse(out, out.contains("042g9g58"));
        assertEquals("扫到 VV1…（连接码已隐藏），以及小写的 vv1…（连接码已隐藏）。", out);
        // 在行首、紧跟标点
        assertEquals("VV1…（连接码已隐藏）", Redactor.redact(CODE));
        assertEquals("码：VV1…（连接码已隐藏）", Redactor.redact("码：" + CODE));
    }

    @Test
    public void leavesOrdinaryTextAlone() {
        for (String s : new String[]{
                "VV1 太短 VV1ABC", "vv远程 0.2.0", "AVV1234567890123456（前面紧挨字母）",
                "设备码 123 456 789", "http://192.168.1.23:7843", "VV12345678901（11 个）"}) {
            assertEquals(s, Redactor.redact(s));
        }
        // 正好 12 个字母数字就遮
        assertEquals("VV1…（连接码已隐藏）", Redactor.redact("VV1234567890123"));
    }

    @Test
    public void hidesRegisteredSecrets() {
        Redactor.add("0f3a9c2b7d1e4f60a5b8c9d0e1f2a3b4");
        String out = Redactor.redact("密钥 0f3a9c2b7d1e4f60a5b8c9d0e1f2a3b4 不该出现");
        assertTrue(out, out.contains("***"));
        assertFalse(out, out.contains("0f3a9c2b"));
    }
}
