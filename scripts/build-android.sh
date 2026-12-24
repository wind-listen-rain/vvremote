#!/bin/sh
# 构建安卓平板主控端：编 Rust 的 libvv_android.so（只编 arm64-v8a），再用 Gradle 打发布版 APK，
# 产物复制到 dist/vv远程-<工作区版本号>-安卓.apk。
#
# 需要（都装在 ~/.vv-tools/android/ 下，见 ~/.vv-tools/android/env.sh）：
#   - JDK 17、Android SDK（platform 37、build-tools 37.0.0）、NDK 29.0.14206865
#   - Rust 目标 aarch64-linux-android 和 cargo-ndk
#   - 发布版签名密钥 ~/.vv-tools/android/keystore/release.jks，密码在同目录 store.pass（权限 600，不进仓库）
#
# 用法：
#   ./scripts/build-android.sh          # 发布版（混淆、签名），输出到 dist/
#   ./scripts/build-android.sh debug    # 调试版（不混淆，调试签名），输出到 dist/vv远程-<版本>-安卓-调试版.apk
set -eu

cd "$(dirname "$0")/.."
ROOT="$(pwd)"
. "$HOME/.cargo/env"
. "$HOME/.vv-tools/android/env.sh"
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/29.0.14206865"

# 已发布版本（0.4.0、0.5.0）的签名证书指纹（公开信息，从任何一个已发布的 APK 里都能读出来）。
RELEASE_CERT_SHA256=de04e563038bbbcc65396bc27a99070ecde3f663e7fe6b0deff4b9811ae8e40c

VARIANT="${1:-release}"
VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml)"
if [ -z "$VERSION" ]; then
    echo "读不到 Cargo.toml 里的工作区版本号" >&2
    exit 1
fi

echo "== 1/3 编译 Rust（libvv_android.so，arm64-v8a）"
# 去掉调试信息（APK 里只要符号表剥掉的版本；Gradle 打包时也会再剥一次）。
# 注意：安卓的编译配置永远不能加 panic = "abort"（iroh 在安卓上靠 catch_unwind 退回备用 DNS）。
CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=true \
    cargo ndk -t arm64-v8a -P 21 build --release -p vv-android
# 只拷 libvv_android.so（target 目录里还有依赖产出的别的 .so，用不着）。
JNI="android/vvlink/src/main/jniLibs/arm64-v8a"
rm -rf android/vvlink/src/main/jniLibs
mkdir -p "$JNI"
cp target/aarch64-linux-android/release/libvv_android.so "$JNI/"

echo "== 2/3 Gradle 构建（$VARIANT）"
cd android
if [ "$VARIANT" = "debug" ]; then
    ./gradlew --no-daemon --console=plain :app:assembleDebug
    APK="app/build/outputs/apk/debug/app-debug.apk"
    OUT="$ROOT/dist/vv远程-$VERSION-安卓-调试版.apk"
else
    KS="$HOME/.vv-tools/android/keystore/release.jks"
    PASS="$HOME/.vv-tools/android/keystore/store.pass"
    if [ ! -f "$KS" ] || [ ! -f "$PASS" ]; then
        echo "找不到签名密钥 $KS 或密码文件 $PASS" >&2
        exit 1
    fi
    VV_ANDROID_KEYSTORE="$KS" VV_ANDROID_KEYSTORE_PASS_FILE="$PASS" \
        ./gradlew --no-daemon --console=plain :app:assembleRelease
    APK="app/build/outputs/apk/release/app-release.apk"
    OUT="$ROOT/dist/vv远程-$VERSION-安卓.apk"
fi

echo "== 3/3 核对签名并复制产物"
APKSIGNER="$ANDROID_HOME/build-tools/37.0.0/apksigner"
if ! CERTS=$("$APKSIGNER" verify --print-certs "$APK" 2>&1); then
    echo "$CERTS" >&2
    echo "APK 的签名核对没有通过，没有复制到 dist/" >&2
    exit 1
fi
echo "$CERTS" | grep -E "certificate (DN|SHA-256)" || true
if [ "$VARIANT" != "debug" ] && ! echo "$CERTS" | grep -qi "certificate SHA-256 digest: $RELEASE_CERT_SHA256"; then
    echo "签名证书和已经发布的版本不是同一个：用户装过旧版的话装不上去。没有复制到 dist/" >&2
    exit 1
fi
mkdir -p "$ROOT/dist"
if [ "$VARIANT" != "debug" ]; then
    . "$ROOT/scripts/common.sh"
    keep_old "$OUT"
fi
cp "$APK" "$OUT"
ls -l "$OUT"
