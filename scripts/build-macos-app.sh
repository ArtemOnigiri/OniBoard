#!/bin/sh
# Builds Board.app, a signed macOS application bundle with the Board icon.
#
#   scripts/build-macos-app.sh            build target/macos/Board.app
#   scripts/build-macos-app.sh --install  also copy it to /Applications
#
# BOARD_SIGN_IDENTITY picks the code signing certificate, as in run-signed-macos.sh.
# Without that certificate, or with BOARD_SIGN_IDENTITY=-, the app gets an ad hoc signature.
# BOARD_INSTALL_DIR changes where --install puts the app.
set -eu

if [ "$(uname -s)" != Darwin ]; then
    printf '%s\n' 'Board.app can only be built on macOS.' >&2
    exit 1
fi

install=false
case "${1:-}" in
    '') ;;
    --install) install=true ;;
    *)
        printf 'Unknown option: %s\nUsage: %s [--install]\n' "$1" "$0" >&2
        exit 1
        ;;
esac

default_identity='Board Local Signing'
identity=${BOARD_SIGN_IDENTITY:-$default_identity}
if [ -z "${BOARD_SIGN_IDENTITY:-}" ] &&
    ! security find-identity -p codesigning | grep -qF "\"$default_identity\""; then
    identity=-
fi
if [ "$identity" = "-" ]; then
    printf '%s\n' \
        'Signing Board.app ad hoc. The signature changes on every rebuild, so macOS asks again' \
        'for Keychain and microphone access. Add a "Board Local Signing" certificate to avoid that.' >&2
fi

bundle_id=org.board.app
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
target="$root/target"
cargo build --locked --release --bin board --target-dir "$target"

version=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -n 1)
out_dir="$target/macos"
mkdir -p "$out_dir"
staging=$(mktemp -d "$out_dir/.build.XXXXXXXX")
trap 'rm -rf "$staging"' EXIT

app="$staging/Board.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$target/release/board" "$app/Contents/MacOS/board"

# The bundle's Info.plist starts from the one embedded in the executable, so the bundle
# identifier and privacy descriptions stay the same whichever way Board is launched.
plist="$app/Contents/Info.plist"
cp Info.plist "$plist"
plist_set() {
    /usr/libexec/PlistBuddy -c "Delete :$1" "$plist" >/dev/null 2>&1 || true
    /usr/libexec/PlistBuddy -c "Add :$1 $2 $3" "$plist"
}
plist_set CFBundleDisplayName string Board
plist_set CFBundleExecutable string board
plist_set CFBundleIconFile string AppIcon
plist_set CFBundleInfoDictionaryVersion string 6.0
plist_set CFBundlePackageType string APPL
plist_set CFBundleShortVersionString string "$version"
plist_set CFBundleVersion string "$version"
plist_set LSApplicationCategoryType string public.app-category.graphics-design
plist_set NSHighResolutionCapable bool true
plutil -lint "$plist" >/dev/null

# macOS stretches non-square icons, and Dock icons keep a margin around the artwork:
# fit the artwork into 824 px and centre it on a transparent 1024 px square.
iconset="$staging/AppIcon.iconset"
mkdir -p "$iconset"
sips -Z 824 assets/etc/icon.png --out "$staging/icon-fit.png" >/dev/null
sips --padToHeightWidth 1024 1024 "$staging/icon-fit.png" --out "$staging/icon-1024.png" >/dev/null
for size in 16 32 128 256 512; do
    double=$((size * 2))
    sips -z "$size" "$size" "$staging/icon-1024.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
    sips -z "$double" "$double" "$staging/icon-1024.png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil --convert icns --output "$app/Contents/Resources/AppIcon.icns" "$iconset"

# Keychain items and the microphone permission are tied to this signature, so with a certificate
# every build is signed with the same certificate and identifier.
if ! codesign --force --sign "$identity" --identifier "$bundle_id" --timestamp=none "$app"; then
    printf 'Board.app could not be signed with "%s". Set BOARD_SIGN_IDENTITY to a code signing certificate in Keychain.\n' "$identity" >&2
    exit 1
fi
codesign --verify --strict --deep "$app"

# Replace an existing Board.app only if it is ours.
replace_app() {
    from=$1
    to=$2
    if [ -e "$to" ]; then
        existing_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$to/Contents/Info.plist" 2>/dev/null || true)
        if [ "$existing_id" != "$bundle_id" ]; then
            printf '%s already exists and is not Board. Move it away and try again.\n' "$to" >&2
            exit 1
        fi
        rm -rf "$to"
    fi
    ditto "$from" "$to"
}

result="$out_dir/Board.app"
replace_app "$app" "$result"
rm -rf "$staging"
trap - EXIT

# Let Finder and the Dock pick up the new icon.
touch "$result"
printf '%s\n' "$result"

if [ "$install" = true ]; then
    install_dir=${BOARD_INSTALL_DIR:-/Applications}
    mkdir -p "$install_dir"
    replace_app "$result" "$install_dir/Board.app"
    touch "$install_dir/Board.app"
    printf 'Installed %s\n' "$install_dir/Board.app"
fi
