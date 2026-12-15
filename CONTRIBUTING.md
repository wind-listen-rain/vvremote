# 参与贡献

谢谢你愿意帮忙。vv远程 现在由一个人维护，真机和网络环境都很有限，所以**每一份实测反馈都很有用**。

## 欢迎什么样的贡献

- **不同网络、不同设备上的实测反馈**：家用宽带、校园网、公司网络、手机热点、不同运营商之间；不同型号的 Windows 电脑、Mac、安卓平板。能不能直连、画面流不流畅、哪一步卡住了，都值得说。
- **附上日志的问题报告**：在 vv远程 里点“导出日志”，会生成一个 zip（已自动去掉访问密钥、配对码、连接码）。开 issue 时请写清：
  - 两端各是什么系统、vv远程 的版本；
  - 各自连的是什么网络（例如“家里宽带”“手机热点”），走的是直连还是中转；
  - 做了什么、期望什么、实际发生了什么；
  - 两端的导出日志（发之前可以自己打开看一眼）。
- 修 bug、改进界面文字、补文档。
- 较大的改动（新功能、换依赖、改协议）请先开 issue 说一下想法，免得做了用不上。

**安全问题请不要开公开 issue**，在仓库的 Security 页私下报告。

## 搭开发环境、跑测试

需要 Rust（用 rustup 安装；工作区要求 1.91 以上，桌面程序 `vv-desktop` 要求 1.95 以上）。目前开发和跑测试都在 macOS（Apple 芯片）上进行。

提交前请在仓库根目录跑这三条，都要通过：

```sh
cargo fmt --check
cargo clippy --workspace --all-targets   # 要求零警告
cargo test --workspace
```

- 大部分测试只在本机回环上跑，不需要 Sunshine 和 Moonlight。
- 构建各平台安装包、安卓 APK 的方法见 [README 的“从源码构建”](README.md#从源码构建) 和 [技术说明](docs/技术说明.md)。
- 安卓部分：`./scripts/build-android.sh debug` 出调试版；Java 单元测试在 `android/` 目录下用 Gradle 跑。
- 改了 iroh 相关的代码或升级 iroh 时，`crates/vv-agent/tests/iroh_relay_behaviour.rs` 必须仍然通过。

## DCO：提交时签名

本项目用 [DCO](https://developercertificate.org/)（Developer Certificate of Origin），不收 CLA。提交时加 `-s`：

```sh
git commit -s -m "说明这次改了什么"
```

这会在提交说明末尾加一行 `Signed-off-by: 你的名字 <你的邮箱>`，意思是你声明：这些改动是你自己写的（或你有权提交），并且同意按项目的开源许可证发布。没有这一行的提交没法合并。

署名会公开在 git 历史里。不想公开私人邮箱的话，可以用 GitHub 提供的免打扰邮箱（`…@users.noreply.github.com`）。

## 许可证

你的贡献按它所在 crate 的许可证授权：

- `crates/vv-server`（会合与中转服务器）：AGPL-3.0；
- 其余 crate 和安卓应用：GPL-3.0。

许可证全文在 [`LICENSES/`](LICENSES/)。新增第三方依赖时，请在 PR 里写明它的许可证，必须与 GPL-3.0 兼容。

## 上游副本：改动规则

仓库里有两份别人的源码副本，直接放在仓库里（不是 git 子模块）：

- `vendor/iroh`：iroh 1.5.0，只改了 `src/socket/transports.rs` 里的一个分支，通过根目录 `Cargo.toml` 的 `[patch.crates-io]` 接入。不要在这里做别的修改；升级 iroh 时要重新核对这处补丁。
- `android/moonlight-android`：Moonlight 安卓版 v12.2。上游文件**只做接线式的小改**（加钩子、关掉不需要的行为），每处用 `// vv远程：` 注释标出，并记在 [`android/UPSTREAM.md`](android/UPSTREAM.md)。我们自己的代码放在 `android/app/`、`android/vvlink/`，不要往上游目录里加新功能。

这样做是为了以后跟进上游新版本时，能清楚地知道改过哪里。

## 写界面文字和文档

- 界面只有简体中文，用大白话：说清楚发生了什么、用户该怎么办，少用术语。例如写“连不上服务器，请检查地址和网络”，不写“HTTP 请求失败”。
- 出错时给出能照着做的下一步。
- 日志里**不要写**访问密钥、配对码、连接码、密码；导出日志前还会再遮一遍，但源头就不该写。
- 文档同样用简体中文。截图只用示例数据，不要带真实的地址、设备码或用户名。
