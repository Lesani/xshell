import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, it, expect, vi } from "vitest";
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
import { invoke } from "@tauri-apps/api/core";
import { registry } from "../hosts/registry";
import { hostUpdates } from "../hosts/hostUpdate";
import { HostUpdateAction, HostUpdateConfirmation, resultLine, updateAllText, updateAllBody, updateErrorText } from "./HostUpdateAction";
import type { HostStatus } from "../hosts/types";
const host = { id: "h_aaaaaaaa", name: "Windows fixture", sshTarget: "test" };
const status: HostStatus = { host: host.id, status: "upgrade-pending", phase: null, lastError: null, errorHint: null, daemonVersion: "1.5.0", desktopVersion: "1.5.0", protocol: 1, os: "windows", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 1, updateAction: "update" };
const render = (patch: Partial<HostStatus> = {}) => renderToStaticMarkup(createElement(HostUpdateAction, { host, status: { ...status, ...patch }, description: true }));
describe("shared Host update action", () => {
  it("describes an offer without build hashes, never as a build to use", () => {
    expect(render()).toContain("Windows fixture is running xshell 1.5.0");
    expect(render({ daemonBuild: { commit: "42c9be9636a9", dirty: null, time: 1 }, desktopBuild: { commit: "81badb2ccf31", dirty: null, time: 2 } })).not.toMatch(/42c9be|81badb/);
    expect(render()).not.toContain("Use this Desktop’s build");
  });
  it("shows backend preparation, waiting and failure rather than treating an invocation as completion", () => {
    expect(render({ phase: "preparing" })).toContain("Sending update…");
    expect(render({ phase: "installing" })).toContain("Sending update…");
    expect(render({ phase: "upgrading" })).toContain("Restarting…");
    // A failure in approved words only, never the backend's text.
    expect(render({ lastError: "stage failed", errorHint: "update-failed" })).toContain("reconnected after the update.");
    expect(render({ lastError: "stage failed", errorHint: "update-failed" })).not.toContain("stage failed");
    expect(render({ status: "offline", phase: null, lastError: "offline: deadline reached", errorHint: "update-failed" })).toContain("Windows fixture is offline.");
    expect(render({ status: "offline", phase: null, lastError: "offline: deadline reached", errorHint: "update-failed" })).not.toContain("deadline reached");
  });
  it("has no operative update for an old Windows owner, even during reconnect", () => {
    for (const kind of ["upgrade-pending", "reconnecting"] as const) {
      const html = render({ status: kind, updateUnavailable: "windows-owner" });
      expect(html).toContain("first update and reopen xshell");
      expect(html).not.toContain("<button");
    }
    expect(render({ status: "connected", updateAction: null })).toBe("");
  });
  it("lets exact backend success override a lost invocation acknowledgement", async () => {
    vi.mocked(invoke).mockRejectedValueOnce({ message: "acknowledgement lost" });
    hostUpdates.ask(host, status);
    await hostUpdates.confirm();
    expect(render()).toContain("reconnected after the update");
    expect(render()).not.toContain("acknowledgement lost");
    const build = { commit: "85ee920a1b2c", dirty: null, time: 7 };
    expect(render({ status: "connected", updateAction: null, daemonBuild: build, desktopBuild: build, lastError: null, errorHint: null, phase: null })).toBe("");
  });

  for (const initiallyMounted of [false, true]) {
    it(`remembers registry success across offline and late rejection (${initiallyMounted ? "action unmounts after success" : "no mounted action"})`, async () => {
      let reject!: (reason: Error) => void;
      vi.mocked(invoke).mockImplementation(command => command === "host_upgrade"
        ? new Promise<never>((_, fail) => { reject = fail; })
        : Promise.resolve(command === "hosts_available" ? { sequence: 0, hosts: [] } : []));
      await registry.init([host]);
      const build = { commit: "85ee920a1b2c", dirty: null, time: 7 };
      const initial = { ...status, desktopBuild: build, configGeneration: 7, linkGeneration: 12 };
      registry.applyStatus(initial);
      // useSyncExternalStore's UI subscription may be absent or removed after success.
      const unmount = initiallyMounted ? hostUpdates.subscribe(() => {}) : () => {};
      hostUpdates.ask(host, initial);
      const pending = hostUpdates.confirm();
      const healthy: HostStatus = { ...initial, status: "connected", phase: null, updateAction: null, daemonBuild: build, linkGeneration: 13 };
      registry.applyStatus(healthy);
      if (initiallyMounted) {
        expect(renderToStaticMarkup(createElement(HostUpdateAction, { host, status: healthy, description: true }))).toBe("");
      }
      unmount();
      const offline: HostStatus = { ...healthy, status: "offline" };
      registry.applyStatus(offline);
      reject(new Error("late acknowledgement lost"));
      await pending;
      expect(hostUpdates.getSnapshot().errors[host.id]).toBe("");
      expect(hostUpdates.getSnapshot().invoking[host.id]).toBe(false);
      // A newly rendered action sees only the current offline status and retained store.
      expect(renderToStaticMarkup(createElement(HostUpdateAction, { host, status: offline, description: true }))).toBe("");
    });
  }

});

it("keeps the Ring limitation and Desktop-owner diagnosis independently visible with no build action", () => {
  const html = render({ routeUpdateUnavailable: "ring-update-unsupported", updateUnavailable: "desktop-owned", updateAction: null });
  expect(html).toContain("runs an older xshell that cannot be updated from here. Run the PowerShell command below");
  expect(html).not.toContain("<button");
});

// rjw.9 D5: a Windows machine that cannot take the update over the Ring is told to update
// xshell there with PowerShell, in the same copy box; never the `curl | sh` command.
it("shows the PowerShell command, never curl | sh, for a Windows machine that cannot take the update", async () => {
  vi.mocked(invoke).mockImplementation(async (command, args) => command !== "host_install_command" ? null
    : (args as { os?: string } | undefined)?.os === "windows" ? "irm https://get.xshell.sh/install.ps1 | iex" : "curl -fsSL https://get.xshell.sh | sh");
  const { fetchInstallCommand } = await import("./HostUpdateAction");
  expect(await fetchInstallCommand(invoke)).toBe("irm https://get.xshell.sh/install.ps1 | iex");
  expect(vi.mocked(invoke)).toHaveBeenCalledWith("host_install_command", { os: "windows" });
  // A Windows machine on rjw.8 over the Ring: the Desktop-owned sentence, the command, no button.
  const owned = render({ os: "windows", routeUpdateUnavailable: "ring-update-unsupported", updateUnavailable: "desktop-owned", updateAction: null, status: "upgrade-pending" });
  expect(owned).toContain("runs an older xshell that cannot be updated from here. Run the PowerShell command below");
  expect(owned).toContain("irm https://get.xshell.sh/install.ps1 | iex");
  expect(owned).not.toContain("curl");
  expect(owned).not.toContain(">Update</button>");
  expect(owned).not.toContain("Use this Desktop");
  // A machine too old for an update over the Ring offers nothing (plan D8): no row at all.
  expect(render({ os: "windows", routeUpdateUnavailable: "ring-update-unsupported", updateUnavailable: null, updateAction: null, status: "upgrade-pending" })).toBe("");
  expect(render({ os: null, routeUpdateUnavailable: "ring-update-unsupported", updateUnavailable: null, updateAction: null, status: "upgrade-pending" })).toBe("");
  // A Desktop-owned Linux machine keeps its sentence alone, as before.
  const linux = render({ os: "linux", routeUpdateUnavailable: "ring-update-unsupported", updateUnavailable: "desktop-owned", updateAction: null, status: "upgrade-pending" });
  expect(linux).toContain("runs an older xshell");
  expect(linux).not.toContain("install.ps1");
  // A Windows machine that takes the update over the Ring: the ordinary Update button.
  const updatable = render({ os: "windows", routeUpdateUnavailable: null, updateUnavailable: null, updateAction: "update", status: "upgrade-pending", daemonVersion: "1.4.0" });
  expect(updatable).toContain(">Update</button>");
  expect(updatable).not.toContain("install.ps1");
});

it("offers Retry after a failed update and shows the backend's rollback text", () => {
  const html = render({ status: "upgrade-pending", updateAction: "update", daemonVersion: "1.4.0", lastError: "The update failed. Windows fixture is back on version 1.4.0. Try again.", errorHint: "update-failed" });
  expect(html).toContain("Retry");
  expect(html).toContain("back on version 1.4.0");
});

describe("Update all confirmation count", () => {
  it("is singular for one machine", () => {
    expect(updateAllBody(1)).toMatch(/^This updates 1 machine and restarts its terminals/);
    expect(updateAllBody(1)).not.toContain("machines");
    expect(updateAllBody(2)).toMatch(/^This updates 2 machines and restarts their terminals/);
  });
});

describe("an update from the latest release", () => {
  const release: Partial<HostStatus> = { status: "upgrade-pending", updateAction: "update", updateSource: "release", updateVersion: "1.6.0", daemonVersion: "1.5.1" };
  it("names the latest release, not this Desktop's version", () => {
    const html = render(release);
    expect(html).toContain("Windows fixture is running xshell 1.5.1. The latest release is 1.6.0.");
    expect(html).not.toContain("This Desktop uses");
    expect(html).toContain(">Update</button>");
  });
  it("says the Host downloads while it prepares, then restarts", () => {
    expect(render({ ...release, phase: "preparing" })).toContain("Downloading update…");
// The Host could not get the release itself: this Desktop sends its own build instead.
    expect(render({ ...release, phase: "installing" })).toContain("Sending update…");
    expect(render({ ...release, phase: "upgrading" })).toContain("Restarting…");
    expect(render({ ...release, phase: "preparing" })).not.toContain("Sending update…");
  });
  it("an older backend without a source keeps this Desktop's sentence and sending line", () => {
    const old: Partial<HostStatus> = { status: "upgrade-pending", updateAction: "update", daemonVersion: "1.4.0" };
    expect(render(old)).toContain("Windows fixture is running xshell 1.4.0. This Desktop uses 1.5.0.");
    expect(render({ ...old, phase: "preparing" })).toContain("Sending update…");
  });
  it("is healthy on another version than this Desktop once nothing is offered", () => {
    expect(render({ status: "connected", updateAction: null, updateSource: null, updateVersion: null, daemonVersion: "1.7.0" })).toBe("");
  });
  it("keeps the confirmed source while the running update offers nothing", async () => {
    let resolve!: () => void;
    vi.mocked(invoke).mockImplementation(command => command === "host_upgrade" ? new Promise<void>(done => { resolve = done; }) : Promise.resolve(null));
    hostUpdates.ask(host, { ...status, ...release });
    const pending = hostUpdates.confirm();
    const running: Partial<HostStatus> = { status: "connected", phase: "preparing", updateAction: null, updateSource: null, updateVersion: null };
    expect(render(running)).toContain("Downloading update…");
    resolve();
    await pending;
  });
  it("maps the app update failures to approved words naming the machine", () => {
    expect(updateErrorText("box", "remote: update-desktop-bad: signature")).toBe("Couldn’t verify the xshell app update for box. Nothing was installed.");
    expect(updateErrorText("box", "update-desktop-busy")).toBe("The xshell app on box is updating itself. This update was skipped. Try again shortly.");
    expect(updateErrorText("box", "update-desktop-no-room: 88 MB")).toBe("The xshell app update is too large to send to box through this connection, or that machine has too little space. Nothing was installed.");
  });
  it("maps the Host's download and verification failures to approved words only", () => {
    expect(updateErrorText("box", "remote: update-download-failed: dns error for get.example")).toBe("box couldn’t download the update. Check that machine’s internet connection, then try again.");
    expect(updateErrorText("box", "remote: update-verify-failed: sha256 mismatch")).toBe("Couldn’t verify the update on box. Nothing was installed.");
    // Already in approved words: kept.
    expect(updateErrorText("box", "box is already up to date.")).toBe("box is already up to date.");
    expect(render({ ...release, lastError: "update-verify-failed: stamp names 1.5.9", errorHint: "update-failed" })).toContain("Couldn’t verify the update on Windows fixture. Nothing was installed.");
    expect(render({ ...release, lastError: "update-verify-failed: stamp names 1.5.9", errorHint: "update-failed" })).not.toContain("stamp");
  });
});

describe("progress rows", () => {
  const ringRow = (patch: Partial<HostStatus>) => renderToStaticMarkup(createElement(HostUpdateAction, { host, status: { ...status, ...patch } }));
  it("name the machine where a description is shown, with the approved sentence unchanged", () => {
    expect(render({ phase: "upgrading" })).toContain("Windows fixture: Restarting…");
    expect(render({ phase: "preparing", updateSource: "release", updateVersion: "1.6.0" })).toContain("Windows fixture: Downloading update…");
    expect(render({ phase: "installing" })).toContain("Windows fixture: Sending update…");
  });
  it("stay as they are in Ring member rows", () => {
    expect(ringRow({ phase: "upgrading" })).toContain('<span role="status">Restarting…</span>');
    expect(ringRow({ phase: "upgrading" })).not.toContain("Windows fixture");
  });
});

// Sol (slice review): whether a result line names its machine comes from its template, not
// from finding the name in the text: a machine called "xshell" occurs in update.noBuild.
describe("result lines", () => {
  it("say by their template whether they name the machine", () => {
    const xshell = { id: "r_x", name: "xshell" };
    const noBuild = "This xshell cannot update this type of machine. Update xshell directly on that machine.";
    expect(resultLine({ host: xshell, outcome: "failed", error: noBuild })).toEqual({ text: noBuild, named: false });
    expect(resultLine({ host: xshell, outcome: "failed", error: "offline: gone" })).toEqual({ text: "xshell is offline. Try updating it when it is online.", named: true });
    expect(resultLine({ host: xshell, outcome: "failed", error: "The update failed. xshell is back on version 1.4.0. Try again." }).named).toBe(true);
    expect(resultLine({ host: xshell, outcome: "ok", version: "1.7.0" })).toEqual({ text: "xshell: Updated to 1.7.0.", named: true });
    expect(resultLine({ host: xshell, outcome: "skipped", reason: "unsupported" }).named).toBe(true);
  });
});

describe("Windows wording (slice 5)", () => {
  const ownedWin = { os: "windows" as const, routeUpdateUnavailable: "ring-update-unsupported" as const, updateUnavailable: "desktop-owned" as const, updateAction: null, status: "connected" as const };
  it("shows the command for every desktop-owned Windows machine, none for Linux", async () => {
    vi.mocked(invoke).mockImplementation(async c => c === "host_install_command" ? "irm https://get.xshell.sh/install.ps1 | iex" : null);
    const { fetchInstallCommand } = await import("./HostUpdateAction");
    await fetchInstallCommand(invoke);
    for (const v of ["1.4.0", "1.6.0"]) expect(render({ ...ownedWin, daemonVersion: v })).toContain("install.ps1");
    expect(render({ ...ownedWin, os: "linux" })).not.toContain("install.ps1");
  });
  it("offers a capable Windows machine like any other", () => {
    const html = render({ os: "windows", updateAction: "update", updateIncludesDesktop: true, updateUnavailable: null, status: "upgrade-pending" } as Partial<HostStatus>);
    expect(html).toContain(">Update</button>");
  });
  it("maps update-owner-unavailable to its text", () => {
    expect(updateErrorText("Box", "rpc: update-owner-unavailable")).toBe("The xshell app on Box is still starting and cannot take the update yet. Try again in a moment.");
  });
  it("appends the Windows note to Update all once, only with a Windows machine", () => {
    const win = { ...status, os: "windows" as const }, lin = { ...status, os: "linux" as const };
    const note = "On Windows machines, xshell restarts and all terminals end";
    const both = updateAllText(3, [win, win, lin]);
    expect(both.split(note).length - 1).toBe(1);
    expect(updateAllText(2, [lin, undefined])).not.toContain(note);
  });
  let gen = 100;
  const confirmText = (os: "windows" | "linux") => {
    hostUpdates.cancel();
    gen++;
    registry.applyStatus({ ...status, configGeneration: gen, linkGeneration: gen, os, status: "connected", updateAction: "update", updateUnavailable: null } as HostStatus);
    hostUpdates.ask(host, { ...status, os, status: "connected", updateAction: "update" } as HostStatus);
    return renderToStaticMarkup(createElement(HostUpdateConfirmation));
  };
  it("uses the Windows confirmation only for a Windows machine", () => {
    expect(confirmText("windows")).toContain("All terminals there end and reopen as new shells");
    expect(confirmText("linux")).toContain("restart all running terminals");
    hostUpdates.cancel();
  });
});
