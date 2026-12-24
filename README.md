<p align="center">
  <img src="docs/images/icon.png" alt="vv远程 图标" width="96">
</p>

<h1 align="center">vv远程</h1>

<p align="center">
  开源的远程控制软件：输入对方电脑的 9 位设备码就能连过去，画面和操作走点对点的加密通道。
</p>

<p align="center">
  开源 · 没有官方服务器 · 没有账号 · 设备码直连
</p>

<h3 align="center">
  <a href="https://wind-listen-rain.github.io/vvremote/">官网 · 了解 vv远程</a>
  &nbsp;&nbsp;|&nbsp;&nbsp;
  <a href="https://wind-listen-rain.github.io/vvremote/#download">下载</a>
  &nbsp;&nbsp;|&nbsp;&nbsp;
  <a href="https://wind-listen-rain.github.io/vvremote/?lang=en">English</a>
</h3>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/desktop-home-dark.png">
    <img src="docs/images/desktop-home-light.png" alt="电脑版主界面" width="210">
  </picture>
  &nbsp;
  <img src="docs/images/tablet-add-device.png" alt="平板版的“添加设备”页面，显示二维码和连接码" width="544">
</p>

vv远程 没有会员档位，也不用注册。两台设备要互相找到对方，需要一台“牵线”的服务器——
它要么是**同一个网络里的某台电脑**，要么是**你自己的云主机**。项目方不运营任何服务器。

- 第一次来：先看[官网](https://wind-listen-rain.github.io/vvremote/)，有图文介绍、价格对比和下载按钮（中英文可切换）
- 想先了解做到哪一步了：[项目现状](docs/项目现状.md)
- 想看实现细节：[技术说明](docs/技术说明.md)

## 两种用法

先选一种。两种用法里的“服务器”都只做牵线：记住设备码对应的网络地址、帮两端打洞直连，直连不通时转发加密后的数据。

| | 用法一：同一个网络里，让一台电脑当服务器 | 用法二：不在同一个网络，用自己的云主机 |
|---|---|---|
| 适合 | 宿舍、家里、办公室、同一个校园网 | 在外面连家里或宿舍的电脑、跨城市、给朋友远程帮忙 |
| 要准备 | 一台常开的 Windows 或 Mac 电脑 | 一台有公网 IP 的 Linux 云主机 |
| 花钱吗 | 不花钱 | 云主机的费用；走中转时有流量费 |

### 用法一：同一个网络里，不花钱

1. 挑一台常开的电脑（Windows 或 Mac），第一次打开 vv远程 时选 **“把这台电脑当服务器”**。
2. 在这台电脑上点右上角 **“添加设备”**，会显示一个二维码和一串以 `VV1` 开头的 **连接码**。
3. 其它设备打开 vv远程，选 **“我有连接码”**：平板直接扫二维码，电脑粘贴连接码。只需设置一次。
4. 之后输入对方的 9 位设备码就能连。

要知道的限制：

- 当服务器的那台电脑关机、睡眠、断网时，别的设备就连不上（建议打开“开机后自动启动”）。
- 这种方式**通常只在同一个网络里有用**。人在外面想连回来，需要那台电脑有公网地址（公网 IPv4、全球 IPv6，或者路由器上做了端口转发）。程序会如实显示三档：“只能在同一个 Wi-Fi 里用”“在外面可能也能用，还没验证”“已确认在外面也能用”。
- 手机和平板不能当服务器。
- 目前没有“同一网络里自动发现”，要靠连接码或二维码。

### 用法二：不在同一个网络，用自己的云主机

> **第一次搭服务器？** 看 [服务器部署教程](docs/服务器部署教程.md)：从买云主机、上传程序、放行端口到在软件里填好，一步一步写清了，没用过 Linux 也能照着做。下面是给熟手的简版。

1. 准备一台有公网 IP 的 Linux 云主机（x86_64，带 systemd；最低配置就够；国内使用选大陆机房）。
2. 把 `vv-server-linux-x64.tar.gz` 传上去，三条命令装好：
   ```sh
   tar -xzf vv-server-linux-x64.tar.gz
   cd vv-server-linux-x64
   sudo sh install.sh
   ```
3. 在云厂商控制台的安全组里放行（入方向）：**TCP 7843、UDP 7843、UDP 7900-7999**。这一步最容易漏。
4. 脚本最后显示“服务器地址”和“访问密钥”，在 vv远程 里选 **“手动填写”** 填进去；之后可以在“添加设备”里生成连接码发给别的设备。

要知道的限制：

- 走中转时流量经过云主机，云主机的带宽决定画质上限（1080P 60 帧大约要 20 Mbps），按流量计费的主机会产生流量费。
- 服务器和电脑之间的会合请求目前是明文 HTTP。访问密钥本身不明文传输；旁观者能看到设备码和网络地址，看不到画面，也冒充不了已经配对过的设备。

完整的部署说明（检查通不通、升级、卸载、换访问密钥、常见问题）见 [服务器部署教程](docs/服务器部署教程.md)。

## 一台服务器，一群人用

宿舍、社团、朋友、小团队可以自己搭一台服务器（用法一或用法二都行），把连接码发给大家，所有人共用这一台。
项目方不运营公共服务器，也没有账号系统：**谁搭的服务器谁做主**。

- **连接码只是“能用这台服务器”的凭证，不是控制权。** 要控制某台电脑，仍然需要那台电脑屏幕上的 9 位设备码，第一次还要 6 位配对码。配对过的设备互相记住对方的公钥，之后只认公钥。
- 连接码里有服务器的访问密钥，只发给信得过的人。
- 目前没有成员管理。想把某人请出去，只能换访问密钥，再把新的连接码发给其他人。
- 中转的流量和费用由搭服务器的人承担。云主机上的服务器默认同时能中转 49 路连接，“把这台电脑当服务器”是 9 路（直连的不占名额）。

## 怎么连

1. 被控的电脑打开 **“允许控制本机”**，屏幕上会显示 9 位设备码和 6 位配对码。
2. 主控这边输入设备码；第一次连这台电脑时再输入配对码（配对码不经过服务器）。以后再连不用任何码。
3. 程序自动完成画面配对、测一下线路、选好分辨率、帧率和码率，然后出画面。

## 功能

- 设备码 + 配对码；信任列表，可以随时移除；配对码输错 5 次暂停新设备配对 10 分钟。
- 能直连就直连，打不通自动走自建服务器上的 UDP 中转；端到端加密。
- 连接后用约 1 到 2 秒测一下线路，自动选画质；串流中线路变差可以自动降画质。
- 平滑发送：把每一帧的数据均匀发出去，在怕突发的线路上明显减少丢帧。
- 连接码和二维码；“把这台电脑当服务器”。
- 电脑之间：剪贴板文字双向同步；文件互传（另开一条给画面让路的连接，支持断点续传）。
- Mac 控制 Windows 时，可以按 Mac 的习惯用快捷键（Command 当 Ctrl）。
- 安卓平板：“点哪是哪”和“触控板”两种触摸方式一键切换；没有外接键盘也能用（悬浮按钮、屏幕键盘、一排辅助键含方向键和 F1–F12、整段文字输入、操作说明）；扫码加入服务器。
- Windows 完整安装（安装时可选，需要管理员权限）：被控的 Windows 电脑弹出“用户账户控制”确认框、锁屏，或者重启后停在登录界面时，对方也能看到并操作，可以远程输密码登录；重启后不用登录、不用打开 vv远程 就能被连上。标准安装下这三种情况仍然控制不了。
- 一键导出日志（自动去掉密钥、配对码、连接码），主界面有网络诊断。
- 新版本提醒（电脑版、安卓平板版）：每天看一次有没有新版本，有就在主界面提示，可以“去下载”（打开官网的下载区）或“这个版本不再提醒”。**只提醒，不会自动下载安装**；设置里可以关掉。
- 麦克风（**实验性，还没有在真机上验证**）：把控制这一边（电脑或平板）的麦克风声音传到被控电脑，让那边的会议、语音软件当麦克风用。每次连接默认关着，要用时手动打开。被控电脑要先自己装一个“虚拟音频线”：Windows 用 [VB-CABLE](https://vb-audio.com/Cable/)，Mac 用 [BlackHole 2ch](https://github.com/ExistentialAudio/BlackHole)；vv远程 不自带、不自动安装，只检测有没有。电脑版没有回声消除，建议戴耳机。
- 副屏（**实验性：Mac 被控已实际跑通，Windows 被控还没有运行过**）：把平板或另一台电脑当作被控电脑的一块额外的扩展屏，连接时勾选“当作对方的副屏”。Windows 被控电脑要先自己装 [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver)（开源，安装要管理员权限）；Mac 被控不用装。副屏方式下不传声音；两边同时动鼠标会抢同一个指针。被控的 Mac 自己接着显示器时，进入副屏的那一两秒里它的菜单栏和程序坞可能跳一下（为了让副屏上的点击落在副屏上，程序会让虚拟屏临时当一下主屏；这一步只用虚拟屏模拟验证过，真显示器上还没试过）。
- 界面只有简体中文；第一版只面向中国大陆的网络环境。

## 平台现状

| 平台 | 能做什么 | 版本 | 说明 |
|---|---|---|---|
| Windows 10/11（x64） | 被控、主控、当服务器 | 0.5.1 | 安装程序：标准安装装在当前用户目录，不需要管理员权限；可选完整安装（需要管理员权限，锁屏、权限确认框、登录界面时也能被控制） |
| macOS（Apple 芯片） | 主控、被控、当服务器 | 0.5.1 | 被控时要给 Sunshine“录屏”和“辅助功能”权限 |
| 安卓平板（arm64，Android 5.0 以上） | 主控 | 0.5.1 | APK 直接安装；纯血鸿蒙不能装 |
| Linux 云主机（x86_64） | 服务器 vv-server | 0.3.1 | 安装脚本 + systemd |
| iPad | 计划中 | — | 调研完成，尚未开工 |
| iPhone、安卓手机、Linux 桌面 | 暂无 | — | |

不同版本之间的连接协议兼容，0.3.x、0.4.0、0.5.0 和 0.5.1 可以互相连接；麦克风和副屏要两边都是 0.4.0 或更新的版本才能用。

## 下载与安装

请到 **[官网的下载区](https://wind-listen-rain.github.io/vvremote/#download)** 选你的设备，点一下就开始下载：Windows 安装程序、Mac 安装镜像、安卓平板 APK，以及自己搭服务器用的 Linux 程序。

历史版本和校验值在 [Releases](../../releases) 页面。

Windows 安装程序有两种安装方式，安装时选：

- **完整安装**（需要管理员权限，装到 `C:\Program Files\vvremote`）：适合自己的电脑，尤其是想在外面长期连家里或宿舍的电脑。锁屏、权限确认框、重启后的登录界面时也能被控制。
- **标准安装**（默认，不需要管理员权限）：适合别人的电脑、公用电脑，或者没有管理员权限的时候。用法和以前一样，但上面三种情况控制不了。

已经是标准安装的，直接运行新的安装程序选“完整安装”即可，设备码和已经配对的设备不变。

安装包**没有代码签名**，第一次打开时系统会拦一下：

- Windows 可能出现“Windows 已保护你的电脑”：点“更多信息”，再点“仍要运行”。
- Mac 第一次打开要到“系统设置 → 隐私与安全性”里点“仍要打开”。
- 安卓要允许“安装未知来源的应用”。

每个安装包里都有一份使用说明，写了详细步骤（原文在 [`packaging/windows/README-zh.txt`](packaging/windows/README-zh.txt) 和 [`packaging/macos/README-zh.txt`](packaging/macos/README-zh.txt)）。请只从你信任的地方下载。

## 从源码构建

需要 Rust（工作区要求 1.91 以上，桌面程序 `vv-desktop` 要求 1.95 以上，用 rustup 安装）。目前开发和跑测试都在 macOS（Apple 芯片）上进行。

```sh
cargo build --release --workspace   # 产物：target/release/vvremote、vv-server、vv、vv-bench
cargo test --workspace
```

各平台的发布包都由 `scripts/` 下的脚本生成，Windows 和 Linux 版是在 Mac 上交叉编译的：

| 产物 | 命令 | 另外需要 |
|---|---|---|
| Windows 版 | `./scripts/build-windows.sh` | `rustup target add x86_64-pc-windows-gnu`、cargo-zigbuild、Zig |
| Windows 安装程序和压缩包 | `./scripts/setup-nsis.sh`（只需一次），再 `./scripts/package-windows.sh` | 官方 Sunshine 和 Moonlight 发布包（地址和校验值写在脚本开头） |
| Mac 应用和安装镜像 | `./scripts/package-mac.sh` | 官方 Sunshine 和 Moonlight 安装镜像（同上） |
| Linux 服务器部署包 | `./scripts/build-server-linux.sh` | `rustup target add x86_64-unknown-linux-musl`、cargo-zigbuild、Zig |
| 安卓平板 APK | `./scripts/build-android.sh debug`（调试版） | JDK 17、Android SDK、NDK、`aarch64-linux-android` 目标、cargo-ndk |

脚本里有些工具路径默认在 `~/.vv-tools/` 下，换位置时看脚本开头的注释。更多细节见 [技术说明](docs/技术说明.md)。

## 仓库结构

| 目录 | 内容 | 许可证 |
|---|---|---|
| `crates/vv-proto` | 共用的消息格式、端口白名单、连接码 | GPL-3.0 |
| `crates/vv-agent` | 连接核心（设备码、配对、打洞、中转、隧道、测速、平滑发送）和 `vv` 命令行 | GPL-3.0 |
| `crates/vv-server` | 会合与中转服务器 `vv-server` | AGPL-3.0 |
| `crates/vv-desktop` | 电脑版程序 `vvremote`（egui 界面，驱动随附的 Sunshine 和 Moonlight） | GPL-3.0 |
| `crates/vv-client`、`crates/vv-android` | 与平台无关的移动端会话；安卓用的 JNI 薄层 | GPL-3.0 |
| `crates/vv-bench` | 测量隧道开销的小工具 | GPL-3.0 |
| `android/` | 安卓平板应用；`android/moonlight-android/` 是上游源码副本，改动记在 [`android/UPSTREAM.md`](android/UPSTREAM.md) | GPL-3.0 |
| `vendor/iroh` | iroh 1.5.0 的副本，带一处补丁（见技术说明） | MIT 或 Apache-2.0 |
| `deploy/`、`packaging/`、`scripts/` | 服务器安装脚本、安装包里的文本、构建脚本 | |
| `docs/` | 服务器部署教程、项目现状、技术说明、配图 | |

## 安全说明

- 画面和操作走端到端加密的通道（QUIC/TLS 1.3，双方用各自的公钥互相验证）。走中转时服务器只转发密文，看不到画面。
- 设备码只用来找到对方，不代表有权限。第一次连接要输入对方屏幕上的配对码（SPAKE2，配对码不经过服务器）；配对之后双方只认对方的公钥。
- 被控端可以随时从信任列表里移除设备；没有配对过的设备拿不到任何画面和操作通道。
- Windows 完整安装只适合自己的电脑：装好后，这台电脑上以你的账号运行的程序都能操作“允许控制本机”这一半；电脑上别的 Windows 账号不能管理它。完整安装下，别人发到本机的文件固定放在 `C:\ProgramData\vvremote\data\received`，被控这一侧不能主动给连着本机的设备发文件（本机去控制别人时收发照旧）。
- 需要知道的：服务器和电脑之间的会合请求是明文 HTTP（见“用法二”里的说明）；本机的私钥、配对码、信任列表以明文保存在数据目录里。

**发现安全问题**：请在仓库的 Security 页私下报告，不要直接开公开 issue。

## 参与贡献

很欢迎在不同网络、不同设备上试用后反馈，尤其是附上“导出日志”的问题报告。写代码、改文档之前请先看 [CONTRIBUTING.md](CONTRIBUTING.md)。提交采用 DCO（`git commit -s`），不收 CLA。

## 许可证与致谢

- 电脑端、安卓端：GPL-3.0；服务器 vv-server：AGPL-3.0。根目录的 [`LICENSE`](LICENSE) 是 GPL-3.0 全文，两份许可证的全文都在 [`LICENSES/`](LICENSES/)。
- vv远程 建立在这些开源项目之上，在此感谢：[Sunshine](https://github.com/SunshineStream/Sunshine)（GPL-3.0）、[Moonlight](https://github.com/moonlight-stream)（GPL-3.0，含 moonlight-android）、[iroh](https://github.com/n0-computer/iroh)（MIT/Apache-2.0）、[egui](https://github.com/emilk/egui)、[ZXing](https://github.com/zxing/zxing)。
- 电脑版把官方的 Sunshine 和 Moonlight 原样带在安装包里，不改它们的代码；安卓平板版以 Moonlight 安卓版源码（v12.2）为基础。
- **vv远程 与上述项目没有关联，也没有得到它们的背书。**
