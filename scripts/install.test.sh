#!/bin/sh
# Tests for scripts/install.sh (against a local HTTP server, scratch homes only) and for
# scripts/publish-release.sh (with a fake `gh`: nothing reaches GitHub).
#
#   sh scripts/install.test.sh [path/to/xshelld]
#
# The xshelld defaults to src-tauri/target/debug/xshelld (a debug build: the trial's settle
# time is shortened through its test hook). Needs python3, strip, git. Never touches the
# real home, crontab, systemd or shell profile: every run uses a scratch HOME and
# XSHELL_SERVICE_MECHANISM=none.
set -eu
umask 0022

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
src="${1:-$root/src-tauri/target/debug/xshelld}"
[ -x "$src" ] || { echo "no xshelld at $src (cargo build -p xshelld)" >&2; exit 1; }

work=$(mktemp -d "${TMPDIR:-/tmp}/xshell-install-test.XXXXXX")
server_pid=
cleanup() {
  for pidfile in "$work"/*/run/xshell/daemon.pid; do
    [ -f "$pidfile" ] || continue
    pid=$(cat "$pidfile" 2>/dev/null || true)
    [ -n "$pid" ] && kill "$pid" 2>/dev/null || true
  done
  [ -n "$server_pid" ] && kill "$server_pid" 2>/dev/null || true
  sleep 1
  rm -rf "$work"
}
trap cleanup EXIT INT TERM

passed=0
ok() { passed=$((passed + 1)); echo "ok - $1"; }
fail() { echo "FAIL - $1" >&2; [ -n "${2:-}" ] && printf '%s\n' "$2" >&2; exit 1; }

# ---- release assets: build A (this xshelld) and build B (another commit stamped in) ----
strip -o "$work/xshelld-a" "$src"
version=$("$work/xshelld-a" --version | sed -n 's/.*"version":"\([^"]*\)".*/\1/p')
commit=$("$work/xshelld-a" --version | sed -n 's/.*"commit":"\([0-9a-f]\{12\}\)".*/\1/p')
[ -n "$version" ] && [ -n "$commit" ] || fail "cannot read the build of $src"
other=0123456789ab
[ "$commit" != "$other" ] || other=ba9876543210
# Build B is a newer release: another commit and a newer version of the same length (the
# major version plus one), as a Daemon accepts from outside only a strictly newer version.
python3 -I - "$work/xshelld-a" "$work/xshelld-b" "$commit" "$other" "$version" <<'EOF'
import sys
src, dst, old, new, ver = sys.argv[1:6]
b = open(src, 'rb').read()
m = b'@@XSHELL-BUILD-V1:' + old.encode()
assert m in b, "no stamp"
b = b.replace(m, b'@@XSHELL-BUILD-V1:' + new.encode())
major, rest = ver.split('.', 1)
newer = str(int(major) + 1) + '.' + rest
assert len(newer) == len(ver), "the newer version must keep the length"
assert ver.encode() in b, "no version literal"
open(dst, 'wb').write(b.replace(ver.encode(), newer.encode()))
EOF
chmod 700 "$work/xshelld-b"
dir_of() { "$1" --version | python3 -I -c 'import json,sys; v=json.load(sys.stdin); b=v["build"]; print(v["version"] + "+" + b["commit"] + ("+d." + b["dirty"] if b.get("dirty") else ""))'; }
dir_a=$(dir_of "$work/xshelld-a")
dir_b=$(dir_of "$work/xshelld-b")

case "$(uname -m)" in
  x86_64|amd64) triple=x86_64-unknown-linux-musl ;;
  aarch64|arm64) triple=aarch64-unknown-linux-musl ;;
  *) fail "unsupported test machine" ;;
esac
www="$work/www"
for t in 1.0.0 2.0.0 bad appbad; do mkdir -p "$www/v$t"; done
cp "$work/xshelld-a" "$www/v1.0.0/xshelld-$triple"
cp "$work/xshelld-b" "$www/v2.0.0/xshelld-$triple"
cp "$work/xshelld-a" "$www/vbad/xshelld-$triple"
(cd "$www/v1.0.0" && sha256sum "xshelld-$triple" > "xshelld-$triple.sha256")
(cd "$www/v2.0.0" && sha256sum "xshelld-$triple" > "xshelld-$triple.sha256")
# A sidecar that does not match (the download was tampered with).
(cd "$www/v2.0.0" && cp "xshelld-$triple.sha256" "../vbad/xshelld-$triple.sha256")
# The xshell app: a stand-in AppImage per release that reports how it was started, and the icon.
for t in 1.0.0 2.0.0 appbad; do
  printf '#!/bin/sh\necho "fake-app %s extract=$APPIMAGE_EXTRACT_AND_RUN args=$*"\n' "$t" > "$www/v$t/xshell-x86_64.AppImage"
  (cd "$www/v$t" && sha256sum xshell-x86_64.AppImage > xshell-x86_64.AppImage.sha256)
  printf 'PNG %s' "$t" > "$www/v$t/xshell-128.png"
done
cp "$www/v1.0.0/xshelld-$triple" "$www/v1.0.0/xshelld-$triple.sha256" "$www/vappbad/"
echo tampered >> "$www/vappbad/xshell-x86_64.AppImage"

# Release signatures as `tauri signer sign` writes them (prehashed minisign, BLAKE2b-512),
# made with a throwaway key: never the real one. The debug xshelld trusts it through
# XSHELL_TEST_UPDATE_PUBKEY. Pure Python (RFC 8032 Ed25519): no signing tool needed.
cat > "$work/minisign.py" <<'EOF2'
import base64, hashlib, os, sys
q = 2**255 - 19; L = 2**252 + 27742317777372353535851937790883648493
d = -121665 * pow(121666, q - 2, q) % q; I = pow(2, (q - 1) // 4, q)
def inv(x): return pow(x, q - 2, q)
def xrecover(y):
    xx = (y * y - 1) * inv(d * y * y + 1); x = pow(xx, (q + 3) // 8, q)
    if (x * x - xx) % q: x = x * I % q
    return q - x if x % 2 else x
By = 4 * inv(5) % q; B = (xrecover(By), By, 1, xrecover(By) * By % q)
def add(P, Q):
    A = (P[1] - P[0]) * (Q[1] - Q[0]) % q; Bb = (P[1] + P[0]) * (Q[1] + Q[0]) % q
    C = 2 * P[3] * Q[3] * d % q; D = 2 * P[2] * Q[2] % q
    E, F, G, H = Bb - A, D - C, D + C, Bb + A
    return (E * F % q, G * H % q, F * G % q, E * H % q)
def mul(s, P):
    R = (0, 1, 1, 0)
    while s:
        if s & 1: R = add(R, P)
        P = add(P, P); s >>= 1
    return R
def enc(P):
    zi = inv(P[2]); x, y = P[0] * zi % q, P[1] * zi % q
    return int.to_bytes(y | ((x & 1) << 255), 32, 'little')
def keys(seed):
    h = hashlib.sha512(seed).digest(); a = int.from_bytes(h[:32], 'little')
    a &= (1 << 254) - 8; a |= 1 << 254
    return a, h[32:], enc(mul(a, B))
def sign(seed, m):
    a, pre, A = keys(seed)
    r = int.from_bytes(hashlib.sha512(pre + m).digest(), 'little') % L
    R = enc(mul(r, B))
    k = int.from_bytes(hashlib.sha512(R + A + m).digest(), 'little') % L
    return R + int.to_bytes((r + k * a) % L, 32, 'little')
cmd, keyfile = sys.argv[1], sys.argv[2]
if cmd == 'keygen':
    open(keyfile, 'wb').write(os.urandom(40))
    sys.exit(0)
raw = open(keyfile, 'rb').read(); kid, seed = raw[:8], raw[8:]
b64 = lambda b: base64.b64encode(b).decode()
if cmd == 'pub':
    pk = keys(seed)[2]
    text = 'untrusted comment: minisign public key: test\n' + b64(b'Ed' + kid + pk) + '\n'
    print(b64(text.encode()))
elif cmd == 'sign':
    data = open(sys.argv[3], 'rb').read()
    sig = sign(seed, hashlib.blake2b(data, digest_size=64).digest())
    tc = 'timestamp:1\tfile:' + os.path.basename(sys.argv[3])
    glob = sign(seed, sig + tc.encode())
    text = ('untrusted comment: signature from tauri secret key\n' + b64(b'ED' + kid + sig) +
            '\ntrusted comment: ' + tc + '\n' + b64(glob) + '\n')
    sys.stdout.write(b64(text.encode()))
EOF2
python3 -I "$work/minisign.py" keygen "$work/test.key"
python3 -I "$work/minisign.py" keygen "$work/foreign.key"
test_pubkey=$(python3 -I "$work/minisign.py" pub "$work/test.key")
for t in 1.0.0 2.0.0; do
  python3 -I "$work/minisign.py" sign "$work/test.key" "$www/v$t/xshelld-$triple" > "$www/v$t/xshelld-$triple.sig"
done
# A release before signatures (no .sig), and one signed with a foreign key.
mkdir -p "$www/vnosig" "$www/vforeign"
cp "$www/v1.0.0/xshelld-$triple" "$www/v1.0.0/xshelld-$triple.sha256" "$www/vnosig/"
cp "$www/v1.0.0/xshelld-$triple" "$www/v1.0.0/xshelld-$triple.sha256" "$www/vforeign/"
python3 -I "$work/minisign.py" sign "$work/foreign.key" "$www/vforeign/xshelld-$triple" > "$www/vforeign/xshelld-$triple.sig"

python3 -I -u -m http.server --bind 127.0.0.1 0 --directory "$www" > "$work/http.log" 2>&1 &
server_pid=$!
i=0
until port=$(sed -n 's/.*port \([0-9]*\).*/\1/p' "$work/http.log" | head -n 1) && [ -n "$port" ]; do
  i=$((i + 1)); [ $i -lt 100 ] || fail "http server did not start" "$(cat "$work/http.log")"
  sleep 0.1
done
base="http://127.0.0.1:$port"

# One scratch machine: HOME, XDG_RUNTIME_DIR, a PATH without any xshelld.
machine() {
  m="$work/$1"
  mkdir -p "$m/home" "$m/run" "$m/bin"
  chmod 700 "$m/run"
}
run_install() {
  m="$work/$1"; tag="$2"; shift 2
  env -i HOME="$m/home" XDG_RUNTIME_DIR="$m/run" PATH="$m/bin:/usr/bin:/bin" \
    XSHELL_SERVICE_MECHANISM=none XSHELLD_LOGIN_ENV=0 XSHELLD_TEST_TRIAL_SETTLE_MS=500 \
    XSHELL_TEST_UPDATE_PUBKEY="$test_pubkey" XSHELL_INSTALL_BASE="$base" XSHELL_TAG="$tag" ${XDISPLAY:+DISPLAY=$XDISPLAY} \
    sh "$here/install.sh" --no-pair "$@"
}
serving() {
  m="$work/$1"
  env -i HOME="$m/home" XDG_RUNTIME_DIR="$m/run" PATH=/usr/bin:/bin XSHELL_SERVICE_MECHANISM=none \
    "$m/home/.xshell/service/xshelld" service status --json | sed -n 's/.*"serving":"\([^"]*\)".*/\1/p'
}

sh -n "$here/install.sh" || fail "install.sh does not parse"
ok "install.sh parses"

# ---- fresh install ----
machine fresh
command -v xshelld >/dev/null 2>&1 && PATH_HAS=1 || PATH_HAS=0
out=$(run_install fresh v1.0.0 2>&1) || fail "fresh install failed" "$out"
h="$work/fresh/home"
[ -x "$h/.xshell/server/$dir_a/xshelld" ] || fail "not installed under $dir_a" "$out"
cmp -s "$h/.xshell/server/$dir_a/xshelld" "$work/xshelld-a" || fail "installed bytes differ"
[ "$(cat "$h/.xshell/server/selected")" = "$dir_a" ] || fail "selected is not $dir_a"
[ -x "$h/.xshell/service/xshelld" ] || fail "no launcher"
[ "$(serving fresh)" = "$dir_a" ] || fail "$dir_a is not serving" "$out"
case "$out" in *"Downloading xshell 1.0.0..."*"Verifying download..."*"Installed xshell 1.0.0."*) ;; *) fail "unexpected output" "$out" ;; esac
# The one status line (copy cli.service.*): nothing is verified to restart it here
# (XSHELL_SERVICE_MECHANISM=none), so never the automatic promise, and no old two-line text.
case "$out" in *"xshell is running. After this machine restarts, it starts only when you next log in to a shell on this machine."*) ;; *) fail "no status line" "$out" ;; esac
case "$out" in *"starts after reboot"*|*"sign in with your usual shell"*) fail "old status text" "$out" ;; esac
[ ! -e "$h/.local/bin/xshelld" ] || fail "linked into a ~/.local/bin that did not exist"
cmp -s "$h/.xshell/server/$dir_a/xshelld.sig" "$www/v1.0.0/xshelld-$triple.sig" || fail "the release's signature is not kept beside the build"
ok "fresh install: verified, installed, selected, serving, signature kept (PATH without xshelld; ambient PATH had one: $PATH_HAS)"
case "$out" in *"Skipped the xshell app: no display detected. To install it anyway, pipe the download into sh -s -- --desktop."*) ;; *) fail "no skipped-app line" "$out" ;; esac
case "$out" in *"Installing the xshell app"*) fail "installed the app without a display" "$out" ;; esac
[ ! -e "$h/.xshell/bin" ] || fail "an app was installed without a display"
ok "no display: the xshell app is skipped and said so"

# ---- run again: nothing to do ----
pid_before=$(cat "$work/fresh/run/xshell/daemon.pid")
mkdir -p "$h/.local/bin"
out=$(run_install fresh v1.0.0 2>&1) || fail "second install failed" "$out"
case "$out" in *"xshell 1.0.0 is already up to date."*) ;; *) fail "re-run did not say up to date" "$out" ;; esac
[ "$(cat "$work/fresh/run/xshell/daemon.pid")" = "$pid_before" ] || fail "re-run restarted the Daemon"
[ "$(readlink "$h/.local/bin/xshelld")" = "$h/.xshell/service/xshelld" ] || fail "~/.local/bin/xshelld is not the launcher"
ok "re-run on an installed machine changes nothing; links ~/.local/bin/xshelld"

# ---- run again with a newer release: only updates, in place ----
out=$(run_install fresh v2.0.0 2>&1) || fail "update failed" "$out"
case "$out" in *"Installed xshell 2.0.0."*) ;; *) fail "update did not install" "$out" ;; esac
[ "$(cat "$h/.xshell/server/selected")" = "$dir_b" ] || fail "selected is not $dir_b"
[ "$(serving fresh)" = "$dir_b" ] || fail "$dir_b is not serving" "$out"
pid_after=$(cat "$work/fresh/run/xshell/daemon.pid")
[ "$pid_after" = "$pid_before" ] || fail "the update did not keep the Daemon's process ($pid_before -> $pid_after)"
[ "$(readlink "/proc/$pid_after/exe")" = "$h/.xshell/server/$dir_b/xshelld" ] || fail "the Daemon does not run $dir_b"
ok "re-run with a newer release updates the running Daemon in place"

# ---- a release without a .sig, and one whose .sig is foreign ----
# Trust rests on the checksum: both install; only a signature that verifies is kept. A
# machine installed without a kept signature (as by the old install.sh) still updates: the
# build it moves onto is the one that must carry a verifying signature.
machine nosig
out=$(run_install nosig vnosig 2>&1) || fail "a release without a .sig did not install" "$out"
hn="$work/nosig/home"
[ "$(serving nosig)" = "$dir_a" ] || fail "nosig: $dir_a is not serving" "$out"
[ ! -e "$hn/.xshell/server/$dir_a/xshelld.sig" ] || fail "nosig: a signature was kept"
out=$(run_install nosig v2.0.0 2>&1) || fail "nosig: the update failed" "$out"
[ "$(serving nosig)" = "$dir_b" ] || fail "nosig: $dir_b is not serving after the update" "$out"
cmp -s "$hn/.xshell/server/$dir_b/xshelld.sig" "$www/v2.0.0/xshelld-$triple.sig" || fail "nosig: b's signature not kept"
machine foreign
out=$(run_install foreign vforeign 2>&1) || fail "a foreign .sig stopped the install" "$out"
[ "$(serving foreign)" = "$dir_a" ] || fail "foreign: $dir_a is not serving" "$out"
[ ! -e "$work/foreign/home/.xshell/server/$dir_a/xshelld.sig" ] || fail "foreign: a foreign signature was kept"
case "$out" in *"the release's signature is not kept"*) ;; *) fail "foreign: not said" "$out" ;; esac
ok "no .sig or a foreign one: installs, keeps none; a machine without a kept signature updates once"

# ---- an older Daemon (no in-place update) that acknowledges and exits late (P1-3) ----
for mech in none profile; do
  machine "old-$mech"
  mo="$work/old-$mech"
  # Build a plays a Daemon from before in-place updates: no daemon.stage, exits on an
  # upgrade, and only 1.5 s later (still holding its start lock).
  out=$(env -i HOME="$mo/home" XDG_RUNTIME_DIR="$mo/run" PATH="$mo/bin:/usr/bin:/bin" \
    XSHELL_SERVICE_MECHANISM="$mech" XSHELLD_LOGIN_ENV=0 \
    XSHELLD_TEST_HIDE_CAPABILITIES=daemon.stage,daemon.upgrade-selected \
    XSHELLD_TEST_NO_REEXEC=1 XSHELLD_TEST_EXIT_DELAY_MS=1500 \
    XSHELL_INSTALL_BASE="$base" XSHELL_TAG=v1.0.0 sh "$here/install.sh" --no-pair 2>&1) \
    || fail "old Daemon install ($mech) failed" "$out"
  [ "$(serving "old-$mech")" = "$dir_a" ] || fail "old Daemon ($mech) not serving"
  old_pid=$(cat "$mo/run/xshell/daemon.pid")
  out=$(env -i HOME="$mo/home" XDG_RUNTIME_DIR="$mo/run" PATH="$mo/bin:/usr/bin:/bin" \
    XSHELL_SERVICE_MECHANISM="$mech" XSHELLD_LOGIN_ENV=0 \
    XSHELL_INSTALL_BASE="$base" XSHELL_TAG=v2.0.0 sh "$here/install.sh" --no-pair 2>&1) \
    || fail "update of an old Daemon ($mech) failed" "$out"
  [ "$(serving "old-$mech")" = "$dir_b" ] || fail "update of an old Daemon ($mech): $dir_b not serving" "$out"
  [ "$(cat "$mo/home/.xshell/server/selected")" = "$dir_b" ] || fail "old Daemon ($mech): $dir_b not selected"
  new_pid=$(cat "$mo/run/xshell/daemon.pid")
  [ "$new_pid" != "$old_pid" ] || fail "old Daemon ($mech): still the old process"
  ! kill -0 "$old_pid" 2>/dev/null || fail "old Daemon ($mech) still runs"
  ok "an older Daemon ($mech) that exits late is replaced by the new build"
done

# ---- whatever umask the installer inherits, everything it creates is private (P1-7) ----
for um in 0000 0002 0277; do
  machine "um$um"
  mu="$work/um$um"
  # A fake systemd user manager: nothing real is touched.
  printf '#!/bin/sh\nexit 0\n' > "$mu/bin/systemctl"
  printf '#!/bin/sh\nexit 0\n' > "$mu/bin/loginctl"
  chmod 755 "$mu/bin/systemctl" "$mu/bin/loginctl"
  out=$( (umask "$um"; env -i HOME="$mu/home" XDG_RUNTIME_DIR="$mu/run" PATH="$mu/bin:/usr/bin:/bin" \
    XSHELL_SERVICE_MECHANISM=systemd XSHELLD_LOGIN_ENV=0 \
    XSHELL_INSTALL_BASE="$base" XSHELL_TAG=v1.0.0 sh "$here/install.sh" --no-pair) 2>&1) \
    || fail "install with umask $um failed" "$out"
  hu="$mu/home"
  for d in .xshell .xshell/server ".xshell/server/$dir_a" .xshell/service .xshell/log .config .config/systemd .config/systemd/user; do
    m=$(stat -c %a "$hu/$d" 2>/dev/null || echo missing)
    [ "$m" = 700 ] || fail "umask $um: $d is $m, not 700" "$out"
  done
  [ "$(stat -c %a "$hu/.xshell/server/$dir_a/xshelld")" = 700 ] || fail "umask $um: binary mode"
  m=$(stat -c %a "$hu/.xshell/server/selected"); [ $(( 0$m & 077 )) -eq 0 ] || fail "umask $um: selected is $m"
  [ "$(serving "um$um")" = "$dir_a" ] || fail "umask $um: not serving" "$out"
  ok "umask $um: every directory 0700, files private, serving"
done

# `xshelld service install` run directly (not through install.sh) under a loose umask.
machine direct
md="$work/direct"
printf '#!/bin/sh\nexit 0\n' > "$md/bin/systemctl"; cp "$md/bin/systemctl" "$md/bin/loginctl"
chmod 755 "$md/bin/systemctl" "$md/bin/loginctl"
( umask 0002; env -i HOME="$md/home" XDG_RUNTIME_DIR="$md/run" PATH="$md/bin:/usr/bin:/bin" \
  "$work/xshelld-a" service install --mechanism systemd >/dev/null ) || fail "direct service install failed"
for d in .config .config/systemd .config/systemd/user .xshell .xshell/service; do
  m=$(stat -c %a "$md/home/$d" 2>/dev/null || echo missing)
  [ "$m" = 700 ] || fail "direct service install, umask 0002: $d is $m"
done
ok "service install creates missing ancestors 0700 under umask 0002"

# ---- a download that does not match its checksum ----
machine bad
if out=$(run_install bad vbad 2>&1); then fail "a bad checksum was accepted" "$out"; fi
case "$out" in *"Checksum verification failed. Installation stopped. Nothing was run. Download again and retry."*) ;; *) fail "no checksum message" "$out" ;; esac
[ ! -e "$work/bad/home/.xshell" ] || fail "something was installed after a bad checksum"
ok "bad checksum: nothing installed, nothing run"

# ---- the xshell app ----
machine app
ha="$work/app/home"
out=$(XDISPLAY=:99 run_install app v1.0.0 2>&1) || fail "install with a display failed" "$out"
case "$out" in *"Installing the xshell app…"*"xshell app installed. Open xshell from your app menu."*) ;; *) fail "no app lines" "$out" ;; esac
cmp -s "$ha/.xshell/bin/xshell.AppImage" "$www/v1.0.0/xshell-x86_64.AppImage" || fail "AppImage not installed"
[ -x "$ha/.xshell/bin/xshell.AppImage" ] || fail "AppImage not executable"
[ "$(cat "$ha/.xshell/bin/xshell.AppImage.version")" = "$(printf '1.0.0\n%s' "$(sha256sum < "$www/v1.0.0/xshell-x86_64.AppImage" | cut -c1-64)")" ] || fail "no marker for a with its hash" "$(cat "$ha/.xshell/bin/xshell.AppImage.version")"
[ "$(stat -c %a "$ha/.xshell")" = 700 ] || fail "~/.xshell is not 0700"
got=$("$ha/.xshell/bin/xshell" one "two words")
[ "$got" = "fake-app 1.0.0 extract=1 args=one two words" ] || fail "the launcher does not run the AppImage extracted" "$got"
grep -qx "Exec=\"$ha/.xshell/bin/xshell\"" "$ha/.local/share/applications/xshell.desktop" || fail "no absolute Exec" "$(cat "$ha/.local/share/applications/xshell.desktop")"
grep -qx "Icon=xshell" "$ha/.local/share/applications/xshell.desktop" || fail "no Icon"
[ "$(cat "$ha/.local/share/icons/hicolor/128x128/apps/xshell.png")" = "PNG 1.0.0" ] || fail "no icon"
[ ! -e "$ha/.local/bin/xshell" ] || fail "linked into a ~/.local/bin that did not exist"
ls -A "$ha/.xshell/bin" | grep -q '^\.' && fail "temporary files left" "$(ls -A "$ha/.xshell/bin")"
ok "display: the AppImage (checksum verified), its version, the launcher (extract-and-run), the menu entry and the icon"

mkdir -p "$ha/.local/bin"
printf '#!/bin/sh\necho other\n' > "$work/app/bin/xshell"; chmod 755 "$work/app/bin/xshell"
out=$(XDISPLAY=:99 run_install app v2.0.0 2>&1) || fail "app update failed" "$out"
cmp -s "$ha/.xshell/bin/xshell.AppImage" "$www/v2.0.0/xshell-x86_64.AppImage" || fail "AppImage not updated"
[ "$(head -n 1 "$ha/.xshell/bin/xshell.AppImage.version")" = 2.0.0 ] || fail "no version marker b"
[ "$(sed -n 2p "$ha/.xshell/bin/xshell.AppImage.version")" = "$(sha256sum < "$www/v2.0.0/xshell-x86_64.AppImage" | cut -c1-64)" ] || fail "marker b without b's hash"
[ "$(readlink "$ha/.local/bin/xshell")" = "$ha/.xshell/bin/xshell" ] || fail "~/.local/bin/xshell is not the launcher"
case "$out" in *"Found another xshell command at $work/app/bin/xshell. Left it unchanged."*) ;; *) fail "no note on the other xshell" "$out" ;; esac
[ "$(cat "$work/app/bin/xshell")" = "$(printf '#!/bin/sh\necho other')" ] || fail "the other xshell was changed"
ok "re-run: the app updated, ~/.local/bin/xshell linked, another xshell on PATH named and left alone"

out=$(XDISPLAY=:99 run_install app v1.0.0 2>&1) || fail "install of an older release failed" "$out"
cmp -s "$ha/.xshell/bin/xshell.AppImage" "$www/v2.0.0/xshell-x86_64.AppImage" || fail "the app was moved back to an older release"
[ "$(head -n 1 "$ha/.xshell/bin/xshell.AppImage.version")" = 2.0.0 ] || fail "marker moved back"
# Nor the Daemon: the newer one keeps serving, and the script says so.
[ "$(serving app)" = "$dir_b" ] || fail "the Daemon was moved back to an older release" "$out"
case "$out" in *"A newer version of xshell is already installed and running. Left it unchanged."*) ;; *) fail "no note on the newer Daemon" "$out" ;; esac
ok "an older release's install.sh keeps the newer app (updated by itself) and the newer Daemon"

# A marker whose hash is not the file's says nothing: the release is installed over it.
printf 'z\n%s\n' "$(printf x | sha256sum | cut -c1-64)" > "$ha/.xshell/bin/xshell.AppImage.version"
out=$(XDISPLAY=:99 run_install app v1.0.0 2>&1) || fail "install over a stale marker failed" "$out"
cmp -s "$ha/.xshell/bin/xshell.AppImage" "$www/v1.0.0/xshell-x86_64.AppImage" || fail "a stale marker kept an older app in place"
[ "$(head -n 1 "$ha/.xshell/bin/xshell.AppImage.version")" = 1.0.0 ] || fail "the stale marker was not replaced"
out=$(XDISPLAY=:99 run_install app v2.0.0 2>&1) || fail "re-install of b failed" "$out"
ok "a marker whose hash does not match the AppImage is ignored"

# SemVer precedence for the no-downgrade decision (not sort -V).
eval "$(sed -n '/^semver_cmp() {$/,/^}$/p' "$here/install.sh")"
for c in "1.6.0 1.6.0-rjw.16 1" "1.6.0-rjw.16 1.6.0 -1" "1.6.0-rjw.15 1.6.0-rjw.15.dev.2612051900 -1" \
         "1.6.0-rjw.15.dev.2612051900 1.6.0-rjw.16 -1" "1.6.0-rjw.15 1.6.0-rjw.16 -1" "1.6.0-rjw.9 1.6.0-rjw.10 -1" \
         "1.6.0+a 1.6.0+b 0" "1.6.0-rjw.15+x 1.6.0-rjw.15 0" "1.0.0-alpha 1.0.0-alpha.1 -1" \
         "1.0.0-alpha.1 1.0.0-alpha.beta -1" "1.0.0-1 1.0.0-a -1" "1.10.0 1.9.0 1" "2.0.0 2.0.0 0" "a 1.0.0 ?" "1.0 1.0.0 ?"; do
  set -- $c
  [ "$(semver_cmp "$1" "$2")" = "$3" ] || fail "semver_cmp $1 $2 is $(semver_cmp "$1" "$2"), not $3"
done
ok "SemVer precedence: a release is newer than its prereleases, numeric identifiers are numbers, build metadata ignored"

# The app is installed under ~/.xshell/desktop.lock and never while a machine update is open.
stale() { printf 'z\n%s\n' "$(printf x | sha256sum | cut -c1-64)" > "$ha/.xshell/bin/xshell.AppImage.version"; }
skip="Skipped the xshell app: it is being updated right now. Run this command again shortly."
stale
flock "$ha/.xshell/desktop.lock" sleep 30 &
holder=$!
sleep 0.5
out=$(XDISPLAY=:99 run_install app v1.0.0 2>&1) || fail "install with the lock held failed" "$out"
kill "$holder" 2>/dev/null || true
wait "$holder" 2>/dev/null || true
case "$out" in *"$skip"*) ;; *) fail "no skip line with the lock held" "$out" ;; esac
cmp -s "$ha/.xshell/bin/xshell.AppImage" "$www/v2.0.0/xshell-x86_64.AppImage" || fail "the app was replaced while the lock was held"
mkdir -p "$ha/.xshell/server"; printf '{}' > "$ha/.xshell/server/machine-update"
out=$(XDISPLAY=:99 run_install app v1.0.0 2>&1) || fail "install with an open machine update failed" "$out"
rm "$ha/.xshell/server/machine-update"
case "$out" in *"$skip"*) ;; *) fail "no skip line with an open machine update" "$out" ;; esac
cmp -s "$ha/.xshell/bin/xshell.AppImage" "$www/v2.0.0/xshell-x86_64.AppImage" || fail "the app was replaced during a machine update"
mkdir -p "$work/noflock"
for f in /usr/bin/* /bin/*; do
  b=$(basename "$f"); [ "$b" = flock ] || [ -e "$work/noflock/$b" ] || ln -s "$f" "$work/noflock/$b"
done
m="$work/app"
out=$(env -i HOME="$m/home" XDG_RUNTIME_DIR="$m/run" PATH="$work/noflock" XSHELL_SERVICE_MECHANISM=none XSHELLD_LOGIN_ENV=0 \
  XSHELLD_TEST_TRIAL_SETTLE_MS=500 XSHELL_INSTALL_BASE="$base" XSHELL_TAG=v1.0.0 DISPLAY=:99 sh "$here/install.sh" --no-pair 2>&1) \
  || fail "install without flock failed" "$out"
case "$out" in *"Skipped the xshell app: flock is missing"*) ;; *) fail "no line about the missing flock" "$out" ;; esac
cmp -s "$ha/.xshell/bin/xshell.AppImage" "$www/v2.0.0/xshell-x86_64.AppImage" || fail "the app was replaced without the lock"
out=$(XDISPLAY=:99 run_install app v2.0.0 2>&1) || fail "re-install of 2.0.0 failed" "$out"
[ "$(head -n 1 "$ha/.xshell/bin/xshell.AppImage.version")" = 2.0.0 ] || fail "2.0.0 not installed again"
ok "the app is installed only under the desktop lock: held, an open machine update, or no flock: skipped and said so, nothing replaced"

rm "$ha/.local/bin/xshell"; printf 'mine\n' > "$ha/.local/bin/xshell"
out=$(XDISPLAY=:99 run_install app v2.0.0 2>&1) || fail "re-run with a user file failed" "$out"
[ "$(cat "$ha/.local/bin/xshell")" = mine ] || fail "a user's ~/.local/bin/xshell was replaced"
case "$out" in *"Found another xshell command at $ha/.local/bin/xshell. Left it unchanged."*) ;; *) fail "no note on ~/.local/bin/xshell" "$out" ;; esac
ok "a user's own ~/.local/bin/xshell is left alone and named"

machine app2
out=$(XDISPLAY=:99 run_install app2 v1.0.0 --no-desktop 2>&1) || fail "--no-desktop install failed" "$out"
case "$out" in *"xshell app"*) fail "--no-desktop mentioned the app" "$out" ;; esac
[ ! -e "$work/app2/home/.xshell/bin" ] || fail "--no-desktop installed the app"
out=$(run_install app2 v1.0.0 --desktop 2>&1) || fail "--desktop install failed" "$out"
cmp -s "$work/app2/home/.xshell/bin/xshell.AppImage" "$www/v1.0.0/xshell-x86_64.AppImage" || fail "--desktop did not install the app"
ok "--no-desktop skips the app with a display; --desktop installs it without one"

machine appbad
if out=$(XDISPLAY=:99 run_install appbad vappbad 2>&1); then fail "a bad AppImage checksum was accepted" "$out"; fi
case "$out" in *"The xshell app download failed verification. It was not installed. Run this command again."*) ;; *) fail "no checksum message for the app" "$out" ;; esac
[ ! -e "$work/appbad/home/.xshell/bin" ] || fail "something of the app was installed after a bad checksum"
ok "bad AppImage checksum: the app is not installed"

# ---- an unsupported platform ----
machine odd
printf '#!/bin/sh\ncase "$1" in -s) echo FreeBSD;; -m) echo x86_64;; esac\n' > "$work/odd/bin/uname"
chmod 755 "$work/odd/bin/uname"
if out=$(run_install odd v1.0.0 2>&1); then fail "an unsupported platform was accepted" "$out"; fi
case "$out" in *"xshell isn't available for FreeBSD x86_64. Installation stopped."*) ;; *) fail "no platform message" "$out" ;; esac
[ ! -e "$work/odd/home/.xshell" ] || fail "something was installed on an unsupported platform"
ok "unsupported platform refused"

# ---- publish-release.sh with a fake gh ----
sh -n "$here/publish-release.sh" || fail "publish-release.sh does not parse"
pub="$work/pub"
mkdir -p "$pub/repo/scripts" "$pub/repo/src-tauri" "$pub/bin"
cat > "$pub/bin/gh" <<'EOF'
#!/bin/sh
echo "gh $*" >> "$GH_LOG"
case "$1 $2" in
  "api repos/"*)
    case "$2" in
      */commits/*) [ "${GH_COMMIT_ON_REPO:-1}" = 1 ] || exit 1; echo '{}' ;;
      */git/ref/tags/*) [ -n "${GH_TAG_SHA:-}" ] || exit 1; echo "$GH_TAG_SHA" ;;
    esac ;;
  "release view") [ "${GH_RELEASE_EXISTS:-0}" = 1 ] || exit 1 ;;
  "release create") ;;
  "release upload") for f in "$@"; do case "$f" in */latest.json) cp "$f" "$GH_SAVE/latest.json" ;; esac; done ;;
  *) exit 2 ;;
esac
EOF
cat > "$pub/bin/file" <<'EOF'
#!/bin/sh
echo "ELF 64-bit LSB pie executable, static-pie linked, stripped"
EOF
cat > "$pub/bin/stamp" <<'EOF'
#!/bin/sh
grep -q "@@XSHELL-BUILD-V1:$2:" "$1"
EOF
# A throwaway minisign public key (never the real one) and a fake signer and verifier: a
# "signature" is the file's SHA-256; FAKE_SIGN_SKIP / FAKE_VERIFY_FAIL name a file to leave
# unsigned / to fail verification.
python3 -I -c 'import base64, os
raw = b"Ed" + os.urandom(40)
text = "untrusted comment: minisign public key: test\n" + base64.b64encode(raw).decode() + "\n"
print(base64.b64encode(text.encode()).decode())' > "$pub/key.pub"
pubkey=$(cat "$pub/key.pub")
keyid=$(python3 -I -c 'import base64, sys
raw = base64.b64decode(base64.b64decode(sys.argv[1]).decode().splitlines()[1])
print("%016X" % int.from_bytes(raw[2:10], "little"))' "$pubkey")
cat > "$pub/bin/sign" <<'EOF'
#!/bin/sh
echo "sign $(basename "$1") $2" >> "$SIGN_LOG"
[ "$(basename "$1")" = "${FAKE_SIGN_SKIP:-}" ] && exit 0
printf 'sig:%s\n' "$(sha256sum < "$1" | cut -c1-64)" > "$1.sig"
EOF
cat > "$pub/bin/verify" <<'EOF'
#!/bin/sh
[ "$1" = "$FAKE_PUBKEY" ] || exit 1
[ "$(basename "$2")" = "${FAKE_VERIFY_FAIL:-}" ] && exit 1
[ "$(cat "$3")" = "sig:$(sha256sum < "$2" | cut -c1-64)" ]
EOF
chmod 755 "$pub/bin/gh" "$pub/bin/file" "$pub/bin/stamp" "$pub/bin/sign" "$pub/bin/verify"
(
  cd "$pub/repo"
  git init -q .
  git -c user.email=t@example.invalid -c user.name=t commit -q --allow-empty -m init
  short=$(git rev-parse --short=12 HEAD)
  printf '[package]\nname = "xshell"\nversion = "9.9.9-test.1"\n' > src-tauri/Cargo.toml
  sed 's/^TAG=".*"$/TAG="v9.9.9-test.1"/' "$here/install.sh" > scripts/install.sh
  sed 's/^\( *\)\$TAG = ".*"$/\1$TAG = "v9.9.9-test.1"/' "$here/install.ps1" > scripts/install.ps1
  for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    mkdir -p "src-tauri/target/$t/release-daemon"
  done
  mkdir -p src-tauri/icons src-tauri/target/appimage
  printf 'PNG icon' > src-tauri/icons/128x128.png
  printf '.gitignore\nsrc-tauri/target/\n' > .gitignore
  git add . && git -c user.email=t@example.invalid -c user.name=t commit -q -m files
)
sha=$(git -C "$pub/repo" rev-parse HEAD)
short=$(git -C "$pub/repo" rev-parse --short=12 HEAD)
fake_daemon() { # fake_daemon <triple> <commit> [<update key id>] [<embedded public key>]
  printf '#!/bin/sh\n# @@XSHELL-BUILD-V1:%s:1@@\n# %s\necho %s\n' "$2" "${4-$pubkey}" \
    "'{\"name\":\"xshelld\",\"version\":\"9.9.9-test.1\",\"build\":{\"commit\":\"$2\",\"dirty\":null,\"time\":1},\"updateKey\":\"${3-$keyid}\"}'" \
    > "$pub/repo/src-tauri/target/$1/release-daemon/xshelld"
  chmod 755 "$pub/repo/src-tauri/target/$1/release-daemon/xshelld"
}
fake_daemon x86_64-unknown-linux-musl "$short"
fake_daemon aarch64-unknown-linux-musl "$short"
# A stand-in for bin/appimage-build's output: an "AppImage" that extracts an AppRun answering
# --version and a usr/bin/xshell holding the file <embed> (default: the Linux Daemon), and the
# BUILD receipt. fake_appimage [<commit>] [<update key id>] [<embed>]
appdir="$pub/repo/src-tauri/target/appimage"
fake_appimage() {
  cat > "$appdir/xshell-x86_64.AppImage" <<EOF
#!/bin/sh
[ "\$1" = --appimage-extract ] || exit 1
mkdir -p squashfs-root/usr/bin
printf "#!/bin/sh\necho '%s'\n" '{"version":"9.9.9-test.1","build":{"commit":"${1-$short}","dirty":null,"time":1},"updateKey":"${2-$keyid}"}' > squashfs-root/AppRun
chmod 755 squashfs-root/AppRun
{ echo ELF; cat "${3-$pub/repo/src-tauri/target/x86_64-unknown-linux-musl/release-daemon/xshelld}"; echo end; } > squashfs-root/usr/bin/xshell
EOF
  chmod 755 "$appdir/xshell-x86_64.AppImage"
  printf 'commit=%s\nbuild_dirty=\nversion=9.9.9-test.1\nappimage_sha256=%s\nglibc_floor=2.35\n' \
    "$sha" "$(sha256sum "$appdir/xshell-x86_64.AppImage" | cut -d' ' -f1)" > "$appdir/BUILD"
}
fake_appimage
mkdir -p "$pub/save"
publish() {
  : > "$pub/gh.log"
  : > "$pub/sign.log"
  env PATH="$pub/bin:/usr/bin:/bin" GH_LOG="$pub/gh.log" XSHELL_PUBLISH_ROOT="$pub/repo" \
    XSHELL_PUBLISH_STAMP="$pub/bin/stamp" SIGN_LOG="$pub/sign.log" FAKE_PUBKEY="$pubkey" \
    XSHELL_PUBLISH_SIGN="$pub/bin/sign" XSHELL_PUBLISH_VERIFY="$pub/bin/verify" \
    XSHELL_PUBLISH_PUBKEY_FILE="$pub/key.pub" XSHELL_PUBLISH_KEY_FILE=/nonexistent/key GH_SAVE="$pub/save" \
    "$@" sh "$here/publish-release.sh"
}
created() { grep -q "^gh release create" "$pub/gh.log"; }

out=$(publish env 2>&1) || fail "publish failed" "$out"
grep -q "^gh release create v9.9.9-test.1 --repo Lesani/xshell --prerelease --target $sha " "$pub/gh.log" || fail "wrong release command" "$(cat "$pub/gh.log")"
for f in xshelld-x86_64-unknown-linux-musl xshelld-x86_64-unknown-linux-musl.sha256 xshelld-aarch64-unknown-linux-musl xshelld-aarch64-unknown-linux-musl.sha256 install.sh; do
  grep -q "/$f\( \|$\)" "$pub/gh.log" || fail "release lacks $f" "$(cat "$pub/gh.log")"
done
ok "publish: pre-release of the exact commit with both builds, sidecars and install.sh"
for f in xshelld-x86_64-unknown-linux-musl xshelld-aarch64-unknown-linux-musl install.sh; do
  grep -q "/$f.sig\( \|$\)" "$pub/gh.log" || fail "release lacks $f.sig" "$(cat "$pub/gh.log")"
  grep -qx "sign $f 9.9.9-test.1" "$pub/sign.log" || fail "$f was not signed for 9.9.9-test.1" "$(cat "$pub/sign.log")"
done
grep -q "\.sha256\.sig\( \|$\)" "$pub/gh.log" && fail "a .sha256 was signed" "$(cat "$pub/gh.log")"
ok "publish: every payload signed and its .sig published; the .sha256 files are not signed"

# Under `sh -x` the trace never shows signing material (amendment 17): the default signer
# (the properties file, then `tauri signer sign`), dummy key and password, a fake tauri.
mkdir -p "$pub/repo/node_modules/.bin"
printf 'node_modules/\n' >> "$pub/repo/.gitignore"
cat > "$pub/repo/node_modules/.bin/tauri" <<'EOF'
#!/bin/sh
# fake `tauri signer sign --app-version V FILE`: needs the key in its environment.
[ -n "$TAURI_SIGNING_PRIVATE_KEY" ] && [ -n "$TAURI_SIGNING_PRIVATE_KEY_PASSWORD" ] || exit 1
printf 'sig:%s\n' "$(sha256sum < "$5" | cut -c1-64)" > "$5.sig"
EOF
chmod 755 "$pub/repo/node_modules/.bin/tauri"
printf 'TAURI_SIGNING_PRIVATE_KEY=DUMMYKEYq7Zx41\nTAURI_SIGNING_PRIVATE_KEY_PASSWORD=DUMMYPWq7Zx42\n' > "$pub/dummy.properties"
chmod 600 "$pub/dummy.properties"
: > "$pub/gh.log"
env PATH="$pub/bin:/usr/bin:/bin" GH_LOG="$pub/gh.log" XSHELL_PUBLISH_ROOT="$pub/repo" \
  XSHELL_PUBLISH_STAMP="$pub/bin/stamp" FAKE_PUBKEY="$pubkey" XSHELL_PUBLISH_VERIFY="$pub/bin/verify" \
  XSHELL_PUBLISH_PUBKEY_FILE="$pub/key.pub" XSHELL_PUBLISH_KEY_FILE="$pub/dummy.properties" GH_SAVE="$pub/save" \
  sh -x "$here/publish-release.sh" --dry-run > "$pub/trace" 2>&1 || fail "publish --dry-run under sh -x failed" "$(tail -20 "$pub/trace")"
grep -q "^+ " "$pub/trace" || fail "no trace was written"
grep -q "would run: gh release create .*xshelld-x86_64-unknown-linux-musl.sig" "$pub/trace" || fail "the default signer did not sign" "$(tail -5 "$pub/trace")"
grep -q -e DUMMYKEY -e DUMMYPW "$pub/trace" && fail "the trace shows signing material" "$(grep -e DUMMYKEY -e DUMMYPW "$pub/trace")"
ok "publish under sh -x with the default signer: the trace never shows the key or the password"

out=$(publish env FAKE_SIGN_SKIP=install.sh 2>&1) && fail "published an unsigned install.sh" "$out"
created && fail "created a release with an unsigned file"
case "$out" in *"install.sh is unsigned"*) ;; *) fail "no unsigned message" "$out" ;; esac
out=$(publish env FAKE_SIGN_SKIP=xshelld-aarch64-unknown-linux-musl 2>&1) && fail "published an unsigned Daemon" "$out"
created && fail "created a release with an unsigned Daemon"
ok "publish refuses a file the signer left unsigned"

out=$(publish env FAKE_VERIFY_FAIL=xshelld-x86_64-unknown-linux-musl 2>&1) && fail "published a bad signature" "$out"
created && fail "created a release with a signature that does not verify"
case "$out" in *"does not verify against key $keyid"*) ;; *) fail "no verification message" "$out" ;; esac
ok "publish refuses a signature that does not verify against the release key"

fake_daemon x86_64-unknown-linux-musl "$short" 0123456789ABCDEF
out=$(publish env 2>&1) && fail "published a Daemon built against another update key" "$out"
created && fail "created a release with a Daemon of another update key"
case "$out" in *"update key '0123456789ABCDEF', not the release key $keyid"*) ;; *) fail "no key message" "$out" ;; esac
fake_daemon x86_64-unknown-linux-musl "$short" ""
out=$(publish env 2>&1) && fail "published a Daemon without an update key" "$out"
created && fail "created a release with a Daemon without an update key"
fake_daemon x86_64-unknown-linux-musl "$short"
fake_daemon aarch64-unknown-linux-musl "$short" "$keyid" "no key here"
out=$(publish env 2>&1) && fail "published a foreign-machine Daemon without the release key" "$out"
created && fail "created a release with a foreign-machine Daemon without the release key"
fake_daemon aarch64-unknown-linux-musl "$short"
ok "publish refuses a Daemon whose updateKey is not the release key id, or that lacks the public key"

# ---- the Linux Desktop AppImage ----
rm -f "$pub/save/latest.json"
out=$(publish env 2>&1) || fail "publish with the AppImage failed" "$out"
for f in xshell-x86_64.AppImage xshell-x86_64.AppImage.sha256 xshell-x86_64.AppImage.sig xshell-128.png; do
  grep -q "/$f\( \|$\)" "$pub/gh.log" || fail "release lacks $f" "$(cat "$pub/gh.log")"
done
grep -q "xshell-128.png.sig" "$pub/gh.log" && fail "the icon was signed"
grep -qx "sign xshell-x86_64.AppImage 9.9.9-test.1" "$pub/sign.log" || fail "the AppImage was not signed for 9.9.9-test.1"
[ "$(tail -n 1 "$pub/gh.log" | cut -d' ' -f1-5)" = "gh release upload v9.9.9-test.1 --repo" ] || fail "latest.json is not uploaded last" "$(cat "$pub/gh.log")"
python3 -I - "$pub/save/latest.json" <<'EOF' || fail "wrong latest.json" "$(cat "$pub/save/latest.json")"
import hashlib, json, sys
m = json.load(open(sys.argv[1]))
assert m["version"] == "9.9.9-test.1" and m["notes"] and m["pub_date"].endswith("Z")
assert set(m["platforms"]) == {"linux-x86_64", "linux-x86_64-appimage"}
for p in m["platforms"].values():
    assert p["url"] == "https://get.xshell.sh/release/v9.9.9-test.1/xshell-x86_64.AppImage", p
    assert p["signature"].startswith("sig:"), p
EOF
ok "publish: the AppImage with .sha256, .sig (--app-version) and the icon, then latest.json for linux-x86_64(-appimage)"

out=$(publish env FAKE_SIGN_SKIP=xshell-x86_64.AppImage 2>&1) && fail "published an unsigned AppImage" "$out"
created && fail "created a release with an unsigned AppImage"
fake_appimage "$short" 0123456789ABCDEF
out=$(publish env 2>&1) && fail "published an AppImage of another update key" "$out"
created && fail "created a release with an AppImage of another update key"
fake_appimage 0123456789ab
out=$(publish env 2>&1) && fail "published an AppImage of another commit" "$out"
created && fail "created a release with an AppImage of another commit"
fake_appimage "$short" "$keyid" "$pub/key.pub"
out=$(publish env 2>&1) && fail "published an AppImage that does not embed the Daemon" "$out"
created && fail "created a release with an AppImage without the Daemon"
fake_appimage
mv "$appdir/BUILD" "$appdir/BUILD.ok"
out=$(publish env 2>&1) && fail "published an AppImage without its receipt" "$out"
created && fail "created a release without the AppImage receipt"
sed "s/^commit=.*/commit=0000000000000000000000000000000000000000/" "$appdir/BUILD.ok" > "$appdir/BUILD"
out=$(publish env 2>&1) && fail "published an AppImage whose receipt names another commit" "$out"
created && fail "created a release with a foreign AppImage receipt"
mv "$appdir/BUILD.ok" "$appdir/BUILD"
echo x >> "$appdir/xshell-x86_64.AppImage"
out=$(publish env 2>&1) && fail "published an AppImage that does not match its receipt" "$out"
created && fail "created a release with a changed AppImage"
fake_appimage
mv "$appdir/xshell-x86_64.AppImage" "$appdir/x"
out=$(publish env 2>&1) && fail "published without the AppImage" "$out"
created && fail "created a release without the AppImage"
mv "$appdir/x" "$appdir/xshell-x86_64.AppImage"
ok "publish refuses an unsigned AppImage, a wrong key or commit, no embedded Daemon, a missing or foreign receipt, a changed or missing AppImage"

out=$(publish env GH_COMMIT_ON_REPO=0 2>&1) && fail "published a commit missing on the repo" "$out"
created && fail "created a release for a commit missing on the repo"
ok "publish refuses a commit that is not on the repository"

out=$(publish env GH_RELEASE_EXISTS=1 2>&1) && fail "published over an existing release" "$out"
created && fail "created a release that exists"
ok "publish refuses an existing release"

out=$(publish env GH_TAG_SHA=0000000000000000000000000000000000000000 2>&1) && fail "published over a tag at another commit" "$out"
created && fail "created a release over a foreign tag"
out=$(publish env GH_TAG_SHA="$sha" 2>&1) || fail "a tag at the same commit was refused" "$out"
ok "publish refuses a tag at another commit, accepts one at this commit"

grep -q "xshell-windows-x86_64" "$pub/gh.log" && fail "published a Windows file that is not there"
grep -q "/install.ps1\( \|$\)" "$pub/gh.log" && fail "published install.ps1 without a Windows build"
# A stand-in for `bin/windows-build --nsis` output: the installer, the Desktop it was bundled
# from (holding the Daemon and the public key), the bare Daemon and the receipt.
win="$pub/win"
mkdir -p "$win"
printf 'MZ fake daemon %s' "$pubkey" > "$win/xshelld.exe"
dsha=$(sha256sum "$win/xshelld.exe" | cut -d' ' -f1)
{ printf 'MZ fake desktop %s ' "$pubkey"; cat "$win/xshelld.exe"; } > "$win/xshell.exe"
printf 'MZ fake NSIS installer' > "$win/xshell-windows-x86_64-setup.exe"
fake_win_build() { # fake_win_build [<field>=<value> ...]: the receipt, with fields replaced
  python3 -I - "$win/BUILD" "$@" <<EOF
import sys
path, *over = sys.argv[1:]
f = {
  "version": "9.9.9-test.1-202612051200-${short%??}", "app_version": "9.9.9-test.1", "commit": "$sha",
  "mode": "release", "test_key": "no", "update_key": "$keyid",
  "setup": "xshell-windows-x86_64-setup.exe",
  "setup_sha256": "$(sha256sum "$win/xshell-windows-x86_64-setup.exe" | cut -d' ' -f1)",
  "setup_from_xshell_sha256": "$(sha256sum "$win/xshell.exe" | cut -d' ' -f1)",
  "daemon_version": '{"name":"xshelld","version":"9.9.9-test.1","build":{"commit":"$short","dirty":null,"time":1},"updateKey":"$keyid"}',
  "embeds": "XSHELL_DAEMON_ASSET=$dsha",
}
for o in over:
    k, v = o.split("=", 1)
    f[k] = v
open(path, "w").write("".join(f"{k}={v}\n" for k, v in f.items()))
EOF
}
fake_win_build
rm -f "$pub/save/latest.json"
out=$(publish env XSHELL_PUBLISH_WINDOWS_DIR="$win" 2>&1) || fail "publish with a Windows build failed" "$out"
for f in xshell-windows-x86_64-setup.exe xshell-windows-x86_64-setup.exe.sha256 xshell-windows-x86_64-setup.exe.sig \
  install.ps1 install.ps1.sig install.sh xshelld-x86_64-pc-windows-msvc.exe xshelld-x86_64-pc-windows-msvc.exe.sha256 \
  xshelld-x86_64-pc-windows-msvc.exe.sig; do
  grep -q "/$f\( \|$\)" "$pub/gh.log" || fail "release lacks $f" "$(cat "$pub/gh.log")"
done
grep -q "xshell-windows-x86_64.zip" "$pub/gh.log" && fail "published a Windows zip"
grep -q "/xshell.exe\( \|$\)" "$pub/gh.log" && fail "published the bare Windows Desktop"
for f in xshell-windows-x86_64-setup.exe xshelld-x86_64-pc-windows-msvc.exe install.ps1; do
  grep -qx "sign $f 9.9.9-test.1" "$pub/sign.log" || fail "$f was not signed for 9.9.9-test.1" "$(cat "$pub/sign.log")"
done
python3 -I - "$pub/save/latest.json" "$win/xshell-windows-x86_64-setup.exe" <<'EOF' || fail "wrong latest.json with Windows" "$(cat "$pub/save/latest.json")"
import hashlib, json, sys
m = json.load(open(sys.argv[1]))
assert set(m["platforms"]) == {"linux-x86_64", "linux-x86_64-appimage", "windows-x86_64", "windows-x86_64-nsis"}, m
for k in ("windows-x86_64", "windows-x86_64-nsis"):
    p = m["platforms"][k]
    assert p["url"] == "https://get.xshell.sh/release/v9.9.9-test.1/xshell-windows-x86_64-setup.exe", p
    assert p["signature"] == "sig:%s\n" % hashlib.sha256(open(sys.argv[2], "rb").read()).hexdigest(), p
assert m["platforms"]["linux-x86_64"]["url"].endswith("/xshell-x86_64.AppImage")
EOF
ok "publish: the Windows installer with .sha256 and .sig (--app-version), install.ps1, the bare Daemon; latest.json windows-x86_64(-nsis) names the installer; no zip"
out=$(publish env XSHELL_PUBLISH_WINDOWS_DIR="$win" XSHELL_PUBLISH_GET_URL=http://127.0.0.1:9/ 2>&1) || fail "publish with another get URL failed" "$out"
grep -q '"url": "http://127.0.0.1:9/release/v9.9.9-test.1/xshell-windows-x86_64-setup.exe"' "$pub/save/latest.json" || fail "the get URL is not used for Windows" "$(cat "$pub/save/latest.json")"
ok "publish: the Windows URL in latest.json follows XSHELL_PUBLISH_GET_URL"

refused() { # refused <what>: the last publish must fail and create nothing
  out=$(publish env XSHELL_PUBLISH_WINDOWS_DIR="$win" "$@" 2>&1) && fail "published: $what" "$out"
  created && fail "created a release: $what"
  return 0
}
what="unsigned installer"; refused FAKE_SIGN_SKIP=xshell-windows-x86_64-setup.exe
case "$out" in *"xshell-windows-x86_64-setup.exe is unsigned"*) ;; *) fail "no unsigned message for the installer" "$out" ;; esac
what="installer signature that does not verify"; refused FAKE_VERIFY_FAIL=xshell-windows-x86_64-setup.exe
mv "$win/xshelld.exe" "$win/xshelld.exe.ok"
what="no xshelld.exe"; refused
printf 'MZ another daemon %s' "$pubkey" > "$win/xshelld.exe"
what="a Daemon that is not the embedded one"; refused
mv "$win/xshelld.exe.ok" "$win/xshelld.exe"
for field in "commit=0000000000000000000000000000000000000000" mode=tests test_key=yes app_version=9.9.9-test.2 \
  setup=xshell_9.9.9-test.1_x64-setup.exe "setup_sha256=$(printf x | sha256sum | cut -d' ' -f1)" \
  "setup_from_xshell_sha256=$(printf x | sha256sum | cut -d' ' -f1)" \
  'daemon_version={"version":"9.9.9-test.1","build":{"commit":"'"$short"'","dirty":null},"updateKey":"0123456789ABCDEF"}' \
  'daemon_version={"version":"9.9.9-test.1","build":{"commit":"'"$short"'","dirty":"1a2b"},"updateKey":"'"$keyid"'"}' \
  daemon_version=; do
  fake_win_build "$field"
  what="receipt with $field"; refused
done
fake_win_build
mv "$win/BUILD" "$win/BUILD.ok"
what="no receipt"; refused
mv "$win/BUILD.ok" "$win/BUILD"
echo tampered >> "$win/xshell-windows-x86_64-setup.exe"
what="an installer that does not match its receipt"; refused
printf 'MZ fake NSIS installer' > "$win/xshell-windows-x86_64-setup.exe"
fake_win_build
ok "publish refuses an unsigned or unverifiable installer, a missing or foreign Daemon, and a receipt that is missing, of another commit, mode, key, version or file, or of a dirty or foreign-key Daemon"
recommit() { # recommit <message>: commit the fake repo and rebuild every fake for the new commit
  git -C "$pub/repo" -c user.email=t@example.invalid -c user.name=t commit -q -am "$1"
  sha=$(git -C "$pub/repo" rev-parse HEAD); short=$(git -C "$pub/repo" rev-parse --short=12 HEAD)
  fake_daemon x86_64-unknown-linux-musl "$short"; fake_daemon aarch64-unknown-linux-musl "$short"
  fake_appimage; fake_win_build
}
sed -i 's/^\( *\)\$TAG = ".*"$/\1$TAG = "v0.0.1"/' "$pub/repo/scripts/install.ps1"
recommit pin-ps1
what="install.ps1 pinned to another release"; refused
case "$out" in *"scripts/install.ps1 is pinned to v0.0.1"*) ;; *) fail "no install.ps1 pin message" "$out" ;; esac
sed -i 's/^\( *\)\$TAG = ".*"$/\1$TAG = "v9.9.9-test.1"/' "$pub/repo/scripts/install.ps1"
recommit pin-ps1-back
out=$(publish env XSHELL_PUBLISH_WINDOWS_DIR="$win" 2>&1) || fail "publish after re-pinning failed" "$out"
ok "publish refuses an install.ps1 pinned to another release"
zipdir="$pub/winzip"; mkdir -p "$zipdir"; printf 'PK' > "$zipdir/xshell-windows-x86_64.zip"
out=$(publish env XSHELL_PUBLISH_WINDOWS_DIR="$zipdir" 2>&1) && fail "published from a directory holding only a Windows zip" "$out"
created && fail "created a release from a Windows zip"
case "$out" in *"ships as the installer now"*) ;; *) fail "no zip message" "$out" ;; esac
ok "publish refuses a Windows directory that holds the old zip instead of the installer"

fake_daemon aarch64-unknown-linux-musl 0123456789ab
out=$(publish env 2>&1) && fail "published a build of another commit" "$out"
created && fail "created a release with a foreign build"
fake_daemon aarch64-unknown-linux-musl "$short"
ok "publish refuses a build whose stamp names another commit"

sed -i 's/^TAG=".*"$/TAG="v0.0.1"/' "$pub/repo/scripts/install.sh"
git -C "$pub/repo" -c user.email=t@example.invalid -c user.name=t commit -q -am pin
out=$(publish env 2>&1) && fail "published with a wrongly pinned install.sh" "$out"
created && fail "created a release with a wrongly pinned install.sh"
ok "publish refuses an install.sh pinned to another release"

echo dirty >> "$pub/repo/scripts/install.sh"
out=$(publish env 2>&1) && fail "published from a dirty tree" "$out"
created && fail "created a release from a dirty tree"
ok "publish refuses a dirty tree"

echo "all $passed install/publish tests passed"
