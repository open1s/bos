#!/usr/bin/env bash
# Build /Applications/BSH.app (or any --dest) around a built binary.
#
# Why this exists: copying a fresh target/release/bsh over
# BSH.app/Contents/MacOS/bsh leaves the bundle's old
# Contents/_CodeSignature/CodeResources in place. That seal describes the
# previous executable and version, so macOS refuses the app with
# "The application "BSH" can't be opened." and codesign reports
#
#   BSH.app: code has no resources but signature indicates they must be present
#
# Replacing the executable alone is never enough: the whole bundle has to be
# re-sealed (and the Info.plist rewritten) every time the binary changes. This
# script assembles the bundle from scratch, signs it, verifies it, then swaps
# it into place.
#
# Usage:
#   scripts/install-macos-app.sh [--binary target/release/bsh]
#                                [--dest /Applications/BSH.app]
#                                [--version X.Y.Z]
#                                [--keep-previous]
#
# Environment:
#   APPLE_SIGNING_IDENTITY   "Developer ID Application: ..." identity; when
#                            empty the bundle is ad-hoc signed, which is what a
#                            locally built binary can carry.

set -euo pipefail

usage() {
  sed -n '3,26p' "${BASH_SOURCE[0]}" | sed 's/^#\{0,1\} \{0,1\}//'
}

die() {
  printf 'install-macos-app: error: %s\n' "$*" >&2
  exit 1
}

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
binary=""
dest="/Applications/BSH.app"
version=""
keep_previous=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary) binary="${2:-}"; shift 2 ;;
    --dest) dest="${2:-}"; shift 2 ;;
    --version) version="${2:-}"; shift 2 ;;
    --keep-previous) keep_previous=true; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

[[ -n "$binary" ]] || binary="$root/target/release/bsh"

if [[ -z "$version" ]]; then
  version="$(
    sed -n '/^\[workspace\.package\]/,/^\[/p' "$root/Cargo.toml" \
      | sed -n 's/^version = "\(.*\)"$/\1/p' \
      | head -n 1
  )"
fi
[[ -n "$version" ]] || die "no workspace.package.version in Cargo.toml; pass --version"

[[ -f "$binary" ]] || die "binary not found: $binary (run: cargo build --release -p bsh)"

icon="$root/crates/bsh/src/assets/bos-harness-icon.icns"
entitlements="$root/installer/bsh.entitlements"
[[ -f "$icon" ]] || die "icon not found: $icon"

for tool in codesign ditto plutil; do
  command -v "$tool" >/dev/null 2>&1 || die "required tool missing: $tool"
done

# A prerelease or build-metadata suffix cannot live in CFBundleShortVersionString.
core_version="${version%%[-+]*}"

# Stage beside the destination so the final move stays on one filesystem.
dest_dir="$(cd "$(dirname "$dest")" && pwd)"
staged="$dest_dir/.BSH.app.install.$$"
trap 'rm -rf "$staged"' EXIT

rm -rf "$staged"
mkdir -p "$staged/Contents/MacOS" "$staged/Contents/Resources"
install -m 755 "$binary" "$staged/Contents/MacOS/bsh"
install -m 644 "$icon" "$staged/Contents/Resources/bos-harness-icon.icns"

cat > "$staged/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>BSH</string>
  <key>CFBundleDisplayName</key><string>BOS Harness</string>
  <key>CFBundleExecutable</key><string>bsh</string>
  <key>CFBundleIdentifier</key><string>com.bos.bsh</string>
  <key>CFBundleIconFile</key><string>bos-harness-icon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleShortVersionString</key><string>$core_version</string>
  <key>CFBundleVersion</key><string>$core_version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSHumanReadableCopyright</key><string>Copyright © 2026 open1s</string>
</dict>
</plist>
PLIST

plutil -lint "$staged/Contents/Info.plist" >/dev/null

# Sign the assembled bundle, never the bare executable: the seal records the
# executable hash plus Info.plist and Resources, so it must be written last.
identity="${APPLE_SIGNING_IDENTITY:-}"
if [[ -n "$identity" ]]; then
  [[ -f "$entitlements" ]] || die "entitlements not found: $entitlements"
  codesign --force --timestamp --options runtime \
    --entitlements "$entitlements" \
    --sign "$identity" "$staged"
else
  codesign --force --sign - "$staged"
fi
codesign --verify --deep --strict --verbose=2 "$staged"

# Swap: a running BSH keeps its own inode, so parking the old bundle first is
# safe. It is then discarded unless --keep-previous is passed: a second copy in
# /Applications carries the same bundle identifier, and Launch Services can
# resolve "open -a BSH" to whichever copy it indexed last - usually the stale,
# failing one.
if [[ -e "$dest" ]]; then
  rm -rf "$dest.previous"
  mv "$dest" "$dest.previous"
fi
ditto "$staged" "$dest"

codesign --verify --deep --strict "$dest"

if [[ -e "$dest.previous" ]]; then
  if [[ "$keep_previous" == true ]]; then
    echo "install-macos-app: kept previous bundle at $dest.previous"
  else
    rm -rf "$dest.previous"
  fi
fi

lsregister="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
if [[ -x "$lsregister" ]]; then
  "$lsregister" -f "$dest"
fi

printf 'install-macos-app: installed BSH %s at %s\n' "$version" "$dest"
printf 'install-macos-app: signed with %s\n' "${identity:-an ad-hoc identity}"
