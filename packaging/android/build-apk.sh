#!/usr/bin/env bash
# Build the PhotoCraft Android APK (no Gradle: cargo + aapt2 + apksigner from the Android SDK).
#
#   packaging/android/build-apk.sh [--debug] [--abi arm64-v8a|x86_64|universal]
#
# Produces dist/android/photocraft-<version>-android-<abi>.apk:
#   arm64-v8a  real tablets and phones (the default)
#   x86_64     the emulator only
#   universal  one APK with lib/arm64-v8a + lib/x86_64 (installs anywhere)
# Signed with the debug keystore unless ANDROID_KEYSTORE (+ _ALIAS, _PASSWORD) is set —
# release signing plugs in through those, see docs/releasing.md.
#
# Needs: cargo with the rustup targets below, ANDROID_HOME (or ~/android-sdk), an NDK, Java 17+
# (javac and the SDK build-tools' d8 pack the small Java SAF activity).
#   rustup target add aarch64-linux-android x86_64-linux-android
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SDK="${ANDROID_HOME:-$HOME/android-sdk}"
# Highest-versioned entry of a directory (ndk/27.0.12077973, build-tools/36.0.0, …). `find` rather
# than `ls`: packaging-lint runs plain shellcheck, and parsing `ls` is SC2012. Linux-only, like the
# NDK clang path below.
latest() {
    find "$1" -mindepth 1 -maxdepth 1 -printf '%f\n' 2>/dev/null | sort -V | tail -n 1
}
NDK="${ANDROID_NDK_HOME:-$SDK/ndk/$(latest "$SDK/ndk")}"
BT="$SDK/build-tools/$(latest "$SDK/build-tools")"
PLATFORM="$SDK/platforms/$(latest "$SDK/platforms")"
ABI="${ABI:-arm64-v8a}"
MIN_SDK=26
TARGET_SDK=34
RELEASE=1

while [[ $# -gt 0 ]]; do
    case "$1" in
        --debug) RELEASE=0 ;;
        --abi) ABI="${2:?--abi needs a value}"; shift ;;
        --abi=*) ABI="${1#--abi=}" ;;
        *) echo "unknown argument: $1" >&2; exit 1 ;;
    esac
    shift
done

# The ABIs this APK carries. `universal` packs every one of them into a single file.
case "$ABI" in
    arm64-v8a) ABIS=(arm64-v8a) ;;
    x86_64) ABIS=(x86_64) ;;
    universal) ABIS=(arm64-v8a x86_64) ;;
    *) echo "unsupported abi: $ABI (want arm64-v8a, x86_64 or universal)" >&2; exit 1 ;;
esac

rust_target() {
    case "$1" in
        arm64-v8a) echo aarch64-linux-android ;;
        *) echo x86_64-linux-android ;;
    esac
}

[[ -d "$NDK" ]] || { echo "no NDK found under $SDK/ndk" >&2; exit 1; }
CLANG_DIR="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
for abi in "${ABIS[@]}"; do
    t="$(rust_target "$abi")"
    [[ -x "$CLANG_DIR/${t}${MIN_SDK}-clang" ]] || { echo "no NDK clang at $CLANG_DIR/${t}${MIN_SDK}-clang" >&2; exit 1; }
done
[[ -x "$BT/aapt2" ]] || { echo "no build-tools at $BT" >&2; exit 1; }
[[ -f "$PLATFORM/android.jar" ]] || { echo "no platform jar at $PLATFORM" >&2; exit 1; }

VERSION="$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"]=="photocraft-android"))')"
# Android ordering: major*10000 + minor*100 + patch (0.23.1 → 2301). Newer than the old 700.
VERSION_CODE="$(echo "$VERSION" | awk -F'[.-]' '{printf "%d", $1*10000 + $2*100 + $3}')"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
OUT="$ROOT/dist/android"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$OUT"

# Release by default; `--debug` keeps the debug profile: much faster to build for an emulator
# check.
if [[ "$RELEASE" == 1 ]]; then PROFILE=(--profile android-release); else PROFILE=(); fi
SO_DIR="release"
[[ "$RELEASE" == 1 ]] && SO_DIR="android-release"
[[ "$RELEASE" == 1 ]] || SO_DIR="debug"

for abi in "${ABIS[@]}"; do
    t="$(rust_target "$abi")"
    # ring (TLS for the update/agent stack) compiles C: point cc-rs at the NDK clang too, not only
    # the linker. The underscored variables are the ones cc-rs reads for a Rust target triple.
    cc_var="$(echo "$t" | tr '-' '_')"
    echo "== cargo build --target $t -p photocraft-android"
    env \
        "CARGO_TARGET_$(echo "$t" | tr 'a-z-' 'A-Z_')_LINKER=$CLANG_DIR/$t${MIN_SDK}-clang" \
        "CC_${cc_var}=$CLANG_DIR/$t${MIN_SDK}-clang" \
        "CXX_${cc_var}=$CLANG_DIR/$t${MIN_SDK}-clang++" \
        "AR_${cc_var}=$CLANG_DIR/llvm-ar" \
        cargo build "${PROFILE[@]}" --target "$t" -p photocraft-android --manifest-path "$ROOT/Cargo.toml"
    SO="$TARGET_DIR/$t/$SO_DIR/libphotocraft_android.so"
    [[ -f "$SO" ]] || { echo "missing $SO" >&2; exit 1; }
    echo "== add lib/$abi/libphotocraft_android.so"
    mkdir -p "$WORK/lib/$abi"
    cp "$SO" "$WORK/lib/$abi/"
done

echo "== Java activity (SAF result) + d8"
JAVA_SRC="$ROOT/packaging/android/java"
[[ -d "$JAVA_SRC" ]] || { echo "missing $JAVA_SRC" >&2; exit 1; }
mkdir -p "$WORK/classes" "$WORK/dex"
find "$JAVA_SRC" -name '*.java' -print0 | xargs -0 javac -source 8 -target 8 -Xlint:-options -classpath "$PLATFORM/android.jar" -d "$WORK/classes"
find "$WORK/classes" -name '*.class' -print0 | xargs -0 "$BT/d8" --lib "$PLATFORM/android.jar" --min-api "$MIN_SDK" --output "$WORK/dex"
[[ -f "$WORK/dex/classes.dex" ]] || { echo "d8 produced no classes.dex" >&2; exit 1; }
cp "$WORK/dex/classes.dex" "$WORK/classes.dex"

echo "== aapt2 compile resources (launcher icon)"
RES="$ROOT/packaging/android/res"
[[ -d "$RES" ]] || { echo "missing $RES" >&2; exit 1; }
"$BT/aapt2" compile --dir "$RES" -o "$WORK/res.zip"

echo "== aapt2 link"
UNSIGNED="$WORK/photocraft-unsigned.apk"
"$BT/aapt2" link -o "$UNSIGNED" \
    --manifest "$ROOT/packaging/android/AndroidManifest.xml" \
    -I "$PLATFORM/android.jar" \
    --min-sdk-version "$MIN_SDK" --target-sdk-version "$TARGET_SDK" \
    --version-name "$VERSION" --version-code "$VERSION_CODE" \
    "$WORK/res.zip"
(cd "$WORK" && zip -q -r "$UNSIGNED" lib classes.dex)

echo "== zipalign + apksigner"
ALIGNED="$WORK/photocraft-aligned.apk"
"$BT/zipalign" -f -p 4 "$UNSIGNED" "$ALIGNED"

if [[ "$RELEASE" == 1 && -n "${ANDROID_KEYSTORE:-}" ]]; then
    KS="$ANDROID_KEYSTORE"
    KSARGS=(--ks-key-alias "${ANDROID_KEY_ALIAS:-photocraft}")
    [[ -n "${ANDROID_KEYSTORE_PASSWORD:-}" ]] && KSARGS+=(--ks-pass "pass:$ANDROID_KEYSTORE_PASSWORD")
    [[ -n "${ANDROID_KEY_PASSWORD:-}" ]] && KSARGS+=(--key-pass "pass:$ANDROID_KEY_PASSWORD")
else
    KS="$HOME/.android/debug.keystore"
    # A CI runner has no SDK-created debug keystore; make one. Sideloadable only, never a release
    # key (set ANDROID_KEYSTORE for that).
    if [[ ! -f "$KS" ]]; then
        mkdir -p "$(dirname "$KS")"
        keytool -genkeypair -keystore "$KS" -storepass android -keypass android \
            -alias androiddebugkey -keyalg RSA -keysize 2048 -validity 10000 \
            -dname "CN=Android Debug,O=Android,C=US"
    fi
    KSARGS=(--ks-key-alias androiddebugkey --ks-pass pass:android --key-pass pass:android)
fi
FINAL="$OUT/photocraft-$VERSION-android-$ABI.apk"
"$BT/apksigner" sign "${KSARGS[@]}" --ks "$KS" --out "$FINAL" "$ALIGNED"
"$BT/apksigner" verify "$FINAL" >/dev/null

echo "APK: $FINAL ($(du -h "$FINAL" | cut -f1))"
echo "Install: adb install -r $FINAL"
