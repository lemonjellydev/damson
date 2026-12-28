#!/bin/sh
# Assemble and ad hoc sign a local build from the repository root.
set -eu
export PATH=/usr/bin:/bin LC_ALL=C

fail() {
    echo "$1" >&2
    exit 1
}

[ "$#" -eq 4 ] || fail "Usage: sh desktop/macos/bundle.sh identifier damson service output-directory"
identifier=$1
case "$identifier" in
    *[!A-Za-z0-9.-]*|[-.]*|*[-.]|*..*) fail "Invalid bundle identifier" ;;
    *.*) ;;
    *) fail "Use a reverse DNS bundle identifier" ;;
esac
lower=$(awk -v id="$identifier" 'BEGIN { print tolower(id) }')
case "$lower" in
    org.damson.picturedecoder|org.damson.clippreview|org.damson.clipplayer)
        fail "The app and its services need different identifiers" ;;
esac
main=$2
helper=$3
minimum=$(plutil -extract LSMinimumSystemVersion raw -expect string -o - desktop/macos/Info.plist)
for binary in "$main" "$helper"; do
    case "$binary" in
        /*) ;;
        *) fail "Supply absolute executable paths" ;;
    esac
    [ -f "$binary" ] && [ -x "$binary" ] || fail "Missing executable"
    # Finder checks only the property list, so it has to match the code.
    target=$(otool -l "$binary" | awk '$1 == "minos" { print $2 }' | sort -u)
    [ "$target" = "$minimum" ] || fail "Build both executables for macOS $minimum"
done
case "$4" in
    /*) ;;
    *) fail "Supply an absolute output directory" ;;
esac

version=$(awk -F '"' '/^version = "/ { print $2 }' desktop/Cargo.toml)
case "$version" in
    ''|*[!0-9.]*|.*|*.|*..*) fail "Expected a numeric version in desktop/Cargo.toml" ;;
esac

destination="$4/Damson.app"
[ ! -e "$destination" ] && [ ! -L "$destination" ] || fail "Damson.app already exists"

# Build beside the destination so the final rename stays on one volume.
stage=$(mktemp -d "$4/.damson.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
trap 'exit 1' HUP INT TERM
app="$stage/Damson.app"
contents="$app/Contents"
mkdir -p "$contents/MacOS" "$contents/Resources" "$contents/XPCServices"
install -m 755 "$main" "$contents/MacOS/damson"
install -m 644 desktop/logo/damson.icns LICENSE NOTICE.md desktop/fonts/OFL-Scada.txt "$contents/Resources"
plist="$contents/Info.plist"
install -m 644 desktop/macos/Info.plist "$plist"
plutil -insert CFBundleIdentifier -string "$identifier" "$plist"
plutil -insert CFBundleShortVersionString -string "$version" "$plist"
plutil -insert CFBundleVersion -string "$version" "$plist"
plutil -lint "$plist"

bundle_service() {
    service="$contents/XPCServices/org.damson.$1.xpc"
    mkdir -p "$service/Contents/MacOS"
    install -m 755 "$helper" "$service/Contents/MacOS/damson-picture-service"
    install -m 644 "desktop/preview/$2.plist" "$service/Contents/Info.plist"
    codesign --force --sign - --timestamp=none --entitlements desktop/preview/preview.entitlements "$service"
    codesign -d --entitlements - --xml "$service" > "$stage/entitlements.plist"
    sandbox=$(plutil -extract 'com\.apple\.security\.app-sandbox' raw -expect bool -o - "$stage/entitlements.plist")
    [ "$sandbox" = true ] || fail "Missing App Sandbox entitlement for $1"
}

bundle_service PictureDecoder Info
bundle_service ClipPreview ClipPreview
bundle_service ClipPlayer ClipPlayer
codesign --force --sign - --timestamp=none "$app"
codesign --verify --deep --strict "$app"
mv -n "$app" "$4/"
[ ! -e "$app" ] || fail "Damson.app already exists"
