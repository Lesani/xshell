// Agent access state per Terminal binding (ADR-0023): one controller for each Tab and the
// Terminal it shows, kept while the side panel is closed or the Tab hidden. A change that is
// pending stays pending when the panel closes and opens again, is never offered twice, and its
// outcome arrives once. The controller ends with the binding (the Tab closed, or it shows another
// Terminal after a relaunch): its fallback timers stop and a late reply is dropped.

import type { Tab } from "../types";
import type { RegistrySnapshot } from "../hosts/registry";
import type { SendRights } from "../hosts/rights";
import type { MemberView } from "../ring/types";
import { AgentAccessController } from "./controller";

export interface AccessBindingDeps {
  tabs: () => Tab[];
  snapshot: () => RegistrySnapshot;
  refresh?: () => Promise<void>;
  members?: () => readonly MemberView[] | null;
  send?: SendRights;
}

export const accessBindingKey = (tab: Tab) => `${tab.id}|${tab.host ?? ""}:${tab.terminal ?? ""}`;

export class AccessBindings {
  private controllers = new Map<string, AgentAccessController>();
  constructor(private deps: AccessBindingDeps) {}

  // The binding's controller, made and opened on the Tab the first time. (The panel opens it
  // again, in an effect, when a change of the Terminal's Host or list closed it.)
  get(tab: Tab): AgentAccessController {
    const key = accessBindingKey(tab);
    let c = this.controllers.get(key);
    if (!c) {
      const d = this.deps;
      c = new AgentAccessController(() => d.tabs(), () => d.snapshot(), d.send, () => d.refresh?.() ?? Promise.resolve(), () => d.members?.() ?? null);
      this.controllers.set(key, c);
      c.open(tab);
    }
    return c;
  }

  // Call on every change of the Tabs: bindings whose Tab is gone end.
  prune(tabs: readonly Tab[]) {
    const live = new Set(tabs.map(accessBindingKey));
    for (const [key, c] of this.controllers) if (!live.has(key)) { c.dispose(); this.controllers.delete(key); }
  }

  dispose() { this.prune([]); }

  get size() { return this.controllers.size; }
}
