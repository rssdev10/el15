#!/bin/bash
# Build EL15.app, and optionally EL15.dmg, for macOS.
set -euo pipefail

usage() {
    cat <<'USAGE'
Usage: create_app_bundle.sh [options]

  --release            Build with optimizations (default: debug)
  --dmg                Also create EL15.dmg
  --binary-path FILE   Package this binary instead of building one for this Mac
  --output-dir DIR     Where to put the result (default: dist)
  --version VERSION    Version shown by macOS (default: from Cargo.toml)
  -h, --help           Show this help

Example:
  ./packaging/macos/create_app_bundle.sh --release --dmg
USAGE
}

fail() { echo "error: $*" >&2; exit 1; }

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
APP_NAME="EL15"
IDENTIFIER="org.el15.controller"
# The oldest macOS for Apple Silicon. release.yml builds with the same value.
export MACOSX_DEPLOYMENT_TARGET="11.0"

CREATE_DMG=false
PROFILE="debug"
BINARY_PATH=""
OUTPUT_DIR="$PROJECT_ROOT/dist"
VERSION=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --dmg) CREATE_DMG=true; shift;;
        --release) PROFILE="release"; shift;;
        --binary-path|--output-dir|--version)
            [[ $# -ge 2 ]] || fail "$1 needs a value"
            case "$1" in
                --binary-path) BINARY_PATH="$2";;
                --output-dir) OUTPUT_DIR="$2";;
                --version) VERSION="$2";;
            esac
            shift 2;;
        -h|--help) usage; exit 0;;
        *) echo "Unknown option: $1" >&2; usage >&2; exit 1;;
    esac
done

[[ "$(uname)" == Darwin ]] || fail "this script runs on macOS only"

if [[ -z "$VERSION" ]]; then
    VERSION="$(awk -F'"' '/^\[/ { p = ($0 == "[workspace.package]") } p && /^version *=/ { print $2; exit }' "$PROJECT_ROOT/Cargo.toml")"
fi
# macOS accepts only numbers here: the tag v0.1.5-beta becomes 0.1.5.
VERSION="${VERSION#v}"
VERSION="${VERSION%%[!0-9.]*}"
[[ "$VERSION" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]] || fail "the version must look like 1.2.3"

WORK_DIR="$(mktemp -d -t el15-package)"
trap 'rm -rf "$WORK_DIR"' EXIT

if [[ -z "$BINARY_PATH" ]]; then
    TARGET_DIR="${CARGO_TARGET_DIR:-$PROJECT_ROOT/target}"
    BUILD=(cargo build --locked --manifest-path "$PROJECT_ROOT/Cargo.toml" --target-dir "$TARGET_DIR" -p el15-app)
    [[ "$PROFILE" == release ]] && BUILD+=(--release)
    "${BUILD[@]}"
    BINARY_PATH="$TARGET_DIR/$PROFILE/el15"
fi
[[ -f "$BINARY_PATH" ]] || fail "binary not found: $BINARY_PATH"

# A library from Homebrew exists only on the Mac that built the app.
if otool -L "$BINARY_PATH" | grep -E '^[[:space:]]+(/opt/|/usr/local/)' >&2; then
    fail "the binary needs the libraries above, so it would not start on another Mac"
fi

mkdir -p "$OUTPUT_DIR"
APP_DIR="$OUTPUT_DIR/$APP_NAME.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
install -m 755 "$BINARY_PATH" "$APP_DIR/Contents/MacOS/el15"
install -m 644 "$PROJECT_ROOT/img/icon_el15.icns" "$APP_DIR/Contents/Resources/AppIcon.icns"
sed \
    -e "s|__APP_NAME__|$APP_NAME|g" \
    -e "s|__IDENTIFIER__|$IDENTIFIER|g" \
    -e "s|__VERSION__|$VERSION|g" \
    -e "s|__MIN_MACOS__|$MACOSX_DEPLOYMENT_TARGET|g" \
    "$SCRIPT_DIR/Info.plist.template" > "$APP_DIR/Contents/Info.plist"
plutil -lint -s "$APP_DIR/Contents/Info.plist"

# An ad-hoc signature: it names no developer, so macOS still asks the user to confirm the first
# launch, but without it a downloaded app is reported as damaged on Apple Silicon.
codesign --force --sign - "$APP_DIR"
codesign --verify --strict "$APP_DIR"
echo "App:  $APP_DIR ($VERSION, $(lipo -archs "$APP_DIR/Contents/MacOS/el15"))"

if [[ "$CREATE_DMG" == true ]]; then
    # The window shows the app next to a link to Applications, to drag it there.
    STAGE="$WORK_DIR/dmg"
    mkdir "$STAGE"
    ditto "$APP_DIR" "$STAGE/$APP_NAME.app"
    ln -s /Applications "$STAGE/Applications"
    cp "$SCRIPT_DIR/README-unsigned.txt" "$STAGE/Read me first.txt"
    # ULMO (LZMA, macOS 10.15 or newer) is about 30% smaller than the usual UDZO.
    hdiutil create -quiet -volname "$APP_NAME" -srcfolder "$STAGE" -ov -format ULMO "$OUTPUT_DIR/$APP_NAME.dmg"
    echo "DMG:  $OUTPUT_DIR/$APP_NAME.dmg"
fi
