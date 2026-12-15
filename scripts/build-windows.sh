#!/bin/sh
# 在 Mac 上交叉编译 Windows（64 位）版，产物放到 dist/vv-windows-x64/ 并打成 zip。
# 包括桌面程序 vvremote.exe；它要求同一文件夹里有 sunshine\sunshine.exe 和 moonlight\Moonlight.exe
# （官方发布包，本脚本不下载，见 docs/技术说明.md“Windows 上的文件夹布局”）。
#
# 需要：
#   - Rust 的 Windows 目标库：rustup target add x86_64-pc-windows-gnu
#   - cargo-zigbuild：cargo install cargo-zigbuild --locked
#   - Zig：默认从 ~/.vv-tools 下找，也可以用环境变量 ZIG_DIR 指定 zig 所在目录
#
# 编译完成后，用本机工具 packaging/windows/vv-winres（纯 Rust，基于 editpe 库）给 dist 里的
# vvremote.exe 写入图标（crates/vv-desktop/assets/icon/vvremote.ico）和版本信息，再读回来核对。
# 原因见 packaging/windows/vv-winres/src/main.rs 开头。target/ 里 cargo 的产物保持原样。
set -eu

cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"

ZIG_DIR="${ZIG_DIR:-$(ls -d "$HOME"/.vv-tools/zig-* 2>/dev/null | sort | tail -1)}"
if [ -z "$ZIG_DIR" ] || [ ! -x "$ZIG_DIR/zig" ]; then
    echo "找不到 zig，请设置 ZIG_DIR" >&2
    exit 1
fi
export PATH="$ZIG_DIR:$PATH"

TARGET=x86_64-pc-windows-gnu
# 发给用户的版本去掉调试信息，体积从约 160 MB 降到十几 MB。
export CARGO_PROFILE_RELEASE_DEBUG=0
export CARGO_PROFILE_RELEASE_STRIP=true

cargo zigbuild --release --workspace --target "$TARGET"

OUT=dist/vv-windows-x64
rm -rf "$OUT" dist/vv-windows-x64.zip
mkdir -p "$OUT"
cp "target/$TARGET/release/vv.exe" "target/$TARGET/release/vv-server.exe" \
    "target/$TARGET/release/vv-bench.exe" "target/$TARGET/release/vvremote.exe" "$OUT/"

# 给 vvremote.exe 写图标和版本信息。版本号取根 Cargo.toml 的 [workspace.package] version。
VERSION=$(awk '/^\[workspace.package\]/{f=1;next} /^\[/{f=0} f&&/^version *=/{gsub(/.*= *"|".*/,"");print;exit}' Cargo.toml)
if [ -z "$VERSION" ]; then
    echo "没能从 Cargo.toml 读出版本号" >&2
    exit 1
fi
# 这个小工具在本机（Mac）上运行，单独编译，产物放在 target/vv-winres，不与 Windows 目标混在一起。
cargo build --release --locked --quiet \
    --manifest-path packaging/windows/vv-winres/Cargo.toml --target-dir target/vv-winres
WINRES=target/vv-winres/release/vv-winres
"$WINRES" set "$OUT/vvremote.exe" \
    --icon crates/vv-desktop/assets/icon/vvremote.ico \
    --version "$VERSION" \
    --name "vv远程" \
    --description "vv远程" \
    --copyright "GPL-3.0-only" \
    --original-filename vvremote.exe
"$WINRES" check "$OUT/vvremote.exe" --version "$VERSION" --name "vv远程"
(cd dist && zip -q -r vv-windows-x64.zip vv-windows-x64)
ls -lh "$OUT" dist/vv-windows-x64.zip
