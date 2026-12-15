# 捆绑并驱动官方 Sunshine 与 Moonlight 的要点

2026-12-02 从 Sunshine v2026.914.233613 和 Moonlight 6.2.0 的源码、发布包里查到的事实，供桌面程序（vv-desktop）使用。
标「未验证」的条目只是从代码推断，没有在真实 Windows 上跑过。macOS 上已实测的流程见 [技术说明](技术说明.md)「在同一台 Mac 上单机测试」。

## Sunshine（被控端子进程）

- **发布包**：`Sunshine-Windows-AMD64-lite.zip` 就是免安装版，内含 `sunshine.exe`（控制台程序）、`zlib1.dll`、`assets/`、`scripts/`、`tools/`。不含任何驱动，不装服务。
- **必须放在可写目录，并把工作目录设成它自己的文件夹**：Windows 上配置目录固定是 `<exe 所在目录>\config`，资源按相对路径 `assets` 读取。目录建不出来时它会打印 "Do not run Sunshine.exe manually"，等 10 秒后退出。所以装到 `%LOCALAPPDATA%` 一类的位置，不要放 Program Files。路径尽量只用英文字符（中文路径是否正常未验证）。
- **命令行**：不带 `=` 的参数是配置文件路径；`名字=值` 可以覆盖任何配置项，优先级高于文件。路径类的键（`pkey`、`cert`、`log_path`、`file_state`、`credentials_file`、`file_apps`）要写绝对路径。
- **只监听回环**：`bind_address=127.0.0.1` 对 HTTP、HTTPS、网页管理、RTSP 以及视频、音频、控制三个 UDP 套接字全部生效。
- **端口全部由 `port` 推出**：HTTP = 基准，HTTPS = 基准−5，网页管理 = 基准+1，视频 UDP = +9，控制 UDP = +10，音频 UDP = +11，RTSP = +21。`port` 取值 1029 到 65514。用户机器上如果已经装了 Sunshine 服务，我们要用不同的基准端口；不要指望端口冲突时绑定会报错（它设了 reuse_address）。
- **配对码**：`-0` 让它从标准输入读 PIN。它先打印不带换行的 `Please insert pin: ` 再读一行；用管道时提示可能收不到，所以不要等提示，直接往标准输入写 `PIN\n`。多写的行会被下一次配对吃掉，要避免。
- **网页管理关不掉**，监听在基准+1。首次启动前没有设置用户名时，任何本机进程都能抢先设置密码，所以首次启动前先用 `sunshine.exe <配置> --creds 用户名 随机密码` 预置凭据（`--creds` 之后的参数都算它的）。
- **mDNS 广播关不掉**（这个版本没有开关），可能触发防火墙弹窗（未验证）。
- **建议附带的配置**：`system_tray=disabled`（否则多一个托盘图标）、`gamepad_driver=vigembus`（避免弹出选择驱动的提示）、`nvenc_opengl_vulkan_on_dxgi=disabled nvenc_latency_over_power=disabled`（避免改动 NVIDIA 全局配置）。
- **普通用户权限运行的限制**：UAC 弹窗、锁屏、登录界面、Ctrl+Alt+Del 时画面会黑或卡住；以管理员身份运行的窗口收不到键鼠输入。要解决得做成 SYSTEM 服务，第一版不做，界面上要告诉用户。
- **退出**：正常退出要发 Ctrl+C（它处理 SIGINT 来恢复显示和显卡设置），直接结束进程会跳过这些恢复。Windows 上给另一个进程发 Ctrl+C 需要附着到它的控制台。启动时用 `CREATE_NO_WINDOW`，否则会闪一个黑窗口。
- **回环来的连接**按局域网处理，默认不加密串流内容；我们的隧道已经加密，没有问题。
- **许可证**：GPL-3.0。lite 包里没有 LICENSE 文件，分发时要自己附上 GPL 全文并提供对应源码；它静态链接了 Boost、OpenSSL、FFmpeg，需要附相应声明（清单未逐项核对）。
- **基地版 Sunshine**（AlkaidLab）也有免安装包（`Sunshine.v2026.1130.Portable-x64.zip`），`-0` 和 `bind_address` 行为相同，但它会校验 `bind_address` 是否是本机可用地址。以后可以替换进来。

## Moonlight（主控端子进程）

- **发布包**：`MoonlightPortable-x64-6.2.0.zip`。**是否进入便携模式取决于「当前工作目录」里有没有 `portable.dat`**，不是看 exe 旁边。便携模式下设置、配对身份、日志都写在工作目录里。启动时工作目录不对，它会悄悄改用注册表和 AppData 里的另一套身份，表现为「配对丢了」。
- **命令**：`pair <主机> [--pin NNNN]`、`stream <主机> "<应用名>" [选项]`、`list <主机> [--csv]`、`quit <主机>`。
- **`pair` 不会自己退出，也不设失败退出码**：成功或失败都弹一个对话框等用户点确定。判断是否配对成功要用 `list <主机>`（成功退出码 0，连不上或未配对是 −1），然后由我们结束 `pair` 进程。已经配对过的主机再 `pair` 会报失败。
- **`stream`** 正常结束时自己退出；出错时弹对话框并停着不退。主机上正在运行另一个应用时会弹「是否退出该应用」的对话框。
- **常用串流选项**：`--1080` 等或 `--resolution 宽x高`、`--fps`、`--bitrate`（单位 Kbps）、`--packet-size`（不小于 1024）、`--display-mode fullscreen|windowed|borderless`、`--video-codec auto|H.264|HEVC|AV1`、`--capture-system-keys never|fullscreen|always`、`--quit-after`。命令行选项只在本次生效，不保存。
- **一定要显式传 `--packet-size 1024`**：回环地址会被它判成「远程」还是「本地」不确定，1392 字节的包加上隧道开销可能超过路径上限。
- **日志**：它是图形界面程序。标准错误没被重定向时，日志写到日志目录下的 `Moonlight-<时间戳>.log`；重定向了就全部输出到我们的管道。
- **主机身份**：按 serverinfo 里的 uniqueid 区分电脑，同一台电脑换了地址会合并到原条目并更新地址；不同电脑（不同的 Sunshine 状态文件）即使都在 127.0.0.x 上也是不同条目。地址后面是另一台电脑时它会拒绝（"Found unexpected PC"）。
- **mDNS**：默认会监听局域网广播，可能触发防火墙弹窗（未验证），在设置里写 `mdns=false` 关掉。
- **许可证**：GPL-3.0。便携包里没有许可证文件，分发时要附 GPL 全文、第三方声明和对应源码（发布页有 `MoonlightSrc-6.2.0.tar.gz`）。

## Windows 本身

- 在 127.0.0.2 到 127.0.0.254 上监听一般不需要任何配置，只监听回环一般也不会触发防火墙弹窗，但这两点都没有找到微软的正式说明，第一次上真机要先确认（未验证）。
- Moonlight 发往 127.0.0.2 的包，源地址可能是 127.0.0.1（未验证）。隧道回包必须发往实际看到的源地址（现在的实现就是这样）。
- 桌面程序用 eframe/egui 交叉编译到 `x86_64-pc-windows-gnu`：没有查到确定的障碍，也没有查到成功的证据。注意事项：默认字体没有中文，运行时加载 `C:\Windows\Fonts\msyh.ttc`；中文输入法要尽早实测；加 `#![windows_subsystem = "windows"]`；渲染后端优先 wgpu（DX12），glow 在没有显卡驱动的远程桌面或虚拟机上可能失败。
