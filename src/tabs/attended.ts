import type { HostId } from "../hosts/types";

// A Terminal is attended while a person is at it on this Desktop: the window has focus, its
// Tab is visible and there was keyboard or pointer activity in the window lately. The Desktop
// reports the attended Terminals to each Daemon as a lease (`term.attended`, #125), and the
// Daemon sends no push for them. Everything here errs towards "not attended": a missed report
// costs one notification, a wrong one silences the phone.

export const ATTENDED_CAPABILITY = "term.attended";
/** No keyboard or pointer activity for this long: nobody is at the Desktop. */
export const ATTENDED_IDLE_MS = 5 * 60_000;
/** A running lease is renewed this often. */
export const ATTENDED_RENEW_MS = 30_000;
/** How long the Daemon keeps a lease that is not renewed (a crashed or sleeping Desktop). */
export const ATTENDED_TTL_MS = 90_000;

/** A visible Terminal of a Daemon that takes `term.attended`. `link` names the connection:
 *  a new one starts without a lease. */
export interface VisibleTerminal { host: HostId; terminal: string; link: number }
export interface AttendedInput {
  focused: boolean;
  visible: readonly VisibleTerminal[];
  /** When the last keyboard or pointer activity was, on the clock of `now`; null: none yet. */
  lastActivity: number | null;
  now: number;
}
export interface AttendedSet { link: number; terminals: string[] }

/** Whether the activity at `lastActivity` still counts at `now`. A clock that went backwards
 *  counts as idle. */
export function recentlyActive(lastActivity: number | null, now: number): boolean {
  return lastActivity !== null && now >= lastActivity && now - lastActivity < ATTENDED_IDLE_MS;
}

/** The attended Terminals per Host (sorted, each once); empty when nobody attends anything. */
export function attendedTerminals({ focused, visible, lastActivity, now }: AttendedInput): Map<HostId, AttendedSet> {
  const out = new Map<HostId, AttendedSet>();
  if (!focused || !recentlyActive(lastActivity, now)) return out;
  for (const v of visible) {
    const set = out.get(v.host) ?? { link: v.link, terminals: [] };
    if (!set.terminals.includes(v.terminal)) set.terminals.push(v.terminal);
    out.set(v.host, set);
  }
  for (const set of out.values()) set.terminals.sort();
  return out;
}

export interface AttendanceDeps {
  now(): number;
  /** Reports `terminals` of `host` as attended for `ttlMs`; an empty list ends the lease. */
  send(host: HostId, terminals: string[], ttlMs: number): Promise<unknown>;
  setTimeout(callback: () => void, delay: number): unknown;
  clearTimeout(handle: unknown): void;
}

/** A withdrawal that did not go out is tried again this often, while the lease may be live. */
export const ATTENDED_WITHDRAW_RETRY_MS = 5_000;

/** Keeps every Daemon's lease equal to what is attended now: a changed set goes out at once,
 *  a running one is renewed every `ATTENDED_RENEW_MS`, and it ends when the activity runs
 *  out. One timer for the whole app.
 *
 *  Two things are kept apart. `sent` is the last report that is not known to have failed: it
 *  decides when to report again. `live` is until when a Daemon may hold a lease from here,
 *  counted from every non-empty report whether or not its send succeeded (a failed renewal
 *  leaves the earlier lease running): every Host in it that is no longer attended is sent
 *  the empty set, again and again until one goes out or the lease has run out by itself. */
export class AttendanceReporter {
  private focused = false;
  private visible: readonly VisibleTerminal[] = [];
  private lastActivity: number | null = null;
  private sent = new Map<HostId, { signature: string; at: number }>();
  private live = new Map<HostId, { until: number; withdrawnAt: number | null }>();
  private timer: unknown = null;
  private disposed = false;
  constructor(private readonly deps: AttendanceDeps) {}

  /** Focus, or what is visible, changed. */
  update(focused: boolean, visible: readonly VisibleTerminal[]) {
    this.focused = focused;
    this.visible = visible;
    this.sync();
  }

  /** Keyboard or pointer activity in the window. Cheap while already active. */
  activity() {
    const now = this.deps.now();
    const was = recentlyActive(this.lastActivity, now);
    this.lastActivity = now;
    if (!was) this.sync();
  }

  /** Ends every lease and stops the timer. */
  dispose() {
    this.disposed = true;
    this.focused = false;
    this.sync();
  }

  private sync() {
    const now = this.deps.now();
    const want = attendedTerminals({ focused: this.focused, visible: this.visible, lastActivity: this.lastActivity, now });
    for (const [host, lease] of [...this.live]) {
      if (want.has(host)) continue;
      this.sent.delete(host);
      // Run out by itself (or the clock jumped, and then nothing can be said: let it lapse).
      if (now >= lease.until || now < lease.until - ATTENDED_TTL_MS) { this.live.delete(host); continue; }
      if (lease.withdrawnAt !== null && now >= lease.withdrawnAt && now - lease.withdrawnAt < ATTENDED_WITHDRAW_RETRY_MS) continue;
      lease.withdrawnAt = now;
      this.post(host, [], 0, () => {
        if (this.live.get(host) !== lease) return;
        this.live.delete(host);
        // Nothing left to try again: the timer goes unless something is attended.
        const at = this.deps.now();
        this.schedule(at, attendedTerminals({ focused: this.focused, visible: this.visible, lastActivity: this.lastActivity, now: at }).size > 0);
      }, () => {});
    }
    for (const [host, set] of want) {
      const signature = `${set.link}|${set.terminals.join(",")}`;
      const last = this.sent.get(host);
      if (last && last.signature === signature && now >= last.at && now - last.at < ATTENDED_RENEW_MS) continue;
      const mark = { signature, at: now };
      this.sent.set(host, mark);
      // Sent or not, the Daemon may now hold a lease until then.
      this.live.set(host, { until: now + ATTENDED_TTL_MS, withdrawnAt: null });
      // A report that did not go out is sent again (at the next change or renewal), not assumed delivered.
      this.post(host, set.terminals, ATTENDED_TTL_MS, () => {}, () => { if (this.sent.get(host) === mark) this.sent.delete(host); });
    }
    this.schedule(now, want.size > 0);
  }

  private post(host: HostId, terminals: string[], ttlMs: number, ok: () => void, failed: () => void) {
    let result: Promise<unknown>;
    try { result = this.deps.send(host, terminals, ttlMs); } catch (e) { result = Promise.reject(e); }
    result.then(ok, failed);
  }

  private schedule(now: number, attending: boolean) {
    if (this.timer !== null) { this.deps.clearTimeout(this.timer); this.timer = null; }
    if (this.disposed) return;
    let at = Number.POSITIVE_INFINITY;
    if (attending) {
      // The next renewal, or the moment the activity runs out, whichever is first.
      at = Math.min((this.lastActivity as number) + ATTENDED_IDLE_MS, now + ATTENDED_RENEW_MS);
      for (const s of this.sent.values()) at = Math.min(at, s.at + ATTENDED_RENEW_MS);
    }
    // A withdrawal not yet known to have gone out: try again, until the lease is over.
    for (const lease of this.live.values()) {
      if (lease.withdrawnAt !== null) at = Math.min(at, lease.withdrawnAt + ATTENDED_WITHDRAW_RETRY_MS);
    }
    if (at === Number.POSITIVE_INFINITY) return;
    this.timer = this.deps.setTimeout(() => { this.timer = null; this.sync(); }, Math.max(0, at - now));
  }
}
