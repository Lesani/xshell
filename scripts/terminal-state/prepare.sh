#!/usr/bin/env bash
# Provision one target for offline Cargo builds. Run on a build host, not on
# end users' machines. Cross-builds need the target's C toolchain for Cargo.
set -euo pipefail
rev=58deb5fb92503433c9da25047f9e7932b0ef1a2c
target=${1:-$(rustc -vV | awk '/^host:/ {print $2}')}
case $target in
  x86_64-unknown-linux-musl) zig_target=x86_64-linux-musl ;;
  aarch64-unknown-linux-musl) zig_target=aarch64-linux-musl ;;
  x86_64-unknown-linux-gnu) zig_target=x86_64-linux-gnu ;;
  aarch64-unknown-linux-gnu) zig_target=aarch64-linux-gnu ;;
  aarch64-apple-darwin) zig_target=aarch64-macos ;;
  x86_64-apple-darwin) zig_target=x86_64-macos ;;
  x86_64-pc-windows-gnu) zig_target=x86_64-windows-gnu ;;
  x86_64-pc-windows-msvc) zig_target=x86_64-windows-msvc ;;
  *) echo "Unsupported Rust target: $target" >&2; exit 1 ;;
esac
[[ $(zig version) == 0.17.0 ]] || { echo 'Install Zig 0.17.0 first.' >&2; exit 1; }
root=${2:-$HOME/.cache/xshell/libghostty-vt/$rev/$target}
mkdir -p "$root"
root=$(cd "$root" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git clone --quiet --depth 1 --branch vt-1.1.0 https://github.com/ghostty-org/ghostty.git "$work/source"
cd "$work/source"
[[ $(git rev-parse HEAD) == "$rev" ]] || { echo 'Unexpected Ghostty revision' >&2; exit 1; }
zig build -Demit-lib-vt -Doptimize=ReleaseFast -Dtarget="$zig_target" -Dlib-version-string=1.1.0 -p "$root" -j4
# Apple ld can select the dylib when linking the Rust test harness even
# though the Daemon requests a static archive. Keep the search path static.
if [[ $target == *-apple-darwin ]]; then
  mkdir -p "$root/dynamic"
  for dylib in "$root"/lib/libghostty-vt*.dylib; do
    if [[ -f $dylib || -L $dylib ]]; then mv "$dylib" "$root/dynamic/"; fi
  done
fi
cp LICENSE deps/libghostty-vt-third-party.json "$root/"
printf '%s\n' "$rev $target" >"$root/xshell-target"
printf 'Prepared %s\n' "$root"
