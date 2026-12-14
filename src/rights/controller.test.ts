import { beforeEach, describe, expect, it, vi } from "vitest";
import type { RegistrySnapshot } from "../hosts/registry";
import type { RightsChange, TerminalRights } from "../hosts/types";
import type { Tab } from "../types";
import { accessError, AgentAccessController, LIST_REFRESH_MS, LIST_WAIT_MS } from "./controller";
import { linkCandidates, accessTerminalOf } from "./model";
import { KEY_LOCAL, KEY_REMOTE, REMOTE, snapshot, tabOf, term, uuid } from "./testKit";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const A = uuid(1), B = uuid(2), C = uuid(3), R = uuid(9);
let snap: RegistrySnapshot;
let tabs: Tab[];
let send: ReturnType<typeof vi.fn>;
let ctl: AgentAccessController;
let replies: { resolve: (v: unknown) => void; reject: (e: unknown) => void }[];

function setRights(terminal: string, rights: TerminalRights | null, host = "local") {
  snap = { ...snap, live: { ...snap.live, [host]: snap.live[host]!.map(t => t.terminal === terminal ? { ...t, rights } : t) } };
  ctl.invalidate();
}
const link = (terminal: string, answerPrompts = false) => ({ target: { terminal }, answerPrompts, by: { kind: "desktop" as const }, atMs: 1 });
const inbound = (terminal: string, answerPrompts = false, host?: string) => ({ holder: { terminal, ...(host ? { host } : {}) }, answerPrompts, by: { kind: "desktop" as const }, atMs: 1 });
const linkRequest = (right: Partial<{ target: { terminal: string; host?: string }; targetHint: string; answerPrompts: boolean }>) => ({ id: R, right: { kind: "link" as const, ...right }, atMs: 1 });
const lastCall = () => send.mock.calls[send.mock.calls.length - 1];

beforeEach(() => {
  snap = snapshot([term(1, { name: "A" }), term(2, { name: "B" }), term(3, { name: "C" })]);
  tabs = snap.live.local!.map(t => tabOf(t));
  replies = [];
  send = vi.fn(() => new Promise((resolve, reject) => { replies.push({ resolve, reject }); }));
  ctl = new AgentAccessController(() => tabs, () => snap, send);
  expect(ctl.open(tabs[0])).toBe(true);
});
async function reply(v: unknown = {}) { replies.shift()!.resolve(v); await Promise.resolve(); await Promise.resolve(); }
async function refuse(e: unknown) { replies.shift()!.reject(e); await Promise.resolve(); await Promise.resolve(); }

describe("immediate changes send their exact arguments", () => {
  it.each<[string, RightsChange, string | undefined, string]>([
    ["control off", { op: "control", on: false }, undefined, A],
    ["link-add", { op: "link-add", target: { terminal: B } }, undefined, A],
    ["link-set-answer off", { op: "link-set-answer", target: { terminal: B }, answerPrompts: false }, undefined, A],
    ["link-remove", { op: "link-remove", target: { terminal: B } }, undefined, A],
    ["decline", { op: "decline", request: R }, undefined, A],
    ["inbound remove goes to the holder", { op: "link-remove", target: { terminal: A } }, C, C],
  ])("%s", async (_, change, holder, sentTo) => {
    ctl.change(change, holder);
    expect(send).toHaveBeenCalledTimes(1);
    expect(lastCall()).toEqual(["host_term_rights", { host: "local", terminal: sentTo, change }]);
    expect(ctl.getSnapshot().dialog?.pending).toMatchObject({ terminal: sentTo, replied: false });
  });
});

describe("enabling asks first: no invoke before confirmation, none after cancel", () => {
  it("Control on", async () => {
    ctl.change({ op: "control", on: true });
    expect(send).not.toHaveBeenCalled();
    expect(ctl.getSnapshot().dialog?.confirm).toMatchObject({ kind: "control" });
    ctl.cancelConfirm();
    expect(ctl.getSnapshot().dialog?.confirm).toBeNull(); expect(send).not.toHaveBeenCalled();
    ctl.change({ op: "control", on: true }); void ctl.confirm();
    expect(lastCall()).toEqual(["host_term_rights", { host: "local", terminal: A, change: { op: "control", on: true } }]);
  });
  it("Answer prompts on a Link", async () => {
    setRights(A, { links: [link(B)] });
    ctl.change({ op: "link-set-answer", target: { terminal: B }, answerPrompts: true });
    expect(send).not.toHaveBeenCalled();
    ctl.cancelConfirm(); expect(send).not.toHaveBeenCalled();
    ctl.change({ op: "link-set-answer", target: { terminal: B }, answerPrompts: true }); void ctl.confirm();
    expect(lastCall()[1]).toEqual({ host: "local", terminal: A, change: { op: "link-set-answer", target: { terminal: B }, answerPrompts: true } });
  });
  it("Answer prompts on an inbound entry goes to the holder after confirmation", async () => {
    setRights(A, { inbound: [inbound(C)] });
    setRights(C, { links: [link(A)] });
    ctl.change({ op: "link-set-answer", target: { terminal: A }, answerPrompts: true }, C);
    expect(send).not.toHaveBeenCalled();
    expect(ctl.getSnapshot().dialog?.confirm).toMatchObject({ kind: "link-answer", holder: C, inbound: true });
    ctl.cancelConfirm(); expect(send).not.toHaveBeenCalled();
    ctl.change({ op: "link-set-answer", target: { terminal: A }, answerPrompts: true }, C); void ctl.confirm();
    expect(lastCall()[1]).toEqual({ host: "local", terminal: C, change: { op: "link-set-answer", target: { terminal: A }, answerPrompts: true } });
  });
  it("link-add with Answer prompts and a direct grant change are never sent by change()", () => {
    ctl.change({ op: "link-add", target: { terminal: B }, answerPrompts: true });
    ctl.change({ op: "grant", request: R, target: { terminal: B } });
    expect(send).not.toHaveBeenCalled();
  });
  it("granting a Link: confirmed with the exact target, the person's Answer prompts choice replaces the request's", async () => {
    setRights(A, { requests: [linkRequest({ targetHint: "the reviewer", answerPrompts: true })] });
    ctl.requestGrant(R, { target: { terminal: B }, holderName: "A", targetName: "B", answerPrompts: false });
    expect(send).not.toHaveBeenCalled();
    expect(ctl.getSnapshot().dialog?.confirm).toMatchObject({ kind: "grant-link", holderName: "A", targetName: "B", answerPrompts: false });
    ctl.cancelConfirm(); expect(send).not.toHaveBeenCalled();
    ctl.requestGrant(R, { target: { terminal: B }, holderName: "A", targetName: "B", answerPrompts: false });
    void ctl.confirm();
    expect(lastCall()[1]).toEqual({ host: "local", terminal: A, change: { op: "grant", request: R, target: { terminal: B }, answerPrompts: false } });
  });
  it("granting Control: confirmed, sent without target or Answer prompts", async () => {
    setRights(A, { requests: [{ id: R, right: { kind: "control" }, atMs: 1 }] });
    ctl.requestGrant(R);
    expect(send).not.toHaveBeenCalled();
    expect(ctl.getSnapshot().dialog?.confirm).toMatchObject({ kind: "grant-control", request: R });
    ctl.cancelConfirm(); expect(send).not.toHaveBeenCalled();
    ctl.requestGrant(R); void ctl.confirm();
    expect(lastCall()[1]).toEqual({ host: "local", terminal: A, change: { op: "grant", request: R } });
  });
});

describe("rechecked at submit (D6)", () => {
  it("a confirmation whose Terminal closed is dropped with the dialog; nothing is sent", async () => {
    ctl.change({ op: "control", on: true });
    tabs = tabs.slice(1);
    ctl.invalidate();
    expect(ctl.getSnapshot().dialog).toBeNull();
    void ctl.confirm();
    expect(send).not.toHaveBeenCalled();
  });
  it("the dialog closes when its Terminal leaves the list", () => {
    snap = { ...snap, live: { local: snap.live.local!.filter(t => t.terminal !== A) } };
    ctl.invalidate();
    expect(ctl.getSnapshot().dialog).toBeNull();
  });
  it("a grant whose request went away meanwhile is not sent", async () => {
    setRights(A, { requests: [linkRequest({ target: { terminal: B } })] });
    ctl.requestGrant(R, { target: { terminal: B }, holderName: "A", targetName: "B", answerPrompts: false });
    setRights(A, {});
    void ctl.confirm();
    expect(send).not.toHaveBeenCalled();
    expect(ctl.getSnapshot().dialog?.error).toBe("This request is no longer pending.");
  });
  it("a grant whose target became unavailable is not sent", async () => {
    setRights(A, { requests: [linkRequest({ target: { terminal: B } })] });
    ctl.requestGrant(R, { target: { terminal: B }, holderName: "A", targetName: "B", answerPrompts: false });
    snap = { ...snap, live: { local: snap.live.local!.map(t => t.terminal === B ? { ...t, exitCode: 0 } : t) } };
    void ctl.confirm();
    expect(send).not.toHaveBeenCalled();
  });
  it("a Host gone offline: an error, nothing sent", async () => {
    snap = { ...snap, status: { local: { ...snap.status.local, status: "offline" } } };
    ctl.change({ op: "link-remove", target: { terminal: B } });
    expect(send).not.toHaveBeenCalled();
    expect(ctl.getSnapshot().dialog?.error).toBe("Reconnect this Terminal’s Host to manage Agent access.");
  });
});

describe("one change at a time; the list is the only authority (D7)", () => {
  it("single flight", () => {
    ctl.change({ op: "link-remove", target: { terminal: B } });
    ctl.change({ op: "decline", request: R });
    ctl.change({ op: "control", on: true });
    expect(send).toHaveBeenCalledTimes(1);
    expect(ctl.getSnapshot().dialog?.confirm).toBeNull();
  });
  it("reply before list: pending until the next list", async () => {
    ctl.change({ op: "link-add", target: { terminal: B } });
    await reply({ links: [link(B)] });
    expect(ctl.getSnapshot().dialog?.pending).toMatchObject({ replied: true });
    expect(snap.live.local!.find(t => t.terminal === A)?.rights).toBeUndefined(); // the reply installed nothing
    setRights(A, { links: [link(B)] });
    expect(ctl.getSnapshot().dialog?.pending).toBeNull();
  });
  it("list before reply: settled at the reply", async () => {
    ctl.change({ op: "control", on: false });
    setRights(A, {});
    expect(ctl.getSnapshot().dialog?.pending).toMatchObject({ replied: false });
    await reply({});
    expect(ctl.getSnapshot().dialog?.pending).toBeNull();
  });
  it("concurrent decline elsewhere: the grant's refusal says the request is gone; the list shows no request", async () => {
    setRights(A, { requests: [{ id: R, right: { kind: "control" }, atMs: 1 }] });
    ctl.requestGrant(R); void ctl.confirm();
    setRights(A, {});
    await refuse({ code: "not_found", message: "no such request" });
    expect(ctl.getSnapshot().dialog).toMatchObject({ pending: null, error: "This request is no longer pending." });
  });
  it("concurrent revoke: a reply for a Link the list no longer has ends pending at the next list, no overlay", async () => {
    setRights(A, { links: [link(B, true)] });
    ctl.change({ op: "link-set-answer", target: { terminal: B }, answerPrompts: false });
    await reply({ links: [link(B)] });
    expect(ctl.getSnapshot().dialog?.pending).not.toBeNull();
    setRights(A, {});
    expect(ctl.getSnapshot().dialog).toMatchObject({ pending: null, error: null });
  });
  it("concurrent revoke with both lists before the reply: one bounded refresh, then settled on it", async () => {
    vi.useFakeTimers();
    try {
      const refresh = vi.fn(async () => {});
      ctl = new AgentAccessController(() => tabs, () => snap, send, refresh);
      ctl.open(tabs[0]);
      ctl.change({ op: "link-add", target: { terminal: B } });
      setRights(A, { links: [link(B)] }); // the grant's list
      setRights(A, {}); // another Desktop removed it again, also before our reply
      await reply({ links: [link(B)] });
      expect(ctl.getSnapshot().dialog?.pending).toMatchObject({ replied: true });
      expect(refresh).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(LIST_WAIT_MS);
      expect(refresh).toHaveBeenCalledTimes(1);
      expect(ctl.getSnapshot().dialog).toMatchObject({ pending: null, error: null });
      expect(ctl.getSnapshot().dialog?.confirm).toBeNull();
    } finally { vi.useRealTimers(); }
  });
  it("a refresh that never answers still ends pending, after its bound", async () => {
    vi.useFakeTimers();
    try {
      const refresh = vi.fn(() => new Promise<void>(() => {}));
      ctl = new AgentAccessController(() => tabs, () => snap, send, refresh);
      ctl.open(tabs[0]);
      ctl.change({ op: "link-add", target: { terminal: B } });
      await reply({ links: [link(B)] });
      await vi.advanceTimersByTimeAsync(LIST_WAIT_MS);
      expect(ctl.getSnapshot().dialog?.pending).not.toBeNull();
      await vi.advanceTimersByTimeAsync(LIST_REFRESH_MS);
      expect(ctl.getSnapshot().dialog?.pending).toBeNull();
    } finally { vi.useRealTimers(); }
  });
  it("a list from before the reply never settles it; a newer list does, with no refresh", async () => {
    vi.useFakeTimers();
    try {
      const refresh = vi.fn(async () => {});
      ctl = new AgentAccessController(() => tabs, () => snap, send, refresh);
      ctl.open(tabs[0]);
      ctl.change({ op: "link-add", target: { terminal: B } });
      setRights(A, { links: [link(C)] }); // unrelated, before the reply
      await reply({ links: [link(B)] });
      expect(ctl.getSnapshot().dialog?.pending).not.toBeNull();
      setRights(A, { links: [link(B)] });
      expect(ctl.getSnapshot().dialog?.pending).toBeNull();
      await vi.advanceTimersByTimeAsync(LIST_WAIT_MS + LIST_REFRESH_MS);
      expect(refresh).not.toHaveBeenCalled();
    } finally { vi.useRealTimers(); }
  });
  it("a grant onto an existing Link: the confirmation says what it does, and is shown again if the Link changed", async () => {
    setRights(A, { links: [link(B)], requests: [linkRequest({ target: { terminal: B }, answerPrompts: true })] });
    const holder = accessTerminalOf(tabs[0], snap)!;
    const b = linkCandidates(holder, tabs, snap, "grant")[0].candidates.find(c => c.terminal === B)!;
    expect(b.disabled).toBeUndefined();
    expect(b.existing).toEqual({ answerPrompts: false });
    expect(linkCandidates(holder, tabs, snap)[0].candidates.find(c => c.terminal === B)!.disabled).toBe("linked");
    ctl.requestGrant(R, { target: b.ref, holderName: "A", targetName: "B", answerPrompts: true, existing: b.existing });
    setRights(A, { links: [link(B, true)], requests: [linkRequest({ target: { terminal: B }, answerPrompts: true })] });
    await ctl.confirm();
    expect(send).not.toHaveBeenCalled();
    expect(ctl.getSnapshot().dialog?.confirm).toMatchObject({ kind: "grant-link", existing: { answerPrompts: true } });
    void ctl.confirm();
    expect(lastCall()).toEqual(["host_term_rights", { host: "local", terminal: A, change: { op: "grant", request: R, target: { terminal: B }, answerPrompts: true } }]);
  });
  it("a timed-out change: the error stays on an unrelated or older list, and clears when a newer list shows the change", async () => {
    ctl.change({ op: "link-add", target: { terminal: B } });
    await refuse({ code: "timeout", message: "" });
    expect(ctl.getSnapshot().dialog?.error).toBe("Couldn’t confirm the change. Check Agent access before trying again.");
    ctl.invalidate(); // the same list again
    expect(ctl.getSnapshot().dialog?.error).not.toBeNull();
    setRights(A, { links: [link(C)] }); // newer, without the change
    expect(ctl.getSnapshot().dialog?.error).not.toBeNull();
    setRights(A, { links: [link(C), link(B)] }); // newer, with it
    expect(ctl.getSnapshot().dialog).toMatchObject({ error: null, unconfirmed: null, pending: null });
  });
  it("a refused change keeps its error whatever the list shows", async () => {
    ctl.change({ op: "link-add", target: { terminal: B } });
    await refuse({ code: "limit_reached", message: "" });
    setRights(A, { links: [link(B)] });
    expect(ctl.getSnapshot().dialog?.error).not.toBeNull();
  });
  it("a reply after the dialog closed changes nothing", async () => {
    ctl.change({ op: "decline", request: R });
    ctl.dismiss();
    await refuse({ code: "timeout", message: "" });
    expect(ctl.getSnapshot().dialog).toBeNull();
  });
});

describe("error mapping", () => {
  const add: RightsChange = { op: "link-add", target: { terminal: B } };
  it.each([
    ["already_held", "This agent already has the requested access."],
    ["limit_reached", "This Terminal can’t hold more Links. Remove a Link before adding another."],
    ["not_agent", "Agent access is only for agent Terminals."],
    ["self_target", "A Terminal can’t have a Link to itself."],
    ["unknown_terminal", "One of the Terminals is no longer available."],
    ["remote_unsupported", "You can’t change Links between Hosts yet."],
    ["exited", "The agent has exited."],
    ["person_only", "Only a person can make this change."],
    ["main_window_only", "On this Mac, only the main xshell window can make this change."],
    ["timeout", "Couldn’t confirm the change. Check Agent access before trying again."],
    ["indeterminate", "Couldn’t confirm the change. Check Agent access before trying again."],
    ["update-needed", "Check for xshell updates on Desktop and the Terminal’s Host."],
    ["bad_request", "Couldn’t change Agent access: boom"],
  ])("%s", (code, text) => { expect(accessError({ code, message: "boom" }, add)).toBe(text); });
  it("not_found depends on the change; a whole Daemon text is parsed for its code", () => {
    expect(accessError({ code: "not_found", message: "" }, { op: "decline", request: R })).toBe("This request is no longer pending.");
    expect(accessError({ code: "not_found", message: "" }, { op: "link-remove", target: { terminal: B } })).toBeNull();
    expect(accessError({ code: "remote", message: "self_target: no" }, add)).toBe("A Terminal can’t have a Link to itself.");
    expect(accessError({ code: "remote", message: "something odd" }, add)).toBe("Couldn’t change Agent access: something odd");
  });
  it("a Ring removal's grant maps the Daemon's text by its code (slice 6)", () => {
    const grant = { op: "grant" as const, request: R };
    expect(accessError({ code: "remote", message: "uncertain: the xshell app did not answer" }, grant, true)).toBe("Couldn’t confirm removal. Check Settings → Ring.");
    expect(accessError({ code: "remote", message: "relay_offline: no Relay" }, grant, true)).toBe("Couldn’t reach the Relay.");
    expect(accessError({ code: "remote", message: "own_host: this computer can't be removed" }, grant, true)).toBe("Couldn’t remove the device: this computer can't be removed");
  });
  it("is shown on the dialog and ends pending", async () => {
    ctl.change(add);
    await refuse({ code: "limit_reached", message: "32" });
    expect(ctl.getSnapshot().dialog).toMatchObject({ pending: null, error: "This Terminal can’t hold more Links. Remove a Link before adding another." });
  });
});

describe("a remote Host (D5)", () => {
  it("a grant between two Terminals on the same remote Host omits host and goes to that Host", async () => {
    snap = snapshot([], [term(1, { name: "A", rights: { requests: [linkRequest({ targetHint: "the other one" })] } }), term(2, { name: "B" })]);
    tabs = snap.live[REMOTE]!.map(t => tabOf(t, REMOTE));
    ctl = new AgentAccessController(() => tabs, () => snap, send);
    expect(ctl.open(tabs[0])).toBe(true);
    const holder = accessTerminalOf(tabs[0], snap)!;
    const b = linkCandidates(holder, tabs, snap).flatMap(g => g.candidates).find(c => c.terminal === B)!;
    expect(b.ref).toEqual({ terminal: B });
    ctl.requestGrant(R, { target: b.ref, holderName: "A", targetName: "B", answerPrompts: false });
    void ctl.confirm();
    expect(lastCall()).toEqual(["host_term_rights", { host: REMOTE, terminal: A, change: { op: "grant", request: R, target: { terminal: B }, answerPrompts: false } }]);
  });
  it("a target on another Host: one confirmation, then the two-Host sequence with the request (E10)", async () => {
    snap = snapshot([term(1, { name: "A", rights: { requests: [linkRequest({ target: { host: KEY_REMOTE, terminal: B } })] } })], [term(2, { name: "B" })]);
    tabs = [tabOf(snap.live.local![0])];
    ctl = new AgentAccessController(() => tabs, () => snap, send);
    ctl.open(tabs[0]);
    ctl.requestGrant(R, { target: { host: KEY_REMOTE, terminal: B }, holderName: "A", targetName: "B", answerPrompts: true });
    expect(send).not.toHaveBeenCalled();
    void ctl.confirm();
    expect(send).toHaveBeenCalledTimes(1);
    expect(lastCall()).toEqual(["host_link_across", { ends: { holderHost: "local", holder: A, targetHost: REMOTE, target: B }, change: { op: "add", answerPrompts: true, request: R, rev: 0 } }]);
    await reply({ holderError: { code: "failed", message: "x" } });
    expect(ctl.getSnapshot().dialog?.note?.text).toBe("The Link was given, but xshell couldn’t mark the request as answered.");
  });
  it("a target on another Host already linked: the same sequence; the Desktop reads the target's Host before marking it given", async () => {
    const inb = { holder: { host: KEY_LOCAL, terminal: A }, answerPrompts: false, by: { kind: "desktop" as const }, atMs: 1, rev: 1 };
    snap = snapshot([term(1, { name: "A", rights: { requests: [linkRequest({ target: { host: KEY_REMOTE, terminal: B } })] } })], [term(2, { name: "B", rights: { inbound: [inb] } })]);
    tabs = [tabOf(snap.live.local![0])];
    ctl = new AgentAccessController(() => tabs, () => snap, send);
    ctl.open(tabs[0]);
    ctl.requestGrant(R, { target: { host: KEY_REMOTE, terminal: B }, holderName: "A", targetName: "B", answerPrompts: false, existing: { answerPrompts: false } });
    void ctl.confirm();
    expect(send).toHaveBeenCalledTimes(1);
    expect(lastCall()).toEqual(["host_link_across", { ends: { holderHost: "local", holder: A, targetHost: REMOTE, target: B }, change: { op: "add", answerPrompts: false, request: R, rev: 1 } }]);
  });
  it("the confirmation binds the Link's revision: a replaced Link refuses OK; a changed confirmation gets a new token (final review, finding 5)", () => {
    const inb = (rev: number, answerPrompts = false) => ({ holder: { host: KEY_LOCAL, terminal: A }, answerPrompts, by: { kind: "desktop" as const }, atMs: 1, rev });
    const holderTerm = term(1, { name: "A", rights: { requests: [linkRequest({ target: { host: KEY_REMOTE, terminal: B } })] } });
    snap = snapshot([holderTerm], [term(2, { name: "B", rights: { inbound: [inb(1)] } })]);
    tabs = [tabOf(snap.live.local![0])];
    ctl = new AgentAccessController(() => tabs, () => snap, send);
    ctl.open(tabs[0]);
    const pick = { target: { host: KEY_REMOTE, terminal: B }, holderName: "A", targetName: "B", answerPrompts: false, existing: { answerPrompts: false } };
    ctl.requestGrant(R, pick);
    const c = ctl.getSnapshot().dialog!.confirm!;
    expect(c).toMatchObject({ kind: "grant-link", rev: 1 });
    // Another Desktop removed the Link and gave it again with the same Answer prompts.
    snap = snapshot([holderTerm], [term(2, { name: "B", rights: { inbound: [inb(3)] } })]);
    void ctl.confirm(c.token);
    expect(send).not.toHaveBeenCalled();
    expect(ctl.getSnapshot().dialog?.confirm).toBeNull();
    expect(ctl.getSnapshot().dialog?.error).toBe("Agent access changed. Review it before trying again.");
    // Answer prompts changed there: the confirmation is shown again under a new token; the old
    // OK answers nothing.
    ctl.requestGrant(R, pick);
    const first = ctl.getSnapshot().dialog!.confirm!;
    snap = snapshot([holderTerm], [term(2, { name: "B", rights: { inbound: [inb(4, true)] } })]);
    void ctl.confirm(first.token);
    const again = ctl.getSnapshot().dialog!.confirm!;
    expect(again).toMatchObject({ kind: "grant-link", existing: { answerPrompts: true } });
    expect(again.token).not.toBe(first.token);
    void ctl.confirm(first.token);
    expect(send).not.toHaveBeenCalled();
    // Its own OK sends the revision it shows now.
    expect(again).toMatchObject({ rev: 4 });
    void ctl.confirm(again.token);
    expect(lastCall()).toEqual(["host_link_across", { ends: { holderHost: "local", holder: A, targetHost: REMOTE, target: B }, change: { op: "add", answerPrompts: false, request: R, rev: 4 } }]);
  });
});

describe("Links and Control across Hosts", () => {
  const holderRef = { host: KEY_LOCAL, terminal: A };
  const inb = (answerPrompts = false) => ({ holder: holderRef, answerPrompts, by: { kind: "desktop" as const }, atMs: 1, rev: 1 });
  beforeEach(() => {
    snap = snapshot([term(1, { name: "A" })], [term(2, { name: "B" })]);
    tabs = [tabOf(snap.live.local![0])];
    ctl = new AgentAccessController(() => tabs, () => snap, send);
    ctl.open(tabs[0]);
  });
  const ends = { holderHost: "local", holder: A, targetHost: REMOTE, target: B };
  it("a plain Add to another Host asks first, naming both Terminals and both Hosts, then one call", () => {
    ctl.change({ op: "link-add", target: { host: KEY_REMOTE, terminal: B } });
    expect(send).not.toHaveBeenCalled();
    expect(ctl.getSnapshot().dialog?.confirm).toMatchObject({ kind: "link-add", holderName: "A", targetName: "B", holderHost: "This computer", targetHost: "Studio", rev: 0 });
    ctl.cancelConfirm(); expect(send).not.toHaveBeenCalled();
    ctl.change({ op: "link-add", target: { host: KEY_REMOTE, terminal: B } });
    void ctl.confirm();
    expect(lastCall()).toEqual(["host_link_across", { ends, change: { op: "add", answerPrompts: false, rev: 0 } }]);
  });
  it("OK answers only the confirmation it showed", () => {
    ctl.change({ op: "link-add", target: { host: KEY_REMOTE, terminal: B } });
    const first = ctl.getSnapshot().dialog!.confirm!.token;
    ctl.change({ op: "control", on: true });
    void ctl.confirm(first);
    expect(send).not.toHaveBeenCalled();
    void ctl.confirm(ctl.getSnapshot().dialog!.confirm!.token);
    expect(lastCall()[0]).toBe("host_control_across");
  });
  it("set Answer prompts off and remove name the revision the dialog showed", () => {
    snap = { ...snap, live: { ...snap.live, [REMOTE]: [term(2, { name: "B", rights: { inbound: [inb(true)] } })] } };
    ctl.change({ op: "link-set-answer", target: { host: KEY_REMOTE, terminal: B }, answerPrompts: false });
    expect(lastCall()).toEqual(["host_link_across", { ends, change: { op: "set-answer", answerPrompts: false, rev: 1 } }]);
  });
  it("a removal with no list of the target's Host names no revision (the Desktop refuses to guess)", async () => {
    snap = { ...snap, live: { local: snap.live.local } };
    ctl.change({ op: "link-remove", target: { host: KEY_REMOTE, terminal: B } });
    expect(lastCall()).toEqual(["host_link_across", { ends, change: { op: "remove" } }]);
  });
  it("Answer prompts on asks once, then one call; settles when the target's Host shows it", async () => {
    snap = { ...snap, live: { ...snap.live, local: [term(1, { name: "A", rights: { links: [{ target: { host: KEY_REMOTE, terminal: B }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1 }] } })], [REMOTE]: [term(2, { name: "B", rights: { inbound: [inb()] } })] } };
    ctl.change({ op: "link-set-answer", target: { host: KEY_REMOTE, terminal: B }, answerPrompts: true });
    expect(send).not.toHaveBeenCalled();
    expect(ctl.getSnapshot().dialog?.confirm).toMatchObject({ kind: "link-answer", holderName: "A", targetName: "B", rev: 1 });
    void ctl.confirm();
    expect(send).toHaveBeenCalledTimes(1);
    expect(lastCall()).toEqual(["host_link_across", { ends, change: { op: "set-answer", answerPrompts: true, rev: 1 } }]);
    await reply({});
    expect(ctl.getSnapshot().dialog?.pending).toMatchObject({ replied: true, watch: REMOTE });
    // The holder's copy alone does not settle it; the target's record does.
    setRights(A, { links: [{ target: { host: KEY_REMOTE, terminal: B }, answerPrompts: true, by: { kind: "desktop" }, atMs: 1 }] });
    expect(ctl.getSnapshot().dialog?.pending).not.toBeNull();
    setRights(B, { inbound: [inb(true)] }, REMOTE);
    expect(ctl.getSnapshot().dialog?.pending).toBeNull();
  });
  it("an inbound Link from another Host is changed on this Terminal's Host via host_link_across", () => {
    snap = snapshot([], [term(2, { name: "B", rights: { inbound: [{ holder: { host: KEY_LOCAL, terminal: A }, answerPrompts: false, by: { kind: "desktop" }, atMs: 1, rev: 1 }] } })]);
    snap = { ...snap, live: { ...snap.live, local: [term(1, { name: "A" })] } };
    tabs = [tabOf(snap.live[REMOTE]![0], REMOTE)];
    ctl = new AgentAccessController(() => tabs, () => snap, send);
    expect(ctl.open(tabs[0])).toBe(true);
    ctl.change({ op: "link-remove", target: { terminal: B } }, A, "local");
    expect(lastCall()).toEqual(["host_link_across", { ends: { holderHost: "local", holder: A, targetHost: REMOTE, target: B }, change: { op: "remove", rev: 1 } }]);
  });
  it("half-linked, conflict and an offline Host read as their messages; a pending removal is a note", async () => {
    const add = () => { ctl.change({ op: "link-add", target: { host: KEY_REMOTE, terminal: B } }); void ctl.confirm(); };
    add();
    await refuse({ code: "half-linked", message: "x" });
    expect(ctl.getSnapshot().dialog?.error).toBe("The change may still be in effect on the target’s Host. Check the Link there before trying again.");
    add();
    await refuse({ code: "conflict", message: "x" });
    expect(ctl.getSnapshot().dialog?.error).toBe("Agent access changed. Review it before trying again.");
    add();
    await refuse({ code: "offline", message: "x" });
    expect(ctl.getSnapshot().dialog?.error).toBe("Reconnect both Hosts to make this change.");
    add();
    await refuse({ code: "save_failed", message: "x" });
    expect(ctl.getSnapshot().dialog?.error).toBe("xshell couldn’t save the change. Check Agent access before trying again.");
    ctl.change({ op: "link-remove", target: { host: KEY_REMOTE, terminal: B } });
    await reply({ pending: true });
    expect(ctl.getSnapshot().dialog?.note?.text).toBe("The agent still has this Link on Studio until xshell can reach that Host and remove it.");
    // The note names the owed removal, so the panel can drop it once the record no longer has it.
    expect(ctl.getSnapshot().dialog?.note?.removal).toEqual({ holder: A, target: B });
    // Seen and closed: a note of a removal still owed stays (it is still true), an error goes.
    ctl.acknowledge();
    expect(ctl.getSnapshot().dialog?.note?.text).toContain("still has this Link");
    ctl.dropNote(ctl.getSnapshot().dialog!.note!);
    expect(ctl.getSnapshot().dialog?.note ?? null).toBeNull();
  });
  it("Control on every Host: confirmed once, one host_control_across; off at once", async () => {
    ctl.change({ op: "control", on: true });
    expect(send).not.toHaveBeenCalled();
    void ctl.confirm();
    expect(send).toHaveBeenCalledTimes(1);
    expect(lastCall()).toEqual(["host_control_across", { host: "local", terminal: A, on: true, request: null }]);
    await reply({ on: true, generation: 1, hosts: [] });
    await vi.waitFor(() => expect(ctl.getSnapshot().dialog?.pending).toBeNull(), { timeout: LIST_WAIT_MS + 500 });
    ctl.change({ op: "control", on: false });
    expect(lastCall()).toEqual(["host_control_across", { host: "local", terminal: A, on: false, request: null }]);
  });
  it("a confirmed Control request goes to every Host like Control on", async () => {
    snap = { ...snap, live: { ...snap.live, local: [term(1, { name: "A", rights: { requests: [{ id: R, right: { kind: "control" }, atMs: 1 }] } })] } };
    ctl.requestGrant(R);
    expect(send).not.toHaveBeenCalled();
    void ctl.confirm();
    expect(lastCall()).toEqual(["host_control_across", { host: "local", terminal: A, on: true, request: R }]);
  });
});

describe("open", () => {
  it("refuses an unavailable Terminal", () => {
    const shell = term(4, { shell: true });
    snap = { ...snap, live: { local: [...snap.live.local!, shell] } };
    expect(new AgentAccessController(() => tabs, () => snap, send).open(tabOf(shell))).toBe(false);
  });
});
