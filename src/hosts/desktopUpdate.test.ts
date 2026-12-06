import { describe, expect, it } from "vitest";
import { desktopErrorText, desktopManualText, desktopNotice, desktopRunningText, type DesktopUpdateState } from "./desktopUpdate";

const state = (patch: Partial<DesktopUpdateState> = {}): DesktopUpdateState => ({
  current: "1.6.0", channel: "stable", available: { version: "1.7.0", notes: null, date: null }, dismissed: false,
  canSelfUpdate: true, reason: null, phase: "idle", progress: null, error: null, checking: false, lastCheckFailed: false, ...patch,
});

describe("desktopNotice", () => {
  it("offers an available, undismissed version", () => {
    expect(desktopNotice(state())).toEqual({ kind: "offer", version: "1.7.0" });
  });
  it("shows nothing for an older backend, no offer, or a dismissed version", () => {
    expect(desktopNotice(null)).toBeNull();
    expect(desktopNotice(state({ available: null }))).toBeNull();
    expect(desktopNotice(state({ dismissed: true }))).toBeNull();
  });
  it("shows the manual text, with its reason, when the Desktop cannot update itself", () => {
    expect(desktopNotice(state({ canSelfUpdate: false, reason: "unwritable" }))).toEqual({ kind: "manual", version: "1.7.0", reason: "unwritable" });
    expect(desktopNotice(state({ canSelfUpdate: false, reason: "platform", dismissed: true }))).toBeNull();
  });
  it("shows a running update, also for a dismissed version, and not the offer", () => {
    expect(desktopNotice(state({ phase: "downloading", progress: 0.4, dismissed: true }))).toEqual({ kind: "running", phase: "downloading", progress: 0.4 });
    expect(desktopNotice(state({ phase: "restarting" }))?.kind).toBe("running");
  });
  it("shows a failure, also for a dismissed version or with nothing on offer", () => {
    const error = { kind: "offline" as const, detail: "x" };
    expect(desktopNotice(state({ error, dismissed: true }))).toEqual({ kind: "failed", error });
    expect(desktopNotice(state({ error, available: null }))?.kind).toBe("failed");
  });
});

describe("texts", () => {
  it("names the percent only when the progress is known", () => {
    expect(desktopRunningText("downloading", 0.426)).toBe("Downloading update… 43%");
    expect(desktopRunningText("downloading", null)).toBe("Downloading update…");
    expect(desktopRunningText("installing", 1)).toBe("Installing update…");
    expect(desktopRunningText("restarting", null)).toBe("Restarting xshell…");
  });
  it("maps every error kind; busy has its own text", () => {
    expect(desktopErrorText({ kind: "offline", detail: "" })).toContain("Couldn’t reach the update server");
    expect(desktopErrorText({ kind: "badSignature", detail: "" })).toContain("could not be verified");
    expect(desktopErrorText({ kind: "refused", detail: "" })).toContain("older or not allowed");
    expect(desktopErrorText({ kind: "unwritable", detail: "" })).toContain("not writable");
    expect(desktopErrorText({ kind: "busy", detail: "another window" })).toBe("Another xshell update is being installed on this computer. This attempt changed nothing. Try again shortly.");
    expect(desktopErrorText({ kind: "failed", detail: "disk full" })).toContain("Details: disk full");
  });
  it("maps every manual reason", () => {
    expect(desktopManualText("not-appimage")).toContain("cannot update itself");
    expect(desktopManualText("unwritable")).toContain("not writable");
    expect(desktopManualText("platform")).toContain("this type of computer");
    expect(desktopManualText(null)).toContain("cannot update itself");
  });
});
