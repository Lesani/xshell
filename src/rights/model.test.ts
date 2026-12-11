import { describe, expect, it } from "vitest";
import type { RightRequest } from "../hosts/types";
import type { MemberView } from "../ring/types";
import { accessMarks, accessTerminalOf, accessUnavailable, accessUnavailableReason, asksByProject, controlPending, grantorLabel, hostNameIn, inboundLinks, linkCandidates, nameOfRef, outboundLinks, removalsPending, requestView, filterCandidates, ringRemoveExpired, slotRev, survivingControl, timeLeft } from "./model";
import { hostStatus, KEY_LOCAL, KEY_REMOTE, REMOTE, snapshot, tabOf, term, uuid } from "./testKit";

const holderInfo = term(1, { name: "Holder" });
const holderTab = tabOf(holderInfo);

describe("accessMarks", () => {
  it("counts Control, Links and pending requests; nothing for no rights", () => {
    expect(accessMarks(null)).toEqual({ control: false, links: 0, asks: 0 });
    expect(accessMarks({})).toEqual({ control: false, links: 0, asks: 0 });
    expect(accessMarks({ control: true, links: [{ target: { terminal: uuid(2) }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1 }],
      requests: [{ id: uuid(9), right: { kind: "control" }, atMs: 1 }, { id: uuid(8), right: { kind: "link", targetHint: "x" }, atMs: 1 }] }))
      .toEqual({ control: true, links: 1, asks: 2 });
  });
});

describe("accessUnavailable", () => {
  it("names each reason", () => {
    const snap = snapshot([holderInfo, term(2, { shell: true })]);
    expect(accessUnavailableReason(holderTab, snap)).toBeNull();
    expect(accessUnavailableReason({ ...holderTab, terminal: undefined }, snap)).toBe("inProcess");
    expect(accessUnavailableReason(tabOf(term(2, { shell: true })), snap)).toBe("shell");
    expect(accessUnavailableReason(holderTab, { ...snap, status: { local: hostStatus("local", { status: "offline" }) } })).toBe("offline");
    expect(accessUnavailableReason(holderTab, { ...snap, status: { local: hostStatus("local", { daemonCapabilities: [] }) } })).toBe("unsupported");
    expect(accessUnavailableReason(tabOf(term(5)), snap)).toBe("gone");
    expect(accessUnavailable(tabOf(term(5)), snap)).toBe("This Terminal is no longer available.");
    expect(accessUnavailable({ ...holderTab, terminal: undefined }, snap)).toBe("This Terminal runs in Desktop and doesn’t support Agent access.");
  });
});

describe("linkCandidates", () => {
  const holder = accessTerminalOf(holderTab, snapshot([holderInfo]))!;
  it("lists Terminals grouped by Host, this computer first; shells disabled with their reason; leaves out ended ones and the holder", () => {
    const snap = snapshot([holderInfo, term(2, { name: "Reviewer" }), term(3, { shell: true }), term(4, { exitCode: 0 }), term(5, { agentStatus: "ended" })],
      [term(6, { name: "Far", agent: "codex" })]);
    const groups = linkCandidates(holder, [holderTab], snap);
    expect(groups.map(g => g.hostName)).toEqual(["This computer", "Studio"]);
    expect(groups[0].candidates.map(c => [c.terminal, c.disabled])).toEqual([[uuid(2), undefined], [uuid(3), "shell"]]);
    expect(groups[0].candidates[0]).toMatchObject({ name: "Reviewer", agent: "claude", project: "p", ref: { terminal: uuid(2) } });
    expect(groups[0].candidates[0].ref).not.toHaveProperty("host");
    expect(groups[0].candidates[0].disabled).toBeUndefined();
  });
  it("hostNameIn: this computer by its Ring member's name (the one with the local Daemon's key), others by their Host name", () => {
    const snap = snapshot([holderInfo], [term(6)]);
    const m = (name: string, me: boolean, daemonKey: string | null) =>
      ({ name, thisApp: me, thisComputer: me, daemonKey, signKey: `${name}-sign` }) as unknown as MemberView;
    expect(hostNameIn(snap, "local", null)).toBe("This computer");
    expect(hostNameIn(snap, "local", [m("far", false, KEY_REMOTE)])).toBe("This computer");
    expect(hostNameIn(snap, "local", [m("old-desktop", true, null), m("devbox", true, KEY_LOCAL)])).toBe("devbox");
    expect(hostNameIn(snap, "local", [m("devbox", true, null)])).toBe("devbox");
    expect(hostNameIn(snap, REMOTE, [m("devbox", true, KEY_LOCAL)])).toBe("Studio");
  });
  it("a shell is a shell, not an agent: no agent, its shell id (the Tab's, else its record's), found as Shell", () => {
    const snap = snapshot([holderInfo, term(3, { shell: true, name: "S" })]);
    const sh = linkCandidates(holder, [holderTab, tabOf(term(3, { shell: true, name: "S" }))], snap)[0].candidates[0];
    expect(sh).toMatchObject({ terminal: uuid(3), agent: null, shellId: "bash", disabled: "shell" });
    const zsh = { ...term(3, { shell: true }), spec: { cwd: "/work/p", shellMode: "raw", shellId: "zsh" } } as typeof holderInfo;
    expect(linkCandidates(holder, [], snapshot([holderInfo, zsh]))[0].candidates[0]).toMatchObject({ agent: null, shellId: "zsh" });
    const groups = linkCandidates(holder, [], snap);
    expect(filterCandidates(groups, "shell")[0].candidates.map(c => c.terminal)).toEqual([uuid(3)]);
    expect(filterCandidates(groups, "claude")).toEqual([]);
  });
  it("enables a Terminal on another Host of the Ring, ref.host = its sign key", () => {
    const groups = linkCandidates(holder, [], snapshot([holderInfo], [term(6, { agent: "codex" })]));
    const c = groups.find(g => g.wire === REMOTE)!.candidates[0];
    expect(c).toMatchObject({ ref: { host: KEY_REMOTE, terminal: uuid(6) }, agent: "codex" });
    expect(c.disabled).toBeUndefined();
  });
  it("another Host: needs both Hosts updated and in the Ring; linked by that Host's record", () => {
    const snap = snapshot([holderInfo], [term(6)]);
    const remoteOf = (s: typeof snap) => linkCandidates(holder, [], s).find(g => g.wire === REMOTE)!.candidates[0];
    expect(remoteOf({ ...snap, status: { ...snap.status, [REMOTE]: hostStatus(REMOTE, { daemonCapabilities: ["agent.control"] }) } }).disabled).toBe("unsupported");
    expect(remoteOf({ ...snap, status: { ...snap.status, local: hostStatus("local", { daemonCapabilities: ["agent.control"] }) } }).disabled).toBe("holderUnsupported");
    expect(remoteOf({ ...snap, available: snap.available.map(h => h.id === REMOTE ? { ...h, daemonKey: null } : h) }).disabled).toBe("noRing");
    // The target's Host has an inbound Link from the holder (half-linked: no copy): linked.
    const g = term(6, { rights: { inbound: [{ holder: { host: KEY_LOCAL, terminal: uuid(1) }, answerPrompts: true, by: { kind: "desktop" }, atMs: 1, rev: 1 }] } });
    const linked = snapshot([holderInfo], [g]);
    expect(remoteOf(linked).disabled).toBe("linked");
    expect(linkCandidates(holder, [], linked, "grant").find(x => x.wire === REMOTE)!.candidates[0].existing).toEqual({ answerPrompts: true });
  });
  it("disables an already linked target, an offline Host and a Host without agent.control", () => {
    const linked = { ...holderInfo, rights: { links: [{ target: { terminal: uuid(2) }, answerPrompts: false, by: { kind: "desktop" as const }, atMs: 1 }] } };
    let groups = linkCandidates(holder, [], snapshot([linked, term(2), term(3)]));
    expect(groups[0].candidates.map(c => c.disabled)).toEqual(["linked", undefined]);
    const snap = snapshot([holderInfo], [term(6)]);
    groups = linkCandidates(holder, [], { ...snap, status: { ...snap.status, [REMOTE]: hostStatus(REMOTE, { status: "offline" }) } });
    expect(groups.find(g => g.wire === REMOTE)!.candidates[0].disabled).toBe("offline");
    groups = linkCandidates(holder, [], { ...snap, status: { ...snap.status, [REMOTE]: hostStatus(REMOTE, { daemonCapabilities: [] }) } });
    expect(groups.find(g => g.wire === REMOTE)!.candidates[0].disabled).toBe("unsupported");
  });
  it("on a remote Host, a target on that same Host omits host (D5)", () => {
    const a = term(1, { name: "A" }), b = term(2, { name: "B" });
    const snap = snapshot([], [a, b]);
    const remoteHolder = accessTerminalOf(tabOf(a, REMOTE), snap)!;
    const groups = linkCandidates(remoteHolder, [], snap);
    expect(groups.map(g => g.hostName)).toEqual(["Studio"]);
    expect(groups[0].candidates[0]).toMatchObject({ terminal: uuid(2), ref: { terminal: uuid(2) } });
    expect(groups[0].candidates[0].ref).not.toHaveProperty("host");
    expect(groups[0].candidates[0].disabled).toBeUndefined();
  });
  it("filters by name, project, agent and Host", () => {
    const groups = linkCandidates(holder, [], snapshot([holderInfo, term(2, { name: "Reviewer" }), term(3, { name: "Writer", agent: "codex" })]));
    expect(filterCandidates(groups, "codex")[0].candidates.map(c => c.name)).toEqual(["Writer"]);
    expect(filterCandidates(groups, "nothing")).toEqual([]);
  });
});

describe("requestView", () => {
  const snap = snapshot([holderInfo, term(2, { name: "Reviewer" })], [term(6)]);
  const holder = accessTerminalOf(holderTab, snap)!;
  const groups = linkCandidates(holder, [], snap);
  const req = (right: RightRequest["right"]): RightRequest => ({ id: uuid(9), right, atMs: 1 });
  it("control", () => { expect(requestView(req({ kind: "control" }), holder, groups, snap)).toEqual({ kind: "control" }); });
  it("named target found", () => {
    const v = requestView(req({ kind: "link", target: { terminal: uuid(2) }, answerPrompts: true }), holder, groups, snap);
    expect(v).toMatchObject({ kind: "link-named", missing: false, asksAnswer: true, candidate: { terminal: uuid(2) } });
  });
  it("named target missing, or on another Host (unavailable)", () => {
    expect(requestView(req({ kind: "link", target: { terminal: uuid(7) } }), holder, groups, snap)).toMatchObject({ kind: "link-named", missing: true, candidate: null });
    const named = requestView(req({ kind: "link", target: { host: KEY_REMOTE, terminal: uuid(6) } }), holder, groups, snap);
    expect(named).toMatchObject({ kind: "link-named", missing: false });
    expect(named).not.toHaveProperty("unavailable");
    const old = { ...snap, status: { ...snap.status, [REMOTE]: hostStatus(REMOTE, { daemonCapabilities: ["agent.control"] }) } };
    expect(requestView(req({ kind: "link", target: { host: KEY_REMOTE, terminal: uuid(6) } }), holder, linkCandidates(holder, [], old, "grant"), old))
      .toMatchObject({ unavailable: "unsupported" });
  });
  it("hint only", () => {
    expect(requestView(req({ kind: "link", targetHint: "the claude one" }), holder, groups, snap)).toEqual({ kind: "link-hint", hint: "the claude one", asksAnswer: false });
  });
  const ringRemove = (role: string, kind: string, expiresAtMs = 10_000): RightRequest["right"] => ({ kind: "ring-remove",
    member: { key: "abcdef0123456789", name: "Old laptop", role, kind }, enrollment: "e1", ring: "r1", expiresAtMs, removal: uuid(11) });
  it("ring-remove: device name, role as Settings → Ring says it, short key, expiry and removal id", () => {
    expect(requestView(req(ringRemove("desktop", "computer")), holder, groups, snap, 1_000)).toEqual({
      kind: "ring-remove", device: "Old laptop", role: "Machine", shortKey: "abcdef01", expiresAtMs: 10_000, expired: false, removal: uuid(11) });
    expect(requestView(req(ringRemove("daemon", "daemon")), holder, groups, snap, 1_000)).toMatchObject({ role: "Machine without a window" });
    expect(requestView(req(ringRemove("mobile", "mobile")), holder, groups, snap, 1_000)).toMatchObject({ role: "Phone" });
  });
  it("ring-remove expires at expiresAtMs exactly", () => {
    expect(requestView(req(ringRemove("desktop", "computer")), holder, groups, snap, 9_999)).toMatchObject({ expired: false });
    expect(requestView(req(ringRemove("desktop", "computer")), holder, groups, snap, 10_000)).toMatchObject({ expired: true });
    expect(ringRemoveExpired(10_000, 10_001)).toBe(true);
  });
  it("an unknown kind is never shown as Control", () => {
    const v = requestView(req({ kind: "something-new" } as unknown as RightRequest["right"]), holder, groups, snap);
    expect(v).toEqual({ kind: "unknown" });
  });
  it("timeLeft: m:ss, rounded up, never negative", () => {
    expect(timeLeft(600_000, 0)).toBe("10:00");
    expect(timeLeft(61_500, 0)).toBe("1:02");
    expect(timeLeft(1, 0)).toBe("0:01");
    expect(timeLeft(0, 5_000)).toBe("0:00");
  });
});

describe("names", () => {
  const snap = snapshot([holderInfo, term(2, { name: "Reviewer" })], [term(6, { name: "Far" })]);
  it("nameOfRef: same Host, another Host by key, an unknown Terminal and an unknown Host", () => {
    expect(nameOfRef({ terminal: uuid(2) }, "local", [], snap)).toBe("Reviewer");
    expect(nameOfRef({ host: KEY_LOCAL, terminal: uuid(2) }, "local", [], snap)).toBe("Reviewer");
    expect(nameOfRef({ host: KEY_REMOTE, terminal: uuid(6) }, "local", [], snap)).toBe("Far");
    expect(nameOfRef({ terminal: uuid(7) }, "local", [], snap)).toBe("00000007");
    expect(nameOfRef({ host: "nope", terminal: uuid(7) }, "local", [], snap)).toBe("00000007 · Unknown Host");
  });
  it("prefers the Tab's custom name", () => {
    expect(nameOfRef({ terminal: uuid(2) }, "local", [tabOf(term(2), undefined, { customTitle: "Mine" })], snap)).toBe("Mine");
  });
  it("grantorLabel", () => {
    expect(grantorLabel({ kind: "desktop" }, "local", [], snap)).toBe("Given on Desktop");
    expect(grantorLabel({ kind: "user" }, "local", [], snap)).toBe("Given on the command line");
    expect(grantorLabel({ kind: "terminal", terminal: { terminal: uuid(2) } }, "local", [], snap)).toBe("Given by Reviewer");
  });
});

describe("asksByProject", () => {
  it("sums pending requests per Project", () => {
    const asking = term(2, { rights: { requests: [{ id: uuid(9), right: { kind: "control" }, atMs: 1 }] } });
    const snap = snapshot([holderInfo, asking]);
    const m = asksByProject([holderTab, tabOf(asking)], snap);
    expect([...m.values()]).toEqual([1]);
  });
});

describe("Links across Hosts in the dialog", () => {
  const H = { host: KEY_LOCAL, terminal: uuid(1) };
  const desk = { kind: "desktop" as const };
  const holder = accessTerminalOf(holderTab, snapshot([holderInfo]))!;
  it("outbound: copy with the target's record is ok (Answer prompts from there); target only is half-linked; copy only is not confirmed", () => {
    const h = term(1, { rights: { links: [
      { target: { host: KEY_REMOTE, terminal: uuid(6) }, answerPrompts: false, by: desk, atMs: 1 },
      { target: { host: KEY_REMOTE, terminal: uuid(7) }, answerPrompts: false, by: desk, atMs: 1 },
    ] } });
    const snap = snapshot([h], [
      term(6, { rights: { inbound: [{ holder: H, answerPrompts: true, by: desk, atMs: 1, rev: 3 }] } }),
      term(7),
      term(8, { rights: { inbound: [{ holder: H, answerPrompts: false, by: desk, atMs: 1, rev: 1 }] } }),
    ]);
    const rows = outboundLinks(holder, snap);
    expect(rows.map(r => [r.target.terminal, r.health, r.answerPrompts, r.wire])).toEqual([
      [uuid(6), "ok", true, REMOTE], [uuid(7), "notConfirmed", false, REMOTE], [uuid(8), "halfLinked", false, REMOTE]]);
    // The target's Host offline: its list proves nothing.
    const off = { ...snap, status: { ...snap.status, [REMOTE]: hostStatus(REMOTE, { status: "offline" }) } };
    expect(outboundLinks(holder, off)[1].health).toBe("ok");
  });
  it("inbound: a holder on another Host, by its Host; half-linked when that Host has no copy", () => {
    const t = term(1, { rights: { inbound: [{ holder: { host: KEY_REMOTE, terminal: uuid(6) }, answerPrompts: false, by: desk, atMs: 1, rev: 1 },
      { holder: { host: KEY_REMOTE, terminal: uuid(7) }, answerPrompts: false, by: desk, atMs: 1, rev: 1 },
      { holder: { host: "unknown-key", terminal: uuid(9) }, answerPrompts: false, by: desk, atMs: 1, rev: 1 }] } });
    const snap = snapshot([t], [term(6, { rights: { links: [{ target: H, answerPrompts: false, by: desk, atMs: 1 }] } }), term(7)]);
    expect(inboundLinks(holder, snap).map(r => [r.link.holder.terminal, r.wire, r.health])).toEqual([
      [uuid(6), REMOTE, "ok"], [uuid(7), REMOTE, "halfLinked"], [uuid(9), null, "ok"]]);
    expect(nameOfRef({ host: KEY_REMOTE, terminal: uuid(42) }, "local", [], snap)).toBe("00000042 · Studio");
  });
  it("Control and Link removals waiting for Hosts are this holder's only; owed removals come from its Host", () => {
    const snap = snapshot([holderInfo], []);
    const studio = { key: KEY_REMOTE, host: REMOTE, name: "Studio", state: "pending" as const };
    const cross = {
      removals: [{ holder: H, target: { host: KEY_REMOTE, terminal: uuid(6) }, targetName: "Studio", atMs: 1, state: "pending" as const }],
      remote: [{ key: KEY_REMOTE, host: REMOTE, name: "Studio", generation: 1 }, { key: "k3", host: "r_3", name: "Lab", generation: 3, blocked: true }, { key: "k4", host: "r_4", name: "Box", generation: 2 }],
    };
    // Its Host has Control on at generation 2 (whoever turned it on): Studio does not report it
    // yet, Lab will not take it, Box has it.
    expect(controlPending(holder, snap, { ...cross, held: { on: true, generation: 2, owed: [] } })).toEqual({ on: true, hosts: [studio, { key: "k3", host: "r_3", name: "Lab", state: "stale" }], owed: [] });
    // Its Host has Control off and owes Studio the removal (a Mobile turned it off).
    expect(controlPending(holder, snap, { ...cross, held: { on: false, generation: 2, owed: [studio] } })).toEqual({ on: false, hosts: [], owed: [studio] });
    expect(removalsPending(holder, snap, cross)).toHaveLength(1);
    // Its Host could not be read: nothing claimed either way.
    expect(controlPending(holder, snap, cross)).toBeNull();
    expect(controlPending(holder, snap, { removals: [] })).toBeNull();
  });
  it("the slot revision a change names comes from the target's Host's list; none without a list", () => {
    const snap = snapshot([holderInfo], [
      term(6, { rights: { inbound: [{ holder: H, answerPrompts: false, by: { kind: "desktop" }, atMs: 1, rev: 4 }] } }),
      term(7, { rights: { removed: [{ holder: H, rev: 6 }] } }),
      term(8)]);
    expect(slotRev(snap, "local", holderInfo.terminal, REMOTE, uuid(6))).toBe(4);
    expect(slotRev(snap, "local", holderInfo.terminal, REMOTE, uuid(7))).toBe(6);
    expect(slotRev(snap, "local", holderInfo.terminal, REMOTE, uuid(8))).toBe(0);
    expect(slotRev(snap, "local", holderInfo.terminal, REMOTE, uuid(99))).toBeUndefined();
    expect(slotRev({ ...snap, live: { local: snap.live.local } }, "local", holderInfo.terminal, REMOTE, uuid(6))).toBeUndefined();
  });
  it("Control a Host still reports counts only while Control is off here and the Host answered", () => {
    const remote = [{ key: "a", host: "r_a", name: "A", generation: 3 }, { key: "b", host: "r_b", name: "B", generation: null }, { key: "c", host: "r_c", name: "C" }];
    expect(survivingControl(false, { removals: [], remote }).map(r => r.key)).toEqual(["a"]);
    expect(survivingControl(true, { removals: [], remote })).toEqual([]);
  });
});
