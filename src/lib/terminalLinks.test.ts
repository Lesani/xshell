// @vitest-environment happy-dom
import { describe, expect, it, vi } from "vitest";
import { Terminal } from "@xterm/xterm";
import { activateLink, isHttpLink, oscLinkHandler } from "./terminalLinks";

function click(mods: { ctrlKey?: boolean; metaKey?: boolean } = {}): MouseEvent {
  return new MouseEvent("click", { ...mods, cancelable: true });
}

describe("terminal links", () => {
  it("opens http(s) links on Ctrl+click or Cmd+click only", () => {
    const open = vi.fn();
    expect(activateLink(click(), "https://example.com/x", open)).toBe(false);
    expect(open).not.toHaveBeenCalled();

    const ev = click({ ctrlKey: true });
    expect(activateLink(ev, "https://example.com/x", open)).toBe(true);
    expect(ev.defaultPrevented).toBe(true);
    expect(activateLink(click({ metaKey: true }), "http://localhost:8080/cb", open)).toBe(true);
    expect(open.mock.calls).toEqual([["https://example.com/x"], ["http://localhost:8080/cb"]]);
  });

  it("never opens other schemes", () => {
    const open = vi.fn();
    for (const uri of ["file:///etc/passwd", "javascript:alert(1)", "vscode://x", "https://", "not a url"]) {
      expect(isHttpLink(uri)).toBe(false);
      expect(activateLink(click({ ctrlKey: true }), uri, open)).toBe(false);
    }
    expect(open).not.toHaveBeenCalled();
  });

  it("is xterm's OSC 8 handler, http(s) only", () => {
    const open = vi.fn();
    const h = oscLinkHandler(open);
    expect(h.allowNonHttpProtocols).toBe(false);
    h.activate(click(), "https://example.com/x", { start: { x: 1, y: 1 }, end: { x: 4, y: 1 } });
    expect(open).not.toHaveBeenCalled();
    h.activate(click({ ctrlKey: true }), "https://example.com/x", { start: { x: 1, y: 1 }, end: { x: 4, y: 1 } });
    expect(open).toHaveBeenCalledWith("https://example.com/x");
    // The option xterm reads.
    const term = new Terminal({ linkHandler: h, allowProposedApi: true });
    expect(term.options.linkHandler).toBe(h);
    term.dispose();
  });
});
