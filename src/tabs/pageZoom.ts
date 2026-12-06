// The page itself never zooms (Lesani/xshell#139, decisions Z1-Z3). Only a Tab's font size
// changes, through Ctrl+= / Ctrl++ / Ctrl+- / Ctrl+0 and Ctrl+wheel inside a Terminal.
//
// A touchpad pinch reaches the page on some webviews (WebView2, Chromium) as a `wheel` event
// with `ctrlKey` set, but no Ctrl key is down. This module tracks the real Ctrl keys. One
// principle: a Ctrl+wheel is a pinch only when it is positively known that no Ctrl key is
// down. Everything else, including an unknown state, counts as a real Ctrl+wheel (Z3 only
// drops what can be told apart).

/** What a `wheel` event means for zoom. */
export type WheelZoomKind = "none" | "font" | "pinch";

/**
 * The decision. `ctrlKey` is the wheel event's flag; `noCtrlKnown` is whether it is positively
 * known that no physical Ctrl key is down.
 */
export function wheelZoomKind(ctrlKey: boolean, noCtrlKnown: boolean): WheelZoomKind {
  if (!ctrlKey) return "none";
  return noCtrlKnown ? "pinch" : "font";
}

/** The keys that zoom a browser page with Ctrl held: Ctrl+= / Ctrl++ / Ctrl+- / Ctrl+0. */
export function isZoomKey(ev: { key: string; ctrlKey: boolean; metaKey?: boolean; altKey?: boolean }): boolean {
  if (!(ev.ctrlKey || ev.metaKey) || ev.altKey) return false;
  return ev.key === "=" || ev.key === "+" || ev.key === "-" || ev.key === "_" || ev.key === "0";
}

interface ModifierEvent {
  ctrlKey: boolean;
  timeStamp?: number;
  getModifierState?(key: string): boolean;
}
interface KeyEvent extends ModifierEvent {
  key: string;
  code?: string;
  repeat?: boolean;
}

const altGrOf = (ev: ModifierEvent) => ev.getModifierState?.("AltGraph") === true;

/** Windows sends a synthetic Left Ctrl keydown right before an AltGr keydown. */
const FAKE_CTRL_WINDOW_MS = 50;

/**
 * Tracks the physical Ctrl keys, left and right apart. Fed with key, pointer and focus events.
 * Unknown at start, after the window lost focus, and whenever an event says Ctrl is down
 * while no tracked Ctrl key is (it was pressed while the window had no focus).
 */
export class CtrlKeyState {
  private left = false;
  private right = false;
  private known = false;
  /** The time of a fresh Left Ctrl keydown that the next AltGraph keydown may reveal as fake. */
  private leftDownAt: number | undefined;

  /** Whether it is positively known that no physical Ctrl key is down. */
  get noCtrlKnown(): boolean {
    return this.known && !this.left && !this.right;
  }

  /** A `keydown` or `keyup`. */
  key(type: "keydown" | "keyup", ev: KeyEvent): void {
    const down = type === "keydown";
    const leftDownAt = this.leftDownAt;
    this.leftDownAt = undefined;
    if (ev.key === "AltGraph") {
      // AltGr on Windows: the Left Ctrl keydown just before it was synthetic.
      if (down && leftDownAt !== undefined && (ev.timeStamp ?? 0) - leftDownAt <= FAKE_CTRL_WINDOW_MS) this.left = false;
      return;
    }
    if (ev.key === "Control") {
      if (ev.code === "ControlRight") this.right = down;
      else {
        this.left = down;
        if (down && !ev.repeat) this.leftDownAt = ev.timeStamp ?? 0;
      }
    }
    this.reconcile(ev);
  }

  /** A pointer event (not `wheel`). */
  pointer(ev: ModifierEvent): void {
    this.reconcile(ev);
  }

  /** The window lost focus: keys released elsewhere send no `keyup` here. */
  blur(): void {
    this.left = this.right = false;
    this.known = false;
    this.leftDownAt = undefined;
  }

  /**
   * An event's Ctrl flag against the tracked keys. With AltGraph active the flag says nothing
   * about the physical Ctrl keys (AltGr sets it, an AltGr character may clear it): no change.
   */
  private reconcile(ev: ModifierEvent): void {
    if (altGrOf(ev)) return;
    if (!ev.ctrlKey) {
      this.left = this.right = false;
      this.known = true;
    } else if (!this.left && !this.right) {
      this.known = false;
    }
  }
}

/** The one tracker of this page. */
export const ctrlKeyState = new CtrlKeyState();

/** Whether this wheel event is a Ctrl+wheel that must not zoom anything (a pinch). */
export function isPinchWheel(ev: ModifierEvent, state: CtrlKeyState = ctrlKeyState): boolean {
  return wheelZoomKind(ev.ctrlKey, state.noCtrlKnown) === "pinch";
}

/**
 * Installs the page-wide guard on `target` (the window): it tracks the Ctrl keys in the
 * capture phase, so no element below can hide a key from it, and cancels every Ctrl+wheel
 * and zoom key the page would otherwise zoom on. Returns the uninstall function.
 */
export function installPageZoomGuard(target: Window, state: CtrlKeyState = ctrlKeyState): () => void {
  const onKey = (ev: KeyboardEvent) => state.key(ev.type === "keyup" ? "keyup" : "keydown", ev);
  const onPointer = (ev: PointerEvent) => state.pointer(ev);
  const onBlur = () => state.blur();
  // Capture phase and not passive: runs first and can cancel, whatever an element does with it.
  const onWheel = (ev: WheelEvent) => {
    if (ev.ctrlKey) ev.preventDefault();
  };
  const onZoomKey = (ev: KeyboardEvent) => {
    if (isZoomKey(ev)) ev.preventDefault();
  };
  const capture = { capture: true };
  target.addEventListener("keydown", onKey, capture);
  target.addEventListener("keyup", onKey, capture);
  target.addEventListener("pointerdown", onPointer, capture);
  target.addEventListener("pointermove", onPointer, capture);
  target.addEventListener("blur", onBlur);
  target.addEventListener("wheel", onWheel, { capture: true, passive: false });
  target.addEventListener("keydown", onZoomKey, capture);
  return () => {
    target.removeEventListener("keydown", onKey, capture);
    target.removeEventListener("keyup", onKey, capture);
    target.removeEventListener("pointerdown", onPointer, capture);
    target.removeEventListener("pointermove", onPointer, capture);
    target.removeEventListener("blur", onBlur);
    target.removeEventListener("wheel", onWheel, capture);
    target.removeEventListener("keydown", onZoomKey, capture);
  };
}
