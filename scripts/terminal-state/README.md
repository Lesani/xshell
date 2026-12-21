# Daemon Terminal state

Run `scripts/terminal-state/prepare.sh [rust-target] [absolute-output-directory]` with Zig 0.17.0. It builds pinned Ghostty source, not a downloaded executable. The default destination is `~/.cache/xshell/libghostty-vt/58deb5fb92503433c9da25047f9e7932b0ef1a2c/<rust-target>`. Cargo uses the static library there without network access. For offline hosts transfer the prepared target directory, including `xshell-target`, and set `XSHELL_GHOSTTY_PREFIX` to its absolute path. On Windows the default cache is under the build user's profile. Use `x86_64-pc-windows-gnu` for the xshell Windows build VM. The header and library must match the target. Keep the upstream license and dependency notices with distribution artifacts.

On macOS, rerun `prepare.sh` if an existing cache has any `lib/libghostty-vt*.dylib` files, even when `xshell-target` is current. The script moves these to `dynamic/` so Apple ld finds only the static archive when linking the test harness.

## Compatibility probe

For [ADR-0024](../../docs/adr/0024-daemon-terminal-state.md). No runtime dependency. From the xshell checkout with npm dependencies installed, Zig 0.17.0, a C compiler and Node 22 on Linux:

```sh
g=$(mktemp -d)
git clone --depth 1 --branch vt-1.1.0 https://github.com/ghostty-org/ghostty.git "$g/src"
test "$(git -C "$g/src" rev-parse HEAD)" = 58deb5fb92503433c9da25047f9e7932b0ef1a2c || exit 1
(cd "$g/src" && zig build -Demit-lib-vt -Doptimize=ReleaseFast -j4)
prefix=$g/src/zig-out
cc -Wall -Wextra -Werror -I"$prefix/include" scripts/terminal-state/snapshot.c \
  -L"$prefix/lib" -Wl,-rpath,"$prefix/lib" -lghostty-vt -o "$g/probe"
node scripts/terminal-state/check.mjs "$g/probe"
```

Optional second argument: a **synthetic, offline** Pi 1.10.0 PTY capture at 90 columns by 24 rows ending before Pi exits. Never check in a real conversation. The test repeats the redraw portion beyond the old replay capacity, not the mouse setup. It compares text, cursor position, active screen, xterm modes and actual wheel bytes against a continuously attached xterm.js. It does not compare all cell attributes or run the Daemon.

Linux results with the pinned Ghostty source and xshell `8079afb`: synthetic Pi redraws 2,300,087 bytes → 413 bytes; locally captured Pi redraws 2,305,396 bytes → 2,532 bytes. Both restored SGR wheel reporting. Split CSI and UTF-8, shell history with a trailing empty line and return from fullscreen also matched. These are small fixed screens, not general compression ratios.

The probe uses the same bounded C adapter as the Daemon. It makes a temporary Ghostty clone to see the primary screen. Mobile has a smaller output budget than the probe. Before shipping, test the limits and remaining state described in the ADR. In particular, preserve custom colors without installing Ghostty's default palette on clients, and test the cost of projecting large primary histories behind fullscreen applications.
