#!/bin/sh
set -eu

if [ "$(uname -s)" != Darwin ]; then
    printf '%s\n' 'Board signing is available on macOS.' >&2
    exit 1
fi

identity=${BOARD_SIGN_IDENTITY:-Board Local Signing}
if [ "$identity" = "-" ]; then
    printf '%s\n' 'Choose a certificate for BOARD_SIGN_IDENTITY. Ad hoc signatures change on rebuild.' >&2
    exit 1
fi

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
target="$root/target"
cargo build --locked --release --bin board --target-dir "$target"

signed_dir="$target/signed-macos"
mkdir -p "$signed_dir"
staging=$(mktemp -d "$signed_dir/.build.XXXXXXXX")
trap 'rm -f "$staging/board"; rmdir "$staging"' EXIT
cp "$target/release/board" "$staging/board"

# Publish a new executable only after signing it with the same identifier as previous builds.
if ! codesign --force --sign "$identity" --identifier org.board.app --timestamp=none "$staging/board"; then
    printf 'Board could not be signed with "%s". Set BOARD_SIGN_IDENTITY to a code signing certificate in Keychain.\n' "$identity" >&2
    exit 1
fi
codesign --verify --strict "$staging/board"
binary="$signed_dir/board"
mv -f "$staging/board" "$binary"
rmdir "$staging"
trap - EXIT

if [ "${1:-}" = "--build-only" ]; then
    printf '%s\n' "$binary"
    exit 0
fi
exec "$binary" "$@"
