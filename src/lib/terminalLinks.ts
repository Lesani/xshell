import type { ILinkHandler } from "@xterm/xterm";

// Links in a Terminal open in this computer's browser on Ctrl+click (Cmd+click on macOS),
// like Windows Terminal, VS Code and iTerm: a plain click selects text instead. Plain-text
// URLs (WebLinksAddon) and OSC 8 hyperlinks (which Claude Code prints) follow the same
// rule, http/https only (#129). The Rust side checks the URL again before opening it.

export type OpenUrl = (url: string) => void;

export function isHttpLink(uri: string): boolean {
  try {
    const u = new URL(uri);
    return (u.protocol === "http:" || u.protocol === "https:") && u.host !== "";
  } catch {
    return false;
  }
}

/** Opens `uri` when the click held Ctrl or Cmd; returns whether it did. */
export function activateLink(ev: MouseEvent, uri: string, open: OpenUrl): boolean {
  if (!ev.ctrlKey && !ev.metaKey) return false;
  if (!isHttpLink(uri)) return false;
  ev.preventDefault();
  open(uri);
  return true;
}

/**
 * xterm's handler for OSC 8 hyperlinks. Without one, xterm asks with `confirm()` and calls
 * `window.open`, which does nothing in the Tauri WebView. `allowNonHttpProtocols` stays
 * off, so xterm does not even underline other schemes.
 */
export function oscLinkHandler(open: OpenUrl): ILinkHandler {
  return {
    activate: (ev, text) => {
      activateLink(ev, text, open);
    },
    allowNonHttpProtocols: false,
  };
}
