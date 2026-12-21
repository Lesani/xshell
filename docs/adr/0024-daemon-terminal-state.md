# 0024. Reconnect to Terminal state, not a byte window

Implemented on the 1.6.1 development branch. The compatibility probe in `scripts/terminal-state` uses the Daemon adapter. Release verification is pending.

## Why

Pi 1.10 enters the alternate screen and enables SGR mouse reporting at startup. The Daemon keeps 2 MiB of recent PTY output. After enough redraws, the startup commands are gone. On attach, resetting xterm.js and replaying the tail leaves it on the normal screen without mouse reporting. Page Up still reaches Pi but the wheel does not. Reopening Desktop requests the same incomplete replay. A larger byte buffer only delays the failure.

## Decision

Keep a headless terminal emulator in the Daemon for **every** Terminal, including shells. Use [libghostty-vt 1.1.0](https://github.com/ghostty-org/ghostty/tree/vt-1.1.0), not the Ghostty application. Feed the emulator original PTY output and actual grid changes in order, even with no viewers. Keep bounded primary-screen history separately from screen state. Evicting old lines must never reset input modes or the active screen. Pi, not the Daemon, owns the transcript inside its fullscreen UI.

On attach or output loss, send a self-contained rendering of current state, then live bytes starting exactly after the snapshot. Keep xterm.js on Desktop and Mobile. Test a VT projection on the existing output stream first. Ghostty binary snapshots are not an xterm.js format. Do not send old raw stream history or replay side effects such as clipboard writes, terminal queries or bells. Keep the existing authority for PTY answers; the headless observer must not also answer. No extra traffic through the Relay while Terminal View is closed.

## Gates before replacing replay

1. Compare a continuously attached xterm.js with a fresh one after attach **and subsequent output**. Check both screens across fullscreen exit, cursor and saved cursor, wrapping and margins, styles, Unicode widths, tab stops, keyboard, mouse protocol and encoding, paste, and unfinished CSI/OSC/UTF-8. A formatter for the active screen alone cannot restore the hidden primary screen. Do not ship that as complete recovery.
2. Order attach with output, resize and detach. Make a single cut, queue later bytes once, and never hold the PTY reader while waiting for a client. Bound history, serialization, continuation and slow-client queues. Recover using a new state cut, not an arbitrary suffix. Test two Desktops and the Mobile size handoff, including a stalled viewer. Respect existing frame sizes and pacing. If the wire format has to change, negotiate it in `xshell-protocol` before use.
3. Keep the existing prompt recognizer until parity tests show that replacing its `vt100` grid preserves Chat View and input decisions. Measure memory per Terminal and CPU under sustained redraws, with and without viewers. Exercise the original Pi wheel case on real artifacts, Claude, shells and fullscreen editors, including reconnect without restarting the PTY.
4. Pin source and toolchain, verify reproducible Linux musl, Windows and macOS builds, and include licenses and notices for the actual linked dependencies. Ghostty's MIT license permits commercial distribution. The [dependency manifest](https://github.com/ghostty-org/ghostty/blob/vt-1.1.0/deps/libghostty-vt-third-party.json) lists permissive alternatives and Unicode data terms. No change to free Terminal View or paid Push (ADR-0006, ADR-0020).
