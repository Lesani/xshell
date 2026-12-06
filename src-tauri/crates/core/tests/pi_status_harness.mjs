// Drives the owned Pi extension (`pi_status.js`, copied beside a fake Pi package) with a fake
// `pi` and checks what it reports and appends. Run by `pi_status_js.rs`:
// node pi_status_harness.mjs <dir with pi_status.js> <argv log> <fake event exe> [real Pi package]
// Run with the working directory <dir>: the directory "Pi" started in.
import assert from "node:assert/strict";
import { mkdirSync, readFileSync, writeFileSync, existsSync, realpathSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const [dir, log, exe, piPkg] = process.argv.slice(2);
const cwd = realpathSync(process.cwd());
const ext = (await import(pathToFileURL(join(dir, "pi_status.js")).href)).default;
const project = join(dir, "sessions", "--proj--");
const other = join(dir, "sessions", "--other--");
mkdirSync(project, { recursive: true });
mkdirSync(other, { recursive: true });

function fakePi() {
  const handlers = {}, appended = [];
  return {
    handlers, appended,
    on(name, fn) { handlers[name] = fn; },
    appendEntry(type, data) { appended.push([type, data]); },
  };
}
function ctx(sm) {
  return { isIdle: () => true, ui: { notify() {} }, sessionManager: sm };
}
function sm(over = {}) {
  return {
    getSessionId: () => "S1",
    getSessionDir: () => project,
    getSessionFile: () => join(project, "a_S1.jsonl"),
    getEntries: () => [{ id: "e1" }, { id: "e2" }],
    getLeafId: () => "e2",
    ...over,
  };
}
const reports = () => existsSync(log) ? readFileSync(log, "utf8").trim().split("\n").filter(Boolean) : [];
const clear = () => writeFileSync(log, "");

// Without the event executable nothing is registered.
delete process.env.XSHELL_EVENT_EXE;
const none = fakePi();
ext(none);
assert.deepEqual(Object.keys(none.handlers), []);

process.env.XSHELL_EVENT_EXE = exe;
process.env.XSHELL_EVENT_SOCKET = join(dir, "sock");
process.env.XSHELL_TERMINAL_ID = "00000000-0000-0000-0000-000000000001.1";

// Every reason sends the session, a growing sequence and the reason with the status.
let pi = fakePi();
ext(pi);
let seq = 0;
const inc = globalThis[Symbol.for("xshell.pi-status")].incarnation;
assert.match(inc, /^[0-9a-f-]{36}$/);
for (const reason of ["startup", "reload", "new", "resume", "fork"]) {
  if (reason === "reload") { pi = fakePi(); ext(pi); } // /reload loads the module again
  clear();
  const id = `01a24af8-${reason}`;
  await pi.handlers.session_start({ type: "session_start", reason }, ctx(sm({ getSessionId: () => id })));
  seq += 1;
  assert.deepEqual(reports(), [`event --strict --session ${id} --incarnation ${inc} --seq ${seq} --reason ${reason} - finished`], reason);
}
// A later report of the same session carries the same session and sequence.
clear();
await pi.handlers.agent_start();
await new Promise(r => setTimeout(r, 50));
assert.deepEqual(reports(), [`event --strict --session 01a24af8-fork --incarnation ${inc} --seq ${seq} --reason fork - working`]);
await pi.handlers.agent_settled();
pi.handlers.session_shutdown();

// An invalid id sends no session; an unknown reason no reason.
for (const bad of ["--x", "../a", "a".repeat(201), 7, undefined]) {
  pi = fakePi(); ext(pi); clear();
  await pi.handlers.session_start({ reason: "startup" }, ctx(sm({ getSessionId: () => bad })));
  assert.deepEqual(reports(), ["event --strict - finished"], String(bad));
  pi.handlers.session_shutdown();
}
pi = fakePi(); ext(pi); clear();
await pi.handlers.session_start({ reason: "bogus" }, ctx(sm()));
assert.match(reports()[0], /^event --strict --session S1 --incarnation [0-9a-f-]+ --seq \d+ - finished$/);

// session_tree: the leaf is written only when it is not the file's last entry.
const tree = (over) => { pi.appended.length = 0; pi.handlers.session_tree({ type: "session_tree" }, ctx(sm(over))); return pi.appended.slice(); };
const head = (c) => JSON.stringify({ type: "session", version: 3, id: "S1", cwd: c }) + "\n";
writeFileSync(join(project, "a_S1.jsonl"), "\n" + head(cwd));
assert.deepEqual(tree({ getLeafId: () => "e1" }), [["xshell.leaf", {}]]);
assert.deepEqual(tree({ getLeafId: () => "e2" }), []);
assert.deepEqual(tree({ getLeafId: () => null }), [["xshell.leaf", {}]]);
assert.deepEqual(tree({ getLeafId: () => null, getEntries: () => [] }), []);
assert.deepEqual(tree({ getLeafId: () => "e1", getEntries: () => { throw new Error("x"); } }), []);
// Not persisted yet (no file), or a session of another Project's storage: nothing.
assert.deepEqual(tree({ getLeafId: () => "e1", getSessionFile: () => join(project, "missing.jsonl") }), []);
assert.deepEqual(tree({ getLeafId: () => "e1", getSessionFile: () => undefined }), []);
writeFileSync(join(other, "b_S9.jsonl"), head(cwd));
assert.deepEqual(tree({ getLeafId: () => "e1", getSessionFile: () => join(other, "b_S9.jsonl"), getSessionDir: () => other }), []);
// In the right directory, but its header names another working directory (a resumed
// session of another Project whose directory name encodes alike, like /a-b and /a/b).
writeFileSync(join(project, "c_S2.jsonl"), head(join(cwd, "elsewhere")));
assert.deepEqual(tree({ getLeafId: () => "e1", getSessionFile: () => join(project, "c_S2.jsonl") }), []);
// No header at all.
writeFileSync(join(project, "d_S3.jsonl"), "not json\n");
assert.deepEqual(tree({ getLeafId: () => "e1", getSessionFile: () => join(project, "d_S3.jsonl") }), []);
// Two Pi processes on one real session file (Pi's own SessionManager): each moves to
// another branch and writes its leaf; reloading the file takes the last writer's branch.
if (piPkg) {
  const { SessionManager } = await import(pathToFileURL(join(piPkg, "dist/index.js")).href);
  const a = SessionManager.create(cwd, project, { id: "TWO" });
  const u1 = a.appendMessage({ role: "user", content: "u1", timestamp: Date.now() });
  const u2 = a.appendMessage({ role: "user", content: "u2", timestamp: Date.now() });
  a.appendMessage({ role: "user", content: "u3", timestamp: Date.now() });
  const file = a.getSessionFile();
  const one = SessionManager.open(file, project), two = SessionManager.open(file, project);
  const writer = (sm) => {
    const p = { on() {}, appendEntry: (t, d) => sm.appendCustomEntry(t, d) };
    const h = {}; p.on = (n, f) => { h[n] = f; };
    ext(p);
    return () => h.session_tree({}, ctx(sm));
  };
  const moveOne = writer(one), moveTwo = writer(two);
  one.branch(u1); moveOne();
  two.branch(u2); moveTwo();
  const reloaded = SessionManager.open(file, project);
  const leaf = reloaded.getEntry(reloaded.getLeafId());
  assert.equal(leaf.type, "custom");
  assert.equal(leaf.customType, "xshell.leaf");
  assert.equal(leaf.parentId, u2, "the last writer's branch");
  const texts = reloaded.getBranch().filter(e => e.type === "message").map(e => e.message.content);
  assert.deepEqual(texts, ["u1", "u2"]);
  console.log("pi_status harness: two writers on a real Pi file: last writer decides");
} else {
  console.log("pi_status harness: no Pi package: two-writer case not exercised");
}
console.log("pi_status harness: ok");
