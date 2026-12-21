// Exercise the Daemon's real adapter at the probe's 90x24 grid.
#include "../../src-tauri/crates/xshelld/src/server/terminal_state.c"
#include <stdio.h>
#include <stdlib.h>

int main(void) {
    GhosttyTerminal t = xs_vt_new(90, 24, 2 * 1024 * 1024);
    if (!t) return EXIT_FAILURE;
    uint8_t input[8192];
    size_t n;
    while ((n = fread(input, 1, sizeof input, stdin)) != 0)
        ghostty_terminal_vt_write(t, input, n);
    static uint8_t out[4 * 1024 * 1024], temp[16 * 1024 * 1024];
    n = xs_vt_snapshot(t, out, sizeof out, temp, sizeof temp, false);
    ghostty_terminal_free(t);
    return n && !ferror(stdin) && fwrite(out, 1, n, stdout) == n && !fflush(stdout)
        ? EXIT_SUCCESS : EXIT_FAILURE;
}
