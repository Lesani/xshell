import { describe, expect, it } from "vitest";
import type { RightRequest } from "../hosts/types";
import { accessMarks, accessTerminalOf, accessUnavailable, accessUnavailableReason, asksByProject, grantorLabel, linkCandidates, nameOfRef, requestView, filterCandidates, ringRemoveExpired, timeLeft } from "./model";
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
  it("lists agent Terminals grouped by Host, this computer first; leaves out shells, ended ones and the holder", () => {
    const snap = snapshot([holderInfo, term(2, { name: "Reviewer" }), term(3, { shell: true }), term(4, { exitCode: 0 }), term(5, { agentStatus: "ended" })],
      [term(6, { name: "Far", agent: "codex" })]);
    const groups = linkCandidates(holder, [holderTab], snap);
    expect(groups.map(g => g.hostName)).toEqual(["This computer", "Studio"]);
    expect(groups[0].candidates.map(c => c.terminal)).toEqual([uuid(2)]);
    expect(groups[0].candidates[0]).toMatchObject({ name: "Reviewer", agent: "claude", project: "p", ref: { terminal: uuid(2) } });
    expect(groups[0].candidates[0].ref).not.toHaveProperty("host");
    expect(groups[0].candidates[0].disabled).toBeUndefined();
  });
  it("disables a Terminal on another Host (otherHost) with ref.host = its sign key", () => {
    const groups = linkCandidates(holder, [], snapshot([holderInfo], [term(6, { agent: "codex" })]));
    expect(groups.find(g => g.wire === REMOTE)!.candidates[0]).toMatchObject({ disabled: "otherHost", ref: { host: KEY_REMOTE, terminal: uuid(6) }, agent: "codex" });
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
    expect(requestView(req({ kind: "link", target: { host: KEY_REMOTE, terminal: uuid(6) } }), holder, groups, snap)).toMatchObject({ kind: "link-named", missing: false, unavailable: "otherHost" });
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
