#!/bin/sh
# Publish locally built Daemons as a GitHub pre-release that install.sh downloads (ADR-0019,
# D8). No CI: everything is built and checked here; GitHub only hosts the files.
#
#   scripts/publish-release.sh [--dry-run]
#
# Inputs: the version in src-tauri/Cargo.toml and `--profile release-daemon` builds in
# src-tauri/target/<triple>/release-daemon/xshelld. The build for this machine's own triple is
# required; other triples (aarch64-unknown-linux-musl, Darwin) are published when built. Every version is published once: give each pre-release
# its own semver version (for example 1.6.0-rjw.3).
#
# Checks before anything is published (S4 C9):
# - the working tree is clean, and its commit exists on the release repository;
# - each build is statically linked, its build stamp names exactly that commit (not dirty),
#   and the one for this machine reports the version and commit when it runs;
# - install.sh is pinned to v<version>;
# - no release v<version> exists, and no tag v<version> points at another commit (never
#   --clobber).
# - each Daemon is built against the release key, and every payload's signature verifies.
# Then the release is created as a pre-release whose tag targets that exact commit, with
# xshelld-<triple>, xshelld-<triple>.sha256, install.sh and a .sig for each payload.
#
# Windows (optional, xshell#137): when $XSHELL_PUBLISH_WINDOWS_DIR (default
# src-tauri/target/windows-release) holds the output of `xshell-meta/bin/windows-build --nsis`
# (xshell-windows-x86_64-setup.exe, the NSIS installer, with xshell.exe, xshelld.exe and the
# BUILD receipt), the installer with its .sha256 and .sig, scripts/install.ps1 and the bare
# Daemon as xshelld-x86_64-pc-windows-msvc.exe with its .sha256 and .sig (what a Windows Daemon
# and a saved SSH route download) are published too, and latest.json gets the entries
# windows-x86_64 and windows-x86_64-nsis (URL $XSHELL_PUBLISH_GET_URL/release/v<version>/
# xshell-windows-x86_64-setup.exe). No zip: a directory holding one is refused. Checked first:
# the receipt is a release build (mode=release, test_key=no) of exactly this commit and
# version; the installer matches the receipt's setup_sha256 and xshell.exe the SHA-256 of the
# xshell.exe it was bundled from; xshelld.exe is the Daemon the receipt lists as embedded in
# xshell.exe, its --version (recorded on the VM) names this version, the clean commit and the
# release key, and both binaries contain the release public key; install.ps1 is pinned to
# v<version>.
#
# Linux Desktop (required, ADR-0022 slice 3): $XSHELL_PUBLISH_APPIMAGE_DIR (default
# src-tauri/target/appimage) holds the output of xshell-meta/bin/appimage-build
# (xshell-x86_64.AppImage and its BUILD receipt). Checked first: the receipt names exactly this
# commit and the AppImage's SHA-256; extracted (--appimage-extract), its AppRun --version
# reports this version, this commit (clean) and the release key id; usr/bin/xshell contains
# the published Linux x86_64 Daemon's bytes. Published: the AppImage, its .sha256 and .sig
# (signed with --app-version, which requireSignedVersion checks), the icon xshell-128.png, and,
# after everything else, latest.json (the Tauri updater's manifest: version, notes, pub_date,
# platforms linux-x86_64 and linux-x86_64-appimage with the .sig text and the URL
# $XSHELL_PUBLISH_GET_URL/release/v<version>/xshell-x86_64.AppImage, default get.xshell.sh).
#
# Signatures (ADR-0022, D16): every payload (Daemons, the Windows installer and Daemon, install.sh,
# install.ps1) gets a <file>.sig made with the update signing key, and each .sig is verified
# against the real public key before anything is published; the .sha256 files are not signed.
# The private key is loaded only in the subshell that runs `tauri signer sign`. A Daemon must be
# built against the real key: the one for this machine must report its key id as `updateKey`
# in `--version`, the others must contain the public key. install.sh and install.ps1 still
# check only the SHA-256 (a shell has no minisign).
#
# Environment (tests): XSHELL_PUBLISH_REPO (default Lesani/xshell), XSHELL_PUBLISH_ROOT (the
# checkout, default this script's parent), XSHELL_PUBLISH_STAMP (the build-stamp checker:
# a command taking <binary> <expected display>; default the build_stamp example),
# XSHELL_PUBLISH_SIGN (a command taking <file> <version> that writes <file>.sig; default
# `tauri signer sign` with $XSHELL_PUBLISH_KEY_FILE, default
# ~/.config/xshell/updater-signing.properties), XSHELL_PUBLISH_VERIFY (a command taking
# <public key> <file> <file.sig>, exit 0 only when valid; default the xshell-release verify
# example), XSHELL_PUBLISH_PUBKEY_FILE (default ~/.config/xshell/updater-signing.key.pub).
set -eu

dry=0
case "${1:-}" in
  --dry-run) dry=1 ;;
  "") ;;
  *) echo "usage: $0 [--dry-run]" >&2; exit 2 ;;
esac

root="${XSHELL_PUBLISH_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}"
repo="${XSHELL_PUBLISH_REPO:-Lesani/xshell}"
cd "$root"

fail() { echo "publish-release: $*" >&2; exit 1; }

command -v gh >/dev/null 2>&1 || fail "gh is required"
command -v file >/dev/null 2>&1 || fail "file is required"

version=$(sed -n '/^\[package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' src-tauri/Cargo.toml | head -n 1)
[ -n "$version" ] || fail "no version in src-tauri/Cargo.toml"
tag="v$version"

[ -z "$(git status --porcelain)" ] || fail "the working tree is not clean"
sha=$(git rev-parse HEAD)
short=$(git rev-parse --short=12 HEAD)

pinned=$(sed -n 's/^TAG="\(.*\)"$/\1/p' scripts/install.sh | head -n 1)
[ "$pinned" = "$tag" ] || fail "scripts/install.sh is pinned to $pinned, not $tag"

gh api "repos/$repo/commits/$sha" >/dev/null 2>&1 || fail "commit $sha is not on $repo; push it first"

if gh release view "$tag" --repo "$repo" >/dev/null 2>&1; then
  fail "release $tag exists already; publish a new version"
fi
if existing=$(gh api "repos/$repo/git/ref/tags/$tag" --jq .object.sha 2>/dev/null); then
  [ "$existing" = "$sha" ] || fail "tag $tag exists at $existing, not at $sha"
fi

pubfile="${XSHELL_PUBLISH_PUBKEY_FILE:-$HOME/.config/xshell/updater-signing.key.pub}"
keyfile="${XSHELL_PUBLISH_KEY_FILE:-$HOME/.config/xshell/updater-signing.properties}"
[ -r "$pubfile" ] || fail "no update public key at $pubfile"
pubkey=$(tr -d ' \r\n' < "$pubfile")
# The key id as minisign shows it (the public key's comment): 16 upper-case hex digits.
keyid=$(python3 -I -c 'import base64, sys
lines = base64.b64decode(sys.argv[1], validate=True).decode().splitlines()
raw = base64.b64decode(lines[1], validate=True)
assert len(raw) == 42 and raw[:2] == b"Ed"
print("%016X" % int.from_bytes(raw[2:10], "little"))' "$pubkey" 2>/dev/null) \
  || fail "$pubfile is not a minisign public key"

sign() { # sign <file>: writes <file>.sig
  if [ -n "${XSHELL_PUBLISH_SIGN:-}" ]; then
    $XSHELL_PUBLISH_SIGN "$1" "$version"
  else
    [ -x "$root/node_modules/.bin/tauri" ] || fail "no tauri CLI in $root/node_modules (npm ci)"
    [ -r "$keyfile" ] || fail "no update signing key at $keyfile"
    # Only this subshell ever holds the private key; nothing it prints is kept. Tracing is
    # off in it before the key is loaded or looked at (`sh -x` would print it; amendment 17).
    (
      { set +x; } 2>/dev/null
      set -a
      . "$keyfile" >/dev/null 2>&1 || exit 1
      set +a
      [ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" ] || exit 1
      "$root/node_modules/.bin/tauri" signer sign --app-version "$version" "$1" >/dev/null 2>&1
    )
  fi
}
verify() { # verify <file>: exit 0 only when <file>.sig is a valid signature by the real key
  if [ -n "${XSHELL_PUBLISH_VERIFY:-}" ]; then
    $XSHELL_PUBLISH_VERIFY "$pubkey" "$1" "$1.sig"
  else
    cargo run -q --manifest-path src-tauri/Cargo.toml -p xshell-release --locked \
      --example verify -- "$pubkey" "$1" "$1.sig"
  fi
}

stamp() {
  if [ -n "${XSHELL_PUBLISH_STAMP:-}" ]; then
    $XSHELL_PUBLISH_STAMP "$1" "$2"
  else
    cargo run -q --manifest-path src-tauri/Cargo.toml -p xshell-protocol \
      --no-default-features --locked --example build_stamp -- "$1" "$2"
  fi
}

case "$(uname -s)/$(uname -m)" in
  Linux/x86_64) native=x86_64-unknown-linux-musl ;;
  Linux/aarch64) native=aarch64-unknown-linux-musl ;;
  Darwin/arm64) native=aarch64-apple-darwin ;;
  Darwin/x86_64) native=x86_64-apple-darwin ;;
  *) native= ;;
esac

out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT INT TERM
files=""
for triple in x86_64-unknown-linux-musl aarch64-unknown-linux-musl aarch64-apple-darwin x86_64-apple-darwin; do
  bin="src-tauri/target/$triple/release-daemon/xshelld"
  case "$triple" in
    "$native") [ -f "$bin" ] || fail "missing $bin: cargo build -p xshelld --profile release-daemon --target $triple" ;;
    *) [ -f "$bin" ] || { echo "publish-release: no build for $triple, not published" >&2; continue; } ;;
  esac
  case "$triple" in
    *-linux-musl)
      file -b "$bin" | grep -q "static" || fail "$bin is not statically linked" ;;
  esac
  stamp "$bin" "$short" >/dev/null || fail "$bin is not a build of $short"
  if [ "$triple" = "$native" ]; then
    v=$("$bin" --version) || fail "$bin --version failed"
    case "$v" in *"\"version\":\"$version\""*) ;; *) fail "$bin reports $v, not $version" ;; esac
    case "$v" in *"\"commit\":\"$short\",\"dirty\":null"*) ;; *) fail "$bin reports $v, not commit $short" ;; esac
    got=$(printf '%s' "$v" | sed -n 's/.*"updateKey":"\([^"]*\)".*/\1/p' | tr a-f A-F)
    [ "$got" = "$keyid" ] || fail "$bin is built against update key '${got:-none}', not the release key $keyid"
  else
    # A build for another machine cannot run here: it must at least carry the real public key.
    grep -qF "$pubkey" "$bin" || fail "$bin does not contain the release public key $keyid"
  fi
  cp "$bin" "$out/xshelld-$triple"
  (cd "$out" && sha256sum "xshelld-$triple" > "xshelld-$triple.sha256")
  files="$files $out/xshelld-$triple $out/xshelld-$triple.sha256"
done
cp scripts/install.sh "$out/install.sh"
files="$files $out/install.sh"

windir="${XSHELL_PUBLISH_WINDOWS_DIR:-src-tauri/target/windows-release}"
winsetup=xshell-windows-x86_64-setup.exe
windows=0
receipt_of() { sed -n "s/^$1=//p" "$windir/BUILD" | head -n 1; }
if [ -f "$windir/$winsetup" ]; then
  [ -f "$windir/BUILD" ] || fail "$windir has no BUILD receipt (bin/windows-build writes it)"
  grep -qx "commit=$sha" "$windir/BUILD" || fail "$windir/BUILD is not a build of $sha"
  [ "$(receipt_of mode)" = release ] || fail "$windir/BUILD is not a release build"
  [ "$(receipt_of app_version)" = "$version" ] || fail "$windir/BUILD is version $(receipt_of app_version), not $version"
  [ "$(receipt_of test_key)" = no ] || fail "$windir/BUILD is a build against a test key"
  [ "$(receipt_of setup)" = "$winsetup" ] || fail "$windir/BUILD does not name $winsetup"
  want=$(receipt_of setup_sha256)
  [ -n "$want" ] && [ "$want" = "$(sha256sum "$windir/$winsetup" | cut -d' ' -f1)" ] \
    || fail "$windir/$winsetup does not match its BUILD receipt"
  [ -f "$windir/xshell.exe" ] || fail "$windir has no xshell.exe (the Desktop in the installer)"
  want=$(receipt_of setup_from_xshell_sha256)
  [ -n "$want" ] && [ "$want" = "$(sha256sum "$windir/xshell.exe" | cut -d' ' -f1)" ] \
    || fail "$windir/xshell.exe is not the xshell.exe the installer was bundled from"
  grep -qF "$pubkey" "$windir/xshell.exe" || fail "$windir/xshell.exe does not contain the release public key $keyid"
  windaemon="$windir/xshelld.exe"
  wintriple=x86_64-pc-windows-msvc
  [ -f "$windaemon" ] || fail "$windir has no xshelld.exe (the Windows Daemon of this build)"
  dsha=$(sha256sum "$windaemon" | cut -d' ' -f1)
  # bin/windows-build lists every Daemon it embedded, by SHA-256, after checking that
  # xshell.exe contains it.
  grep -q "^embeds=.*XSHELL_\(WINDOWS_\)\{0,1\}DAEMON_ASSET=$dsha\( \|$\)" "$windir/BUILD" \
    || fail "$windaemon is not the Daemon embedded in this build's xshell.exe (BUILD embeds=)"
  dver=$(receipt_of daemon_version)
  python3 -I -c 'import json, sys
v, version, short, keyid = json.loads(sys.argv[1]), *sys.argv[2:]
b = v.get("build") or {}
sys.exit(0 if v.get("version") == version and b.get("commit") == short and b.get("dirty") is None
         and str(v.get("updateKey", "")).upper() == keyid else 1)' "${dver:-null}" "$version" "$short" "$keyid" 2>/dev/null \
    || fail "$windaemon reports '$dver', not version $version, clean commit $short and key $keyid"
  grep -qF "$pubkey" "$windaemon" || fail "$windaemon does not contain the release public key $keyid"
  winpinned=$(sed -n 's/^ *\$TAG = "\(.*\)"$/\1/p' scripts/install.ps1 | head -n 1)
  [ "$winpinned" = "$tag" ] || fail "scripts/install.ps1 is pinned to $winpinned, not $tag"
  cp "$windir/$winsetup" "$out/$winsetup"
  (cd "$out" && sha256sum "$winsetup" > "$winsetup.sha256")
  cp scripts/install.ps1 "$out/install.ps1"
  cp "$windaemon" "$out/xshelld-$wintriple.exe"
  (cd "$out" && sha256sum "xshelld-$wintriple.exe" > "xshelld-$wintriple.exe.sha256")
  files="$files $out/$winsetup $out/$winsetup.sha256 $out/install.ps1 $out/xshelld-$wintriple.exe $out/xshelld-$wintriple.exe.sha256"
  windows=1
else
  [ ! -f "$windir/xshell-windows-x86_64.zip" ] \
    || fail "$windir holds a Windows zip: the Windows Desktop ships as the installer now (bin/windows-build --nsis)"
  echo "publish-release: no Windows installer in $windir, not published" >&2
fi

appdir="${XSHELL_PUBLISH_APPIMAGE_DIR:-src-tauri/target/appimage}"
appimage="$appdir/xshell-x86_64.AppImage"
[ -f "$appimage" ] || fail "no Linux Desktop at $appimage: xshell-meta/bin/appimage-build . $appdir"
[ -f "$appdir/BUILD" ] || fail "$appdir has no BUILD receipt (bin/appimage-build writes it)"
grep -qx "commit=$sha" "$appdir/BUILD" || fail "$appdir/BUILD is not a build of $sha"
grep -qx "build_dirty=" "$appdir/BUILD" || fail "$appdir/BUILD is a build with uncommitted changes"
want=$(sed -n 's/^appimage_sha256=\([0-9a-f]\{64\}\)$/\1/p' "$appdir/BUILD")
[ -n "$want" ] && [ "$want" = "$(sha256sum "$appimage" | cut -d' ' -f1)" ] || fail "$appimage does not match its BUILD receipt"
floor=$(sed -n 's/^glibc_floor=//p' "$appdir/BUILD")
ax="$out/appimage-extract"
mkdir -p "$ax"
abs_appimage=$(cd "$(dirname "$appimage")" && pwd)/$(basename "$appimage")
(cd "$ax" && APPIMAGE_EXTRACT_AND_RUN=1 "$abs_appimage" --appimage-extract >/dev/null 2>&1) \
  || fail "$appimage cannot be extracted"
[ -x "$ax/squashfs-root/AppRun" ] && [ -f "$ax/squashfs-root/usr/bin/xshell" ] || fail "$appimage has no AppRun or usr/bin/xshell"
v=$("$ax/squashfs-root/AppRun" --version 2>/dev/null) || fail "$appimage --version failed"
python3 -I - "$v" "$version" "$short" "$keyid" <<'EOF' || fail "$appimage reports $v, not version $version, clean commit $short and key $keyid"
import json, sys
v, version, short, keyid = json.loads(sys.argv[1]), *sys.argv[2:]
b = v.get("build") or {}
ok = (v.get("version") == version and b.get("commit") == short and b.get("dirty") is None
      and str(v.get("updateKey", "")).upper() == keyid)
sys.exit(0 if ok else 1)
EOF
linuxd="$out/xshelld-x86_64-unknown-linux-musl"
[ -f "$linuxd" ] || fail "the Linux Desktop needs the x86_64-unknown-linux-musl Daemon in the same release"
python3 -I -c 'import sys
sys.exit(0 if open(sys.argv[2], "rb").read() in open(sys.argv[1], "rb").read() else 1)' \
  "$ax/squashfs-root/usr/bin/xshell" "$linuxd" || fail "$appimage does not embed the published Linux Daemon"
rm -rf "$ax"
cp "$appimage" "$out/xshell-x86_64.AppImage"
(cd "$out" && sha256sum xshell-x86_64.AppImage > xshell-x86_64.AppImage.sha256)
[ -f src-tauri/icons/128x128.png ] || fail "no src-tauri/icons/128x128.png for xshell-128.png"
cp src-tauri/icons/128x128.png "$out/xshell-128.png"
files="$files $out/xshell-x86_64.AppImage $out/xshell-x86_64.AppImage.sha256 $out/xshell-128.png"

# Sign every payload, then check each signature against the real public key.
signed=""
for f in $files; do
  case "$f" in *.sha256|*.png) signed="$signed $f"; continue ;; esac
  rm -f "$f.sig"
  sign "$f" || fail "signing $(basename "$f") failed"
  [ -s "$f.sig" ] || fail "$(basename "$f") is unsigned; refusing to publish it"
  verify "$f" >/dev/null || fail "the signature of $(basename "$f") does not verify against key $keyid"
  signed="$signed $f $f.sig"
done
files=$signed

# The updater's manifest, published last: it names the AppImage, which must be there first.
getbase="${XSHELL_PUBLISH_GET_URL:-https://get.xshell.sh}"
winurl=
[ "$windows" = 1 ] && winurl="${getbase%/}/release/$tag/$winsetup"
python3 -I - "$out/latest.json" "$version" "$short" "${getbase%/}/release/$tag/xshell-x86_64.AppImage" \
  "$out/xshell-x86_64.AppImage.sig" "$winurl" "$out/$winsetup.sig" <<'EOF'
import datetime, json, sys
path, version, short, url, sig, winurl, winsig = sys.argv[1:]
entry = {"signature": open(sig).read(), "url": url}
platforms = {"linux-x86_64": entry, "linux-x86_64-appimage": entry}
if winurl:
    # The Windows Desktop updates itself only from the installer (an installed copy).
    win = {"signature": open(winsig).read(), "url": winurl}
    platforms["windows-x86_64"] = win
    platforms["windows-x86_64-nsis"] = win
json.dump({
    "version": version,
    "notes": f"xshell {version} (commit {short})",
    "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "platforms": platforms,
}, open(path, "w"), indent=2)
EOF

notes="xshell $version (commit $short). Install or update a machine (and, on Linux x86_64 with a
display, the xshell app):

    curl -fsSL https://github.com/$repo/releases/download/$tag/install.sh | sh

The xshell app for Linux (xshell-x86_64.AppImage) needs glibc ${floor:-2.35} or newer: Ubuntu 22.04+,
Debian 12+, Fedora, Arch, openSUSE Tumbleweed/Leap 16; not RHEL 9. It updates itself from
Settings → About."
if [ "$windows" = 1 ]; then
  notes="$notes

Install or update the xshell Desktop on Windows (PowerShell, no administrator rights; it runs
the installer xshell-windows-x86_64-setup.exe, which is not code-signed yet, so Windows may
warn):

    irm https://github.com/$repo/releases/download/$tag/install.ps1 | iex"
fi

if [ "$dry" = 1 ]; then
  echo "would run: gh release create $tag --repo $repo --prerelease --target $sha --title \"xshell $version\"$files"
  echo "then: gh release upload $tag --repo $repo $out/latest.json"
  exit 0
fi
# shellcheck disable=SC2086
gh release create "$tag" --repo "$repo" --prerelease --target "$sha" \
  --title "xshell $version" --notes "$notes" $files
gh release upload "$tag" --repo "$repo" "$out/latest.json"
echo "published $tag ($short) to $repo"
