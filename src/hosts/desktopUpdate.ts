import { useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { fmt, type StringKey } from "./strings";
import { detectPlatform, type Platform } from "../shells";

// This Desktop's own update (CONTEXT.md: Desktop update). The backend owns the state (the
// check, the offer, the dismissed versions, the download); this module mirrors it and sends
// the user's actions. An older backend has no `desktop_update_state`: the state stays null and
// nothing about the Desktop update is shown.

export type DesktopUpdateErrorKind = "offline" | "badSignature" | "refused" | "unwritable" | "busy" | "failed";
export type DesktopUpdatePhase = "idle" | "downloading" | "installing" | "restarting";

export interface DesktopUpdateState {
  current: string;
  channel: "stable" | "dev";
  available: { version: string; notes: string | null; date: string | null } | null;
  dismissed: boolean;
  canSelfUpdate: boolean;
  reason: "not-appimage" | "unwritable" | "platform" | "not-installed" | null;
  phase: DesktopUpdatePhase;
  progress: number | null;
  error: { kind: DesktopUpdateErrorKind; detail: string } | null;
  checking: boolean;
  lastCheckFailed: boolean;
}

export type DesktopNotice =
  | { kind: "offer"; version: string }
  | { kind: "manual"; version: string; reason: DesktopUpdateState["reason"] }
  | { kind: "running"; phase: Exclude<DesktopUpdatePhase, "idle">; progress: number | null }
  | { kind: "failed"; error: NonNullable<DesktopUpdateState["error"]> };

/// What the bottom-right notice shows. A running update and a failure stay visible also for a
/// dismissed version; an offer (or the manual text) only while the version is not dismissed.
export function desktopNotice(state: DesktopUpdateState | null): DesktopNotice | null {
  if (!state) return null;
  if (state.phase !== "idle") return { kind: "running", phase: state.phase, progress: state.progress };
  if (state.error) return { kind: "failed", error: state.error };
  if (!state.available || state.dismissed) return null;
  return state.canSelfUpdate
    ? { kind: "offer", version: state.available.version }
    : { kind: "manual", version: state.available.version, reason: state.reason };
}

const ERROR_KEYS: Record<DesktopUpdateErrorKind, StringKey> = {
  offline: "update.desktop.error.offline",
  badSignature: "update.desktop.error.badSignature",
  refused: "update.desktop.error.refused",
  unwritable: "update.desktop.error.unwritable",
  busy: "update.desktop.error.busy",
  failed: "update.desktop.error.failed",
};

export const LAST_NOT_INSTALLED = "last-update-not-installed";

export const desktopErrorText = (e: NonNullable<DesktopUpdateState["error"]>): string =>
  e.kind === "failed" && e.detail === LAST_NOT_INSTALLED
    ? fmt("update.desktop.error.lastNotInstalled") // on its own: an incomplete installer run may have changed something
    : fmt(ERROR_KEYS[e.kind] ?? "update.desktop.error.failed", { detail: e.detail });

// The platform this Desktop runs on; replaceable in tests.
let platformOf: () => Platform = detectPlatform;
export function setDesktopPlatform(f: (() => Platform) | null) { platformOf = f ?? detectPlatform; }

/// The consequence line of an offered update: a Windows Desktop's terminals end and reopen as
/// new shells (the installer restarts it).
export const desktopConsequenceText = (): string => fmt(platformOf() === "windows" ? "update.desktop.consequence.windows" : "update.desktop.consequence");

/// The manual text needs the PowerShell command below it.
export const desktopManualNeedsCommand = (reason: DesktopUpdateState["reason"]): boolean => reason === "not-installed";

export function desktopManualText(reason: DesktopUpdateState["reason"]): string {
  if (reason === "not-installed") return fmt("update.desktop.manual.windowsZip");
  return fmt(reason === "unwritable" ? "update.desktop.manual.unwritable" : reason === "platform" ? "update.desktop.manual.platform" : "update.desktop.manual.notAppImage");
}

export function desktopRunningText(phase: Exclude<DesktopUpdatePhase, "idle">, progress: number | null): string {
  if (phase === "installing") return fmt("update.desktop.installing");
  if (phase === "restarting") return fmt("update.desktop.restarting");
  return progress === null ? fmt("update.desktop.downloadingUnknown") : fmt("update.desktop.downloading", { percent: Math.round(Math.min(1, Math.max(0, progress)) * 100) });
}

type Snapshot = { state: DesktopUpdateState | null };

class DesktopUpdateStore {
  private snap: Snapshot = { state: null };
  private listeners = new Set<() => void>();
  private started = false;
  private seq = 0;
  getSnapshot = () => this.snap;
  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    this.start();
    return () => { this.listeners.delete(listener); };
  };
  private set(state: DesktopUpdateState | null) {
    this.snap = { state };
    for (const l of this.listeners) l();
  }
  private start() {
    if (this.started) return;
    this.started = true;
    // An event that arrives before the first answer is newer than that answer.
    const mark = this.seq;
    listen<DesktopUpdateState>("desktop-update:state", e => { this.seq++; this.set(e.payload); }).catch(() => {});
    invoke<DesktopUpdateState>("desktop_update_state")
      .then(s => { if (this.seq === mark && s) this.set(s); })
      .catch(() => {});
  }
  /// Forget everything (tests).
  reset() { this.snap = { state: null }; this.started = false; this.seq = 0; }
  check = () => invoke("desktop_update_check").catch(() => {});
  install = () => invoke("desktop_update_install").catch(() => {});
  dismiss = (version: string) => invoke("desktop_update_dismiss", { version }).catch(() => {});
  /// Retry after a failure. After an offline failure the backend checks again, waits for the
  /// answer and installs the refreshed offer, as one operation.
  retry = async (_state: DesktopUpdateState) => {
    await this.install();
  };
}

export const desktopUpdate = new DesktopUpdateStore();

export const useDesktopUpdate = (): DesktopUpdateState | null =>
  useSyncExternalStore(desktopUpdate.subscribe, desktopUpdate.getSnapshot, desktopUpdate.getSnapshot).state;
