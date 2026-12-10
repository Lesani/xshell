import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { detectPlatform } from "../shells";

/** Windows: how often the foreground window is asked again while the document is visible. */
export const WINDOWS_FOREGROUND_RECHECK_MS = 1000;

// Foreground: this app's window is the user's active window, not minimized, and the document
// is visible. Conservative (false) until the native query answers and on any error. Never
// infer foreground from DOM focus alone.
export function useDesktopForeground() {
  const [foreground, setForeground] = useState(false);
  const current = useRef(false);
  const isForeground = () => current.current;
  useEffect(() => {
    const apply = (value: boolean) => { current.current = value; setForeground(value); };
    return detectPlatform() === "windows"
      ? windowsForeground(apply, () => { current.current = false; })
      : windowForeground(apply, () => { current.current = false; });
  }, []);
  return { foreground, isForeground };
}

// Linux and macOS: the window API (`isFocused` and not `isMinimized`), refreshed by its focus
// event and visibilitychange; a native blur or a hidden document answers false at once.
function windowForeground(apply: (value: boolean) => void, reset: () => void) {
  let live = true, revision = 0;
  let unlisten: (() => void) | undefined;
  const win = getCurrentWindow();
  const refresh = async () => {
    const rev = ++revision;
    try {
      const [focused, minimized] = await Promise.all([win.isFocused(), win.isMinimized()]);
      if (live && rev === revision) apply(focused && !minimized && document.visibilityState === "visible");
    } catch { if (live && rev === revision) apply(false); }
  };
  const visibility = () => {
    if (document.visibilityState !== "visible") { revision++; apply(false); }
    else void refresh();
  };
  // Subscribe before querying so a focus loss during startup cannot be overwritten.
  try {
    void win.onFocusChanged(e => {
      if (!e.payload) { revision++; if (live) apply(false); }
      else void refresh();
    }).then(off => { if (live) unlisten = off; else off(); }).then(refresh).catch(() => {});
  } catch { /* Native window API unavailable: never infer foreground from DOM alone. */ }
  document.addEventListener("visibilitychange", visibility);
  return () => { live = false; reset(); revision++; unlisten?.(); document.removeEventListener("visibilitychange", visibility); };
}

// Windows: Windows itself answers (`window_foreground`, src-tauri foreground.rs). tao's
// `isFocused` follows WM_SETFOCUS of the top-level window while the keyboard focus lives in the
// WebView2 child, so it stays false after a start although the window is in front.
// - The foreground window counts when it is ours, a child of ours or owned by ours (a file
//   picker of ours: the user is at xshell). A locked session or the secure desktop has no
//   foreground window of ours: false.
// - Events only trigger a new query and never decide: the Tauri focus event, DOM focus and
//   blur. The Tauri blur event (WebView2 LostFocus) invalidates at once (false, any pending
//   answer dropped) and asks again, so an owned dialog gives one answer in either callback
//   order.
// - Leaving the app can happen without any event reaching us (from our picker to another app),
//   so the answer is asked again every WINDOWS_FOREGROUND_RECHECK_MS while the document is
//   visible: a stale answer lasts about a second.
function windowsForeground(apply: (value: boolean) => void, reset: () => void) {
  let live = true, revision = 0, inFlight = false;
  let unlisten: (() => void) | undefined;
  const win = getCurrentWindow();
  const refresh = async () => {
    const rev = ++revision;
    inFlight = true;
    try {
      const value = (await invoke<boolean>("window_foreground")) === true;
      if (live && rev === revision) apply(value && document.visibilityState === "visible");
    } catch { if (live && rev === revision) apply(false); }
    finally { if (rev === revision) inFlight = false; }
  };
  const invalidate = () => { revision++; inFlight = false; if (live) apply(false); };
  const ask = () => { void refresh(); };
  const visibility = () => {
    if (document.visibilityState !== "visible") invalidate();
    else void refresh();
  };
  const timer = window.setInterval(() => {
    if (live && !inFlight && document.visibilityState === "visible") void refresh();
  }, WINDOWS_FOREGROUND_RECHECK_MS);
  try {
    void win.onFocusChanged(e => {
      if (!e.payload) invalidate();
      void refresh();
    }).then(off => { if (live) unlisten = off; else off(); }).then(refresh).catch(() => {});
  } catch { /* Native window API unavailable: the command and the timer still answer. */ }
  void refresh();
  document.addEventListener("visibilitychange", visibility);
  window.addEventListener("focus", ask);
  window.addEventListener("blur", ask);
  return () => {
    live = false; reset(); revision++; unlisten?.();
    window.clearInterval(timer);
    document.removeEventListener("visibilitychange", visibility);
    window.removeEventListener("focus", ask);
    window.removeEventListener("blur", ask);
  };
}
