package com.vvremote.android.glue;

import android.content.Context;
import android.content.Intent;

import com.limelight.Game;
import com.vvremote.android.link.VvGameHooks;

import java.security.cert.CertificateEncodingException;

/** 组装打开上游串流界面 {@link Game} 的意图（参数与上游 ServerHelper.createStartIntent 相同，另加我们的画质参数）。 */
public final class GameLauncher {
    private GameLauncher() {}

    public static Intent intent(Context context, String host, int httpPort, int httpsPort, String hostName,
                                String hostId, PicturePairing.Result pairing,
                                int width, int height, int fps, int bitrateKbps) {
        Intent i = new Intent(context, Game.class);
        i.putExtra(Game.EXTRA_HOST, host);
        i.putExtra(Game.EXTRA_PORT, httpPort);
        i.putExtra(Game.EXTRA_HTTPS_PORT, httpsPort);
        i.putExtra(Game.EXTRA_APP_NAME, pairing.appName);
        i.putExtra(Game.EXTRA_APP_ID, pairing.appId);
        i.putExtra(Game.EXTRA_APP_HDR, pairing.hdrSupported);
        i.putExtra(Game.EXTRA_UNIQUEID, pairing.uniqueId);
        i.putExtra(Game.EXTRA_PC_UUID, hostId);
        i.putExtra(Game.EXTRA_PC_NAME, hostName);
        try {
            if (pairing.serverCert != null) {
                i.putExtra(Game.EXTRA_SERVER_CERT, pairing.serverCert.getEncoded());
            }
        } catch (CertificateEncodingException ignored) {
            // 不会发生
        }
        i.putExtra(VvGameHooks.EXTRA_WIDTH, width);
        i.putExtra(VvGameHooks.EXTRA_HEIGHT, height);
        i.putExtra(VvGameHooks.EXTRA_FPS, fps);
        i.putExtra(VvGameHooks.EXTRA_BITRATE_KBPS, bitrateKbps);
        return i;
    }
}
