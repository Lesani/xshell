import type { Terminal } from "@xterm/xterm";

// xterm's `onData` carries two kinds of bytes: what the person typed, pasted, clicked or
// scrolled, and what the emulator answers by itself when the program asks (a cursor-position
// report for `CSI 6 n`, device attributes for `CSI c`, focus reports). Only the first is an
// interaction: the second must reach the program without taking the Terminal's size, or a
// Desktop that merely shows a Terminal takes it from the one in use (#127 review).
// xterm fires its internal `onUserInput` synchronously right before `onData` for the first
// kind only, so the flag it sets tells the two apart.

export interface UserInputTracker {
  /** Whether the `onData` being handled is the person's input; call once per `onData`. */
  consume(): boolean;
  dispose(): void;
}

export function trackUserInput(term: Terminal): UserInputTracker {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const service = (term as any)._core?.coreService;
  if (!service?.onUserInput) {
    // Not this xterm: everything counts as input, as before.
    return { consume: () => true, dispose() {} };
  }
  let user = false;
  const sub = service.onUserInput(() => { user = true; });
  return {
    consume() { const u = user; user = false; return u; },
    dispose() { sub.dispose(); },
  };
}
