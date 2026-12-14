#!/bin/sh
# 本機使用。預設建立最佳化版本，開發時可加 --debug。
set -eu
cd "$(dirname "$0")"
if [ "$(uname -s)" != Darwin ]; then
    echo "請在 Mac 上執行。" >&2
    exit 1
fi
case "${1-}" in
    --debug) profile=debug; set -- ;;
    "") profile=release; set -- --release ;;
    --check-signing) profile=check; set -- ;;
    --install) profile=install; set -- ;;
    *) echo "用法：./build-mac.sh [--debug | --check-signing | --install]" >&2; exit 2 ;;
esac

mkdir -p target/macos
dest=target/macos/OpenUUYC.app

# Replacing an executable while its process is still alive can leave replayd
# unable to identify that client on the next ScreenCaptureKit request.
require_stopped() {
    [ -e "$1" ] || return 0
    binary_path="$1/Contents/MacOS/OpenUUYC"
    test -f "$binary_path"
    if output=$(lsof -nP -a -d txt -t "$binary_path" 2>&1); then
        echo "$1 仍在執行，已取消更新。請等遠端連線結束，從選單列完整結束程式後再試。" >&2
        exit 1
    else
        # lsof returns 1 without output when no process has the file open.
        if [ "$?" -ne 1 ] || [ -n "$output" ]; then
            echo "無法確認 $1 是否已結束，已取消更新。" >&2
            exit 1
        fi
    fi
}

if [ "$profile" = install ]; then
    installed="$HOME/Applications/OpenUUYC.app"
    require_stopped "$installed"
    codesign --verify --deep --strict "$dest"
    if [ -e "$installed" ]; then
        requirement=$(codesign -d -r- "$installed" 2>&1 | sed -n 's/^designated => //p')
        test -n "$requirement"
        codesign --verify --deep --strict -R="$requirement" "$dest"
    fi
    mkdir -p "$HOME/Applications"
    stage=$(mktemp -d "$HOME/Applications/.openuuyc.XXXXXXXX")
    trap 'rm -rf "$stage"' EXIT
    ditto "$dest" "$stage/OpenUUYC.app"
    codesign --verify --deep --strict "$stage/OpenUUYC.app"
    require_stopped "$installed"
    if [ -e "$installed" ]; then
        xcrun swift -e 'import Darwin
            let args = CommandLine.arguments
            if renamex_np(args[1], args[2], UInt32(RENAME_SWAP)) != 0 {
                perror("OpenUUYC"); exit(1)
            }' "$stage/OpenUUYC.app" "$installed"
    else
        mv "$stage/OpenUUYC.app" "$installed"
    fi
    echo "已安裝 $installed"
    exit 0
fi

stage=$(mktemp -d target/macos/.stage.XXXXXXXX)
trap 'rm -rf "$stage"' EXIT

# Ad hoc identities are tied to one binary's hash. Prefer the same public
# certificate as the previous build, including after cargo clean.
identity="${MAC_SIGN_IDENTITY:-}"
if [ -z "$identity" ]; then
    for previous in "$dest" "$HOME/Applications/OpenUUYC.app"; do
        [ -d "$previous" ] || continue
        codesign -d --extract-certificates="$stage/cert-" "$previous" 2>/dev/null
        if [ -s "$stage/cert-0" ]; then
            identity=$(shasum -a 1 "$stage/cert-0" | awk '{print toupper($1)}')
            break
        fi
    done
fi
if [ -z "$identity" ]; then
    entries=$(security find-identity -v -p codesigning)
    identity=$(printf '%s\n' "$entries" | awk '
        $1 ~ /^[0-9]+\)$/ && /"Apple Development:/ { found[$2] = 1 }
        END {
            for (id in found) { count++; selected = id }
            if (count > 1) exit 1
            print count ? selected : "-"
        }
    ') || {
        echo "找到多張 Apple Development 憑證，請以 MAC_SIGN_IDENTITY 指定憑證指紋。" >&2
        exit 1
    }
fi
if [ "$identity" = - ]; then
    echo "使用臨時簽章。重編後，macOS 可能再次針對每筆鑰匙圈項目要求授權。" >&2
    if [ "$profile" = check ]; then exit 1; fi
else
    if ! security find-identity -v -p codesigning | grep -Fiq -- "$identity"; then
        echo "找不到原有的簽署身分，請在 Xcode 確認憑證和私密金鑰，或用 MAC_SIGN_IDENTITY 指定新憑證。" >&2
        exit 1
    fi
    echo "已找到固定的程式碼簽署身分。"
    if [ "$profile" = check ]; then exit 0; fi
fi
export MACOSX_DEPLOYMENT_TARGET=13.0
cargo build --locked --bin OpenUUYC "$@"
binary="target/$profile/OpenUUYC"
version=$("$binary" --version | awk 'NR == 1 { print $2 }')
test -n "$version"

app="$stage/OpenUUYC.app"
contents="$app/Contents"
resources="$contents/Resources"
icons="$stage/OpenUUYC.iconset"
mkdir -p "$contents/MacOS" "$resources" "$icons"
install -m 755 "$binary" "$contents/MacOS/OpenUUYC"
install -m 644 packaging/macos/Info.plist "$contents/Info.plist"
plutil -replace CFBundleShortVersionString -string "$version" "$contents/Info.plist"
plutil -replace CFBundleVersion -string "${version%%-*}" "$contents/Info.plist"
plutil -lint "$contents/Info.plist"
cp LICENSE THIRD_PARTY_NOTICES "$resources/"
cp -R assets/licenses "$resources/"
for n in 16 32 128 256 512; do
    sips -z "$n" "$n" assets/icon.png --out "$icons/icon_${n}x${n}.png" >/dev/null
    sips -z "$((n * 2))" "$((n * 2))" assets/icon.png --out "$icons/icon_${n}x${n}@2x.png" >/dev/null
done
iconutil -c icns "$icons" -o "$resources/OpenUUYC.icns"
codesign --force --sign "$identity" --timestamp=none "$app"
codesign --verify --strict --verbose=2 "$app"

if [ -e "$dest" ]; then
    require_stopped "$dest"
    mv "$dest" "$stage/previous.app"
fi
if ! mv "$app" "$dest"; then
    if [ -d "$stage/previous.app" ]; then mv "$stage/previous.app" "$dest"; fi
    exit 1
fi
echo "已建立 $dest"
