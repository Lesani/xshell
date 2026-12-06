// One Relaunch at a time per Tab, for both of its Relaunch actions (skip permissions and
// Startup Parameters, B10). Synchronous: a second action started before React has rendered
// the first one's busy state is refused here, so it never reaches the Daemon.
export class RelaunchGuard {
  private running = false;
  get busy(): boolean { return this.running; }
  // Runs `action` unless another one runs; null when refused.
  run<T>(action: () => Promise<T>): Promise<T> | null {
    if (this.running) return null;
    this.running = true;
    let p: Promise<T>;
    try { p = action(); } catch (e) { this.running = false; return Promise.reject(e); }
    return p.finally(() => { this.running = false; });
  }
}

// A monotonic revision of a Tab's binding (B9). `observe` is called on every render with the
// binding's key; the revision goes up each time the key differs from the last one, so a return
// to an earlier key (A -> B -> A) is still a new revision.
export class BindingRevision {
  private key: string | null = null;
  private rev = 0;
  get current(): number { return this.rev; }
  observe(key: string): number {
    if (this.key !== null && key !== this.key) this.rev++;
    this.key = key;
    return this.rev;
  }
}
