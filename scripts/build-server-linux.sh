#!/bin/sh
# 在 Mac 上交叉编译 Linux（x86_64，静态链接）版的 vv-server，并和安装脚本一起打成
# dist/vv-server-linux-x64.tar.gz。拷到云主机上解压后运行 sudo sh install.sh 即可。
#
# 需要：rustup target add x86_64-unknown-linux-musl、cargo-zigbuild、Zig（同 build-windows.sh）。
set -eu

cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"

ZIG_DIR="${ZIG_DIR:-$(ls -d "$HOME"/.vv-tools/zig-* 2>/dev/null | sort | tail -1)}"
if [ -z "$ZIG_DIR" ] || [ ! -x "$ZIG_DIR/zig" ]; then
    echo "找不到 zig，请设置 ZIG_DIR" >&2
    exit 1
fi
export PATH="$ZIG_DIR:$PATH"

TARGET=x86_64-unknown-linux-musl
export CARGO_PROFILE_RELEASE_DEBUG=0
export CARGO_PROFILE_RELEASE_STRIP=true

cargo zigbuild --release -p vv-server --target "$TARGET"

OUT=dist/vv-server-linux-x64
rm -rf "$OUT" dist/vv-server-linux-x64.tar.gz
mkdir -p "$OUT"
cp "target/$TARGET/release/vv-server" "$OUT/"
cp deploy/install.sh "$OUT/"
cp deploy/README-zh.txt "$OUT/使用说明.txt"
cp LICENSES/AGPL-3.0.txt "$OUT/LICENSE-AGPL-3.0.txt"
chmod 755 "$OUT/vv-server" "$OUT/install.sh"
# COPYFILE_DISABLE 避免 macOS 的 tar 把 ._ 开头的附加文件打进去；--no-xattrs 不带 macOS 的扩展属性，
# 否则在 Linux 上解压时每个文件都会冒一行「Ignoring unknown extended header keyword」的警告（2026-12-03 在一台云主机的 Ubuntu 上见到）。
(cd dist && COPYFILE_DISABLE=1 tar --no-xattrs -czf vv-server-linux-x64.tar.gz vv-server-linux-x64)
ls -lh "$OUT" dist/vv-server-linux-x64.tar.gz
