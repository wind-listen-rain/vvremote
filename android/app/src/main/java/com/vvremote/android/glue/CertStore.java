package com.vvremote.android.glue;

import android.content.Context;
import android.content.SharedPreferences;
import android.util.Base64;

import java.io.ByteArrayInputStream;
import java.security.cert.CertificateEncodingException;
import java.security.cert.CertificateException;
import java.security.cert.CertificateFactory;
import java.security.cert.X509Certificate;

/**
 * 画面配对成功后对方 Sunshine 的证书（之后用它固定 HTTPS 连接），按对方身份（tunnel_ready 的 host_id）存。
 * 上游原本把它存在电脑列表的数据库里；我们不用那个列表，所以自己存。证书是公开信息，不是秘密。
 */
public final class CertStore {
    private static final String PREFS = "vv_server_certs";

    private CertStore() {}

    private static SharedPreferences prefs(Context c) {
        return c.getApplicationContext().getSharedPreferences(PREFS, Context.MODE_PRIVATE);
    }

    public static X509Certificate load(Context c, String hostId) {
        String b64 = prefs(c).getString(hostId, null);
        if (b64 == null) {
            return null;
        }
        try {
            byte[] der = Base64.decode(b64, Base64.NO_WRAP);
            return (X509Certificate) CertificateFactory.getInstance("X.509")
                    .generateCertificate(new ByteArrayInputStream(der));
        } catch (CertificateException | IllegalArgumentException e) {
            return null;
        }
    }

    public static void save(Context c, String hostId, X509Certificate cert) {
        try {
            prefs(c).edit().putString(hostId, Base64.encodeToString(cert.getEncoded(), Base64.NO_WRAP)).apply();
        } catch (CertificateEncodingException ignored) {
            // 不会发生
        }
    }

    public static void forget(Context c, String hostId) {
        prefs(c).edit().remove(hostId).apply();
    }
}
