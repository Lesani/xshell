import { invoke, Channel } from "@tauri-apps/api/core";
import type { Tab } from "../types";
import { getShellById } from "../shells";
import { registry } from "./registry";
import { cache } from "./cache";
import { daemonHost } from "./localHost";
import { backoffDelay, sleep } from "./backoff";
import { isHostError, type HostErrorCode, type HostId, type HostSnapshot, type LaunchSpec, type OpenResult, type RemoteExit, type RemoteSize, type TerminalMeta } from "./types";

// The one place TerminalTab talks to a PTY. In-process Local tabs use today's
// spawn/write/resize/close commands unchanged; Daemon Tabs (Remote, and Local ones under the
// wire id "local", see `daemonHost`) use host_term_* and a lifecycle controller that makes the
// asynchronous start cancellable and idempotent (amendment 16).

export interface TerminalSinks {
  data(bytes: Uint8Array): void;
  exit(code: number): void;
  reset?(): void;
  /** The Terminal's PTY size, at attach and on every change (Daemon Tabs on a Daemon with
   *  `term.size.desktop` only, #128), at its place in the output. */
  size?(cols: number, rows: number): void;
}

export interface StartOptions {
  cols: number;
  rows: number;
  shellMode: string;
  shellCommand: string | null;
  shellId: string | null;
  fullscreenRendering: boolean;
  forceSyncOutput: boolean;
}

// The pre-hosts spawn arguments, computed exactly as TerminalTab did: raw shells use the
// tab's shellId; agent sessions fall back to the user's default shell.
export function localShellOptions(tab: Tab, defaultShellId: string): { shellMode: string; shellId: string | null; shellCommand: string | null } {
  const shellMode = tab.shellMode || "claude";
  const shellId = tab.shellId || (shellMode === "claude" ? defaultShellId : null);
  const shellCommand = shellId ? (getShellById(shellId)?.command || null) : null;
  return { shellMode, shellId, shellCommand };
}

// A remote Terminal this Desktop is creating. Kept until a `terminals` list confirms it, so
// reconcile never drops a Tab whose Terminal is still being opened.
export interface PendingOpen {
  host: HostId;
  spec: LaunchSpec;
  meta: TerminalMeta;
  state: "opening" | "sent" | "failed";
  error?: string;
}
export const pendingOpens = new Map<string, PendingOpen>();
export const pendingUuids = (): ReadonlySet<string> => new Set(pendingOpens.keys());

// Connection-level failures of a start: the TerminalTab waits for the Host and tries again.
// An open is retried only when the request never reached the Daemon (offline/busy); after a
// timeout the Terminal may exist, so that open is reported as failed.
const RETRY_ATTACH: ReadonlySet<HostErrorCode> = new Set<HostErrorCode>(["offline", "busy", "timeout", "incompatible"]);
const CLOSE_RETRY: ReadonlySet<HostErrorCode> = new Set<HostErrorCode>(["offline", "busy", "timeout", "incompatible", "unknown-host"]);
const RETRY_OPEN: ReadonlySet<HostErrorCode> = new Set<HostErrorCode>(["offline", "busy", "incompatible"]);
export function isRetryableStartError(err: unknown, kind: "open" | "attach"): boolean {
  return isHostError(err) && (kind === "open" ? RETRY_OPEN : RETRY_ATTACH).has(err.code);
}

const toBytes = (buf: ArrayBuffer | number[] | Uint8Array): Uint8Array =>
  buf instanceof Uint8Array ? buf : buf instanceof ArrayBuffer ? new Uint8Array(buf) : Uint8Array.from(buf);

// The Daemon's answer for a Terminal it does not have (any more): "unknown terminal[ <uuid>]"
// as a remote error.
function isUnknownTerminal(e: unknown): boolean {
  return isHostError(e) && e.code === "remote" && e.message.startsWith("unknown terminal");
}

function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e && typeof e === "object" && "message" in e) return String((e as { message: unknown }).message);
  return String(e);
}

// ── Local ───────────────────────────────────────────────────────────

async function startLocal(tab: Tab, o: StartOptions, sinks: TerminalSinks) {
  // PTY output arrives as raw bytes over a Channel, pre-coalesced into whole frames on the
  // Rust side; xterm reassembles multibyte sequences across chunks.
  const onData = new Channel<ArrayBuffer>();
  onData.onmessage = (buf) => sinks.data(new Uint8Array(buf));
  const onExit = new Channel<number>();
  onExit.onmessage = (code) => sinks.exit(code);
  localChannels.set(tab.id, { onData, onExit });
  await invoke("spawn_terminal", { id: tab.id, sessionId: tab.sessionId || null, cwd: tab.projectPath || ".", cols: o.cols, rows: o.rows, shellMode: o.shellMode, shellCommand: o.shellCommand, shellId: o.shellId, agent: tab.agent || null, fullscreenRendering: o.fullscreenRendering, forceSyncOutput: o.forceSyncOutput, skipPermissions: tab.skipPermissions ?? null, onData, onExit });
}
const localChannels = new Map<string, { onData: Channel<ArrayBuffer>; onExit: Channel<number> }>();

// ── Remote lifecycle controller ─────────────────────────────────────

interface Entry {
  host: HostId;
  uuid: string;
  mountGen: number;       // bumped per mount; a stale mount's unmount is ignored
  sinks: TerminalSinks | null;
  inflight: Promise<RemoteStartResult> | null; // single-flight start per uuid
  epoch: number;          // bumped per attach/open call; older channels are ignored
  attached: boolean;
  opening: Promise<unknown> | null;
  closeIntent: boolean;
  closing: Promise<void> | null;
  closeAbort: AbortController | null; // cancels a close waiting to be retried
  gone: boolean;          // no longer listed by the Daemon
  inputGeneration: number; // advanced only when resync retires or restores this viewer
  resyncPending: boolean; // this viewer must reconcile before accepting input/output again
  resync: Promise<RemoteStartResult | null> | null;
  resyncAbort: AbortController | null;
  signal?: AbortSignal;
}

// A close the Host rejected for good while the Terminal is still listed. The Tab is restored
// (attachable again) and the error shown.
export interface CloseFailure { host: HostId; uuid: string; error: string }

export interface RemoteTerminalsDeps {
  waitUsable(host: HostId, signal?: AbortSignal): Promise<void>;
  isUsable(host: HostId): boolean;
}
const registryDeps: RemoteTerminalsDeps = {
  waitUsable: (h, s) => registry.waitUsable(h, s),
  isUsable: (h) => registry.isUsable(h),
};

// A start that failed for a connection reason; the caller waits for the Host and retries.
export class RetryableStartError extends Error {
  readonly cause: unknown;
  constructor(cause: unknown) { super(errorText(cause)); this.name = "RetryableStartError"; this.cause = cause; }
}

export interface StartRetryDeps {
  statusVersion(host: HostId): number;
  waitUsable(host: HostId, signal?: AbortSignal, after?: number): Promise<void>;
}
const registryRetryDeps: StartRetryDeps = {
  statusVersion: (h) => registry.statusVersion(h),
  waitUsable: (h, s, after) => registry.waitUsable(h, s, after),
};

// Runs a remote start until it succeeds, the signal aborts, or it fails for a non-connection
// reason. `busy` (Host connected, queue full) backs off 250 ms → 5 s; other connection
// failures wait for a Host status newer than the one seen before the attempt, so a status
// that still says "connected" for a dead link cannot spin the loop.
export async function startWithRetry<T>(host: HostId, start: () => Promise<T>, signal: AbortSignal, deps: StartRetryDeps = registryRetryDeps): Promise<T> {
  for (let attempt = 0; ; attempt++) {
    const version = deps.statusVersion(host);
    try {
      return await start();
    } catch (err) {
      if (!(err instanceof RetryableStartError) || signal.aborted) throw err;
      if (isHostError(err.cause) && err.cause.code === "busy") await sleep(backoffDelay(attempt), signal);
      else await deps.waitUsable(host, signal, version);
    }
  }
}

// `adoptedBy`: the Daemon answered the open with another Terminal that already runs this
// session; nothing runs under this Tab's UUID (see `RemoteTerminals.onAdopted`).
export interface RemoteStartResult { kind: "opened" | "attached"; exitCode: number | null; pid: number | null; adoptedBy?: string }

// An open answered with the Terminal that already runs its session (xshell#41).
export interface Adoption { host: HostId; from: string; to: string }

export class RemoteTerminals {
  private entries = new Map<string, Entry>();
  private gen = 0;
  private closeFailedListeners = new Set<(f: CloseFailure) => void>();
  private adoptedListeners = new Set<(a: Adoption) => void>();
  constructor(private deps: RemoteTerminalsDeps = registryDeps) {}

  onCloseFailed(cb: (f: CloseFailure) => void): () => void { this.closeFailedListeners.add(cb); return () => { this.closeFailedListeners.delete(cb); }; }

  // A pending open was answered with another Terminal: its Tab should give way to that one's.
  onAdopted(cb: (a: Adoption) => void): () => void { this.adoptedListeners.add(cb); return () => { this.adoptedListeners.delete(cb); }; }

  private identityRebinds = new Map<string, { host: HostId; ready: boolean }>();

  hasIdentityRebind(uuid: string): boolean { return this.identityRebinds.has(uuid); }
  identityHost(uuid: string, fallback: HostId): HostId { return this.identityRebinds.get(uuid)?.host ?? fallback; }
  inputBlocked(uuid: string, host: HostId): boolean {
    const binding = this.identityRebinds.get(uuid);
    return !!this.entries.get(uuid)?.resyncPending || registry.isRetargeting(host) || (!!binding && (!binding.ready || binding.host !== host || !this.deps.isUsable(host)));
  }

  needsResync(uuid: string): boolean { return !!this.entries.get(uuid)?.resyncPending; }
  inputGeneration(uuid: string): number | undefined { return this.entries.get(uuid)?.inputGeneration; }

  // A positively verified old identity is retained through explicit SSH retarget. Fence
  // bytes/input first, then await Detach (never Close) before configure may replace h_.
  async prepareIdentityRebind(host: HostId, identity: HostId, uuids: string[]): Promise<void> {
    const old = uuids.map(uuid => {
      this.identityRebinds.set(uuid, { host: identity, ready: false });
      const entry = this.entries.get(uuid);
      if (entry) { entry.resyncAbort?.abort(); entry.epoch++; entry.sinks = null; entry.gone = true; }
      return { uuid, entry };
    });
    const results = await Promise.allSettled(old.map(async ({ uuid, entry }) => {
      try {
        if (entry?.inflight) await entry.inflight.catch(() => {});
        if (entry?.resync) await entry.resync.catch(() => {});
        await invoke("host_term_detach", { host, terminal: uuid });
      } finally {
        if (this.entries.get(uuid) === entry) this.entries.delete(uuid);
        pendingOpens.delete(uuid); // commit and recovery only Attach, never replay Open
      }
    }));
    // A late successful Detach must not tear down a subscription already recovered after
    // another UUID failed. Wait for every disposition before exposing commit or abort.
    const failed = results.find((r): r is PromiseRejectedResult => r.status === "rejected");
    if (failed) throw failed.reason;
  }
  abortIdentityRebind(identity: HostId, uuids: string[]) {
    // Old channel generations remain retired. Mounted transports recover fresh sinks via
    // the original r_ identity; this never restores the saved-h access or replays Open.
    this.finishIdentityRebind(identity, uuids);
  }
  finishIdentityRebind(identity: HostId, uuids: string[]) {
    for (const uuid of uuids) {
      const binding = this.identityRebinds.get(uuid);
      if (binding?.host === identity) binding.ready = true;
    }
  }

  private entry(host: HostId, uuid: string): Entry {
    let e = this.entries.get(uuid);
    if (!e) {
      e = { host, uuid, mountGen: 0, sinks: null, inflight: null, epoch: 0, attached: false, opening: null, closeIntent: false, closing: null, closeAbort: null, gone: false, inputGeneration: 0, resyncPending: false, resync: null, resyncAbort: null };
      this.entries.set(uuid, e);
    }
    return e;
  }

  // Registers the xterm that receives this Terminal's output; returns the mount generation.
  mount(host: HostId, uuid: string, sinks: TerminalSinks): number {
    const e = this.entry(host, uuid);
    // The Tab moved to another Host (its machine left the Ring and joined again under a new
    // id): the entry follows. Nothing is attached on a Host that left, and an idle entry has
    // nothing to keep.
    if (e.host !== host && !e.closeIntent && (registry.isDeparted(e.host) || (!e.attached && !e.inflight))) {
      e.host = host;
      e.attached = false;
      e.resyncPending = false;
    }
    e.mountGen = ++this.gen;
    e.sinks = sinks;
    return e.mountGen;
  }

  isClosing(uuid: string): boolean { return !!this.entries.get(uuid)?.closeIntent; }

  // Opens (pending) or attaches the Terminal. Concurrent starts for one uuid share one call.
  // Returns null when the mount went stale, the signal aborted or the Tab is being closed.
  async start(host: HostId, uuid: string, gen: number, o: StartOptions, signal?: AbortSignal): Promise<RemoteStartResult | null> {
    // A deferred, already-admitted start is still pending, not cancelled. Continue on
    // its original host after commit/abort; doStart alone decides Open versus Attach.
    while (registry.isRetargeting(host)) await registry.waitRetarget(host, signal);
    const e = this.entry(host, uuid);
    if (signal?.aborted || e.closeIntent || e.mountGen !== gen || !e.sinks) return null;
    e.signal = signal;
    if (e.resyncPending) {
      // A remount may arrive before its cancelled predecessor's Attach has settled.
      if (e.resyncAbort?.signal.aborted && e.resync) await e.resync.catch(() => {});
      if (signal?.aborted || e.closeIntent || e.mountGen !== gen || !e.sinks || e.gone) return null;
      return this.recover(e);
    }
    if (this.inputBlocked(uuid, host)) return null;
    if (!e.inflight) {
      const p = this.doStart(e, o);
      e.inflight = p;
      p.finally(() => {
        if (e.inflight === p) e.inflight = null;
        // Nobody is mounted any more (unmounted while the call was in flight): drop the
        // attachment again, unless the Tab is being closed.
        if (!e.sinks && e.attached && !e.closeIntent && !e.gone) this.detachNow(e);
      }).catch(() => {});
    }
    const r = await e.inflight;
    // Stale continuation: unmounted, remounted, aborted or closing meanwhile.
    if (signal?.aborted || e.mountGen !== gen || !e.sinks || e.closeIntent) return null;
    return r;
  }

  // Re-run the attach for a mounted Tab (amendment 20: config replacement). Single-flight.
  async reattach(host: HostId, uuid: string, gen: number, o: StartOptions, signal?: AbortSignal): Promise<RemoteStartResult | null> {
    const e = this.entry(host, uuid);
    if (e.inflight || !e.attached) return this.start(host, uuid, gen, o, signal);
    e.attached = false;
    return this.start(host, uuid, gen, o, signal);
  }

  private channels(e: Entry) {
    const epoch = ++e.epoch;
    let received = 0;
    let pendingExit: RemoteExit | null = null;
    const current = () => !e.gone && !e.signal?.aborted && e.epoch === epoch;
    const fireExit = (code: number) => { if (current()) e.sinks?.exit(code); };
    // #128: a size carries the bytes delivered before it; apply it only at that point.
    const pendingSizes: RemoteSize[] = [];
    const fireSize = (x: RemoteSize) => { if (current()) e.sinks?.size?.(x.cols, x.rows); };
    const flushSizes = () => { while (pendingSizes.length && received >= pendingSizes[0].bytes) fireSize(pendingSizes.shift()!); };
    const onData = new Channel<ArrayBuffer>();
    onData.onmessage = (buf) => {
      const bytes = toBytes(buf);
      if (pendingSizes.length) flushSizes();
      received += bytes.length;
      if (current()) e.sinks?.data(bytes);
      if (pendingSizes.length) flushSizes();
      if (pendingExit && received >= pendingExit.bytes) { const c = pendingExit.code; pendingExit = null; fireExit(c); }
    };
    // Amendment 8: exit carries the number of bytes delivered before it; apply it only once
    // that much output has arrived on the data channel.
    const onExit = new Channel<RemoteExit | number>();
    onExit.onmessage = (p) => {
      const x: RemoteExit = typeof p === "number" ? { code: p, bytes: 0 } : p;
      if (received >= x.bytes) fireExit(x.code);
      else pendingExit = x;
    };
    const onResync = new Channel<null>();
    onResync.onmessage = () => {
      if (!current() || !e.sinks || e.closeIntent || e.signal?.aborted) return;
      // Retire this viewer synchronously. Other UUIDs/channels are untouched, and input
      // remains paused until an authorized list and a fresh same-identity Attach succeed.
      e.epoch++;
      e.attached = false;
      e.resyncPending = true;
      e.inputGeneration++;
      void this.recover(e).catch(() => {});
    };
    // Created last: the order of the channels is the order tests see them in.
    const onSize = new Channel<RemoteSize>();
    onSize.onmessage = (x) => { pendingSizes.push(x); flushSizes(); };
    return { onData, onExit, onResync, onSize };
  }

  private recover(e: Entry): Promise<RemoteStartResult | null> {
    if (e.resync) return e.resync;
    const gen = e.mountGen, signal = e.signal;
    const abort = new AbortController();
    e.resyncAbort = abort;
    const cancel = () => abort.abort();
    signal?.addEventListener("abort", cancel, { once: true });
    if (signal?.aborted) cancel();
    const current = () => this.entries.get(e.uuid) === e && e.mountGen === gen && !!e.sinks && !e.gone && !e.closeIntent && !abort.signal.aborted;
    const run = (async () => {
      // Resync may precede the original Open/Attach reply. Never overlap that operation
      // or replay its Open intent, including an indeterminate Open.
      if (e.inflight) await e.inflight.catch(() => {});
      if (!current()) return null;
      return startWithRetry(e.host, async () => {
        for (;;) {
          await this.deps.waitUsable(e.host, abort.signal);
          if (!current()) return null;
          while (registry.isRetargeting(e.host)) await registry.waitRetarget(e.host, abort.signal);
          if (!current()) return null;
          let snapshots: HostSnapshot[];
          try { snapshots = await invoke<HostSnapshot[]>("hosts_status"); }
          catch (error) { throw isRetryableStartError(error, "attach") ? new RetryableStartError(error) : error; }
          if (!current()) return null;
          // A transaction may begin during hosts_status. Discard that observation and
          // wait through all replacement guards before reading inventory again.
          if (registry.isRetargeting(e.host)) continue;
          if (!this.deps.isUsable(e.host)) throw new RetryableStartError({ code: "offline", message: "Host is not usable" });
          // Resolve only the observation's key. The command always retains the original r_
          // (or explicit saved/local) authority, never the representative saved h_ alias.
          const snapshot = snapshots.find(s => s.status.host === registry.resolveAlias(e.host));
          const status = registry.getStatus(e.host);
          if (!snapshot || (status && (status.configGeneration !== snapshot.status.configGeneration || status.linkGeneration !== snapshot.status.linkGeneration)) || !["connected", "upgrade-pending"].includes(snapshot.status.status) || snapshot.terminals === null) {
            throw new RetryableStartError({ code: "offline", message: "Terminal list is not current" });
          }
          if (!snapshot.terminals.some(t => t.terminal === e.uuid)) return null;
          pendingOpens.delete(e.uuid); // the authorized list confirms it; recovery never replays Open
          e.sinks?.reset?.();
          if (!current()) return null;
          if (registry.isRetargeting(e.host)) continue;
          const channels = this.channels(e), epoch = e.epoch;
          const result = await this.attach(e, channels);
          if (!current()) return null;
          if (e.epoch !== epoch) throw new RetryableStartError({ code: "busy", message: "Terminal viewer requires resync" });
          e.resyncPending = false;
          e.inputGeneration++;
          return result;
        }
      }, abort.signal);
    })();
    e.resync = run;
    run.finally(() => {
      signal?.removeEventListener("abort", cancel);
      if (e.resync === run) { e.resync = null; e.resyncAbort = null; }
      if (!e.sinks && e.attached && !e.closeIntent && !e.gone) this.detachNow(e);
    }).catch(() => {});
    return run;
  }

  private async doStart(e: Entry, o: StartOptions): Promise<RemoteStartResult> {
    const pending = this.identityRebinds.has(e.uuid) ? undefined : pendingOpens.get(e.uuid);
    const channels = this.channels(e);
    const { onData, onExit, onResync, onSize } = channels;
    if (pending && pending.state === "opening") {
      pending.state = "sent";
      // `adopt`: a Daemon that already runs this agent session answers with its Terminal
      // instead of starting a second agent on it.
      const call = invoke<OpenResult>("host_term_open", {
        host: e.host, terminal: e.uuid, spec: pending.spec, meta: pending.meta, cols: o.cols, rows: o.rows, onData, onExit, onResync, adopt: true, onSize,
      });
      e.opening = call;
      try {
        const r = await call;
        if (r?.saveUncertain) console.warn("term.open: the Terminal runs, but its save is not confirmed durable");
        const owner = r?.existed ? r.terminal : null;
        if (owner && owner !== e.uuid) {
          // Nothing runs under this UUID (hostlink dropped its attachment): the Tab gives way.
          pendingOpens.delete(e.uuid);
          e.gone = true;
          e.attached = false;
          for (const cb of this.adoptedListeners) cb({ host: e.host, from: e.uuid, to: owner });
          return { kind: "opened", exitCode: null, pid: r.pid ?? null, adoptedBy: owner };
        }
        e.attached = true;
        return { kind: "opened", exitCode: null, pid: r?.pid ?? null };
      } catch (err) {
        // Not sent (Host went away between waitUsable and the call): open again later.
        if (isRetryableStartError(err, "open")) { pending.state = "opening"; throw new RetryableStartError(err); }
        pending.state = "failed";
        pending.error = errorText(err);
        throw err;
      } finally {
        e.opening = null;
      }
    }
    if (pending && pending.state === "failed") throw pending.error ?? "open failed";
    return this.attach(e, channels);
  }

  private async attach(e: Entry, channels: ReturnType<RemoteTerminals["channels"]>): Promise<RemoteStartResult> {
    let r: { exitCode: number | null };
    try {
      r = await invoke<{ exitCode: number | null }>("host_term_attach", { host: e.host, terminal: e.uuid, ...channels });
    } catch (err) {
      throw isRetryableStartError(err, "attach") ? new RetryableStartError(err) : err;
    }
    e.attached = true;
    return { kind: "attached", exitCode: r?.exitCode ?? null, pid: null };
  }

  private detachNow(e: Entry) {
    e.attached = false;
    e.epoch++; // ignore anything still arriving on the old channels
    invoke("host_term_detach", { host: e.host, terminal: e.uuid }).catch(() => {});
  }

  // Unmount of the xterm (tab removed, or React StrictMode's simulated unmount). Without a
  // close intent the Terminal keeps running: the attachment is dropped.
  unmount(uuid: string, gen: number) {
    const e = this.entries.get(uuid);
    if (!e || e.mountGen !== gen) return;
    e.sinks = null;
    if (e.resyncPending) e.epoch++;
    e.resyncAbort?.abort();
    if (e.closeIntent || e.gone) return;
    if (e.inflight) return; // the start's settle handler detaches
    if (e.attached) this.detachNow(e);
  }

  // Explicit close (the user closed the Tab): ends the Terminal for every Desktop.
  // Independent of unmount and idempotent while in progress. A Terminal that was never opened
  // is just dropped. The intent is kept until the close succeeds or the Daemon stops listing
  // the Terminal: a close that fails for a connection reason is retried once the Host is
  // usable (with backoff while it stays busy). A close the Host rejects for good restores the
  // Tab (attachable again) and reports the error through onCloseFailed.
  // The intent is also recorded in the cache file (a pending close) before the first attempt,
  // so a Desktop restart delivers it instead of restoring the Tab. The record goes when the
  // Terminal is forgotten, the Host rejects the close for good, or the Host is dropped.
  close(host: HostId, uuid: string): Promise<void> {
    host = this.identityHost(uuid, host);
    const e = this.entry(host, uuid);
    e.resyncAbort?.abort();
    e.closeIntent = true;
    if (e.closing) return e.closing;
    const abort = new AbortController();
    e.closeAbort = abort;
    e.closing = (async () => {
      const pending = pendingOpens.get(uuid);
      if (pending && pending.state === "opening") { pendingOpens.delete(uuid); return; }
      if (pending && pending.state === "failed") { pendingOpens.delete(uuid); return; }
      if (e.opening) {
        try { await e.opening; } catch (_) { pendingOpens.delete(uuid); return; }
      }
      e.epoch++;
      if (e.gone) return; // nothing runs under this uuid (adopted, or no longer listed)
      void cache.addPendingClose(host, uuid);
      for (let attempt = 0; ; attempt++) {
        if (e.gone || abort.signal.aborted) return;
        try {
          await invoke("host_term_close", { host, terminal: uuid });
          pendingOpens.delete(uuid);
          return; // the intent stays until the list drops the Terminal (forget)
        } catch (err) {
          if (e.gone || abort.signal.aborted) return;
          if (isUnknownTerminal(err)) {
            // Already gone on the Host: the close is done. The retained list must not bring
            // the Tab back; the in-memory intent stays until a list confirms (forget).
            pendingOpens.delete(uuid);
            cache.forgetTerminal(host, uuid);
            void cache.removePendingClose(uuid);
            return;
          }
          if (isHostError(err) && CLOSE_RETRY.has(err.code)) {
            try {
              // Wait for the Host; if it is usable but busy, back off before trying again.
              if (this.deps.isUsable(host)) await sleep(backoffDelay(attempt), abort.signal);
              else await this.deps.waitUsable(host, abort.signal);
            } catch (_) {
              // The Host is not known (any more, or not yet after a start): the intent and
              // its record stay, and a later close() tries again (settlePendingCloses).
              if (!e.gone && !abort.signal.aborted && e.closeAbort === abort) { e.closing = null; e.closeAbort = null; }
              return;
            }
            continue;
          }
          // Rejected for good: the Terminal keeps running, so its Tab comes back.
          void cache.removePendingClose(uuid);
          e.closeIntent = false;
          e.closing = null;
          e.closeAbort = null;
          const error = errorText(err);
          for (const l of this.closeFailedListeners) l({ host, uuid, error });
          return;
        }
      }
    })();
    return e.closing;
  }

  // The Daemon no longer lists the Terminal: nothing to detach or close (a pending close is
  // done — the Terminal is gone).
  forget(uuid: string) {
    const e = this.entries.get(uuid);
    if (e) { e.gone = true; e.sinks = null; e.resyncAbort?.abort(); e.closeAbort?.abort(); }
    this.entries.delete(uuid);
    void cache.removePendingClose(uuid);
  }

  // A Tab that reconcile reports as removed. A Terminal being closed is left alone: reconcile
  // hides closing Terminals from the list it compares, so its Tab (still animating out) looks
  // removed although the Host may still list it. `forgetUnlisted`, which sees the Host's real
  // list, retires that one.
  forgetRemoved(uuid: string) {
    if (!this.isClosing(uuid)) this.forget(uuid);
  }

  // A saved SSH Host became a Ring machine (`from` is gone): closes still waiting for it go
  // to the Ring id instead, in memory and in the cache file.
  rehostCloses(from: HostId, to: HostId) {
    void cache.movePendingCloses(from, to);
    for (const [uuid, e] of [...this.entries]) {
      if (e.host !== from || !e.closeIntent) continue;
      e.closeAbort?.abort(); // the loop bound to the old id stops
      e.host = to;
      e.closing = null;
      e.closeAbort = null;
      void this.close(to, uuid);
    }
  }

  // A Host's list arrived: Terminals it no longer lists whose Tab was closed here are gone,
  // so their close intent is retired (a close waiting to be retried stops).
  forgetUnlisted(host: HostId, listed: readonly string[]) {
    const keep = new Set(listed);
    for (const [uuid, e] of [...this.entries]) if (registry.resolveAlias(e.host) === registry.resolveAlias(host) && e.closeIntent && !keep.has(uuid) && !pendingOpens.has(uuid)) this.forget(uuid);
  }

  // Host removed from settings: drop every attachment without ending anything.
  dropHost(host: HostId) {
    for (const [uuid, e] of this.entries) if (e.host === host) { e.gone = true; e.sinks = null; e.resyncAbort?.abort(); e.closeAbort?.abort(); this.entries.delete(uuid); void cache.removePendingClose(uuid); }
  }
}

export const remoteTerminals = new RemoteTerminals();

// ── TerminalTab-facing API ──────────────────────────────────────────

export interface MountedTerminal {
  start(o: StartOptions, signal?: AbortSignal): Promise<RemoteStartResult | null | void>;
  reattach(o: StartOptions, signal?: AbortSignal): Promise<RemoteStartResult | null | void>;
  end(): void;
}

export function mountTerminal(tab: Tab, sinks: TerminalSinks, currentTab: () => Tab = () => tab): MountedTerminal {
  const dh = daemonHost(tab);
  if (dh && tab.terminal) {
    const uuid = tab.terminal;
    let host = dh, gen = remoteTerminals.mount(host, uuid, sinks);
    const bind = () => {
      const next = remoteTerminals.identityHost(uuid, daemonHost(currentTab()) ?? host);
      if (next !== host) {
        remoteTerminals.unmount(uuid, gen);
        host = next;
        gen = remoteTerminals.mount(host, uuid, sinks);
      }
    };
    return {
      start: (o, signal) => { bind(); return remoteTerminals.start(host, uuid, gen, o, signal); },
      reattach: (o, signal) => { bind(); return remoteTerminals.reattach(host, uuid, gen, o, signal); },
      end: () => {
        // A close intent was already acted on by markClosing; otherwise this detaches.
        remoteTerminals.unmount(uuid, gen);
      },
    };
  }
  let started = false;
  return {
    start: async (o, signal) => {
      if (signal?.aborted) return;
      started = true;
      await startLocal(tab, o, sinks);
    },
    reattach: async () => {},
    end: () => {
      // Channels have no explicit unsubscribe — dropping the handler stops processing, and
      // close_terminal tears down the PTY (and thus the Rust side of the channel).
      const ch = localChannels.get(tab.id);
      if (ch) { ch.onData.onmessage = () => {}; ch.onExit.onmessage = () => {}; localChannels.delete(tab.id); }
      if (started) invoke("close_terminal", { id: tab.id }).catch(() => {});
    },
  };
}

// Close intent for tabs the user closed. Remote Terminals are closed right away (not on
// unmount), so the close survives whatever happens to the component; the later unmount sees
// the intent and does not detach. Local tabs keep closing their PTY on unmount, as before.
// A Tab of a machine that left the Ring is only forgotten: its close can never be delivered and
// nothing is ended on that machine, but the retained list must not restore the Tab again.
export function markClosing(tabs: Tab[]) {
  for (const t of tabs) {
    const h = daemonHost(t);
    if (!h || !t.terminal) continue;
    if (registry.isDeparted(h)) cache.forgetTerminal(h, t.terminal);
    else remoteTerminals.close(h, t.terminal);
  }
}

// Pending closes from the cache file, at startup and whenever the Hosts change. One whose
// machine left the Ring is converted (the Terminal is forgotten, nothing is closed); the others
// get their close intent back, so their Tabs stay away and the close is delivered once the
// Host is usable. A close that gave up because its Host was not known is tried again only once
// the Host is available.
export interface PendingCloseDeps {
  pending(): Readonly<Record<string, { host: HostId }>>;
  isDeparted(host: HostId): boolean;
  isAvailable(host: HostId): boolean;
  isClosing(uuid: string): boolean;
  close(host: HostId, uuid: string): unknown;
  // Drops the in-memory entry and the durable record.
  forget(uuid: string): void;
  forgetTerminal(host: HostId, uuid: string): void;
}
const pendingCloseDeps: PendingCloseDeps = {
  pending: () => cache.pendingCloses(),
  isDeparted: h => registry.isDeparted(h),
  isAvailable: h => registry.isAvailable(h),
  isClosing: u => remoteTerminals.isClosing(u),
  close: (h, u) => remoteTerminals.close(h, u),
  forget: u => remoteTerminals.forget(u),
  forgetTerminal: (h, u) => cache.forgetTerminal(h, u),
};
export function settlePendingCloses(deps: PendingCloseDeps = pendingCloseDeps) {
  for (const [uuid, { host }] of Object.entries(deps.pending())) {
    if (deps.isDeparted(host)) { deps.forgetTerminal(host, uuid); deps.forget(uuid); }
    else if (!deps.isClosing(uuid) || deps.isAvailable(host)) deps.close(host, uuid);
  }
}

// Capture the complete input identity before any clipboard/upload work. Dispatch never
// consults a newer Tab or connection; ordinary typing captures and writes synchronously.
export interface TerminalInputAction {
  readonly tabId: string;
  readonly host?: HostId;
  readonly terminal?: string;
  readonly inputGeneration?: number;
  readonly handledCompletionId?: string | null;
  readonly inputTarget?: Readonly<{ configGeneration: number; linkGeneration: number }>;
}

export function captureTerminalInput(tab: Tab, handledCompletionId?: string | null): TerminalInputAction {
  const host = daemonHost(tab);
  const status = host ? registry.getStatus(host) : undefined;
  const inputTarget = status?.configGeneration !== undefined && status.linkGeneration !== undefined
    ? Object.freeze({ configGeneration: status.configGeneration, linkGeneration: status.linkGeneration }) : undefined;
  // Capture a positively verified stable alias before clipboard/upload work. A delayed
  // action must not acquire the replacement target's authority through a saved h_ ID.
  const available = tab.host ? registry.availableHost(tab.host) : undefined;
  const identity = available?.daemonKey ? available.aliases.find(alias => /^r_[0-9a-f]{64}$/.test(alias)) : undefined;
  return Object.freeze({ tabId: tab.id, host: identity ?? tab.host, terminal: tab.terminal, ...(tab.terminal ? { inputGeneration: remoteTerminals.inputGeneration(tab.terminal) } : {}), handledCompletionId, inputTarget });
}

// `reply`: the terminal emulator answered the program by itself (a cursor-position report,
// device attributes): no interaction, so it takes no size (`term.reply`, #127 review).
export function writeTerminalInput(action: TerminalInputAction, data: string, reply = false) {
  const host = daemonHost(action);
  const { handledCompletionId, inputTarget } = action;
  if (host) {
    if (action.terminal && (remoteTerminals.inputBlocked(action.terminal, host) || (action.inputGeneration !== undefined && action.inputGeneration !== remoteTerminals.inputGeneration(action.terminal)))) return;
    if (reply) {
      invoke("host_term_input", { host, terminal: action.terminal, data, reply: true, ...(inputTarget ? { inputTarget } : {}) }).catch(() => {});
      return;
    }
    invoke("host_term_input", { host, terminal: action.terminal, data, ...(handledCompletionId ? { handledCompletionId } : {}), ...(inputTarget ? { inputTarget } : {}) }).catch(() => {});
  } else invoke("write_terminal", { id: action.tabId, data }).catch(() => {});
}

export function writeTerminal(tab: Tab, data: string, handledCompletionId?: string | null) {
  writeTerminalInput(captureTerminalInput(tab, handledCompletionId), data);
}

// What a Relaunch changes. Each setting that is absent keeps the Terminal's value (B7): the
// skip-permissions button sends only `skipPermissions`, the Startup Parameters popover only
// `startupParameters`. No stale value of the other setting is ever sent.
export interface RelaunchChange {
  skipPermissions?: boolean;
  startupParameters?: string[];
}

// Restarts the agent with the change applied, resuming its session; the Tab keeps its output
// channels and sees a reset, then the new process. A local Terminal resumes the Tab's current
// session (linked or switched after the start); a remote one the Daemon's. Resolves once the
// new process runs.
export async function relaunchTerminal(tab: Tab, change: RelaunchChange): Promise<void> {
  const h = daemonHost(tab);
  if (h) {
    if (tab.terminal && remoteTerminals.inputBlocked(tab.terminal, h)) throw new Error("Terminal identity is changing");
    await invoke("host_term_relaunch", {
      host: h, terminal: tab.terminal,
      ...(change.skipPermissions !== undefined ? { skipPermissions: change.skipPermissions } : {}),
      ...(change.startupParameters ? { startupParameters: change.startupParameters } : {}),
    });
  } else {
    // The in-process PTY is reached only in tests (XSHELL_LOCAL_DAEMON=0): it has no
    // Startup Parameters, and the UI never offers them there.
    if (change.startupParameters) throw new Error("Startup Parameters need a Daemon");
    await invoke("relaunch_terminal", { id: tab.id, skipPermissions: !!change.skipPermissions, sessionId: tab.sessionId || null, agent: tab.agent || null });
  }
}

export function resizeTerminal(tab: Tab, cols: number, rows: number) {
  const h = daemonHost(tab);
  if (h && tab.terminal && remoteTerminals.inputBlocked(tab.terminal, h)) return;
  if (h) invoke("host_term_resize", { host: h, terminal: tab.terminal, cols, rows }).catch(() => {});
  else invoke("resize_terminal", { id: tab.id, cols, rows }).catch(() => {});
}
