#!/bin/sh
# 在 Mac 上准备 NSIS（用来生成 Windows 安装程序），装到 ~/.vv-tools/nsis/：
#   bin/makensis            本机（macOS）编译出来的 makensis
#   share/nsis/             Windows 版 NSIS 里的 Stubs、Plugins、Include、Contrib 等（makensis 编译时把这个路径写死在程序里）
#
# 只下载两个 NSIS 官方包（SourceForge），外加 scons（装在 ~/.vv-tools/scons-venv 里，不碰系统）：
#   nsis-<版本>-src.tar.bz2   源码，只编译其中的 makensis
#   nsis-<版本>.zip            Windows 版，取其中预编译好的安装程序存根和插件
# 不需要 sudo，不装任何系统级的东西。重复运行是安全的：已经装好就直接退出。
#
# 版本与校验值：NSIS 3.13（2026-12 时 SourceForge 上 NSIS 3 的最新稳定版，3.14 还不存在）。
# 两个 sha256 是本机下载后算出来的，并与 Homebrew 的 makensis 配方
# （https://raw.githubusercontent.com/Homebrew/homebrew-core/HEAD/Formula/m/makensis.rb）里的值核对过，一致。
# 升级 NSIS 时要同时改下面三行，并重新与 Homebrew 配方核对。
set -eu

NSIS_VERSION=3.13
NSIS_SRC_SHA=a8ffe024602d46b6d766f9e1ce30c324ad2a24daeacd3efc2642d436a0c157ac
NSIS_ZIP_SHA=ba63dffc4410ee89193e1cb5a41989991bd77c61068da17e3156d136b7b0b3d8

TOOLS="$HOME/.vv-tools"
DL="$TOOLS/downloads/nsis"
PREFIX="$TOOLS/nsis"
VENV="$TOOLS/scons-venv"
SRC_TAR="$DL/nsis-$NSIS_VERSION-src.tar.bz2"
WIN_ZIP="$DL/nsis-$NSIS_VERSION.zip"
BASE_URL="https://downloads.sourceforge.net/project/nsis/NSIS%203/$NSIS_VERSION"

# makensis 在非 UTF-8 的区域设置下处理 Unicode 脚本有已知问题（NSIS bug #1165），统一用 UTF-8。
export LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8

if [ -x "$PREFIX/bin/makensis" ] && [ -f "$PREFIX/.vv-version" ] \
    && [ "$(cat "$PREFIX/.vv-version")" = "$NSIS_VERSION" ] \
    && "$PREFIX/bin/makensis" -VERSION >/dev/null 2>&1; then
    echo "NSIS $NSIS_VERSION 已经装好：$PREFIX/bin/makensis（$("$PREFIX/bin/makensis" -VERSION)）"
    exit 0
fi

mkdir -p "$DL"

# 下载（已下载且校验通过就跳过）并校验 sha256。
fetch() {
    url="$1"; file="$2"; sha="$3"
    if [ -f "$file" ] && echo "$sha  $file" | shasum -a 256 -c - >/dev/null 2>&1; then
        return 0
    fi
    echo "下载 $url"
    rm -f "$file.part"
    curl -fL --retry 3 -o "$file.part" "$url"
    if ! echo "$sha  $file.part" | shasum -a 256 -c - >/dev/null 2>&1; then
        echo "校验失败：$url 的 sha256 不是预期值，已停止。" >&2
        echo "  预期：$sha" >&2
        echo "  实际：$(shasum -a 256 "$file.part" | cut -d' ' -f1)" >&2
        rm -f "$file.part"
        exit 1
    fi
    mv "$file.part" "$file"
}
fetch "$BASE_URL/nsis-$NSIS_VERSION-src.tar.bz2" "$SRC_TAR" "$NSIS_SRC_SHA"
fetch "$BASE_URL/nsis-$NSIS_VERSION.zip" "$WIN_ZIP" "$NSIS_ZIP_SHA"

# scons：装在独立的虚拟环境里（系统自带 Python 3.9 即可）。
if [ ! -x "$VENV/bin/scons" ]; then
    echo "安装 scons 到 $VENV"
    python3 -m venv "$VENV"
    "$VENV/bin/python" -m pip install --quiet --disable-pip-version-check scons
fi

# 在临时目录里解包、编译，只编 makensis 这一个本机程序（参数参考 Homebrew 配方）：
# 安装程序存根、插件、工具都用 Windows 版 zip 里预编译好的，不需要 MinGW。
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
tar -xjf "$SRC_TAR" -C "$WORK"
SRC="$WORK/nsis-$NSIS_VERSION-src"
echo "编译 makensis（几分钟）"
(
    cd "$SRC"
    "$VENV/bin/scons" makensis \
        CC=clang CXX=clang++ \
        PREFIX="$PREFIX" \
        PREFIX_CONF="$PREFIX/etc" \
        PREFIX_DATA="$PREFIX/share/nsis" \
        PREFIX_DOC="$PREFIX/share/nsis/Docs" \
        SKIPMISC=all SKIPPLUGINS=all SKIPSTUBS=all SKIPUTILS=all \
        STRIP=0 VERSION="$NSIS_VERSION" \
        >"$WORK/scons.log" 2>&1
) || { tail -40 "$WORK/scons.log" >&2; echo "makensis 编译失败（上面是编译日志的最后几十行）" >&2; exit 1; }

# 安装：先装到临时位置，全部就绪后再替换旧的。
STAGE="$WORK/stage"
mkdir -p "$STAGE/bin" "$STAGE/share/nsis"
cp "$SRC/build/urelease/makensis/makensis" "$STAGE/bin/makensis"
unzip -q "$WIN_ZIP" -d "$WORK/win"
cp -R "$WORK/win/nsis-$NSIS_VERSION/." "$STAGE/share/nsis/"
echo "$NSIS_VERSION" > "$STAGE/.vv-version"
rm -rf "$PREFIX"
mkdir -p "$(dirname "$PREFIX")"
mv "$STAGE" "$PREFIX"

"$PREFIX/bin/makensis" -VERSION >/dev/null
echo "已装好 NSIS ${NSIS_VERSION}：${PREFIX}/bin/makensis（$("$PREFIX/bin/makensis" -VERSION)）"
