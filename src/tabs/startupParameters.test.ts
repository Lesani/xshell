import { describe, expect, it } from "vitest";
import {
  addOffered, addTyped, applyFailure, applyList, checkEntry, chipList, decodeOffered, displayList, encodeOffered, followSpec,
  heldByAgent, initDraft, isDirty, isWrapped, mergeSeen, paramsButtonState, paramsOf, parseRefusal, refusalText, refusedEntry,
  removable, removeOffered, sameSet, toggle, typedSent, type DraftResult, type OfferedLists, type ParamsDraft,
} from "./startupParameters";
import { skipPermsState, type RelaunchContext } from "./skipPermissions";
import { AGENT_IDS } from "../agents";
import { fmt } from "../hosts/strings";
import type { Tab } from "../types";
import type { HostStatus, TerminalInfo } from "../hosts/types";

const H = "h_ab12cd34";
const remote: Tab = { id: "remote-u1", type: "terminal", title: "T", host: H, terminal: "u1", sessionId: "stale", agent: "claude", projectPath: "/p" };
const status = (s: HostStatus["status"], caps: string[] = ["call", "term", "term.relaunch"]): HostStatus => ({
  host: H, status: s, phase: null, lastError: null, errorHint: null, daemonVersion: "1.6.0", desktopVersion: "1.6.0",
  protocol: 1, os: "linux", arch: "x86_64", incompatibleReason: null, nextRetryAt: null, sinceMs: 0, daemonCapabilities: caps,
});
const info = (over: Partial<TerminalInfo["spec"]> = {}, exitCode: number | null = null, terminal = "u1"): TerminalInfo => ({
  terminal, spec: { cwd: "/p", agent: "claude", sessionId: "s-live", ...over }, meta: {}, createdAtMs: 1, pid: 2, exitCode,
});
const ctx = (over: Partial<RelaunchContext> = {}): RelaunchContext => ({
  live: [info()], status: status("connected"), hostName: "Dev", localEnded: false, busy: false, ...over,
});
const disabled = (reason: string) => ({ kind: "disabled", reason });
const ok = (r: DraftResult): ParamsDraft => { if ("error" in r) throw new Error(r.error); return r.draft; };

describe("paramsButtonState", () => {
  it("is hidden for a raw shell and an in-process Tab", () => {
    expect(paramsButtonState({ ...remote, shellMode: "raw" }, ctx())).toEqual({ kind: "hidden" });
    const inProcess: Tab = { id: "terminal-s1-a", type: "terminal", title: "T", sessionId: "s1", agent: "claude", projectPath: "/p" };
    expect(paramsButtonState(inProcess, ctx())).toEqual({ kind: "hidden" });
  });

  it("is available for each of the six agents on a usable Host with a session", () => {
    for (const agent of AGENT_IDS) {
      expect(paramsButtonState({ ...remote, agent }, ctx({ live: [info({ agent })] }))).toEqual({ kind: "available" });
    }
    // A local Daemon Tab (wire Host "local") too.
    expect(paramsButtonState({ ...remote, host: undefined }, ctx({ hostName: "This computer" }))).toEqual({ kind: "available" });
  });

  it("is disabled by the same texts as skip-permissions: Host unusable or unlisted, busy, no session", () => {
    const host = disabled(fmt("tab.skipPerms.disabled.hostUnavailable", { host: "Dev" }));
    expect(paramsButtonState(remote, ctx({ status: status("offline", []) }))).toEqual(host);
    expect(paramsButtonState(remote, ctx({ live: [] }))).toEqual(host);
    expect(paramsButtonState(remote, ctx({ busy: true }))).toEqual(disabled(fmt("tab.skipPerms.button.busy")));
    expect(paramsButtonState(remote, ctx({ live: [info({ sessionId: null })] }))).toEqual(disabled(fmt("tab.skipPerms.disabled.noSession")));
    for (const c of [ctx({ status: status("offline", []) }), ctx({ live: [] }), ctx({ busy: true }), ctx({ live: [info({ sessionId: null })] })]) {
      expect(paramsButtonState(remote, c)).toEqual(skipPermsState(remote, c));
    }
  });

  it("stays enabled on an ended agent Terminal with a session (B3), not on one without", () => {
    expect(paramsButtonState(remote, ctx({ live: [info({}, 1)] }))).toEqual({ kind: "available" });
    expect(paramsButtonState(remote, ctx({ live: [info({ sessionId: null }, 1)] }))).toEqual(disabled(fmt("tab.skipPerms.disabled.noSession")));
    // Skip-permissions keeps its rule.
    expect(skipPermsState(remote, ctx({ live: [info({}, 1)] }))).toEqual(disabled(fmt("tab.skipPerms.disabled.ended")));
  });

  it("is not hidden when the Daemon lacks term.relaunch (G1)", () => {
    expect(paramsButtonState(remote, ctx({ status: status("connected", ["call", "term"]) }))).toEqual({ kind: "available" });
  });

  it("is disabled with the wrapped text when the agent runs inside a shell, also shellCommand-only (B6, B15)", () => {
    const wrapped = disabled(fmt("tab.params.disabled.wrapped"));
    expect(paramsButtonState(remote, ctx({ live: [info({ shellId: "bash", shellCommand: "bash" })] }))).toEqual(wrapped);
    expect(paramsButtonState(remote, ctx({ live: [info({ shellCommand: "fish" })] }))).toEqual(wrapped);
    expect(paramsButtonState(remote, ctx({ live: [info({ shellId: "pwsh" })] }))).toEqual(wrapped);
    expect(paramsButtonState(remote, ctx({ live: [info({ shellId: "", shellCommand: null })] }))).toEqual({ kind: "available" });
    expect(isWrapped(undefined)).toBe(false);
  });
});

describe("paramsOf", () => {
  it("reads the live spec and ignores any Tab field", () => {
    const tab = { ...remote, startupParameters: ["--tab-copy"] } as Tab;
    expect(paramsOf(tab, [info({ startupParameters: ["--model opus"] })])).toEqual(["--model opus"]);
  });
  it("is [] for absent, null, empty and unlisted", () => {
    expect(paramsOf(remote, [info()])).toEqual([]);
    expect(paramsOf(remote, [info({ startupParameters: null })])).toEqual([]);
    expect(paramsOf(remote, [info({ startupParameters: [] })])).toEqual([]);
    expect(paramsOf(remote, [info({ startupParameters: ["--x"] }, null, "other")])).toEqual([]);
    expect(paramsOf(remote, null)).toEqual([]);
  });
});

describe("checkEntry", () => {
  it("trims, and refuses empty and whitespace", () => {
    expect(checkEntry("  --model opus \n")).toEqual({ ok: true, entry: "--model opus" });
    expect(checkEntry("")).toEqual({ ok: false, error: "empty" });
    expect(checkEntry("   ")).toEqual({ ok: false, error: "empty" });
  });
  it("takes exactly 200 bytes and refuses 201, counted in UTF-8", () => {
    expect(checkEntry("-".repeat(200))).toEqual({ ok: true, entry: "-".repeat(200) });
    expect(checkEntry("-".repeat(201))).toEqual({ ok: false, error: "tooLong" });
    const multi = "é".repeat(67) + "a".repeat(67); // 134 + 67 = 201 bytes
    expect(checkEntry(multi)).toEqual({ ok: false, error: "tooLong" });
    expect(checkEntry("é".repeat(67) + "a".repeat(66)).ok).toBe(true);
  });
  it("refuses tab, newline, DEL and U+0085 inside the entry", () => {
    for (const c of ["\t", "\n", "\u007f", "\u0085"]) expect(checkEntry(`--a${c}b`)).toEqual({ ok: false, error: "control" });
  });
});

describe("sameSet and isDirty", () => {
  it("ignore order", () => {
    expect(sameSet(["a", "b"], ["b", "a"])).toBe(true);
    expect(sameSet(["a"], ["a", "b"])).toBe(false);
    expect(sameSet([], [])).toBe(true);
    const d = initDraft(["--a", "--b"]);
    expect(isDirty({ ...d, ticked: ["--b", "--a"] }, ["--a", "--b"], ["--a", "--b"])).toBe(false);
    expect(isDirty(ok(toggle(d, "--a")), ["--a", "--b"], ["--a", "--b"])).toBe(true);
  });
});

describe("the draft", () => {
  it("starts from the spec, untouched", () => {
    expect(initDraft(["--a"])).toEqual({ base: ["--a"], ticked: ["--a"], typed: [], touched: false, changedElsewhere: false });
  });
  it("toggles on and off", () => {
    const d = ok(toggle(initDraft([]), "--a"));
    expect(d.ticked).toEqual(["--a"]);
    expect(d.touched).toBe(true);
    expect(ok(toggle(d, "--a")).ticked).toEqual([]);
  });
  it("adds a new typed entry ticked and in typed; a listed one only ticked", () => {
    const d = ok(addTyped(initDraft([]), "  --model opus ", []));
    expect(d.ticked).toEqual(["--model opus"]);
    expect(d.typed).toEqual(["--model opus"]);
    const l = ok(addTyped(initDraft([]), "--verbose", ["--verbose"]));
    expect(l.ticked).toEqual(["--verbose"]);
    expect(l.typed).toEqual([]);
  });
  it("refuses a 17th tick by typing and by ticking (B11), and invalid text", () => {
    const full = { ...initDraft([]), ticked: Array.from({ length: 16 }, (_, i) => `--p${i}`) };
    expect(addTyped(full, "--p16", [])).toEqual({ error: "tooMany" });
    expect(toggle(full, "--p16")).toEqual({ error: "tooMany" });
    expect(ok(toggle(full, "--p3")).ticked).toHaveLength(15);
    expect(addTyped(initDraft([]), "  ", [])).toEqual({ error: "empty" });
    expect(addTyped(initDraft([]), "--a\tb", [])).toEqual({ error: "control" });
    expect(addTyped(initDraft([]), "-".repeat(201), [])).toEqual({ error: "tooLong" });
  });
  it("follows the spec while untouched; touched keeps the ticks and flags a real change only", () => {
    const d = initDraft(["--a"]);
    expect(followSpec(d, ["--b"])).toEqual(initDraft(["--b"]));
    const t = ok(toggle(d, "--c"));
    expect(followSpec(t, ["--a"])).toBe(t);
    const moved = followSpec(t, ["--b"]);
    expect(moved.ticked).toEqual(["--a", "--c"]);
    expect(moved.changedElsewhere).toBe(true);
    expect(moved.base).toEqual(["--b"]);
  });
});

describe("applyList", () => {
  it("keeps spec entries in spec order, then new ones in display order", () => {
    const spec = ["--b", "--a"];
    let d = initDraft(spec);
    d = ok(toggle(d, "--z"));
    d = ok(toggle(d, "--c"));
    expect(applyList(d, spec, ["--a", "--b", "--c", "--z"])).toEqual(["--b", "--a", "--c", "--z"]);
  });
  it("unticking removes; all unticked is an empty list", () => {
    const spec = ["--a", "--b"];
    const d = ok(toggle(initDraft(spec), "--a"));
    expect(applyList(d, spec, spec)).toEqual(["--b"]);
    expect(applyList(ok(toggle(d, "--b")), spec, spec)).toEqual([]);
  });
  it("typedSent names only the typed entries that are sent (B11)", () => {
    let d = ok(addTyped(initDraft([]), "--x", []));
    d = ok(addTyped(d, "--y", []));
    d = ok(toggle(d, "--y"));
    expect(typedSent(d, applyList(d, [], displayList([], [], d.ticked, d.typed)))).toEqual(["--x"]);
  });
});

describe("displayList", () => {
  it("offered order, then spec-only, then ticked-only, then typed, without duplicates", () => {
    expect(displayList(["--o1", "--s1"], ["--s1", "--s2"], ["--t1", "--o1"], ["--y1", "--s2"])).toEqual(["--o1", "--s1", "--s2", "--t1", "--y1"]);
  });
  it("keeps a ticked entry that another Tab removed from the offered list (B11)", () => {
    const d = ok(toggle(initDraft([]), "--gone"));
    expect(displayList([], [], d.ticked, d.typed)).toEqual(["--gone"]);
  });
});

describe("heldByAgent", () => {
  it("collects per agent over several Hosts, skipping raw shells and unknown agents; missing agent is claude", () => {
    const held = heldByAgent([
      [info({ startupParameters: ["--model opus"] }), info({ agent: "codex", startupParameters: ["-m o4"] }, null, "u2")],
      [info({ agent: null, startupParameters: ["--verbose"] }, null, "u3"), info({ shellMode: "raw", startupParameters: ["--raw"] }, null, "u4"),
        info({ agent: "mystery", startupParameters: ["--m"] }, null, "u5")],
    ]);
    expect([...held.keys()].sort()).toEqual(["claude", "codex"]);
    expect([...held.get("claude")!]).toEqual(["--model opus", "--verbose"]);
    expect([...held.get("codex")!]).toEqual(["-m o4"]);
  });
});

describe("decodeOffered / encodeOffered", () => {
  it("round-trips", () => {
    const o: OfferedLists = { claude: ["--model opus", "--verbose"], codex: ["-m o4"] };
    expect(decodeOffered(JSON.parse(JSON.stringify(encodeOffered(o))))).toEqual(o);
  });
  it("reads a store without the key (rjw.15) and bad shapes as {}", () => {
    expect(decodeOffered(undefined)).toEqual({});
    expect(decodeOffered(null)).toEqual({});
    expect(decodeOffered({ version: 2, agents: { claude: ["--a"] } })).toEqual({});
    expect(decodeOffered([])).toEqual({});
    expect(decodeOffered({ version: 1, agents: [] })).toEqual({});
  });
  it("drops non-arrays, invalid and duplicate entries, and unknown agents", () => {
    expect(decodeOffered({ version: 1, agents: { claude: "--a", codex: ["--b", " --b ", 3, "", "--c\nd", "-".repeat(201), "--e"], gemini: ["--x"] } }))
      .toEqual({ codex: ["--b", "--e"] });
  });
});

describe("mergeSeen, addOffered, removable, removeOffered", () => {
  it("appends new entries and returns the same object when nothing is new", () => {
    const o: OfferedLists = { claude: ["--a"] };
    const held = heldByAgent([[info({ startupParameters: ["--a", "--b"] })]]);
    const merged = mergeSeen(o, held);
    expect(merged).toEqual({ claude: ["--a", "--b"] });
    expect(mergeSeen(merged, held)).toBe(merged);
    expect(addOffered(merged, "claude", ["--a"])).toBe(merged);
    expect(addOffered(merged, "pi", ["--thinking high", "--thinking high"])).toEqual({ claude: ["--a", "--b"], pi: ["--thinking high"] });
  });
  it("keeps every entry: no cap, no eviction (B14)", () => {
    const many = Array.from({ length: 100 }, (_, i) => `--p${i}`);
    expect(addOffered({}, "claude", many).claude).toHaveLength(100);
  });
  it("offers X only when no Terminal of that agent holds the entry; another agent's hold does not count", () => {
    const held = heldByAgent([[info({ startupParameters: ["--a"] }), info({ agent: "codex", startupParameters: ["--b"] }, null, "u2")]]);
    expect(removable("--a", "claude", held)).toBe(false);
    expect(removable("--b", "claude", held)).toBe(true);
    expect(removable("--b", "codex", held)).toBe(false);
  });
  it("removes, and a removed entry comes back when it is held again", () => {
    const o = removeOffered({ claude: ["--a", "--b"] }, "claude", "--a");
    expect(o).toEqual({ claude: ["--b"] });
    expect(removeOffered(o, "claude", "--b")).toEqual({});
    expect(removeOffered(o, "claude", "--zz")).toBe(o);
    expect(mergeSeen(o, heldByAgent([[info({ startupParameters: ["--a"] })]]))).toEqual({ claude: ["--b", "--a"] });
  });
});

describe("refusals", () => {
  const msg = (entry: string, code: string, reason: string) => `startup parameter refused: ${JSON.stringify(entry)}: ${code}: ${reason}`;
  it("parses the exact format, also after other text, with escaped quotes", () => {
    expect(parseRefusal(msg("--resume 0000", "managed", "sets --resume, which xshell sets"))).toEqual({ entry: "--resume 0000", code: "managed", reason: "sets --resume, which xshell sets" });
    expect(parseRefusal(`restart failed: ${msg('--x "a: b"', "cannotSplit", "an open quote")}`)).toEqual({ entry: '--x "a: b"', code: "cannotSplit", reason: "an open quote" });
    expect(parseRefusal(msg("--a", "duplicate", ""))?.code).toBe("duplicate");
  });
  it("is null for other errors; an unknown code falls back to the English reason (B18)", () => {
    expect(parseRefusal("terminal has exited")).toBeNull();
    const r = parseRefusal(msg("-c mcp_servers", "inlineConfig", "takes inline structured configuration"));
    expect(r).toEqual({ entry: "-c mcp_servers", code: "inlineConfig", reason: "takes inline structured configuration" });
    expect(refusalText(r!)).toBe(fmt("tab.params.refusal.inlineConfig", { entry: "-c mcp_servers" }));
    expect(refusalText({ entry: "x", code: "toString", reason: "odd" })).toBe("odd");
    expect(applyFailure(msg("--a", "brandNew", "new rule"), ["--a"])).toEqual({ kind: "refused", entry: "--a", text: "new rule" });
    // shellValue and inlineConfig name only the option and key, never the value: no sent row.
    expect(applyFailure(msg("-c shell_environment_policy.set", "shellValue", "sets a shell value"), ["-c shell_environment_policy.set.X=1"]))
      .toEqual({ kind: "refused", entry: null, text: fmt("tab.params.refusal.shellValue", { entry: "-c shell_environment_policy.set" }) });
    expect(parseRefusal('startup parameter refused: --a: managed: x')).toBeNull();
  });
  it("shows the Desktop's text per code and falls back to the English reason", () => {
    expect(refusalText({ entry: "--", code: "bareSeparator", reason: "contains --" })).toBe(fmt("tab.params.refusal.bareSeparator", { entry: "--" }));
    expect(refusalText({ entry: "x", code: "tooLong", reason: "r" })).toBe(fmt("tab.params.invalid.tooLong"));
    expect(refusalText({ entry: "x", code: "shell", reason: "a shell has no Startup Parameters" })).toBe("a shell has no Startup Parameters");
  });
  it("refusedEntry names the sent entry; a redacted secret names none (B15)", () => {
    const sent = ["--model opus", "--api-key sk-123"];
    expect(refusedEntry(msg("--model opus", "notOption", "r"), sent)).toBe("--model opus");
    expect(refusedEntry(msg("--api-key …", "secret", "takes a credential"), sent)).toBeNull();
    expect(refusedEntry("something else", sent)).toBeNull();
    expect(applyFailure(msg("--api-key …", "secret", "r"), sent)).toEqual({ kind: "refused", entry: null, text: fmt("tab.params.refusal.secret", { entry: "--api-key …" }) });
  });
  it("tells an unconfirmed save (A13) from a refusal and from other failures (B16)", () => {
    expect(applyFailure("relaunched (pid 42), but the terminal list is not confirmed saved: io", [])).toEqual({ kind: "unknown" });
    expect(applyFailure("relaunched (pid 42), but cannot save the terminal list: disk full", [])).toEqual({ kind: "unknown" });
    expect(applyFailure("a relaunch is already running", [])).toEqual({ kind: "failed", text: "a relaunch is already running" });
  });
});

describe("chipList and the chip tooltip", () => {
  it("puts one entry per line, and the tooltip fills both placeholders (B15)", () => {
    expect(chipList(["--model opus", "--verbose"])).toBe("--model opus\n--verbose");
    expect(fmt("tab.params.chipTooltip", { agent: "Claude Code", list: chipList(["--a", "--b"]) })).toBe("Startup parameters for Claude Code:\n--a\n--b");
  });
});
