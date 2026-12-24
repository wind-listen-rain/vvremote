# 上游源码：moonlight-android

`android/moonlight-android/` 是 Moonlight 安卓版官方源码的副本（和 `vendor/iroh` 的做法一样，直接放进仓库，不用 git 子模块）。

| 项目 | 值 |
|---|---|
| 上游地址 | https://github.com/moonlight-stream/moonlight-android |
| 版本 | v12.2（2026-09-12） |
| moonlight-android 提交 | `b48494cb96bff23d8886c4775cc4f39a1075495d` |
| 子模块 moonlight-common-c（`app/src/main/jni/moonlight-core/moonlight-common-c`） | `874ac9548f1bd6f095ef2b435c42cdde460e7821` |
| moonlight-common-c 的子模块 enet | `aca87840b57f045a1f7f9299e4b1b9b8e2a5e2f1` |
| moonlight-common-c 的子模块 nanors | `b1e3c22ca0cdc0bb83e3cd6ed1a2fc77869ed99a` |
| 许可证 | GPL-3.0（`moonlight-android/LICENSE.txt`）；enet、nanors 为 MIT |

拷贝时去掉了：所有 `.git`（含子模块的）、`fastlane/`、`store-assets/`、`appveyor.yml`，以及我们不编的三种 ABI
（`x86`、`x86_64`、`armeabi-v7a`）的预编译 OpenSSL/Opus 静态库（`app/src/main/jni/moonlight-core/openssl/` 和 `opus/` 下，
共约 32 MB；只留 `arm64-v8a` 和头文件）。其余文件（包括上游自己的 `build.gradle`、`settings.gradle`、gradle wrapper）
原样保留。以后要支持别的 ABI，从上游同一提交把对应目录拷回来即可。

## 怎么编进 vv远程

上游自己的 Gradle 工程（`moonlight-android/build.gradle`、`app/build.gradle`）**不参与构建**。我们的 Gradle 工程根目录是 `android/`：

- `:moonlight`（`android/moonlight/build.gradle`，我们写的）：把 `moonlight-android/app/src/main` 下的 Java、资源、清单和
  `jni/Android.mk` 当作一个**库模块**编译（命名空间仍是 `com.limelight`），照着上游 `app/build.gradle` 写：同样的依赖版本、
  Java 17、desugaring、ndkBuild，只保留 nonRoot（`PRODUCT_FLAVOR=nonRoot`、`ROOT_BUILD=false`），只编 arm64-v8a。
- `:app`（我们的应用，包名 `com.vvremote.android`）：依赖 `:moonlight` 和 `:vvlink`。上游清单作为库清单合并进来，
  在我们的清单里用 `tools:` 标记改掉入口和组件（见下）。上游的混淆规则 `moonlight-android/app/proguard-rules.pro` 由
  `app/build.gradle` 直接引用（它有全局的 `-dontobfuscate`，不能当库的 consumer 规则）。
- `:vvlink`：我们自己的、不依赖上游类的代码（`VvBridge` 等）。上游 `Game.java` 的钩子调用这里的 `VvGameHooks`。

我们的代码和上游在物理上分开：上游只在 `moonlight-android/` 下；我们的在 `app/`、`vvlink/`、`moonlight/build.gradle`。

## 改过的上游文件（每处都用 `// vv远程：` 注释标出）

共 4 个文件，都是接线式的小改：

1. `app/src/main/java/com/limelight/Game.java`（8 处）
   - `onCreate` 里读完串流设置（`PreferenceConfiguration.readPreferences`）之后：启动意图里带了 `vv.width` 等参数时，
     用它们覆盖 `prefConfig.width/height/fps/bitrate`（画质由 Rust 测速后选定；参数名定义在 `VvGameHooks`）。
   - `stageFailed` 和 `connectionTerminated` 里：不再调用 `MoonBridge.testClientConnectivity(ServerHelper.CONNECTION_TEST_SERVER…)`
     去连 Moonlight 官方的端口测试服务器（`android.conntest.moonlight-stream.org`），直接当作“测试无结论”。
   - `connectionStarted` 末尾：不再 `reportComputerShortcutUsed` / `reportGameLaunched`（会创建桌面快捷方式和电视频道），
     改为在界面线程上调用 `VvGameHooks.streamStarted(this)`，由我们发 `stream_started`。
   - （2026-12-08 起，屏幕键盘与悬浮按钮）`onCreate` 末尾、`streamView.getHolder().addCallback(this)` 之前：
     `VvGameHooks.gameViewsReady(this, streamView, conn)`，由 `:app` 的 `glue/GameOverlay` 在画面上加悬浮按钮、菜单、
     辅助键排、文字输入条、操作说明（`:app/.../stream/`）。`conn` 以 Object 传过去（`:vvlink` 不依赖上游类）。
   - `getModifierState()`：并上 `VvGameHooks.extraKeyModifiers()`（辅助键排里锁住的 Ctrl/Alt/Win/Shift），
     屏幕键盘打出的键和锁住的修饰键一起生效。
   - `toggleKeyboard()`：先调 `VvGameHooks.toggleKeyboard(this)`，处理了就返回；没处理才走原来的 `toggleSoftInput`
     （它在新版安卓上基本呼不出键盘）。三指轻点仍走这个函数。
   - 新增方法 `vvSetTouchscreenTrackpad(boolean)`：菜单里切换触摸方式时重建两个 `TouchContext`（点哪是哪 / 触摸板），
     立即生效；设置项 `checkbox_touchscreen_trackpad` 的保存由 `:app` 负责。
2. `app/src/main/java/com/limelight/computers/ComputerManagerService.java`（1 处）：不查询 `stun.moonlight-stream.org`
   （`stunResolvedAddress` 直接为 null）。这个服务在 vv远程 里本来就不会被启动（只有上游的电脑列表用它），这里是双保险。
3. `app/src/main/java/com/limelight/ui/StreamView.java`（2 处，2026-12-08）：加 `onCheckIsTextEditor`、`onCreateInputConnection`
   两个方法，转到 `:vvlink` 的 `input/ImeTarget`。只有在要呼出屏幕键盘时画面视图才自称文字编辑框，给输入法一个只发按键的
   输入连接（`inputType = TYPE_NULL`，按键仍走上游原有的 `onKey` → `handleKeyDown`）；其余时候和原来一样返回 false / null。
4. `app/src/main/java/com/limelight/preferences/StreamSettings.java`（2 处）
   - Android 13 以前改了界面语言后，重启的是应用的入口界面（`getLaunchIntentForPackage`），不是上游的电脑列表 `PcView`。
     `import com.limelight.PcView;` 留着没删（减少改动行数）。
   - （2026-12-22，0.5.1）`SettingsFragment.onCreate` 的**最后**：去掉分辨率、帧率、码率和“解锁帧率”四项（加了一个小方法
     `removeFrom`）。画质由 Rust 测速后选定，这几项改了不起作用。不能改 `preferences.xml` 或提前去掉：
     `onCreate` 前面的代码会直接用这几个控件，找不到就空指针。上游在 `onCreate` 之后新增了用到它们的代码时要重新核对。

## 不改文件、在我们的清单里关掉的上游行为（`android/app/src/main/AndroidManifest.xml`）

- `PcView` 去掉 `MAIN/LAUNCHER/LEANBACK_LAUNCHER` 等入口，`exported` 改为 `false`；入口是我们的 `MainActivity`。
  于是上游的电脑列表、后台轮询电脑（`ComputerManagerService`）、mDNS 发现（`DiscoveryService`）、记住 Sunshine 自报的局域网/外网地址
  这些都不会运行——我们不经过电脑列表，直接用 `127.0.0.1:<tunnel_ready 给的端口>` 构造 `NvHTTP` 和 `Game` 的启动意图。
- 删除 `ShortcutTrampoline`（桌面快捷方式的跳板，原来是对外开放的）、`PosterContentProvider`（电视频道海报，原来是对外开放的）。
- 删除电视节目单（EPG）权限、`CHANGE_WIFI_MULTICAST_STATE`；去掉 `android:banner`（Moonlight 的电视横幅图）、`isGame`、`appCategory`。
- `allowBackup=false`，备份和换机迁移规则改为全部排除（数据目录里有本机身份密钥和服务器访问密钥）。
- 应用名、图标用我们的：`@mipmap/ic_launcher` 在 `:app` 里重新定义，盖掉上游同名资源（`crates/vv-desktop/examples/make_icon.rs` 生成）。
- `StreamSettings` 的标题改为“高级串流设置”（菜单里的入口）。

## 麦克风（2026-12-15）

上游文件一个没改。录音权限 `RECORD_AUDIO` 加在我们的清单里；权限申请由悬浮层（`:app/.../stream/StreamOverlay`）直接调用
`Activity.requestPermissions`，结果不经上游 `Game` 的 `onRequestPermissionsResult`，而是在窗口重新拿到焦点时查权限；
“串流界面离开前台就关麦克风”靠 `VvApplication` 里的 Activity 生命周期回调（`onActivityStopped`）。

## 我们自己加的第三方依赖（不属于上游）

- `com.google.zxing:core:3.5.3`（Apache-2.0，纯 Java，没有别的依赖）：`:app` 里扫二维码和生成二维码（连接码）。
  扫码界面是我们自己用系统相机接口写的（`app/.../ui/ScanActivity.java`），没用 zxing-android-embedded 之类的界面库，
  也不依赖谷歌服务。“关于”页的开源声明里列了它。上游 Moonlight 没有用到二维码，2026-12-07 这一轮**上游文件一个没改**。
- `junit:junit:4.13.2`：只用于电脑上跑的单元测试，不进 APK。

## 跟进上游新版本时

1. 换掉 `android/moonlight-android/` 的内容（同样去掉 `.git`、`fastlane`、`store-assets`、`appveyor.yml` 和不编的三种 ABI 的预编译库），更新本文件的版本和提交号。
2. 对照上游 `app/build.gradle` 的变化，同步 `android/moonlight/build.gradle`（依赖版本、编译选项、NDK 版本）和根目录 `build.gradle` 的 AGP 版本。
3. 重新打上面 4 个文件的改动（搜 `// vv远程：`）。
4. 检查上游清单有没有新的入口、对外开放的组件或会访问 Moonlight 官方服务器的代码（搜 `moonlight-stream.org`），需要的话在我们的清单里关掉。
5. 确认 `Game` 的启动参数（`ServerHelper.createStartIntent`）和 `NvHTTP`、`PairingManager` 的接口没变（`android/app/.../glue/` 里直接用它们）。
