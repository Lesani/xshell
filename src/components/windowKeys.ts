import { detectPlatform, type Platform } from "../shells";

/** Windows: Alt+F4 closes the window. xterm turns it into an escape sequence for the
 * program and cancels the key event, so WebView2 never gave it to the window and a focused
 * Terminal kept the window open (Lesani/xshell#159). Returns whether xterm must leave the
 * event alone (the custom key handler then returns false), so the window closes the way
 * its close button does, with the close prompt. Other Alt keys still reach the program;
 * on Linux and macOS nothing changes (the window manager owns Alt+F4 there).
 */
export function isWindowCloseKey(
  ev: Pick<KeyboardEvent, "key" | "altKey" | "ctrlKey" | "metaKey">,
  platform: Platform = detectPlatform(),
): boolean {
  return platform === "windows" && ev.key === "F4" && ev.altKey && !ev.ctrlKey && !ev.metaKey;
}
