package com.vvremote.android.ui;

import android.app.Activity;
import android.os.Bundle;
import android.widget.TextView;

import com.vvremote.android.BuildConfig;
import com.vvremote.android.R;

/** 关于：版本、许可证、基于 Moonlight 的声明。 */
public class AboutActivity extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setContentView(R.layout.activity_about);
        Ui.applyInsets(findViewById(R.id.root));
        Ui.header(this, "关于", true);
        ((TextView) findViewById(R.id.about_version)).setText(
                "vv远程 " + BuildConfig.VERSION_NAME + "（安卓版，" + BuildConfig.VERSION_CODE + "）");
        ((TextView) findViewById(R.id.about_text)).setText(
                "用安卓平板控制自己的电脑：输入对方的设备码即可连接，经你自己部署的服务器找到对方，"
                        + "能直连时直连，否则经服务器中转，全程端到端加密。\n\n"
                        + "开源项目，源代码：https://github.com/wind-listen-rain/vvremote\n\n"
                        + "本应用以 GNU 通用公共许可证第 3 版（GPLv3）发布，不提供任何担保。\n\n"
                        + "串流画面、声音和输入部分基于 Moonlight 的开源代码（moonlight-android v12.2，"
                        + "https://github.com/moonlight-stream/moonlight-android ，GPLv3）修改而成，"
                        + "其中包含 moonlight-common-c（GPLv3）、ENet（MIT）、nanors（MIT）、OpenSSL、Opus 等组件，"
                        + "以及 Bouncy Castle（MIT）、OkHttp（Apache-2.0）、JCodec（BSD）、JmDNS（Apache-2.0）等库。\n"
                        + "vv远程 与 Moonlight 项目及其作者没有任何关联，也未获得其认可或背书。\n\n"
                        + "连接部分（设备码、配对、隧道、测速）是 vv远程 自己用 Rust 写的，使用了 iroh 等开源库"
                        + "（MIT 或 Apache-2.0 许可）。麦克风的声音用 Opus 压缩，编解码用 unsafe-libopus"
                        + "（libopus 1.3.1 翻译成的 Rust，https://github.com/DCNick3/unsafe-libopus ，BSD-3-Clause）。\n\n"
                        + "扫二维码和生成二维码（连接码）使用 ZXing core（https://github.com/zxing/zxing ，Apache-2.0）。\n\n"
                        + "各组件的许可证全文见源代码仓库。\n\n"
                        + "被控电脑上需要运行电脑版 vv远程（内含 Sunshine，GPLv3）。");
    }
}
