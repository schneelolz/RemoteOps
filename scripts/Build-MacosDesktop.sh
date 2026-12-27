#!/bin/bash
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$root"
[[ "$(uname -s)" == "Darwin" ]] || { echo '需要在 macOS 上构建人工运维端' >&2; exit 1; }

arch_input="${REMOTEOPS_MACOS_ARCH:-$(uname -m)}"
case "$arch_input" in
    arm64|aarch64)
        clang_arch="arm64"
        rust_target="aarch64-apple-darwin"
        dotnet_rid="osx-arm64"
        arch_tag="arm64"
        ;;
    x86_64|x64)
        clang_arch="x86_64"
        rust_target="x86_64-apple-darwin"
        dotnet_rid="osx-x64"
        arch_tag="x64"
        ;;
    *)
        echo "不支持的 macOS 架构：${arch_input}（支持 arm64 或 x86_64）" >&2
        exit 1
        ;;
esac

dotnet_bin="${DOTNET_BIN:-}"
if [[ -z "$dotnet_bin" ]]; then
    if command -v dotnet >/dev/null 2>&1; then
        dotnet_bin="$(command -v dotnet)"
    elif [[ -x "$HOME/.dotnet/dotnet" ]]; then
        dotnet_bin="$HOME/.dotnet/dotnet"
    else
        echo '未找到 dotnet CLI，请先安装 .NET 10 SDK' >&2
        exit 1
    fi
fi

project="$root/apps/RemoteOps.Desktop/RemoteOps.Desktop.csproj"
version="$(/usr/bin/xmllint --xpath 'string(/Project/PropertyGroup/Version)' "$project")"
build_version="$(/usr/bin/xmllint --xpath 'string(/Project/PropertyGroup/FileVersion)' "$project")"
output="${1:-$root/artifacts/release/$version/desktop}"
mkdir -p "$output"
output="$(cd "$output" && pwd -P)"
product_name="RemoteOps Desktop"
name="${product_name}.app"
archive="RemoteOps-Desktop-macOS-${arch_tag}-${version}.zip"
[[ ! -e "$output/$name" && ! -e "$output/$archive" ]] || { echo '请使用新的输出目录' >&2; exit 1; }
stage="$(mktemp -d "$output/.desktop.XXXXXX")"
trap 'rm -rf "$stage"' EXIT
app="$stage/$name"
bin="$app/Contents/MacOS"
resources="$app/Contents/Resources"
mkdir -p "$bin" "$resources"

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}"
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$root=/remoteops --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo --remap-path-prefix=$HOME=/user"
export CFLAGS="${CFLAGS:-} -ffile-prefix-map=$root=/remoteops -fdebug-prefix-map=$root=/remoteops -ffile-prefix-map=${CARGO_HOME:-$HOME/.cargo}=/cargo -fdebug-prefix-map=${CARGO_HOME:-$HOME/.cargo}=/cargo -ffile-prefix-map=$HOME=/user -fdebug-prefix-map=$HOME=/user"
export CXXFLAGS="${CXXFLAGS:-} $CFLAGS"

if command -v rustup >/dev/null 2>&1; then
    rustup target add "$rust_target"
fi
cargo build --locked --release --target "$rust_target" -p remoteops-human-controller
target_dir="$(cargo metadata --no-deps --locked --format-version 1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"

"$dotnet_bin" publish "$project" -c Release -r "$dotnet_rid" --self-contained true \
    -p:DebugSymbols=false -p:DebugType=None -o "$bin"
find "$bin" -type f -name '*.pdb' -delete

install -m 755 "$target_dir/$rust_target/release/libremoteops_human_controller.dylib" "$bin/"
install_name_tool -id @rpath/libremoteops_human_controller.dylib "$bin/libremoteops_human_controller.dylib"
xcrun clang++ -std=c++17 -fobjc-arc -dynamiclib -arch "$clang_arch" \
    -mmacosx-version-min="$MACOSX_DEPLOYMENT_TARGET" \
    -install_name @rpath/libremoteops_view_decoder.dylib apps/RemoteOps.Desktop/native/decoder.mm \
    -framework Foundation -framework VideoToolbox -framework CoreMedia -framework CoreVideo \
    -o "$bin/libremoteops_view_decoder.dylib"
strip -x "$bin/libremoteops_human_controller.dylib" "$bin/libremoteops_view_decoder.dylib"

lipo -archs "$bin/RemoteOps.Desktop" | grep -qw "$clang_arch"
lipo -archs "$bin/libremoteops_human_controller.dylib" | grep -qw "$clang_arch"
lipo -archs "$bin/libremoteops_view_decoder.dylib" | grep -qw "$clang_arch"

iconset="$stage/RemoteOps.iconset"
mkdir "$iconset"
icon_source="$root/assets/brand/remoteops-desktop-macos.png"
for size in 16 32 128 256 512; do
    for scale in 1 2; do
        px="$((size * scale))"
        suffix=""
        if [[ "$scale" == 2 ]]; then suffix="@2x"; fi
        sips -z "$px" "$px" "$icon_source" \
            --out "$iconset/icon_${size}x${size}${suffix}.png" >/dev/null
    done
done
iconutil -c icns "$iconset" -o "$resources/RemoteOps.icns"

plist="$app/Contents/Info.plist"
plutil -create xml1 "$plist"
plutil -insert CFBundleIdentifier -string 'com.remoteops.desktop' "$plist"
plutil -insert CFBundleExecutable -string 'RemoteOps.Desktop' "$plist"
plutil -insert CFBundleDisplayName -string "$product_name" "$plist"
plutil -insert CFBundleName -string "$product_name" "$plist"
plutil -insert CFBundleIconFile -string 'RemoteOps.icns' "$plist"
plutil -insert CFBundlePackageType -string 'APPL' "$plist"
plutil -insert CFBundleShortVersionString -string "${version%%-*}" "$plist"
plutil -insert CFBundleVersion -string "${build_version#0.}" "$plist"
plutil -insert LSMinimumSystemVersion -string "$MACOSX_DEPLOYMENT_TARGET" "$plist"
plutil -insert NSHighResolutionCapable -bool YES "$plist"

if command -v pwsh >/dev/null 2>&1; then
    pwsh -NoProfile -File "$root/scripts/New-ThirdPartyNotices.ps1" -OutputDirectory "$resources"
else
    cp LICENSE "$resources/"
fi

sign_identity="${MACOS_SIGN_IDENTITY:--}"
if [[ "$sign_identity" == "-" ]]; then
    codesign --force --deep --sign - "$app"
else
    codesign --force --deep --options runtime --timestamp --sign "$sign_identity" "$app"
fi
codesign --verify --deep --strict "$app"

ditto -c -k --sequesterRsrc --keepParent "$app" "$stage/$archive"
if [[ "$sign_identity" != "-" && -n "${MACOS_NOTARY_PROFILE:-}" ]]; then
    xcrun notarytool submit "$stage/$archive" --keychain-profile "$MACOS_NOTARY_PROFILE" --wait
    xcrun stapler staple "$app"
    rm -f "$stage/$archive"
    ditto -c -k --sequesterRsrc --keepParent "$app" "$stage/$archive"
fi

mv "$app" "$stage/$archive" "$output/"
shasum -a 256 "$output/$archive"
echo "macOS 人工运维端安装包：${output}/${archive}"
