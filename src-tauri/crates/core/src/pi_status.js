// Per-launch Pi 1.4+ lifecycle and session reporting. No prompt, input, output or provider
// data is read: only session and entry ids and the session file's header. Every report
// names the session Pi is in, why Pi entered it, a random id of this Pi process and a
// number that only grows within it (kept on globalThis, so a /reload, which loads this
// module again, continues them). After a move in the session tree it appends one empty
// custom entry (`xshell.leaf`) so that Pi loads the branch on screen next time: Pi takes
// the file's last entry as the leaf. Only for a session whose file really lies in the
// session directory Pi started with and whose header names the directory Pi started in;
// when two Pi processes share one file, the last one to write decides which branch both
// load next. That includes a transcript another Terminal runs that the user resumed inside
// Pi: the Daemon refuses the link, the leaf is still written (the documented two-writer
// behaviour).
import { VERSION } from "@earendil-works/pi-coding-agent";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { closeSync, openSync, readSync, realpathSync } from "node:fs";
import { dirname } from "node:path";

export default function (pi) {
  const version = typeof VERSION === "string" && /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.exec(VERSION);
  if (!version || version[1] !== "1" || Number(version[2]) < 4) return;
  const env = { ...process.env };
  const exe = env.XSHELL_EVENT_EXE;
  if (!exe || !env.XSHELL_EVENT_SOCKET || !env.XSHELL_TERMINAL_ID) return;
  let session;
  const real = p => { try { return realpathSync(p); } catch { return undefined; } };
  const shared = globalThis[Symbol.for("xshell.pi-status")] ??= {
    seq: 0, dir: undefined, cwd: real(process.cwd()), incarnation: randomUUID(),
  };
  const REASONS = ["startup", "reload", "new", "resume", "fork"];
  const validId = id => typeof id === "string" && /^[A-Za-z0-9][A-Za-z0-9_-]{0,199}$/.test(id) ? id : undefined;

  function stop(s) {
    if (!s) return;
    s.closed = true;
    clearTimeout(s.idle);
    clearTimeout(s.retry);
    s.cancel?.();
    s.wait?.();
    s.wait = undefined;
  }

  function attempt(s, status) {
    // An uncertain opposite-status send invalidates old acknowledgement knowledge.
    if (s.ack !== status) s.ack = undefined;
    return new Promise(resolve => {
      let child, timer, done = false;
      const finish = (ok, kill = false) => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        if (kill) child?.kill("SIGKILL");
        child?.stdin?.destroy();
        child?.stdout?.destroy();
        child?.stderr?.destroy();
        s.cancel = undefined;
        resolve(ok);
      };
      s.cancel = () => finish(false, true);
      try {
        const report = s.sid
          ? ["--session", s.sid, "--incarnation", shared.incarnation, "--seq", String(s.seq), ...(s.reason ? ["--reason", s.reason] : [])]
          : [];
        child = spawn(exe, ["event", "--strict", ...report, "-", status], {
          shell: false, env, stdio: "ignore", windowsHide: true,
        });
        child.once("error", () => finish(false));
        child.once("exit", code => finish(code === 0));
        timer = setTimeout(() => finish(false, true), 2500);
      } catch {
        finish(false);
      }
    });
  }

  async function pump(s) {
    if (s.closed || s.running) return;
    s.running = true;
    try {
      while (!s.closed && s.pending) {
        const revision = s.revision, status = s.desired;
        s.pending = false;
        const ok = await attempt(s, status);
        if (s.closed) break;
        if (ok) s.ack = status;
        if (revision !== s.revision) continue;
        s.wait?.();
        s.wait = undefined;
        if (!ok) {
          if (s.tries++ === 0) {
            s.retry = setTimeout(() => {
              s.retry = undefined;
              if (s.closed || revision !== s.revision) return;
              s.pending = true;
              void pump(s);
            }, 250);
          } else {
            try { s.ctx.ui.notify("xshell: Pi status reporting unavailable", "warning"); } catch { /* stale/no UI */ }
          }
        }
      }
    } finally {
      s.running = false;
    }
  }

  function desire(s, status) {
    if (s.closed) return Promise.resolve();
    clearTimeout(s.retry);
    s.retry = undefined;
    // Repeated lifecycle boundaries can resynchronize after exhausted delivery.
    if (s.desired === status && (s.pending || s.running)) return Promise.resolve();
    s.wait?.();
    s.wait = undefined;
    s.desired = status;
    s.revision++;
    s.tries = 0;
    if (s.ack === status) return Promise.resolve();
    s.pending = true;
    const firstAttempt = new Promise(resolve => { s.wait = resolve; });
    void pump(s);
    return firstAttempt;
  }

  function active(s) {
    if (s.closed || s.idle) return;
    s.idle = setTimeout(() => {
      s.idle = undefined;
      if (s.closed || s.desired !== "working") return;
      try {
        if (s.ctx.isIdle()) { void desire(s, "finished"); return; }
        active(s);
      } catch { stop(s); }
    }, 250);
  }

  pi.on("session_start", async (event, ctx) => {
    stop(session);
    const s = session = { ctx, closed: false, running: false, pending: false, revision: 0, tries: 0 };
    try {
      const sm = ctx.sessionManager;
      s.sid = validId(sm.getSessionId());
      s.reason = REASONS.includes(event?.reason) ? event.reason : undefined;
      s.seq = ++shared.seq;
      shared.dir ??= typeof sm.getSessionDir() === "string" ? sm.getSessionDir() : undefined;
    } catch { s.sid = undefined; }
    try {
      const status = ctx.isIdle() ? "finished" : "working";
      const sent = desire(s, status);
      if (status === "working") active(s);
      await sent;
    } catch { stop(s); }
  });
  for (const event of ["before_agent_start", "agent_start", "session_before_compact"]) {
    pi.on(event, async () => {
      const s = session;
      if (!s || s.closed) return;
      const sent = desire(s, "working");
      active(s);
      await sent;
    });
  }
  // agent_end can be followed by retries, compaction or queued continuations.
  pi.on("agent_settled", async () => {
    const s = session;
    if (!s || s.closed) return;
    clearTimeout(s.idle);
    s.idle = undefined;
    await desire(s, "finished");
  });
  // The header of session file `file` as Pi reads it: blank and malformed lines skipped,
  // the first parsed entry. Reads at most 64 KiB.
  function header(file) {
    const fd = openSync(file, "r");
    try {
      const buf = Buffer.alloc(64 * 1024);
      const n = readSync(fd, buf, 0, buf.length, 0);
      for (const line of buf.subarray(0, n).toString("utf8").split("\n")) {
        if (!line.trim()) continue;
        let entry;
        try { entry = JSON.parse(line); } catch { continue; }
        if (!entry) continue;
        return entry.type === "session" ? entry : undefined;
      }
    } finally { closeSync(fd); }
    return undefined;
  }

  // A move without a summary changes only the leaf in memory; write it as the last entry.
  pi.on("session_tree", (_event, ctx) => {
    try {
      const sm = ctx.sessionManager;
      const file = sm.getSessionFile();
      if (typeof file !== "string" || !shared.dir || !shared.cwd) return;
      // The transcript itself: persisted, really in the session directory Pi started with,
      // and run in the directory Pi started in.
      const path = real(file), dir = real(shared.dir);
      if (!path || !dir || dirname(path) !== dir) return;
      const h = header(path);
      if (!h || typeof h.cwd !== "string" || real(h.cwd) !== shared.cwd) return;
      const entries = sm.getEntries();
      if (entries.length && sm.getLeafId() !== entries[entries.length - 1].id) pi.appendEntry("xshell.leaf", {});
    } catch { /* never disturb Pi */ }
  });
  pi.on("session_shutdown", () => { stop(session); session = undefined; });
}
