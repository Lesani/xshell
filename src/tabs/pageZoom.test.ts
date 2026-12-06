// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { CtrlKeyState, installPageZoomGuard, isPinchWheel, isZoomKey, wheelZoomKind } from "./pageZoom";

const key = (key: string, code: string, ctrlKey: boolean, opts: { altGr?: boolean; t?: number; repeat?: boolean } = {}) => ({
  key, code, ctrlKey, timeStamp: opts.t ?? 0, repeat: opts.repeat ?? false,
  getModifierState: (k: string) => k === "AltGraph" && !!opts.altGr,
});
const pointer = (ctrlKey: boolean, altGr = false) => ({ ctrlKey, getModifierState: (k: string) => k === "AltGraph" && altGr });
const wheel = (ctrlKey: boolean, altGr = false) => pointer(ctrlKey, altGr);
/** A state known to have no Ctrl key down: a plain key went by. */
function clean() {
  const s = new CtrlKeyState();
  s.key("keydown", key("a", "KeyA", false));
  s.key("keyup", key("a", "KeyA", false));
  expect(s.noCtrlKnown).toBe(true);
  return s;
}

describe("wheelZoomKind", () => {
  it("a wheel without Ctrl is not about zoom", () => {
    expect(wheelZoomKind(false, false)).toBe("none");
    expect(wheelZoomKind(false, true)).toBe("none");
  });
  it("Ctrl+wheel is a pinch only when no Ctrl is known to be down", () => {
    expect(wheelZoomKind(true, true)).toBe("pinch");
    expect(wheelZoomKind(true, false)).toBe("font");
  });
});

describe("isZoomKey", () => {
  it("knows the page zoom keys", () => {
    for (const k of ["=", "+", "-", "_", "0"]) {
      expect(isZoomKey({ key: k, ctrlKey: true })).toBe(true);
      expect(isZoomKey({ key: k, ctrlKey: false, metaKey: true })).toBe(true);
    }
  });
  it("needs Ctrl or Cmd and no Alt", () => {
    expect(isZoomKey({ key: "=", ctrlKey: false })).toBe(false);
    expect(isZoomKey({ key: "=", ctrlKey: true, altKey: true })).toBe(false);
    expect(isZoomKey({ key: "v", ctrlKey: true })).toBe(false);
  });
});

describe("CtrlKeyState", () => {
  it("is unknown at start, and unknown counts as a real Ctrl", () => {
    const s = new CtrlKeyState();
    expect(s.noCtrlKnown).toBe(false);
    expect(isPinchWheel(wheel(true), s)).toBe(false);
  });
  it("a plain pinch after a known-clean state is a pinch", () => {
    expect(isPinchWheel(wheel(true), clean())).toBe(true);
  });
  it("follows the Control key", () => {
    const s = clean();
    s.key("keydown", key("Control", "ControlLeft", true, { t: 100 }));
    expect(isPinchWheel(wheel(true), s)).toBe(false);
    s.key("keyup", key("Control", "ControlLeft", false, { t: 300 }));
    expect(isPinchWheel(wheel(true), s)).toBe(true);
  });
  it("tracks left and right Ctrl apart", () => {
    const s = clean();
    s.key("keydown", key("Control", "ControlLeft", true, { t: 100 }));
    s.key("keydown", key("Control", "ControlRight", true, { t: 300 }));
    s.key("keyup", key("Control", "ControlLeft", true, { t: 500 }));
    expect(s.noCtrlKnown).toBe(false);
    s.key("keyup", key("Control", "ControlRight", false, { t: 700 }));
    expect(s.noCtrlKnown).toBe(true);
  });
  it("refocus with Ctrl held, then Shift, then wheel: real", () => {
    const s = clean();
    s.blur();
    s.key("keydown", key("Shift", "ShiftLeft", true, { t: 100 }));
    s.key("keyup", key("Shift", "ShiftLeft", true, { t: 200 }));
    expect(isPinchWheel(wheel(true), s)).toBe(false);
  });
  it("a Ctrl flag while no tracked Ctrl is down makes the state unknown (pressed while unfocused)", () => {
    const s = clean();
    s.pointer(pointer(true));
    expect(isPinchWheel(wheel(true), s)).toBe(false);
    s.pointer(pointer(false));
    expect(isPinchWheel(wheel(true), s)).toBe(true);
  });
  it("Right Ctrl held, AltGr tapped, wheel: real", () => {
    const s = clean();
    s.key("keydown", key("Control", "ControlRight", true, { t: 100 }));
    // Windows AltGr: a synthetic Left Ctrl keydown, then AltGraph, both at once.
    s.key("keydown", key("Control", "ControlLeft", true, { t: 500 }));
    s.key("keydown", key("AltGraph", "AltRight", true, { altGr: true, t: 501 }));
    s.pointer(pointer(false, true)); // a touch pointer during AltGr, no Ctrl flag
    s.key("keyup", key("AltGraph", "AltRight", true, { t: 700 }));
    s.key("keyup", key("Control", "ControlLeft", true, { t: 701 }));
    expect(isPinchWheel(wheel(true), s)).toBe(false);
  });
  it("AltGr alone is no Ctrl: a pinch while AltGr is held stays a pinch", () => {
    const s = clean();
    s.key("keydown", key("Control", "ControlLeft", true, { t: 500 }));
    s.key("keydown", key("AltGraph", "AltRight", true, { altGr: true, t: 501 }));
    expect(isPinchWheel(wheel(true, true), s)).toBe(true);
    s.key("keydown", key("@", "KeyQ", true, { altGr: true, t: 600 }));
    expect(isPinchWheel(wheel(true, true), s)).toBe(true);
  });
  it("Ctrl+Alt character typed by hand, Alt released, wheel: real", () => {
    const s = clean();
    s.key("keydown", key("Control", "ControlLeft", true, { t: 100 }));
    s.key("keydown", key("Alt", "AltLeft", true, { t: 300 }));
    // Chromium on Windows: the character comes as AltGraph without the Ctrl flag.
    s.key("keydown", key("€", "KeyE", false, { altGr: true, t: 500 }));
    s.key("keyup", key("€", "KeyE", false, { altGr: true, t: 600 }));
    s.key("keyup", key("Alt", "AltLeft", true, { t: 700 }));
    expect(isPinchWheel(wheel(true), s)).toBe(false);
  });
  it("a held Left Ctrl is not taken for AltGr's synthetic one", () => {
    const s = clean();
    s.key("keydown", key("Control", "ControlLeft", true, { t: 100 }));
    s.key("keydown", key("AltGraph", "AltRight", true, { altGr: true, t: 400 }));
    s.key("keyup", key("AltGraph", "AltRight", true, { t: 500 }));
    expect(isPinchWheel(wheel(true), s)).toBe(false);
  });
  it("after the window lost focus the state is unknown again", () => {
    const s = clean();
    s.blur();
    expect(isPinchWheel(wheel(true), s)).toBe(false);
  });
});

describe("installPageZoomGuard (DOM)", () => {
  let state: CtrlKeyState, off: () => void, child: HTMLElement;
  beforeEach(() => {
    state = new CtrlKeyState();
    off = installPageZoomGuard(window, state);
    child = document.createElement("div");
    document.body.append(child);
  });
  afterEach(() => { off(); child.remove(); });

  const ctrlWheel = (target: EventTarget, ctrlKey = true) => {
    const ev = new WheelEvent("wheel", { ctrlKey, deltaY: -100, bubbles: true, cancelable: true });
    // happy-dom's WheelEvent is a UIEvent without modifier flags.
    Object.defineProperty(ev, "ctrlKey", { value: ctrlKey });
    target.dispatchEvent(ev);
    return ev;
  };

  it("tracks keys in the capture phase, before a child that stops propagation", () => {
    child.addEventListener("keydown", (e) => e.stopPropagation());
    child.addEventListener("keyup", (e) => e.stopPropagation());
    child.dispatchEvent(new KeyboardEvent("keydown", { key: "Control", code: "ControlLeft", ctrlKey: true, bubbles: true }));
    expect(state.noCtrlKnown).toBe(false);
    child.dispatchEvent(new KeyboardEvent("keyup", { key: "Control", code: "ControlLeft", bubbles: true }));
    expect(state.noCtrlKnown).toBe(true);
  });

  it("cancels Ctrl+wheel even when a child stops its propagation", () => {
    child.addEventListener("wheel", (e) => e.stopPropagation());
    expect(ctrlWheel(child).defaultPrevented).toBe(true);
    expect(ctrlWheel(child, false).defaultPrevented).toBe(false);
  });

  it("its wheel listener is not passive: the cancel takes effect", () => {
    // Control: this DOM ignores preventDefault in a passive listener.
    off();
    const passive = (e: Event) => { if ((e as WheelEvent).ctrlKey) e.preventDefault(); };
    window.addEventListener("wheel", passive, { capture: true, passive: true });
    expect(ctrlWheel(document.body).defaultPrevented).toBe(false);
    window.removeEventListener("wheel", passive, { capture: true });
    off = installPageZoomGuard(window, state);
    expect(ctrlWheel(document.body).defaultPrevented).toBe(true);
  });

  it("cancels the zoom keys outside a Terminal, even below a child that stops propagation", () => {
    child.addEventListener("keydown", (e) => e.stopPropagation());
    for (const k of ["=", "+", "-", "0"]) {
      const ev = new KeyboardEvent("keydown", { key: k, ctrlKey: true, bubbles: true, cancelable: true });
      child.dispatchEvent(ev);
      expect(ev.defaultPrevented).toBe(true);
    }
    const v = new KeyboardEvent("keydown", { key: "v", ctrlKey: true, bubbles: true, cancelable: true });
    child.dispatchEvent(v);
    expect(v.defaultPrevented).toBe(false);
  });

  it("window blur makes the state unknown", () => {
    child.dispatchEvent(new KeyboardEvent("keyup", { key: "Control", code: "ControlLeft", bubbles: true }));
    expect(state.noCtrlKnown).toBe(true);
    window.dispatchEvent(new Event("blur"));
    expect(state.noCtrlKnown).toBe(false);
  });

  it("uninstall removes the guard", () => {
    off();
    expect(ctrlWheel(child).defaultPrevented).toBe(false);
    off = () => {};
  });
});
