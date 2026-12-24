package com.vvremote.android.link;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import org.junit.After;
import org.junit.Before;
import org.junit.Test;

import java.io.BufferedReader;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.Collections;

/** 新版本提醒里不依赖安卓和 Rust 的部分：地址规则、到没到时间、读取上限、取清单（用本机临时 HTTP 服务）。 */
public class UpdateCheckTest {
    private static final String MANIFEST = "{\"schema\":1,\"latest\":{\"android\":{\"version\":\"0.4.0\"}}}";
    private ServerSocket server;
    private Thread loop;
    private String base;

    /**
     * 本机临时 HTTP 服务（单元测试按安卓的类库编译，用不了 JDK 的 com.sun.net.httpserver，所以自己写一个极简的）：
     * 按路径回复固定内容。
     */
    @Before
    public void start() throws IOException {
        server = new ServerSocket(0, 50, InetAddress.getByName("127.0.0.1"));
        base = "http://127.0.0.1:" + server.getLocalPort();
        loop = new Thread(() -> {
            while (!server.isClosed()) {
                try {
                    Socket s = server.accept();
                    new Thread(() -> serve(s)).start();
                } catch (IOException e) {
                    return;
                }
            }
        });
        loop.start();
    }

    @After
    public void stop() throws IOException {
        server.close();
    }

    private static void serve(Socket s) {
        try (Socket sock = s) {
            BufferedReader r = new BufferedReader(new InputStreamReader(sock.getInputStream(), StandardCharsets.ISO_8859_1));
            String line = r.readLine();
            if (line == null) {
                return;
            }
            String path = line.split(" ")[1];
            while ((line = r.readLine()) != null && !line.isEmpty()) {
                // 丢掉请求头
            }
            OutputStream o = sock.getOutputStream();
            switch (path) {
                case "/ok.json":
                    reply(o, "200 OK", null, MANIFEST.getBytes(StandardCharsets.UTF_8));
                    break;
                case "/big":
                    reply(o, "200 OK", null, new byte[70 * 1024]);
                    break;
                case "/bad-utf8":
                    reply(o, "200 OK", null, new byte[]{'{', (byte) 0xff, (byte) 0xfe, '}'});
                    break;
                case "/redirect-ok":
                    reply(o, "302 Found", "/ok.json", new byte[0]);
                    break;
                case "/redirect-loop":
                    reply(o, "302 Found", "/redirect-loop", new byte[0]);
                    break;
                case "/redirect-ftp":
                    reply(o, "302 Found", "ftp://127.0.0.1/x", new byte[0]);
                    break;
                case "/slow":
                    Thread.sleep(3000);
                    reply(o, "200 OK", null, MANIFEST.getBytes(StandardCharsets.UTF_8));
                    break;
                default:
                    reply(o, "404 Not Found", null, new byte[0]);
            }
        } catch (Exception ignored) {
        }
    }

    private static void reply(OutputStream o, String status, String location, byte[] body) throws IOException {
        StringBuilder h = new StringBuilder("HTTP/1.1 " + status + "\r\n");
        if (location != null) {
            h.append("Location: ").append(location).append("\r\n");
        }
        h.append("Content-Length: ").append(body.length).append("\r\nConnection: close\r\n\r\n");
        o.write(h.toString().getBytes(StandardCharsets.ISO_8859_1));
        o.write(body);
        o.flush();
    }

    @Test
    public void urlRules() {
        assertTrue(UpdateCheck.allowedUrl("https://wind-listen-rain.github.io/vvremote/latest.json", false));
        assertFalse(UpdateCheck.allowedUrl("http://example.com/latest.json", false));
        assertTrue(UpdateCheck.allowedUrl("http://10.0.2.2:8000/latest.json", true));
        assertFalse(UpdateCheck.allowedUrl("ftp://example.com/x", true));
        assertFalse(UpdateCheck.allowedUrl("file:///etc/passwd", true));
        assertFalse(UpdateCheck.allowedUrl("乱写", true));
        assertFalse(UpdateCheck.allowedUrl(null, true));
        assertFalse(UpdateCheck.allowedUrl("https:///nohost", false));
        assertEquals(Arrays.asList("a", "b"), UpdateCheck.parseList(" a, ,b,"));
        assertEquals(Collections.emptyList(), UpdateCheck.parseList(null));
    }

    @Test
    public void dueRules() {
        long day = 24L * 3600 * 1000;
        assertTrue(UpdateCheck.isDue(1000, 0, false, day));
        assertFalse(UpdateCheck.isDue(1000 + 3600_000, 1000, true, day));
        assertTrue(UpdateCheck.isDue(1000 + day, 1000, true, day));
        assertFalse(UpdateCheck.isDue(1000 + 3600_000, 1000, false, day));
        assertTrue(UpdateCheck.isDue(1000 + UpdateCheck.RETRY_AFTER_FAILURE_MS, 1000, false, day));
        assertTrue("时钟往回调过", UpdateCheck.isDue(10, 1000, true, day));
    }

    @Test
    public void readLimit() throws IOException {
        byte[] b = new byte[100];
        assertArrayEquals(b, UpdateCheck.readLimited(new ByteArrayInputStream(b), 100, Long.MAX_VALUE));
        try {
            UpdateCheck.readLimited(new ByteArrayInputStream(new byte[101]), 100, Long.MAX_VALUE);
            fail("超过上限要报错");
        } catch (IOException expected) {
        }
        assertEquals("中文", UpdateCheck.decodeUtf8("中文".getBytes(StandardCharsets.UTF_8)));
        try {
            UpdateCheck.decodeUtf8(new byte[]{(byte) 0xc3});
            fail("坏的 UTF-8 要报错");
        } catch (IOException expected) {
        }
    }

    private UpdateCheck.Fetched fetch(String... paths) {
        String[] urls = new String[paths.length];
        for (int i = 0; i < paths.length; i++) {
            urls[i] = paths[i].startsWith("http") ? paths[i] : base + paths[i];
        }
        return UpdateCheck.fetch(Arrays.asList(urls), 2000, 64 * 1024, "vvremote-android/test", true);
    }

    @Test
    public void fetchFirstWorking() {
        UpdateCheck.Fetched f = fetch("/ok.json");
        assertTrue(f.ok());
        assertEquals(MANIFEST, f.text);
        // 第一个不通、第二个通
        f = fetch("http://127.0.0.1:1/latest.json", "/404", "/ok.json");
        assertTrue(f.ok());
        assertEquals(base + "/ok.json", f.source);
        assertEquals(2, f.errors.size());
        // 同站重定向
        f = fetch("/redirect-ok");
        assertTrue(f.ok());
    }

    @Test
    public void fetchFailures() {
        UpdateCheck.Fetched f = fetch("/big", "/bad-utf8", "/redirect-loop", "/redirect-ftp", "/slow");
        assertFalse(f.ok());
        assertNull(f.text);
        assertEquals(5, f.errors.size());
        assertTrue(f.errors.get(0), f.errors.get(0).contains("太大"));
        assertTrue(f.errors.get(1), f.errors.get(1).contains("UTF-8"));
        assertTrue(f.errors.get(2), f.errors.get(2).contains("重定向"));
        assertTrue(f.errors.get(3), f.errors.get(3).contains("重定向"));
        // 不允许 http 时，测试地址一个都不会去连
        UpdateCheck.Fetched g = UpdateCheck.fetch(Collections.singletonList(base + "/ok.json"), 2000, 65536, "t", false);
        assertFalse(g.ok());
        assertTrue(g.errors.get(0), g.errors.get(0).contains("https"));
    }

    /** 首页点了“关闭”之后，在设置页（或菜单）主动检查到新版本，卡片要重新出现；自动检查和没有新版本时不算。 */
    @Test
    public void manualCheckReopensClosedCard() {
        UpdateCheck.closeForNow("0.9.0");
        assertTrue(UpdateCheck.isClosedForNow("0.9.0"));
        assertFalse(UpdateCheck.isClosedForNow("0.9.1"));
        assertFalse(UpdateCheck.isClosedForNow(null));
        UpdateCheck.onChecked(false, UpdateCheck.Result.simple("available", "0.5.1"));
        UpdateCheck.onChecked(true, UpdateCheck.Result.simple("up_to_date", "0.5.1"));
        assertTrue(UpdateCheck.isClosedForNow("0.9.0"));
        UpdateCheck.onChecked(true, UpdateCheck.Result.simple("available", "0.5.1"));
        assertFalse(UpdateCheck.isClosedForNow("0.9.0"));
    }
}
