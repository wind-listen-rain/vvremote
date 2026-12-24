#!/bin/sh
# 生成 Mac 版（Apple 芯片）的应用包和安装镜像：
#   dist/vv远程.app
#   dist/vv远程-<版本>-Mac-Apple芯片.dmg
#
# 应用包内容：
#   Contents/MacOS/vvremote              我们自己的程序（release 构建，去掉调试信息）
#   Contents/Helpers/Moonlight.app       官方 Moonlight 6.2.0，原样拷出，保留它自己的开发者签名和公证
#   Contents/Helpers/Sunshine.app        官方 Sunshine v2026.914.233613（“允许控制本机”用），同样原样拷出
#   Contents/Resources/AppIcon.icns      图标
#   Contents/Resources/使用说明.txt
#   Contents/Resources/licenses/         许可证和来源说明
#   Contents/Info.plist                  由 packaging/macos/Info.plist 填入版本号
#
# 本脚本不联网，可重复运行。先把两个官方安装镜像放好：
#   Moonlight：$VV_MOONLIGHT_DMG（默认 ~/.vv-tools/downloads/moonlight/Moonlight-6.2.0.dmg）
#     https://github.com/moonlight-stream/moonlight-qt/releases/download/v6.2.0/Moonlight-6.2.0.dmg
#   Sunshine：$VV_SUNSHINE_DMG（默认 ~/.vv-tools/downloads/sunshine/Sunshine-macOS-arm64.dmg）
#     Sunshine 官方发布页 v2026.914.233613 里的 Sunshine-macOS-arm64.dmg（与 Windows 版随附的是同一个版本）
# 升级其中任何一个时，要同时改这里的文件名、校验值和 packaging/macos/NOTICE-zh.txt。
#
# Sunshine 放在包里而不要求用户另装。但程序不直接从包里启动它：放在 vv远程.app 里面的程序，系统会把
# “录屏”等权限算在 vv远程 头上，而 vv远程 只有临时签名，每次升级权限都会失效。所以“允许控制本机”时
# 程序先把包里的 Sunshine.app 原样拷到 ~/Library/Application Support/vvremote/，从那里经 `open` 启动，
# 权限就记在 Sunshine 自己的开发者签名名下（见 crates/vv-desktop/src/platform/macos.rs 开头的说明）。
# 所以这里必须原样保留它的签名。
#
# 签名：我们没有苹果开发者账号，只做“临时签名”（codesign --sign -）。Apple 芯片上不签名的程序根本不能运行；
# 临时签名的程序从网上下载后第一次打开会被系统拦下，需要用户手动放行（见 packaging/macos/第一次打开必读.txt）。
set -eu

cd "$(dirname "$0")/.."
. "$HOME/.cargo/env"

MOONLIGHT_DMG="${VV_MOONLIGHT_DMG:-$HOME/.vv-tools/downloads/moonlight/Moonlight-6.2.0.dmg}"
MOONLIGHT_SHA=43617e5210d53968fcfb4a46526d1625a9056c6fe97e731673c31193dae776fc
SUNSHINE_DMG="${VV_SUNSHINE_DMG:-$HOME/.vv-tools/downloads/sunshine/Sunshine-macOS-arm64.dmg}"
SUNSHINE_SHA=795f03a389c5726f9a7b15f501dc1ddf204b442cae565859ac83aae027a9e07c
SUNSHINE_VERSION=2026.914.233613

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
check "$MOONLIGHT_DMG" "$MOONLIGHT_SHA"
check "$SUNSHINE_DMG" "$SUNSHINE_SHA"

# 版本号：根 Cargo.toml 的 [workspace.package] 段里的 version。
VERSION=$(awk '
    /^\[/ { sect = $0; next }
    sect == "[workspace.package]" && /^version[ \t]*=/ { gsub(/.*=[ \t]*"|".*/, ""); print; exit }
' Cargo.toml)
case "$VERSION" in
    [0-9]*.[0-9]*.[0-9]*) ;;
    *) echo "无法从 Cargo.toml 读出版本号（得到：$VERSION）" >&2; exit 1 ;;
esac

# ---- 1. 编译 ----
# 发给用户的版本去掉调试信息。用单独的目标目录，免得和日常开发的 release 构建互相覆盖、反复重编。
TARGET=aarch64-apple-darwin
export CARGO_TARGET_DIR=target/package-mac
export CARGO_PROFILE_RELEASE_DEBUG=0
export CARGO_PROFILE_RELEASE_STRIP=true
cargo build --release -p vv-desktop --target "$TARGET"
BIN="$CARGO_TARGET_DIR/$TARGET/release/vvremote"
test -x "$BIN"

# ---- 2. 拼应用包 ----
APP_NAME="vv远程"
APP="dist/$APP_NAME.app"
TMP=$(mktemp -d)
MNT="$TMP/official-dmg"
cleanup() {
    if [ -d "$MNT" ] && mount | grep -q " on $MNT "; then
        hdiutil detach -quiet "$MNT" || hdiutil detach -force -quiet "$MNT" || true
    fi
    rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/licenses" "$APP/Contents/Helpers"

cp "$BIN" "$APP/Contents/MacOS/vvremote"
cp crates/vv-desktop/assets/icon/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
sed "s/@VERSION@/$VERSION/g" packaging/macos/Info.plist > "$APP/Contents/Info.plist"
plutil -lint "$APP/Contents/Info.plist" >/dev/null
printf 'APPL????' > "$APP/Contents/PkgInfo"

cp packaging/macos/README-zh.txt "$APP/Contents/Resources/使用说明.txt"
cp packaging/macos/NOTICE-zh.txt "$APP/Contents/Resources/licenses/来源与许可证说明.txt"
cp LICENSES/GPL-3.0.txt "$APP/Contents/Resources/licenses/GPL-3.0.txt"
# vvremote 里包含 vv-server 的代码（“把这台电脑当服务器”），那一部分是 AGPL-3.0。
cp LICENSES/AGPL-3.0.txt "$APP/Contents/Resources/licenses/AGPL-3.0.txt"

# 从官方镜像里原样拷出 <名称>.app（ditto 保留扩展属性、符号链接和签名需要的一切）。
copy_official() { # <镜像> <名称>
    mkdir -p "$MNT"
    hdiutil attach -nobrowse -readonly -noautoopen -quiet -mountpoint "$MNT" "$1"
    test -d "$MNT/$2.app"
    ditto "$MNT/$2.app" "$APP/Contents/Helpers/$2.app"
    hdiutil detach -quiet "$MNT"
    # 拷出来的文件不应带隔离属性（镜像文件本身是我们自己的，这里只是保险）。
    xattr -dr com.apple.quarantine "$APP/Contents/Helpers/$2.app" 2>/dev/null || true
}
copy_official "$MOONLIGHT_DMG" Moonlight
copy_official "$SUNSHINE_DMG" Sunshine
GOT=$(/usr/libexec/PlistBuddy -c "Print :CFBundleVersion" "$APP/Contents/Helpers/Sunshine.app/Contents/Info.plist")
if [ "$GOT" != "$SUNSHINE_VERSION" ]; then
    echo "Sunshine.app 的版本是 $GOT，不是预期的 $SUNSHINE_VERSION" >&2
    exit 1
fi

# 两个随附程序的签名必须完好，并且通过系统的公证检查。
verify_helpers() {
    for name in Moonlight Sunshine; do
        codesign --verify --deep --strict "$APP/Contents/Helpers/$name.app"
        # 先存下输出再判断：接管道的话只看得到 sed 的返回值，没通过也会继续出包。
        if ! ASSESS=$(spctl -a -vv "$APP/Contents/Helpers/$name.app" 2>&1); then
            echo "$ASSESS" | sed 's/^/    /' >&2
            echo "$name.app 没有通过系统的公证检查，停止打包" >&2
            exit 1
        fi
        echo "$ASSESS" | sed 's/^/    /'
    done
}
echo "检查拷出的 Moonlight.app 和 Sunshine.app 的签名："
verify_helpers

# ---- 3. 签名 ----
# 先单独签我们的可执行文件，再签外层应用包。都不用 --deep：--deep 会把里面的 Moonlight.app 和
# Sunshine.app 也重签成临时签名，毁掉它们的开发者签名和公证（Sunshine 的系统权限也就认不出来了）。
# 不带 --deep 时，codesign 把 Helpers/ 里已签名的程序当作嵌套代码，只在外层签名里记下它们的签名摘要。
codesign --force --sign - --timestamp=none "$APP/Contents/MacOS/vvremote"
codesign --force --sign - --timestamp=none "$APP"
codesign --verify --strict "$APP"
echo "签名后再检查一次 Moonlight.app 和 Sunshine.app："
verify_helpers
for name in Moonlight Sunshine; do
    codesign -dvv "$APP/Contents/Helpers/$name.app" 2>&1 | grep -E '^(Identifier|Authority|TeamIdentifier)=' | sed 's/^/    /'
done

# ---- 4. 安装镜像 ----
DMG="dist/$APP_NAME-$VERSION-Mac-Apple芯片.dmg"
STAGE="$TMP/stage"
mkdir -p "$STAGE"
ditto "$APP" "$STAGE/$APP_NAME.app"
ln -s /Applications "$STAGE/Applications"
cp packaging/macos/第一次打开必读.txt "$STAGE/第一次打开必读.txt"
cp packaging/macos/README-zh.txt "$STAGE/使用说明.txt"
# 窗口布局（图标位置、背景图）只能靠 AppleScript 操作访达来做，在没有图形界面授权的环境里不可靠，
# 所以保持访达的默认外观。
. scripts/common.sh
keep_old "$DMG"
hdiutil create -quiet -volname "$APP_NAME" -srcfolder "$STAGE" -fs HFS+ -format ULMO -ov "$DMG"
hdiutil verify -quiet "$DMG"

echo "已生成 $APP 和 $DMG（版本 $VERSION）"
LC_ALL=en_US.UTF-8 du -sh "$APP" "$DMG"
