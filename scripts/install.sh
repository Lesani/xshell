#!/bin/sh
# xshell: install (or update) xshell on this machine and add it to your Ring (ADR-0019).
#
#   curl -fsSL https://github.com/Lesani/xshell/releases/download/<tag>/install.sh | sh
#   ... | sh -s -- --no-pair            # install and keep running, do not pair
#   ... | sh -s -- --relay wss://...    # pair through another Relay
#   ... | sh -s -- --desktop            # also install the xshell app without a display
#   ... | sh -s -- --no-desktop         # never install the xshell app
#
# It downloads the xshelld build of the release this script is pinned to for this machine,
# verifies its SHA-256 before running anything, installs it under
# ~/.xshell/server/<version>+<build>/ (with the release's signature kept beside it when the
# release has one), keeps it running across restarts where it can
# (systemd user unit, else crontab @reboot, else the shell profile), moves a running older
# xshelld onto it, then shows the eight words that add this machine to your Ring. Run again
# on a machine that is already set up, it only updates.
#
# On Linux x86_64 with a display ($DISPLAY or $WAYLAND_DISPLAY), or with --desktop, it also
# installs the xshell app (ADR-0022): the release's xshell-x86_64.AppImage, verified by its
# SHA-256 like the Daemon (a shell has no minisign; the app checks signatures on its own
# updates), at ~/.xshell/bin/xshell.AppImage with its version and SHA-256 in
# xshell.AppImage.version (two lines, the marker the app reads; it counts only while the hash
# matches the file), a
# launcher ~/.xshell/bin/xshell that runs it extracted (APPIMAGE_EXTRACT_AND_RUN=1, no FUSE
# needed), ~/.local/bin/xshell linked to the launcher when ~/.local/bin exists, an app menu
# entry and its icon. An AppImage that is newer than this release (the app updated itself)
# is kept.
#
# Nothing is sent but the downloads (User-Agent "xshell-install").
#
# For tests: XSHELL_INSTALL_BASE (download base URL) and XSHELL_TAG override the release.
set -eu
# Everything this script and what it starts create is private, whatever umask it inherits.
umask 077

# Pinned by publish-release.sh: the release this script belongs to.
TAG="v1.6.0-rjw.15"
REPO_BASE="https://github.com/Lesani/xshell/releases/download"

tag="${XSHELL_TAG:-$TAG}"
base="${XSHELL_INSTALL_BASE:-$REPO_BASE}"
version="${tag#v}"
pair=1
relay=""
desktop=auto

while [ $# -gt 0 ]; do
  case "$1" in
    --no-pair) pair=0 ;;
    --relay)
      [ $# -ge 2 ] || { echo "xshell: --relay needs a URL" >&2; exit 2; }
      relay="$2"; shift ;;
    --relay=*) relay="${1#--relay=}" ;;
    --desktop) desktop=1 ;;
    --no-desktop) desktop=0 ;;
    *) echo "xshell: unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

[ -n "${HOME:-}" ] && [ -d "$HOME" ] || { echo "xshell: HOME is not set" >&2; exit 1; }

os=$(uname -s)
arch=$(uname -m)
case "$os/$arch" in
  Linux/x86_64|Linux/amd64) triple=x86_64-unknown-linux-musl ;;
  Linux/aarch64|Linux/arm64) triple=aarch64-unknown-linux-musl ;;
  Darwin/arm64|Darwin/aarch64) triple=aarch64-apple-darwin ;;
  Darwin/x86_64) triple=x86_64-apple-darwin ;;
  *)
    echo "xshell isn't available for $os $arch. Installation stopped." >&2
    exit 1 ;;
esac

if command -v curl >/dev/null 2>&1; then
  fetch() { curl -fsSL -A xshell-install -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -q -U xshell-install -O "$2" "$1"; }
else
  echo "Install curl or wget, then run this command again." >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  digest() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
  digest() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
  echo "Checksum verification failed. Installation stopped. Nothing was run. Download again and retry." >&2
  exit 1
fi

# semver_cmp A B: prints -1, 0 or 1 by SemVer precedence (build metadata ignored; a final
# release is newer than its prereleases; numeric identifiers compare as numbers and before
# alphanumeric ones; a shorter prerelease is older when all shared identifiers are equal).
# Prints "?" when either is not a version.
semver_cmp() {
  LC_ALL=C awk -v a="$1" -v b="$2" '
    function valid(v) { return v ~ /^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$/ }
    function num(x) { return x ~ /^[0-9]+$/ }
    function ident(x, y) {
      if (num(x) && num(y)) return (x + 0 < y + 0) ? -1 : (x + 0 > y + 0) ? 1 : 0
      if (num(x)) return -1
      if (num(y)) return 1
      return (x < y) ? -1 : (x > y) ? 1 : 0
    }
    BEGIN {
      if (!valid(a) || !valid(b)) { print "?"; exit }
      sub(/\+.*/, "", a); sub(/\+.*/, "", b)
      pa = ""; pb = ""
      if ((i = index(a, "-")) > 0) { pa = substr(a, i + 1); a = substr(a, 1, i - 1) }
      if ((i = index(b, "-")) > 0) { pb = substr(b, i + 1); b = substr(b, 1, i - 1) }
      split(a, ca, "."); split(b, cb, ".")
      for (k = 1; k <= 3; k++) if ((c = ident(ca[k], cb[k])) != 0) { print c; exit }
      if (pa == "" || pb == "") { print (pa == pb) ? 0 : (pa == "") ? 1 : -1; exit }
      na = split(pa, xa, "."); nb = split(pb, xb, ".")
      for (k = 1; k <= na && k <= nb; k++) if ((c = ident(xa[k], xb[k])) != 0) { print c; exit }
      print (na < nb) ? -1 : (na > nb) ? 1 : 0
    }'
}

tmp=$(mktemp -d 2>/dev/null || mktemp -d -t xshell)
trap 'rm -rf "$tmp"' EXIT
trap 'rm -rf "$tmp"; exit 130' INT TERM

echo "Downloading xshell $version..."
fetch "$base/$tag/xshelld-$triple" "$tmp/xshelld"
fetch "$base/$tag/xshelld-$triple.sha256" "$tmp/xshelld.sha256"

echo "Verifying download..."
want=$(sed -n '1s/^\([0-9A-Fa-f]\{64\}\).*/\1/p' "$tmp/xshelld.sha256" | tr 'A-F' 'a-f')
got=$(digest "$tmp/xshelld" | tr 'A-F' 'a-f')
if [ -z "$want" ] || [ "$want" != "$got" ]; then
  echo "Checksum verification failed. Installation stopped. Nothing was run. Download again and retry." >&2
  exit 1
fi
chmod 700 "$tmp/xshelld"
# The release's signature, kept beside the installed build so this machine can later be
# updated from elsewhere like one a Daemon update installed (the Daemon accepts a build
# selected from outside only with a signature that verifies). Trust here still rests on
# the checksum; a release without a .sig installs all the same.
sig=""
if fetch "$base/$tag/xshelld-$triple.sig" "$tmp/xshelld.sig" 2>/dev/null; then
  sig="$tmp/xshelld.sig"
fi

server="$HOME/.xshell/server"
launcher="$HOME/.xshell/service/xshelld"
before=$(head -n 1 "$server/selected" 2>/dev/null || true)

# From here on only absolute paths: the verified download, then the installed build (S4 C6);
# never whatever `xshelld` PATH finds. Installing only installs the bytes; on a machine whose
# Daemon runs, the selection changes only through that Daemon's update (`--switch`).
if [ -n "$sig" ]; then
  dir=$("$tmp/xshelld" self-install --select --signature "$sig")
else
  dir=$("$tmp/xshelld" self-install --select)
fi
bin="$server/$dir/xshelld"
[ -x "$bin" ] || { echo "xshell: $bin is missing" >&2; exit 1; }

if [ "$before" = "$dir" ]; then
  echo "xshell $version is already up to date."
else
  echo "Installed xshell $version."
fi

report=$("$bin" service install --json)

# A running xshelld of another build moves onto this one: in place where it can; an older
# one is asked to exit and waited for, then this build is selected (P1-3). A newer one keeps
# running (nothing is ever downgraded): then that one is what must serve.
switched=$("$bin" self-install --switch)
case "$switched" in
  "kept "*)
    dir="${switched#kept }"
    echo "A newer version of xshell is already installed and running. Left it unchanged."
    ;;
esac

# Start it where nothing runs, again on every round until this build serves: an older
# Daemon may still be on its way out.
i=0
while :; do
  "$bin" service ensure >/dev/null 2>&1 || true
  status=$("$bin" service status --json 2>/dev/null || true)
  case "$status" in *"\"serving\":\"$dir\""*) break ;; esac
  i=$((i + 1))
  if [ $i -ge 120 ]; then
    echo "xshell is not running. Run xshelld serve to start it." >&2
    exit 1
  fi
  sleep 0.5
done

# The status line (copy cli.service.*), as `xshelld service status` prints it.
"$bin" service status | head -n 1

if [ -d "$HOME/.local/bin" ]; then
  ln -sf "$launcher" "$HOME/.local/bin/xshelld"
fi

# ---- the xshell app (Linux x86_64 only) ----
if [ "$desktop" = auto ] && [ "$triple" = x86_64-unknown-linux-musl ]; then
  if [ -n "${DISPLAY:-}" ] || [ -n "${WAYLAND_DISPLAY:-}" ]; then
    desktop=1
  else
    desktop=0
    echo "Skipped the xshell app: no display detected. To install it anyway, pipe the download into sh -s -- --desktop."
  fi
fi
if [ "$desktop" = 1 ] && [ "$triple" != x86_64-unknown-linux-musl ]; then
  echo "The xshell app isn't available for $os $arch. Skipped." >&2
  desktop=0
fi
if [ "$desktop" = 1 ]; then
  echo "Installing the xshell app…"
  fetch "$base/$tag/xshell-x86_64.AppImage" "$tmp/xshell.AppImage"
  fetch "$base/$tag/xshell-x86_64.AppImage.sha256" "$tmp/xshell.AppImage.sha256"
  want=$(sed -n '1s/^\([0-9A-Fa-f]\{64\}\).*/\1/p' "$tmp/xshell.AppImage.sha256" | tr 'A-F' 'a-f')
  got=$(digest "$tmp/xshell.AppImage" | tr 'A-F' 'a-f')
  if [ -z "$want" ] || [ "$want" != "$got" ]; then
    echo "The xshell app download failed verification. It was not installed. Run this command again." >&2
    exit 1
  fi
  appbin="$HOME/.xshell/bin"
  app="$appbin/xshell.AppImage"
  mkdir -p "$appbin"
  # The check and the replacement under the lock the app's own updater and a machine update
  # take (~/.xshell/desktop.lock, flock), and never while a machine update is open.
  lockf="$HOME/.xshell/desktop.lock"
  rc=0
  if ! command -v flock >/dev/null 2>&1; then
    echo "Skipped the xshell app: flock is missing. Install util-linux, then run this command again." >&2
    rc=75
  elif [ -L "$lockf" ]; then
    echo "Skipped the xshell app: $lockf is a symbolic link. Remove it, then run this command again." >&2
    rc=75
  else
    (
      flock -w 10 9 || exit 75
      if [ -e "$HOME/.xshell/server/machine-update" ] || [ -L "$HOME/.xshell/server/machine-update" ]; then
        exit 75
      fi
      # The installed version counts only when the marker's hash is the file's.
      installed=""
      if [ -f "$app" ] && [ "$(sed -n 2p "$app.version" 2>/dev/null | tr 'A-F' 'a-f')" = "$(digest "$app" | tr 'A-F' 'a-f')" ]; then
        installed=$(head -n 1 "$app.version")
      fi
      # Never move the app back: keep an AppImage that updated itself past this release.
      if [ -n "$installed" ] && [ "$(semver_cmp "$installed" "$version")" = 1 ]; then
        exit 0
      fi
      # The marker first, then the AppImage renamed into place (a running copy keeps its own
      # extracted files): a crash in between leaves a marker that does not match, so it is ignored.
      cp "$tmp/xshell.AppImage" "$appbin/.xshell.AppImage.new-$$"
      chmod 700 "$appbin/.xshell.AppImage.new-$$"
      printf '%s\n%s\n' "$version" "$got" > "$appbin/.xshell.AppImage.version-$$"
      mv -f "$appbin/.xshell.AppImage.version-$$" "$app.version"
      mv -f "$appbin/.xshell.AppImage.new-$$" "$app"
    ) 9>>"$lockf" || rc=$?
    if [ "$rc" = 75 ]; then
      echo "Skipped the xshell app: it is being updated right now. Run this command again shortly." >&2
    elif [ "$rc" != 0 ]; then
      echo "Could not finish installing the xshell app. Check the errors above, then run this command again." >&2
      exit 1
    fi
  fi
fi
if [ "$desktop" = 1 ] && [ "$rc" = 0 ]; then
  # The launcher: the AppImage extracted and run, so no FUSE is needed.
  printf '#!/bin/sh\nAPPIMAGE_EXTRACT_AND_RUN=1 exec "%s" "$@"\n' "$app" > "$appbin/.xshell.launcher-$$"
  chmod 700 "$appbin/.xshell.launcher-$$"
  mv -f "$appbin/.xshell.launcher-$$" "$appbin/xshell"
  link="$HOME/.local/bin/xshell"
  if [ -d "$HOME/.local/bin" ] && [ ! -e "$link" ] && [ ! -L "$link" ]; then
    ln -s "$appbin/xshell" "$link"
  fi
  data="${XDG_DATA_HOME:-$HOME/.local/share}"
  icons="$data/icons/hicolor/128x128/apps"
  mkdir -p "$data/applications" "$icons"
  if fetch "$base/$tag/xshell-128.png" "$tmp/xshell.png" 2>/dev/null; then
    cp "$tmp/xshell.png" "$icons/xshell.png"
  fi
  cat > "$data/applications/xshell.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=xshell
Comment=Terminals and agents on all your machines
Exec="$appbin/xshell"
Icon=xshell
Terminal=false
Categories=Development;System;
EOF
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$data/applications" >/dev/null 2>&1 || true
  fi
  # Anything else named xshell (our link aside) is left alone and named.
  ours() { [ "$1" = "$appbin/xshell" ] || { [ "$1" = "$link" ] && [ "$(readlink "$link" 2>/dev/null)" = "$appbin/xshell" ]; }; }
  noted=""
  if [ -e "$link" ] || [ -L "$link" ]; then
    ours "$link" || { echo "Found another xshell command at $link. Left it unchanged."; noted="$link"; }
  fi
  other=$(command -v xshell 2>/dev/null || true)
  if [ -n "$other" ] && [ "$other" != "$noted" ] && ! ours "$other"; then
    echo "Found another xshell command at $other. Left it unchanged."
  fi
  echo "xshell app installed. Open xshell from your app menu."
fi

[ "$pair" = 1 ] || exit 0
# Already in a Ring: nothing to pair (re-running this script only updates).
if "$bin" self-install --in-ring >/dev/null 2>&1; then
  exit 0
fi
rm -rf "$tmp"
trap - EXIT INT TERM
if [ -n "$relay" ]; then
  exec "$launcher" pair --relay "$relay"
fi
exec "$launcher" pair
