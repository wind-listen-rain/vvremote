package com.vvremote.android.link;

import java.util.Collections;
import java.util.HashSet;
import java.util.Set;
import java.util.regex.Pattern;

/**
 * 记住本进程里出现过的秘密（访问密钥、配对码、画面配对 PIN），写日志和导出日志时把它们遮掉；
 * 另外按样子遮掉连接码（里面有访问密钥）。这只是兜底：我们自己的代码本来就不把这些值写进日志。
 */
public final class Redactor {
    private static final Set<String> SECRETS = Collections.synchronizedSet(new HashSet<>());

    /**
     * 连接码的样子（与电脑版 vv_proto::joincode::redact 相同）：“VV”加一位数字（不分大小写），
     * 前面不紧挨字母数字，后面紧跟至少 12 个字母或数字。只保留开头的“VV1”。
     */
    private static final Pattern JOIN_CODE =
            Pattern.compile("(?<![A-Za-z0-9])([Vv][Vv][0-9])[A-Za-z0-9]{12,}");

    private Redactor() {}

    /** 登记一个秘密（太短的不登记，免得误伤普通文字）。 */
    public static void add(String secret) {
        if (secret != null) {
            String s = secret.trim();
            if (s.length() >= 4) {
                SECRETS.add(s);
            }
        }
    }

    public static String redact(String text) {
        if (text == null || text.isEmpty()) {
            return text;
        }
        String out = JOIN_CODE.matcher(text).replaceAll("$1…（连接码已隐藏）");
        String[] all;
        synchronized (SECRETS) {
            all = SECRETS.toArray(new String[0]);
        }
        for (String s : all) {
            if (out.contains(s)) {
                out = out.replace(s, "***");
            }
        }
        return out;
    }
}
