#!/bin/sh
# 用 NSIS 把 dist/vvremote-windows-x64/ 做成 Windows 安装程序：
#   dist/vv远程-<版本>-Windows安装程序.exe
# 一般由 scripts/package-windows.sh 在生成 zip 之后调用；也可以单独运行（前提是 dist/vvremote-windows-x64/ 已经生成）。
#
# 需要本机的 makensis：先运行 scripts/setup-nsis.sh（装到 ~/.vv-tools/nsis/），
# 或用环境变量 MAKENSIS 指定。安装程序脚本在 packaging/windows/installer.nsi。
# makensis 带 -WX 运行：有任何警告都算失败。
set -eu

cd "$(dirname "$0")/.."

MAKENSIS="${MAKENSIS:-$HOME/.vv-tools/nsis/bin/makensis}"
if [ ! -x "$MAKENSIS" ]; then
    echo "没有找到 makensis（$MAKENSIS），跳过生成安装程序。" >&2
    echo "  先运行 ./scripts/setup-nsis.sh 装好 NSIS（只需一次），再重新打包。" >&2
    exit 3
fi

SRC=dist/vvremote-windows-x64
if [ ! -f "$SRC/vvremote.exe" ]; then
    echo "缺少 $SRC/vvremote.exe，请先运行 ./scripts/package-windows.sh" >&2
    exit 1
fi

VERSION=$(awk '/^\[workspace.package\]/{f=1;next} /^\[/{f=0} f&&/^version *=/{gsub(/.*= *"|".*/,"");print;exit}' Cargo.toml)
case "$VERSION" in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *) echo "Cargo.toml 里的版本号不是 x.y.z 的形式：$VERSION" >&2; exit 1 ;;
esac
# 安装程序的版本资源要求四段数字；预发布后缀（如 -beta）去掉。
VERSION4="$(echo "$VERSION" | sed 's/[^0-9.].*$//').0"

OUT="dist/vv远程-${VERSION}-Windows安装程序.exe"

# 要包进去的 vvremote.exe 必须正好是这个版本：单独运行本脚本时，dist/ 里可能还是上一版的 exe
# （2026-12-07 就这样把旧 exe 包成过新版本号）。版本不符时 vv-winres 返回错误，这里随之停下。
WINRES=target/vv-winres/release/vv-winres
if [ ! -x "$WINRES" ]; then
    . "$HOME/.cargo/env"
    cargo build --release --locked --quiet \
        --manifest-path packaging/windows/vv-winres/Cargo.toml --target-dir target/vv-winres
fi
if ! "$WINRES" check "$SRC/vvremote.exe" --version "$VERSION" --name "vv远程"; then
    echo "$SRC/vvremote.exe 不是 $VERSION 版，请先运行 ./scripts/package-windows.sh" >&2
    exit 1
fi
# 版本号相同但源码在那之后改过：不拦，提醒一句。
NEWER=$(find Cargo.toml Cargo.lock crates vendor -name target -prune -o -type f -newer "$SRC/vvremote.exe" -print | head -1)
if [ -n "$NEWER" ]; then
    echo "提醒：源码（例如 $NEWER）比 $SRC/vvremote.exe 新，安装程序里装的是改动之前的程序。" >&2
    echo "      要包进最新的改动，请改用 ./scripts/package-windows.sh" >&2
fi

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

# 许可页显示的文本：UTF-8 带 BOM、CRLF 换行（NSIS 的 Unicode 安装程序按 BOM 识别编码），文件名只用英文。
printf '\357\273\277' > "$TMP/notice.txt"
sed 's/$/\r/' packaging/windows/NOTICE-zh.txt >> "$TMP/notice.txt"

# 按安装内容的顶层条目生成“删除我们装的文件”的宏，卸载和覆盖安装时用。
# 只删这些条目，所以即使安装目录里混进了别的东西，也不会被删掉。
{
    printf '\357\273\277'
    echo "; 由 scripts/package-windows-installer.sh 按 $SRC 的顶层内容自动生成，不要手改。"
    echo "!macro VV_REMOVE_PROGRAM_FILES"
    for p in "$SRC"/*; do
        name=$(basename "$p")
        case "$name" in
            *'"'*|*'$'*|*'`'*) echo "文件名里有 NSIS 不好处理的字符：$name" >&2; exit 1 ;;
        esac
        # 用 printf 而不是 echo：macOS 的 sh 里 echo 会把 \t 之类当成转义。
        if [ -d "$p" ]; then
            printf '  RMDir /r "$INSTDIR\\%s"\n' "$name"
        else
            printf '  Delete "$INSTDIR\\%s"\n' "$name"
        fi
    done
    echo "!macroend"
} > "$TMP/files.nsh"

# makensis 在非 UTF-8 的区域设置下处理中文有已知问题，统一用 UTF-8。
export LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8
ROOT=$(pwd)
"$MAKENSIS" -WX -V"${NSIS_VERBOSE:-2}" \
    "-DVERSION=$VERSION" \
    "-DVERSION4=$VERSION4" \
    "-DSRC_DIR=$ROOT/$SRC" \
    "-DNOTICE_FILE=$TMP/notice.txt" \
    "-DICON_FILE=$ROOT/crates/vv-desktop/assets/icon/vvremote.ico" \
    "-DSTOP_PS1=$ROOT/packaging/windows/stop-vvremote.ps1" \
    "-DFILES_NSH=$TMP/files.nsh" \
    "-DOUT_FILE=$TMP/vvremote-win64.exe" \
    packaging/windows/installer.nsi

# 只动同版本的那一个，别的版本留着。
. scripts/common.sh
keep_old "$OUT"
mv "$TMP/vvremote-win64.exe" "$OUT"
echo "已生成 $OUT"
ls -lh "$OUT"
