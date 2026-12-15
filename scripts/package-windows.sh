#!/bin/sh
# 生成 Windows 版的两种发布形式：
#   dist/vvremote-windows-x64.zip                解压即用的压缩包
#   dist/vv远程-<版本>-Windows安装程序.exe          安装程序（NSIS，见 scripts/package-windows-installer.sh）
# 本机没装 NSIS 时只生成压缩包，并提示先运行 scripts/setup-nsis.sh。
#
# 内容：vvremote.exe、官方 Sunshine（lite 包）和 Moonlight（便携包）原样解压、命令行工具、
# 使用说明、许可证。文件夹名只用英文字符（Sunshine 在中文路径下是否正常还没有验证）。
#
# 本脚本不联网。先把两个官方发布包放到 $VV_BUNDLE_DIR（默认 ~/.vv-tools/downloads/windows）：
#   sunshine/Sunshine-Windows-AMD64-lite.zip
#     https://github.com/SunshineStream/Sunshine/releases/download/v2026.914.233613/Sunshine-Windows-AMD64-lite.zip
#   moonlight/MoonlightPortable-x64-6.2.0.zip
#     https://github.com/moonlight-stream/moonlight-qt/releases/download/v6.2.0/MoonlightPortable-x64-6.2.0.zip
# 升级其中任何一个时，要同时改这里的文件名、校验值和 packaging/windows/NOTICE-zh.txt。
set -eu

cd "$(dirname "$0")/.."

BUNDLE_DIR="${VV_BUNDLE_DIR:-$HOME/.vv-tools/downloads/windows}"
SUNSHINE_ZIP="$BUNDLE_DIR/sunshine/Sunshine-Windows-AMD64-lite.zip"
SUNSHINE_SHA=233008e46f4c0e501a586cbfd6c4fd4a4c0d414a0b5fc7f13c070eb92ec3824b
MOONLIGHT_ZIP="$BUNDLE_DIR/moonlight/MoonlightPortable-x64-6.2.0.zip"
MOONLIGHT_SHA=6f91d268b41ed5ca8066d9d7578dc403b8db190991ff48f00b1700465f8f7ebf

check() {
    if [ ! -f "$1" ]; then
        echo "缺少 $1（下载地址见本脚本开头的注释）" >&2
        exit 1
    fi
    if ! echo "$2  $1" | shasum -a 256 -c - >/dev/null 2>&1; then
        echo "校验失败：$1 不是预期的官方发布包" >&2
        exit 1
    fi
}
check "$SUNSHINE_ZIP" "$SUNSHINE_SHA"
check "$MOONLIGHT_ZIP" "$MOONLIGHT_SHA"

# 先编译我们自己的程序（产物在 dist/vv-windows-x64/）。
./scripts/build-windows.sh >/dev/null
BUILT=dist/vv-windows-x64

NAME=vvremote-windows-x64
OUT="dist/$NAME"
rm -rf "$OUT" "dist/$NAME.zip"
mkdir -p "$OUT/tools" "$OUT/licenses" "$OUT/moonlight"

cp "$BUILT/vvremote.exe" "$OUT/"
cp "$BUILT/vv.exe" "$BUILT/vv-server.exe" "$BUILT/vv-bench.exe" "$OUT/tools/"

# Sunshine 的压缩包自带顶层文件夹 Sunshine/，解压后改名为 sunshine/。
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
unzip -q "$SUNSHINE_ZIP" -d "$TMP"
mv "$TMP/Sunshine" "$OUT/sunshine"
# Moonlight 的压缩包没有顶层文件夹。
unzip -q "$MOONLIGHT_ZIP" -d "$OUT/moonlight"

test -f "$OUT/sunshine/sunshine.exe"
test -f "$OUT/moonlight/Moonlight.exe"

# 给 Windows 记事本看的文本：UTF-8 带 BOM，CRLF 换行。
win_text() {
    printf '\357\273\277' > "$2"
    sed 's/$/\r/' "$1" >> "$2"
}
win_text packaging/windows/README-zh.txt "$OUT/使用说明.txt"
win_text packaging/windows/NOTICE-zh.txt "$OUT/licenses/来源与许可证说明.txt"
win_text LICENSES/GPL-3.0.txt "$OUT/licenses/GPL-3.0.txt"
win_text LICENSES/AGPL-3.0.txt "$OUT/licenses/AGPL-3.0.txt"
# 批处理文件必须是纯英文字符、CRLF 换行、不带 BOM。
sed 's/$/\r/' packaging/windows/selftest.bat > "$OUT/selftest.bat"

# 用 Python 打包：它会给中文文件名打上 UTF-8 标记，Windows 资源管理器才不会显示成乱码
# （macOS 自带的 zip 命令不保证这一点）。
python3 - "dist" "$NAME" <<'EOF'
import os, sys, zipfile
base, name = sys.argv[1], sys.argv[2]
root = os.path.join(base, name)
with zipfile.ZipFile(os.path.join(base, name + ".zip"), "w", zipfile.ZIP_DEFLATED, compresslevel=6) as z:
    for d, _, files in sorted(os.walk(root)):
        for f in sorted(files):
            p = os.path.join(d, f)
            z.write(p, os.path.relpath(p, base))
EOF
echo "已生成 dist/$NAME.zip"
du -sh "$OUT" "dist/$NAME.zip"
ls "$OUT"

# 安装程序（内容就是上面的整棵目录树）。
MAKENSIS="${MAKENSIS:-$HOME/.vv-tools/nsis/bin/makensis}"
if [ -x "$MAKENSIS" ]; then
    MAKENSIS="$MAKENSIS" ./scripts/package-windows-installer.sh
else
    echo "提示：本机还没有装 NSIS，这次只生成了压缩包，没有生成安装程序。" >&2
    echo "      运行一次 ./scripts/setup-nsis.sh（自动下载并编译 NSIS，约几分钟），再重新运行本脚本即可。" >&2
fi
