import { useOpenTabsPersistence } from "./tabs/openTabsPersistence";
import { decodeTabOrder, placeTabs, rememberTabOrder, TAB_ORDER_SETTING } from "./tabs/tabOrder";
import { attentionKey, decodeCompletionSeen, markCompletionSeen, persistedCompletionSeen, pruneCompletionSeen, removeCompletionSeenHost, visibleTerminalIds, COMPLETION_SEEN_SETTING, type CompletionSeen } from "./tabs/attention";
import { useDesktopForeground } from "./tabs/useDesktopForeground";
import { useAttendedTerminals } from "./tabs/useAttendedTerminals";
import { agentStatusOf } from "./tabs/agentStatus";
import { localAgentStatus, useLocalAgentStatuses } from "./tabs/localAgentStatus";
import { groupTabsSetting, normalizeProjectTabs, tabBarEntries } from "./tabs/projectOrder";
import { projectTerminals } from "./tabs/projectTerminals";
import { adoptRightPanel, decodeRightPanels, defaultRightPanel, ensureRightPanels, pruneRightPanels, removeRightPanelHost, rightPanelKey, setRightPanel, RIGHT_PANELS_SETTING, type RightPanel, type RightPanels } from "./tabs/rightPanel";
import { useState, useEffect, useCallback, useLayoutEffect, useMemo, useRef, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { load } from "@tauri-apps/plugin-store";
import { open } from "@tauri-apps/plugin-dialog";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { defaultShellForHost, getDefaultShellId } from "./shells";
import { resolveNewChatChoice } from "./hosts/newChatChoice";
import { loadHostProjects, mergeHostProjects } from "./hosts/hostProjects";
import { resolveTabProject, runtimeProjectKey, runtimeTabProjectKey, titlePollProjects } from "./hosts/projectRuntime";
import { Sidebar } from "./components/Sidebar";
import { TabBar } from "./components/TabBar";
import { HomeView } from "./components/HomeView";
import { UpdateNotices } from "./components/UpdateNotices";
import { NoticeCorner } from "./components/TabNotices";
import { HostUpdateConfirmation } from "./components/HostUpdateAction";
import { hostUpdates } from "./hosts/hostUpdate";
import { TerminalTab } from "./components/TerminalTab";
import { SettingsView, type ThemeMode } from "./components/SettingsView";
import { DARK_TERM_BG, LIGHT_TERM_BG } from "./components/TerminalTab";
import { ProjectEditorDialog } from "./components/ProjectEditorDialog";
import { ProjectPicker } from "./components/ProjectPicker";
import { AgentPickerDialog } from "./components/AgentPickerDialog";
import { AGENT_IDS, AGENTS, type AgentId } from "./agents";
import type { CodexProjectInfo, ProjectInfo, ProjectSettings, SessionFolder, SessionInfo, Tab, Group, LayoutNode, SidebarItem, SidebarFolder } from "./types";
import { GroupView } from "./components/GroupView";
import { countLeaves, collectLeafIds, insertLeaf, removeLeaf, setRatioAt, DropZone } from "./layout";
import { useDesktopUpdate } from "./hosts/desktopUpdate";
import { hostInvoke } from "./hosts/hostInvoke";
import { loadProjectSessions } from "./hosts/projectSessions";
import { lookupProjectValueKey, lookupProjectValue, asProjectKey, toProjectKey, encodedNameFor, keyOf, keyOfTab, lookupKey, parseProjectKey, sameKey, sessionKeyOf, sessionKeyOfTab, type ProjectKey } from "./hosts/projectKey";
import { latestGate } from "./hosts/requestGate";
import { registry } from "./hosts/registry";
import { pollDue, startPoll } from "./hosts/poll";
import { cache } from "./hosts/cache";
import { adoptTab, applyFocusRemovals, dissolveSmallGroups, keepsFocusWhenListed, applyGroupRemovals, applyTabDeltas, focusOf, reconcileHosts, remoteTabId, type Focus } from "./hosts/reconcile";
import { localEdits, metaSync, polledTitle } from "./hosts/metaSync";
import { knownTerminalLists, offeredParameters } from "./tabs/offeredParameters";
import { heldByAgent } from "./tabs/startupParameters";
import { refusal, planNewChat, planNewShell, planOpenSession, type OpenContext, type Plan } from "./hosts/sessionOps";
import { markClosing, pendingOpens, pendingUuids, remoteTerminals, settlePendingCloses } from "./hosts/terminalTransport";
import { hasLaunchPrefix, moveProjectSettings, moveSidebarLayout, moveTerminalKeys, ringMoveTarget, waitRingMoveTarget, type RingStayReason } from "./hosts/sshRing";
import { skippedVersions, SKIPPED_VERSIONS_SETTING } from "./hosts/skippedVersions";
import type { RingArrival } from "./components/RingMembers";
import { daemonHost, type LocalHostInfo } from "./hosts/localHost";
import { isRemoteDataHost, listsForReconcile, restorableTabs, restoreGroups } from "./hosts/appTabs";
import { remoteHosts, statusLabel, useHostsSnapshot } from "./hosts/useHosts";
import { accessUnavailable, asksByProject } from "./rights/model";
import { AgentAccessController } from "./rights/controller";
import { fmt as accessFmt } from "./rights/strings";
import { AgentAccessDialog } from "./components/AgentAccessDialog";
import { useCrossView } from "./rights/crossView";
import type { HostConfig, HostId, TerminalInfo } from "./hosts/types";
import { AppNotice } from "./components/AppNotice";
import { NO_MIGRATION, groupsToPersist, migrateLocalTabsOnce, migrationNotice, renderedGroups, type MigrationOutcome } from "./hosts/localMigration";
import { localMigrationDeps } from "./hosts/localMigrationDeps";
import { applyFenced, singleFlight } from "./hosts/startup";
import { restorePendingCopies } from "./files/syncBackDeps";
import { fmt } from "./hosts/strings";
import { RingSetup, type SetupVariant } from "./components/RingSetup";
import { LocalFailedView } from "./components/LocalFailedView";
import { QuitPrompt } from "./components/QuitPrompt";
import { RingRemovedNotice } from "./components/RingRemovedNotice";
import { useLocalInfo } from "./local/useLocalInfo";
import { localView, type LocalStatus } from "./local/localInfo";
import { awaitLocalReadiness, liveLocalInfo } from "./local/readiness";
import { useRingStatus } from "./ring/useRingStatus";
import { useNotAdded } from "./ring/notAdded";
import { ringHostId } from "./hosts/ringIdentity";
import { OLD_SEEN_SETTING, SETUP_SKIPPED_SETTING, startView } from "./ring/firstLaunch";

// Flatten sidebar items to an ordered list of project keys (folders expanded in place).
// Used to derive `savedPaths` for downstream code that doesn't care about folders. A Local
// Project's key is its bare path, so stored data needs no migration.
function flattenSidebarPaths(layout: SidebarItem[]): ProjectKey[] {
  const out: ProjectKey[] = [];
  for (const item of layout) {
    if (item.kind === "project") out.push(item.path);
    else for (const p of item.projectPaths) out.push(p);
  }
  return out;
}

function removeProjectFromLayout(layout: SidebarItem[], key: ProjectKey): SidebarItem[] {
  const out: SidebarItem[] = [];
  for (const item of layout) {
    if (item.kind === "project") {
      if (!sameKey(item.path, key)) out.push(item);
    } else {
      const kept = item.projectPaths.filter(p => !sameKey(p, key));
      if (kept.length > 0) out.push({ ...item, projectPaths: kept });
      // An empty folder is dropped entirely — no ghost folders sticking around.
    }
  }
  return out;
}

function addProjectToLayout(layout: SidebarItem[], key: ProjectKey): SidebarItem[] {
  if (flattenSidebarPaths(layout).some(p => sameKey(p, key))) return layout;
  return [...layout, { kind: "project", path: key }];
}

// Overlay that paints a drop-zone rectangle (edge of a target pane) while a tab is
// being dragged. Computed from the target pane's live bounding rect + the zone.
function DropZoneOverlay({ targetTabId, zone }: { targetTabId: string; zone: "left" | "right" | "top" | "bottom" }) {
  const el = document.querySelector(`[data-group-leaf="${CSS.escape(targetTabId)}"]`) as HTMLElement | null;
  if (!el) return null;
  const r = el.getBoundingClientRect();
  const area = (el.closest(".work-area") as HTMLElement | null)?.getBoundingClientRect();
  if (!area) return null;
  const left = r.left - area.left;
  const top = r.top - area.top;
  const fullW = r.width, fullH = r.height;
  let box: React.CSSProperties = { left, top, width: fullW, height: fullH };
  if (zone === "left")   box = { left,                    top,                    width: fullW * 0.5, height: fullH };
  if (zone === "right")  box = { left: left + fullW * 0.5, top,                    width: fullW * 0.5, height: fullH };
  if (zone === "top")    box = { left,                    top,                    width: fullW,       height: fullH * 0.5 };
  if (zone === "bottom") box = { left,                    top: top + fullH * 0.5,  width: fullW,       height: fullH * 0.5 };
  return <div className="drop-zone-preview" style={box} />;
}

// The pseudo tab id of the Ring setup screen (like "settings").
const RING_SETUP_TAB = "ring-setup";

// ── Startup (once per window) ─────────────────────────────────────
// Reads the settings, starts the Host registry and, in local Daemon mode, moves saved
// in-process Tabs into the Daemon (issue #4), then computes the Tabs to restore. App applies
// the result (H: the whole startup is single-flight and its state application fenced).
async function loadStartup() {
  const store = await load("settings.json", { defaults: {}, autoSave: true });
  const [paths, icons, savedTabs, savedGroups, gitLazy, bgColor, aot, shell, ctxEnabled, defFont, gitTree, fileExpOnStart, storedLayout, rlSidebar, rowMetrics, storedTheme, fsRender, termHeaderStats, projectStatsChart, statsView, syncOut, eagerInit, webgl, fontWeight, defAgent, rowMetricsCodex, rlSidebarCodex, rowMetricsOpencode, storedHosts, storedRightPanels, storedGroupTabs, storedCompletionSeen, storedTabOrder] = await Promise.all([
    store.get<string[]>("project_paths"),
    store.get<Record<string, ProjectSettings>>("project_icons"),
    store.get<Tab[]>("open_tabs"),
    store.get<Group[]>("open_groups"),
    store.get<boolean>("git_lazy_polling"),
    store.get<string>("terminal_bg_color"),
    store.get<boolean>("always_on_top"),
    store.get<string>("default_shell"),
    store.get<boolean>("context_tree_enabled"),
    store.get<number>("default_terminal_font_size"),
    store.get<boolean>("git_changes_tree"),
    store.get<boolean>("file_explorer_on_start"),
    store.get<SidebarItem[]>("sidebar_layout"),
    store.get<boolean>("rate_limit_in_sidebar"),
    store.get<boolean>("session_row_metrics"),
    store.get<ThemeMode>("theme"),
    store.get<boolean>("fullscreen_rendering_enabled"),
    store.get<boolean>("terminal_header_stats"),
    store.get<boolean>("project_stats_chart"),
    store.get<'cost' | 'tokens'>("project_stats_view"),
    store.get<boolean>("force_sync_output_enabled"),
    store.get<boolean>("eager_init_tabs"),
    store.get<boolean>("webgl_rendering_enabled"),
    store.get<number>("terminal_font_weight"),
    store.get<string>("default_agent"),
    store.get<boolean>("session_row_metrics_codex"),
    store.get<boolean>("rate_limit_in_sidebar_codex"),
    store.get<boolean>("session_row_metrics_opencode"),
    store.get<HostConfig[]>("hosts"),
    store.get<unknown>(RIGHT_PANELS_SETTING),
    store.get<unknown>("group_tabs_by_project"),
    store.get<unknown>(COMPLETION_SEEN_SETTING),
    store.get<unknown>(TAB_ORDER_SETTING),
  ]);
  const v = { paths, icons, savedTabs, savedGroups, gitLazy, bgColor, aot, shell, ctxEnabled, defFont, gitTree, fileExpOnStart, storedLayout, rlSidebar, rowMetrics, storedTheme, fsRender, termHeaderStats, projectStatsChart, statsView, syncOut, eagerInit, webgl, fontWeight, defAgent, rowMetricsCodex, rlSidebarCodex, rowMetricsOpencode, storedHosts, storedRightPanels, storedGroupTabs, storedCompletionSeen };
  // Start discovery even with no SSH configs or Local Daemon. Load retained offline data
  // before restoring layouts; neither cache nor TS descriptors grant Host access.
  const hostConfigs: HostConfig[] = Array.isArray(storedHosts) ? storedHosts : [];
  const localInfo = await invoke<LocalHostInfo>("local_host_info").catch(() => null);
  // Terminals cannot start on this machine, or not yet: nothing is migrated, restored or saved;
  // the blocking view offers Retry, and readiness reloads the window (U5). Live readiness, not
  // only the first read: a Daemon may fail while it starts.
  const readiness = await awaitLocalReadiness(localInfo as LocalStatus | null);
  if (readiness === "failed" || readiness === "timeout") {
    needsReload = true;
    return null;
  }
  const localDaemon = localInfo?.mode === "daemon";
  await cache.load();
  await registry.init(hostConfigs).catch(() => {});
  if (localDaemon) await registry.setLocal(true).catch(() => {});
  // Tabs closed before the last quit whose close did not reach the Host: the intent is set
  // again before anything is restored, so those Tabs stay away and the close is delivered.
  settlePendingCloses();
  // Local Daemon mode: saved in-process Tabs move into the Daemon before anything mounts.
  // Restore and persistence wait for it. The migration's own "not ready" path keeps Tabs
  // in-process, which a Desktop must never run: that outcome is treated as not ready.
  let migrationReady = true;
  const deps: typeof localMigrationDeps = { ...localMigrationDeps, ready: async () => {
    const live = await localMigrationDeps.ready();
    if (!live) migrationReady = false;
    return live;
  } };
  const migration = localDaemon
    ? await migrateLocalTabsOnce(
        { openTabs: savedTabs, openGroups: savedGroups, zoom: null },
        { fullscreenRendering: fsRender ?? true, forceSyncOutput: syncOut ?? true },
        deps,
      ).catch(() => ({ ...NO_MIGRATION, writesLayout: false }))
    : NO_MIGRATION;
  if (localDaemon && (!migrationReady || localView(await liveLocalInfo()) !== "ready")) {
    needsReload = true;
    return null;
  }
  // Restore only in-process tabs that have a real sessionId (not abandoned "New Chat"
  // tabs): in local Daemon mode only those the migration left in-process. Daemon Tabs are not
  // in open_tabs: they come from the cached `terminals` list per Host ("local" too, in local
  // Daemon mode only, merged with the Terminals the migration just confirmed). Held-back
  // Tabs keep their leaves in the saved layouts; only the shown ones are pruned.
  const durableGroups = migration.groups ?? savedGroups ?? [];
  const restorable = restorableTabs({ saved: localDaemon ? migration.inProcess : savedTabs, hosts: [...remoteHosts(registry.getSnapshot()).map(h => h.id), ...cache.retainedHosts()], localDaemon, cached: h => cache.terminals(h), migrated: migration.migrated, closing: uuid => remoteTerminals.isClosing(uuid) });
  // The Tab bar's order as the user left it (xshell#124): the lists above are in creation order.
  const tabOrder = decodeTabOrder(storedTabOrder);
  const restored = restoreGroups(placeTabs(restorable, tabOrder, new Set()), renderedGroups(durableGroups, migration.heldBack));
  // The local Projects and sessions, fetched once with the rest of the startup.
  const data = Promise.all([
    loadHostProjects().then(r => r?.projects ?? []),
    hostInvoke<SessionInfo[]>(undefined, "get_all_recent_sessions", { limit: 100 }).catch(() => [] as SessionInfo[]),
  ]);
  return { v, hostConfigs, localDaemon, migration, durableGroups, restored, tabOrder, data };
}
const startupOnce = singleFlight(loadStartup);
// The startup returned early (or local Terminals failed later in a Daemon-mode window): the
// window reloads once they can run, so the startup runs again.
let needsReload = false;

interface HostData<T> { identity: string | null; value: T[] }

export default function App() {
  const hostsSnap = useHostsSnapshot();
  const projectSources = useRef<Record<string, { claude: ProjectInfo[] | null; pi: CodexProjectInfo[] | null }>>({});
  // Projects per Host ("local" plus each Remote Host id); remote items carry `host`.
  const [projectsByHost, setProjectsByHost] = useState<Record<string, HostData<ProjectInfo>>>({ local: { identity: null, value: [] } });
  const allProjects = useMemo(() => {
    const remote = Object.entries(projectsByHost).filter(([host, data]) => {
      return host !== "local" && data.identity === cache.dataIdentity(host);
    });
    if (remote.length === 0) return projectsByHost.local.value;
    const effective = new Map<string, ProjectInfo>();
    for (const p of [...projectsByHost.local.value, ...remote.flatMap(([, data]) => data.value)]) {
      const host = registry.dataHost(p.host);
      if (p.host && !host) continue; // verified Local equivalent already has Local discovery
      const key = runtimeProjectKey(p);
      const old = effective.get(key);
      if (!old || (!old.host?.startsWith("r_") && p.host?.startsWith("r_"))) effective.set(key, p);
    }
    return [...effective.values()];
  }, [projectsByHost, hostsSnap.available]);
  const setAllProjects = useCallback((local: ProjectInfo[]) => setProjectsByHost(prev => ({ ...prev, local: { identity: null, value: local } })), []);
  const [savedPaths, setSavedPaths] = useState<ProjectKey[]>([]);
  // Discord-style sidebar — top-level list of projects and folders-of-projects. `savedPaths`
  // is kept as a derived flat view (used by other components that just want "which projects
  // are pinned") but `sidebarLayout` is the source of truth for ordering + grouping.
  const [sidebarLayout, setSidebarLayout] = useState<SidebarItem[]>([]);
  const [projectIcons, setProjectIcons] = useState<Record<string, ProjectSettings>>({});
  const [userProjects, setUserProjects] = useState<ProjectInfo[]>([]);
  const [selectedProject, setSelectedProject] = useState<ProjectInfo | null>(null);
  const [tabs, setTabs] = useState<Tab[]>([]);
  const [activeTabId, setActiveTabId] = useState("home");
  const [recentByHost, setRecentByHost] = useState<Record<string, HostData<SessionInfo>>>({ local: { identity: null, value: [] } });
  const recentSessions = useMemo(() => {
    const remote = Object.entries(recentByHost).filter(([host, data]) => {
      return host !== "local" && data.identity === cache.dataIdentity(host);
    });
    if (remote.length === 0) return recentByHost.local.value;
    const effective = new Map<string, SessionInfo>();
    for (const session of [...recentByHost.local.value, ...remote.flatMap(([, data]) => data.value)]) {
      const host = registry.dataHost(session.host);
      if (session.host && !host) continue;
      const key = sessionKeyOf(session);
      const old = effective.get(key);
      if (!old || (!old.host?.startsWith("r_") && session.host?.startsWith("r_"))) effective.set(key, session);
    }
    return [...effective.values()].sort((a, b) => b.timestamp.localeCompare(a.timestamp)).slice(0, 100);
  }, [recentByHost, hostsSnap.available]);
  const setRecentSessions = useCallback((local: SessionInfo[]) => setRecentByHost(prev => ({ ...prev, local: { identity: null, value: local } })), []);
  // Effective Host status, independent of saved SSH configurations.
  const localAgentStatuses = useLocalAgentStatuses();
  const [notice, setNotice] = useState<{ id: number; text: string; good?: boolean } | null>(null);
  const showNotice = useCallback((text: string) => setNotice({ id: Date.now(), text }), []);
  const dismissNotice = useCallback(() => setNotice(null), []);
  const configuredHostsRef = useRef<HostConfig[]>([]);
  // New Local Tabs run in the Daemon this Desktop started (`local_host_info`, ADR-0005).
  const localDaemonRef = useRef(false);
  // Local Daemon mode: what moving the saved in-process Tabs into the Daemon left (issue #4).
  const migrationRef = useRef<MigrationOutcome>(NO_MIGRATION);
  // The saved `open_groups` as restored, held-back leaves included (F).
  const durableGroupsRef = useRef<Group[]>([]);
  // A Remote Host's projects and recent sessions, stamped with `host` at this boundary. Served
  // from the cache while the Host is offline.
  const fetchHostData = useCallback(async (host: HostId) => {
    // The Local Host's data stays on the in-process path, also in local Daemon mode.
    if (!isRemoteDataHost(host)) return;
    const generation = cache.capture(host), identity = cache.dataIdentity(host);
    const [projects, sessions] = await Promise.all([
      loadHostProjects(host),
      hostInvoke<SessionInfo[]>(host, "get_all_recent_sessions", { limit: 100 }).catch(() => null),
    ]);
    if (!cache.isCurrent(host, generation)) return;
    if (projects) {
      const key = identity;
      const previous = projectSources.current[key] ?? { claude: null, pi: null };
      const sources = { claude: projects.claude ?? previous.claude, pi: projects.pi ?? previous.pi };
      projectSources.current[key] = sources;
      const merged = mergeHostProjects(host, sources.claude, sources.pi);
      if (merged !== null) setProjectsByHost(prev => ({ ...prev, [host]: { identity, value: merged } }));
    }
    if (sessions !== null) {
      setRecentByHost(prev => ({ ...prev, [host]: { identity, value: sessions.map(session => ({ ...session, host })) } }));
    }
  }, []);
  // Refetch a Host's data whenever it becomes usable.
  useEffect(() => registry.onUsable(host => { if (isRemoteDataHost(host)) fetchHostData(host); }), [fetchHostData]);
  useEffect(() => {
    for (const h of remoteHosts(hostsSnap)) void fetchHostData(h.id);
  }, [hostsSnap.available, hostsSnap.configs, fetchHostData]);
  const [projectSessions, setProjectSessions] = useState<SessionInfo[]>([]);
  // Remote project page served from the offline cache (stays true until a live fetch).
  const [projectSessionsStale, setProjectSessionsStale] = useState(false);
  const [initialLoading, setInitialLoading] = useState(true);
  const [sessionsLoading, setSessionsLoading] = useState(false);
  // Lazy polling = only fetch git status while the panel is open (a single fetch fires at
  // session start so the activity-bar icon has something to show). Eager polling re-fetches
  // every 3s while the tab is active. Default lazy: most users only need fresh git data
  // when they're actually looking at it.
  const [gitLazyPolling, setGitLazyPolling] = useState(true);
  // Show git changes as a folder tree (default). Off = flat list with a dimmed path per file.
  const [gitChangesTree, setGitChangesTree] = useState(true);
  const [groupTabsByProject, setGroupTabsByProject] = useState(true);
  // When on (default), a newly opened agent terminal shows the file-explorer panel immediately.
  const [fileExplorerOnStart, setFileExplorerOnStart] = useState(true);
  const { foreground: desktopForeground, isForeground } = useDesktopForeground();
  const [tabDialogOpen, setTabDialogOpen] = useState(false);
  const hostUpdateConfirmation = useSyncExternalStore(hostUpdates.subscribe, hostUpdates.getSnapshot, hostUpdates.getSnapshot).confirmation;
  const [completionSeen, setCompletionSeen] = useState<CompletionSeen>({});
  const completionSeenRef = useRef<CompletionSeen>({});
  const completionSeenSaves = useRef(Promise.resolve());
  const updateCompletionSeen = useCallback((next: CompletionSeen) => {
    if (next === completionSeenRef.current) return;
    const previous = persistedCompletionSeen(completionSeenRef.current);
    completionSeenRef.current = next;
    setCompletionSeen(next);
    const entries = persistedCompletionSeen(next);
    if (JSON.stringify(entries) !== JSON.stringify(previous)) {
      completionSeenSaves.current = completionSeenSaves.current.then(async () => {
        const store = await load("settings.json", { defaults: {}, autoSave: true });
        await store.set(COMPLETION_SEEN_SETTING, { version: 1, entries });
      }).catch(() => {});
    }
  }, []);
  const [rightPanels, setRightPanels] = useState<RightPanels>({});
  const rightPanelsRef = useRef<RightPanels>({});
  const [rightPanelsLoaded, setRightPanelsLoaded] = useState(false);
  const rightPanelSavesRef = useRef(Promise.resolve());
  const updateRightPanels = useCallback((next: RightPanels) => {
    if (next === rightPanelsRef.current) return;
    rightPanelsRef.current = next;
    setRightPanels(next);
  }, []);
  // Establish the first-use default before child passive effects can start a Terminal.
  // A missing preference is never reinterpreted when settings or read-only metadata change.
  useLayoutEffect(() => {
    if (rightPanelsLoaded) updateRightPanels(ensureRightPanels(rightPanelsRef.current, tabs, fileExplorerOnStart));
  }, [tabs, rightPanelsLoaded, fileExplorerOnStart, updateRightPanels]);
  useEffect(() => {
    if (!rightPanelsLoaded) return;
    const value = { version: 1, entries: rightPanels };
    // Serialize saves so an older async load cannot overwrite a later explicit choice.
    rightPanelSavesRef.current = rightPanelSavesRef.current.then(async () => {
      const store = await load("settings.json", { defaults: {}, autoSave: true });
      await store.set(RIGHT_PANELS_SETTING, value);
    }).catch(() => {});
  }, [rightPanelsLoaded, rightPanels]);
  const changeRightPanel = useCallback((tab: Tab, panel: RightPanel) => {
    updateRightPanels(setRightPanel(rightPanelsRef.current, tab, panel));
  }, [updateRightPanels]);
  const forgetInProcessPanels = useCallback((removed: Tab[]) => {
    const keys = removed.filter(t => !daemonHost(t)).map(rightPanelKey);
    if (!keys.length) return;
    const next = { ...rightPanelsRef.current };
    for (const key of keys) delete next[key];
    updateRightPanels(next);
    const seen = { ...completionSeenRef.current };
    let changed = false;
    for (const tab of removed.filter(t => !daemonHost(t))) {
      const key = attentionKey(tab);
      if (seen[key] !== undefined) { delete seen[key]; changed = true; }
    }
    if (changed) updateCompletionSeen(seen);
  }, [updateRightPanels, updateCompletionSeen]);
  const [contextTreeEnabled, setContextTreeEnabled] = useState(true);
  // Both default to true: setting up the statusline hook is the meaningful gesture, the
  // toggles let the user hide either feature even with stats available.
  const [showRateLimitInSidebar, setShowRateLimitInSidebar] = useState(true);
  // Codex's twin of rate_limit_in_sidebar. Independent because the data source differs:
  // Claude's limits need the statusline hook, Codex's come straight from its rollout files
  // (so this toggle has no hook gate). The sidebar chip shows whichever agents are enabled
  // and have data; both share one popover.
  const [showRateLimitInSidebarCodex, setShowRateLimitInSidebarCodex] = useState(true);
  const [showSessionRowMetrics, setShowSessionRowMetrics] = useState(true);
  // Codex's twin of session_row_metrics — independent because the data sources differ:
  // Claude row metrics need the statusline hook, Codex reads its rollout files directly.
  const [showSessionRowMetricsCodex, setShowSessionRowMetricsCodex] = useState(true);
  // opencode's twin — its metrics come straight from opencode.db, no hook needed.
  const [showSessionRowMetricsOpencode, setShowSessionRowMetricsOpencode] = useState(true);
  // Replaces the project path in the Claude terminal header with a cost/context strip.
  // Only takes effect when the statusline hook has populated authoritative stats for the
  // session — without it there'd be nothing to show, so the header keeps the path.
  const [showTerminalHeaderStats, setShowTerminalHeaderStats] = useState(true);
  // Daily-cost chart + totals panel above the session list on the project page. Same
  // dependency on the statusline hook — the chart series comes from xshell-stats data.
  const [showProjectStatsChart, setShowProjectStatsChart] = useState(true);
  const [terminalBgColor, setTerminalBgColor] = useState("#1c1c1b");
  const [defaultTerminalFontSize, setDefaultTerminalFontSize] = useState(14);
  const [alwaysOnTop, setAlwaysOnTop] = useState(false);
  // Sets CLAUDE_CODE_NO_FLICKER=1 on every claude session so it uses the alternate-screen
  // buffer renderer. Default ON — flicker-free is what most users want; only flip if the
  // user wants scrollback-style output (or hits a renderer bug).
  const [fullscreenRendering, setFullscreenRendering] = useState(true);
  // Sets CLAUDE_CODE_FORCE_SYNC_OUTPUT=1 so claude wraps each TUI frame in DEC 2026
  // synchronized-output markers. xterm.js v5+ honors them and renders only complete
  // frames — fixes the "flying letters" residue where xterm would otherwise see
  // half-drawn intermediate frames. Default ON — strongly recommended.
  const [forceSyncOutput, setForceSyncOutput] = useState(true);
  // Use xterm.js's GPU-accelerated WebGL renderer. Default ON — it eliminates the subpixel
  // seams that show up in Claude Code's startup banner (half-block Unicode chars on the
  // DOM renderer pick up a faint horizontal line between the upper and lower halves) and
  // is generally smoother. Falls back to the DOM renderer if the host's GPU can't give us
  // a WebGL context.
  const [webglRendering, setWebglRendering] = useState(true);
  // CSS font weight applied to terminal text. 300 matches the original hardcoded value;
  // 400 reads heavier and helps compensate for the WebGL renderer's grayscale-only AA.
  const [terminalFontWeight, setTerminalFontWeight] = useState(400);
  // Spawn each restored tab's PTY on app launch instead of deferring until the user clicks the
  // tab. Default OFF — eager-init spawns every restored agent at once on launch (heavy, and
  // burns rate limits on sessions you may not open). Opt in via Settings; a persisted choice
  // overrides this default. The "Starting…" overlay covers the per-tab boot when deferred.
  const [eagerInitTabs, setEagerInitTabs] = useState(false);
  const [defaultShell, setDefaultShell] = useState<string>(getDefaultShellId());
  // Cost vs Tokens for the per-project stats panel. Global, not per-project — reflects what
  // the user cares about generally, not a trait of any one project.
  const [projectStatsView, setProjectStatsView] = useState<'cost' | 'tokens'>('cost');
  const [theme, setTheme] = useState<ThemeMode>("dark");
  const [showProjectPicker, setShowProjectPicker] = useState(false);
  const [editingProjectKey, setEditingProjectKey] = useState<ProjectKey | null>(null);
  // Which agent CLIs exist on this machine — gates every agent-choice surface (plus
  // button, dropdown group, default-agent setting). Until the probe lands we assume
  // Claude-only, which matches the app's pre-Codex behavior.
  const [installedAgents, setInstalledAgents] = useState<Record<AgentId, boolean>>(() => Object.fromEntries(AGENT_IDS.map(id => [id, id === "claude"])) as Record<AgentId, boolean>);
  // "ask" = show the agent picker dialog per new chat (only relevant with 2+ agents).
  const [defaultAgent, setDefaultAgent] = useState<"ask" | AgentId>("ask");
  // Project waiting on an agent choice — set when a new chat needs the picker dialog.
  const [agentPickerProject, setAgentPickerProject] = useState<ProjectInfo | null>(null);

  // A file dropped where no handler takes it would navigate the webview to the file: cancel
  // every drag-over and drop that no element handled.
  useEffect(() => {
    const over = (e: DragEvent) => {
      if (e.defaultPrevented || !e.dataTransfer?.types.includes("Files")) return;
      e.preventDefault();
      e.dataTransfer.dropEffect = "none";
    };
    const drop = (e: DragEvent) => { if (!e.defaultPrevented) e.preventDefault(); };
    window.addEventListener("dragover", over);
    window.addEventListener("drop", drop);
    return () => { window.removeEventListener("dragover", over); window.removeEventListener("drop", drop); };
  }, []);

  useEffect(() => {
    AGENT_IDS.forEach(id => {
      hostInvoke<{ installed: boolean }>(undefined, "detect_agent_binary", { binary: AGENTS[id].binary })
        .then(p => setInstalledAgents(prev => ({ ...prev, [id]: p.installed })))
        .catch(() => {});
    });
  }, []);
  // The badge on the Settings cog (TabBar, Sidebar) and the About dot: this Desktop has an
  // update on offer, also when its notice was dismissed (D6).
  const desktopUpdateState = useDesktopUpdate();
  const desktopUpdateAvailable = desktopUpdateState?.available != null;
  const tabsRef = useRef<Tab[]>([]);
  const activeTabIdRef = useRef<string>("home");

  useEffect(() => { tabsRef.current = tabs; }, [tabs]);
  // The remembered Tab order (xshell#124) and the Tabs shown at the last pass: a Tab that
  // arrives later (its Host connected after the start) takes its remembered place.
  const tabOrderRef = useRef<readonly string[]>([]);
  const shownTabIdsRef = useRef<ReadonlySet<string>>(new Set());
  const tabOrderSavesRef = useRef<Promise<void>>(Promise.resolve());
  // Set once the saved order was read and applied: a failed start never rewrites it.
  const tabOrderLoadedRef = useRef(false);
  useEffect(() => { activeTabIdRef.current = activeTabId; }, [activeTabId]);

  // Suppress the WebView's native right-click menu (Back / Reload / Save / Print) app-wide —
  // it's never useful in a desktop app and collides with our own context menus. Still allowed
  // on text fields so the OS cut/copy/paste menu works there.
  useEffect(() => {
    const onContextMenu = (e: MouseEvent) => {
      const t = e.target as HTMLElement | null;
      if (t && t.closest('input, textarea, [contenteditable]:not([contenteditable="false"])')) return;
      e.preventDefault();
    };
    document.addEventListener("contextmenu", onContextMenu);
    return () => document.removeEventListener("contextmenu", onContextMenu);
  }, []);

  // Copies of Remote Host files opened in their default app whose saves were not uploaded
  // before xshell quit: resume them (they show in the explorer of their Host).
  useEffect(() => { restorePendingCopies(); }, []);

  // ── Initial load ──────────────────────────────────────────────────
  const [tabsRestored, setTabsRestored] = useState(false);
  useEffect(() => applyFenced(startupOnce().catch(() => null), async (r, alive) => {
    if (r) {
      const { v, hostConfigs, localDaemon, migration, durableGroups, restored, tabOrder } = r;
      tabOrderRef.current = tabOrder;
      tabOrderLoadedRef.current = true;
      shownTabIdsRef.current = new Set(restored.tabs.map(t => t.id));
      localDaemonRef.current = localDaemon;
      configuredHostsRef.current = hostConfigs;
      migrationRef.current = migration;
      durableGroupsRef.current = durableGroups;
      const notice = migrationNotice(migration.failed, migration.pendingNames);
      if (notice) showNotice(notice);
      // Layout: prefer the explicit `sidebar_layout` if present; otherwise migrate
      // from the flat `project_paths` list by wrapping each path in a project item.
      let layout: SidebarItem[] = [];
      if (Array.isArray(v.storedLayout) && v.storedLayout.length > 0) {
        layout = v.storedLayout;
      } else if (v.paths && v.paths.length > 0) {
        layout = v.paths.map(p => ({ kind: "project" as const, path: asProjectKey(p) }));
      }
      setSidebarLayout(layout);
      // Derive the flat paths list from the layout so downstream code stays happy.
      const derivedPaths = flattenSidebarPaths(layout);
      if (derivedPaths.length) setSavedPaths(derivedPaths);
      else if (v.paths) setSavedPaths(v.paths.map(asProjectKey));
      if (v.icons) setProjectIcons(v.icons);
      if (typeof v.gitLazy === "boolean") setGitLazyPolling(v.gitLazy);
      if (typeof v.bgColor === "string") setTerminalBgColor(v.bgColor);
      if (typeof v.aot === "boolean") setAlwaysOnTop(v.aot);
      if (typeof v.shell === "string") setDefaultShell(v.shell);
      if (typeof v.ctxEnabled === "boolean") setContextTreeEnabled(v.ctxEnabled);
      if (typeof v.defFont === "number" && v.defFont >= 8 && v.defFont <= 32) setDefaultTerminalFontSize(v.defFont);
      if (typeof v.rlSidebar === "boolean") setShowRateLimitInSidebar(v.rlSidebar);
      if (typeof v.rowMetrics === "boolean") setShowSessionRowMetrics(v.rowMetrics);
      if (typeof v.gitTree === "boolean") setGitChangesTree(v.gitTree);
      setGroupTabsByProject(groupTabsSetting(v.storedGroupTabs));
      if (typeof v.fileExpOnStart === "boolean") setFileExplorerOnStart(v.fileExpOnStart);
      if (typeof v.fsRender === "boolean") setFullscreenRendering(v.fsRender);
      if (typeof v.syncOut === "boolean") setForceSyncOutput(v.syncOut);
      if (typeof v.eagerInit === "boolean") setEagerInitTabs(v.eagerInit);
      if (typeof v.webgl === "boolean") setWebglRendering(v.webgl);
      if (typeof v.fontWeight === "number" && v.fontWeight >= 100 && v.fontWeight <= 700) setTerminalFontWeight(v.fontWeight);
      if (typeof v.termHeaderStats === "boolean") setShowTerminalHeaderStats(v.termHeaderStats);
      if (typeof v.projectStatsChart === "boolean") setShowProjectStatsChart(v.projectStatsChart);
      if (v.storedTheme === "light" || v.storedTheme === "dark") setTheme(v.storedTheme);
      if (v.statsView === "cost" || v.statsView === "tokens") setProjectStatsView(v.statsView);
      if (v.defAgent === "ask" || (typeof v.defAgent === "string" && (AGENT_IDS as string[]).includes(v.defAgent))) setDefaultAgent(v.defAgent as "ask" | AgentId);
      if (typeof v.rowMetricsCodex === "boolean") setShowSessionRowMetricsCodex(v.rowMetricsCodex);
      if (typeof v.rlSidebarCodex === "boolean") setShowRateLimitInSidebarCodex(v.rlSidebarCodex);
      if (typeof v.rowMetricsOpencode === "boolean") setShowSessionRowMetricsOpencode(v.rowMetricsOpencode);
      updateRightPanels(ensureRightPanels(decodeRightPanels(v.storedRightPanels), restored.tabs, typeof v.fileExpOnStart === "boolean" ? v.fileExpOnStart : true));
      completionSeenRef.current = decodeCompletionSeen(v.storedCompletionSeen);
      setCompletionSeen(completionSeenRef.current);
      setRightPanelsLoaded(true);
      if (restored.tabs.length) {
        setTabs(groupTabsSetting(v.storedGroupTabs) ? normalizeProjectTabs(restored.tabs, restored.groups) : restored.tabs);
        setGroups(restored.groups);
        let maxN = 0;
        for (const g of restored.groups) {
          const m = /^Group\s+(\d+)$/.exec(g.name);
          if (m) maxN = Math.max(maxN, parseInt(m[1], 10));
        }
        groupCounterRef.current = maxN + 1;
      }
      // The journal is retired only once restore applied it against the live list. Until
      // that succeeds nothing is persisted; if it fails, persistence stays off for this run
      // (the journal's base is applied again at the next start).
      const ok = await migration.settle().then(() => true, () => false);
      if (!alive()) return;
      if (!ok) {
        migrationRef.current = { ...migration, ownsOpenTabs: false, writesLayout: false };
        showNotice(fmt("notice.localMigration.unsaved"));
      }
    } else {
      // The startup failed: nothing saved is rewritten from this window's empty state.
      migrationRef.current = { ...NO_MIGRATION, writesLayout: false };
    }
    setTabsRestored(true);
    for (const h of remoteHosts(registry.getSnapshot())) fetchHostData(h.id);
    const [projects, sessions] = r ? await r.data : [[], []];
    if (!alive()) return;
    setAllProjects(projects);
    setRecentSessions(sessions);
    setInitialLoading(false);
  }), []);

  // ── Derive user projects ──────────────────────────────────────────
  useEffect(() => {
    setUserProjects(savedPaths.map(key => {
      const found = allProjects.find(p => runtimeProjectKey(p) === runtimeProjectKey(parseProjectKey(key)));
      const { host, path } = parseProjectKey(key);
      if (found) return { ...found, host, path }; // retain the personal layout namespace
      const name = path.split(/[\\/]/).filter(Boolean).pop() || path;
      const fallback: ProjectInfo = { name, path, encoded_name: "", session_count: 0, last_active: "" };
      return host ? { ...fallback, host } : fallback;
    })); // Revocation withdraws access, never personal pinned paths.
  }, [savedPaths, allProjects, hostsSnap.available]);

  // ── Tab title sync: lightweight poll only when terminals are open ──
  useEffect(() => {
    if (tabs.length === 0) return;

    const syncTitles = async (n: number) => {
      // Keep Unix case-distinct Projects separate, including when choosing a Shell cwd.
      const projectsByKey = titlePollProjects(tabs);
      const projectMap = new Map<string, ProjectInfo>();
      for (const p of allProjects) projectMap.set(runtimeProjectKey(p), p);

      for (const [pp, { host, path: origPath }] of projectsByKey) {
        // Prefer Claude's recorded encoded name; otherwise mirror the Rust encoding so the
        // poll also reaches Codex/Cursor-only projects (which carry no Claude encoded_name).
        const encodedName = encodedNameFor({ encoded_name: projectMap.get(pp)?.encoded_name, path: origPath });
        if (!encodedName || !pollDue(host, n)) continue;
        try {
          const sessions = await hostInvoke<SessionInfo[]>(host, "get_sessions", { encodedName, projectPath: origPath });
          setTabs(prev => {
            let changed = false;
            // Sessions already linked to an open tab — an unlinked tab must not claim them.
            // Host-qualified, so a remote session never claims a local id (amendment 19).
            const claimed = new Set(prev.map(sessionKeyOfTab).filter(Boolean) as string[]);
            const next = prev.map(tab => {
              if (runtimeTabProjectKey(tab) !== pp) return tab;
              // Link an unlinked new-chat tab (Codex — which has no pre-created id — or a Cursor
              // tab whose create-chat fell back) to its freshly-created session: newest unclaimed
              // session of the same agent that appeared after the tab opened and already has a
              // real title (not the bare "Session <id>" fallback), so we rename straight to the
              // meaningful name instead of flashing an intermediate one.
              if (!tab.sessionId && tab.agent && tab.agent !== "claude" && tab.agent !== "pi") {
                const candidate = sessions
                  .filter(s => s.agent === tab.agent && !claimed.has(sessionKeyOf({ ...s, host })) && !s.title.startsWith("Session ") && new Date(s.timestamp).getTime() >= (tab.createdAt ?? 0))
                  .sort((a, b) => b.timestamp.localeCompare(a.timestamp))[0];
                if (candidate) { claimed.add(sessionKeyOf({ ...candidate, host })); changed = true; return { ...tab, sessionId: candidate.id, title: candidate.title }; }
                return tab;
              }
              // Linked tab: keep its title in sync — picks up `/rename`, ai-title, first-prompt alike.
              if (!tab.sessionId) return tab;
              const match = sessions.find(s => sessionKeyOf({ ...s, host }) === sessionKeyOfTab(tab));
              const title = match ? polledTitle(tab.title, match.title, tab.sessionId) : null;
              if (title !== null) { changed = true; return { ...tab, title }; }
              return tab;
            });
            if (!changed) return prev;
            // Remote tabs: a link or rename is a local edit → pushed to the Terminal's meta.
            for (const e of localEdits(prev, next)) metaSync.markDirty(e.tabId, e.field, e.value, e.session);
            return next;
          });
        } catch (_) {}
      }
    };

    return startPoll(syncTitles, 5000);
  }, [tabs.length, allProjects]); // Only re-setup when tab count or projects change

  // ── Persistence ───────────────────────────────────────────────────
  const persistPaths = useCallback(async (paths: ProjectKey[]) => {
    setSavedPaths(paths);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("project_paths", paths); } catch (_) {}
  }, []);

  // Central sidebar-layout mutator. Also refreshes the derived `savedPaths` and persists both
  // so old code paths (which still consume `savedPaths`) keep working.
  const persistSidebarLayout = useCallback(async (layout: SidebarItem[]) => {
    setSidebarLayout(layout);
    const paths = flattenSidebarPaths(layout);
    setSavedPaths(paths);
    try {
      const store = await load("settings.json", { defaults: {}, autoSave: true });
      await store.set("sidebar_layout", layout);
      await store.set("project_paths", paths);
    } catch (_) {}
  }, []);

  const persistIcons = useCallback(async (icons: Record<string, ProjectSettings>) => {
    setProjectIcons(icons);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("project_icons", icons); } catch (_) {}
  }, []);

  const persistGitLazyPolling = useCallback(async (enabled: boolean) => {
    setGitLazyPolling(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("git_lazy_polling", enabled); } catch (_) {}
  }, []);

  const persistGitChangesTree = useCallback(async (enabled: boolean) => {
    setGitChangesTree(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("git_changes_tree", enabled); } catch (_) {}
  }, []);

  const persistGroupTabsByProject = useCallback(async (enabled: boolean) => {
    setGroupTabsByProject(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("group_tabs_by_project", enabled); } catch (_) {}
  }, []);
  const persistFileExplorerOnStart = useCallback(async (enabled: boolean) => {
    setFileExplorerOnStart(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("file_explorer_on_start", enabled); } catch (_) {}
  }, []);

  const persistContextTreeEnabled = useCallback(async (enabled: boolean) => {
    setContextTreeEnabled(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("context_tree_enabled", enabled); } catch (_) {}
  }, []);

  const persistShowRateLimitInSidebar = useCallback(async (enabled: boolean) => {
    setShowRateLimitInSidebar(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("rate_limit_in_sidebar", enabled); } catch (_) {}
  }, []);

  const persistShowRateLimitInSidebarCodex = useCallback(async (enabled: boolean) => {
    setShowRateLimitInSidebarCodex(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("rate_limit_in_sidebar_codex", enabled); } catch (_) {}
  }, []);

  const persistShowSessionRowMetrics = useCallback(async (enabled: boolean) => {
    setShowSessionRowMetrics(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("session_row_metrics", enabled); } catch (_) {}
  }, []);

  const persistShowSessionRowMetricsCodex = useCallback(async (enabled: boolean) => {
    setShowSessionRowMetricsCodex(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("session_row_metrics_codex", enabled); } catch (_) {}
  }, []);

  const persistShowSessionRowMetricsOpencode = useCallback(async (enabled: boolean) => {
    setShowSessionRowMetricsOpencode(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("session_row_metrics_opencode", enabled); } catch (_) {}
  }, []);

  const persistShowTerminalHeaderStats = useCallback(async (enabled: boolean) => {
    setShowTerminalHeaderStats(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("terminal_header_stats", enabled); } catch (_) {}
  }, []);

  const persistShowProjectStatsChart = useCallback(async (enabled: boolean) => {
    setShowProjectStatsChart(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("project_stats_chart", enabled); } catch (_) {}
  }, []);

  const persistDefaultTerminalFontSize = useCallback(async (size: number) => {
    const clamped = Math.max(8, Math.min(32, Math.round(size)));
    setDefaultTerminalFontSize(clamped);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("default_terminal_font_size", clamped); } catch (_) {}
  }, []);

  const persistTerminalBgColor = useCallback(async (color: string) => {
    setTerminalBgColor(color);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("terminal_bg_color", color); } catch (_) {}
  }, []);

  const persistAlwaysOnTop = useCallback(async (value: boolean) => {
    setAlwaysOnTop(value);
    try { await getCurrentWindow().setAlwaysOnTop(value); } catch (_) {}
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("always_on_top", value); } catch (_) {}
  }, []);

  const persistDefaultShell = useCallback(async (shellId: string) => {
    setDefaultShell(shellId);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("default_shell", shellId); } catch (_) {}
  }, []);

  const persistFullscreenRendering = useCallback(async (enabled: boolean) => {
    setFullscreenRendering(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("fullscreen_rendering_enabled", enabled); } catch (_) {}
  }, []);

  const persistProjectStatsView = useCallback(async (view: 'cost' | 'tokens') => {
    setProjectStatsView(view);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("project_stats_view", view); } catch (_) {}
  }, []);

  const persistForceSyncOutput = useCallback(async (enabled: boolean) => {
    setForceSyncOutput(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("force_sync_output_enabled", enabled); } catch (_) {}
  }, []);

  const persistEagerInitTabs = useCallback(async (enabled: boolean) => {
    setEagerInitTabs(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("eager_init_tabs", enabled); } catch (_) {}
  }, []);

  const persistWebglRendering = useCallback(async (enabled: boolean) => {
    setWebglRendering(enabled);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("webgl_rendering_enabled", enabled); } catch (_) {}
  }, []);

  const persistTerminalFontWeight = useCallback(async (weight: number) => {
    setTerminalFontWeight(weight);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("terminal_font_weight", weight); } catch (_) {}
  }, []);

  // Apply synchronously alongside the React state change so the next paint already has
  // the new tokens — avoids a flash and any useEffect-timing oddities in the WebView.
  const persistTheme = useCallback(async (next: ThemeMode) => {
    setTheme(next);
    document.documentElement.dataset.theme = next;
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("theme", next); } catch (_) {}
  }, []);

  const persistDefaultAgent = useCallback(async (next: "ask" | AgentId) => {
    setDefaultAgent(next);
    try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("default_agent", next); } catch (_) {}
  }, []);

  // Safety net: keep the attribute in sync with state on every change (covers the initial
  // restore from settings.json, where setTheme is called outside persistTheme).
  useEffect(() => {
    document.documentElement.dataset.theme = theme;
  }, [theme]);

  // When the theme flips, slide the terminal bg setting from the previous theme's default
  // to the new theme's default — so the Settings color picker shows the right shade and
  // the saved value matches what's actually rendered. Custom colors stay put. Also fires
  // on first load: if the user originally saved #1c1c1b in dark and then picked Light,
  // this normalizes them to #faf9f5 once the stored theme is restored.
  useEffect(() => {
    const newDefault = theme === "light" ? LIGHT_TERM_BG : DARK_TERM_BG;
    const oldDefault = theme === "light" ? DARK_TERM_BG : LIGHT_TERM_BG;
    if (terminalBgColor.toLowerCase() === oldDefault) persistTerminalBgColor(newDefault);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [theme]);

  // Called by TerminalTab when a branched session is detected. Updates only the tab's
  // metadata — the PTY is already attached to the new sessionId's JSONL, so nothing else
  // needs to change.
  const handleSwitchTabToBranch = useCallback((tabId: string, newSessionId: string, newTitle: string) => {
    setTabs(prev => {
      const next = prev.map(t => t.id === tabId ? { ...t, sessionId: newSessionId, title: newTitle } : t);
      for (const e of localEdits(prev, next)) metaSync.markDirty(e.tabId, e.field, e.value, e.session);
      return next;
    });
  }, []);

  // Called by TerminalTab once a Local Tab's agent restarted with skip permissions changed.
  // Persisted with the tab, so a restart of the app relaunches it the same way.
  const handleSkipPermissionsChange = useCallback((tabId: string, value: boolean) => {
    setTabs(prev => prev.map(t => t.id === tabId ? { ...t, skipPermissions: value } : t));
  }, []);

  // Apply always-on-top on startup once the value has been restored from disk.
  useEffect(() => { getCurrentWindow().setAlwaysOnTop(alwaysOnTop).catch(() => {}); }, [alwaysOnTop]);


  // ── Navigation: fresh load on every navigate ──────────────────────
  // Responses for a project that is no longer selected are dropped (amendment 23).
  const projectSessionsGate = useRef(latestGate());
  // Loads the project page's sessions (with provenance). `quiet` skips the loading spinner
  // (background refresh after a reconnect).
  const loadSelectedSessions = useCallback(async (project: ProjectInfo, quiet = false) => {
    // Prefer Claude's recorded encoded name; otherwise mirror the Rust encoding so projects
    // only ever used by Codex/Cursor/opencode (no ~/.claude entry) still list their sessions.
    const encodedName = encodedNameFor(project);
    const token = projectSessionsGate.current.begin(keyOf(project));
    if (!encodedName) { setProjectSessions([]); return; }
    if (!quiet) setSessionsLoading(true);
    const r = await loadProjectSessions(project);
    if (!projectSessionsGate.current.isCurrent(token)) return;
    setProjectSessions(r.sessions);
    setProjectSessionsStale(r.stale);
    setSessionsLoading(false);
  }, []);
  const handleSelectProject = useCallback(async (project: ProjectInfo) => {
    setSelectedProject(project);
    setActiveTabId("home");
    await loadSelectedSessions(project);
  }, [loadSelectedSessions]);
  // A remote project page refetches when its Host becomes usable again or its connection is
  // replaced, so cached (stale) sessions do not stay on screen.
  const selectedEpoch = selectedProject?.host ? (hostsSnap.epochs[registry.resolveAlias(selectedProject.host)] ?? 0) : 0;
  const lastEpochRef = useRef<{ key: string; epoch: number } | null>(null);
  useEffect(() => {
    if (!selectedProject?.host) { lastEpochRef.current = null; return; }
    const k = keyOf(selectedProject);
    const prev = lastEpochRef.current;
    lastEpochRef.current = { key: k, epoch: selectedEpoch };
    if (prev && prev.key === k && prev.epoch !== selectedEpoch) loadSelectedSessions(selectedProject, true);
  }, [selectedProject, selectedEpoch, loadSelectedSessions]);

  const handleGoHome = useCallback(async () => {
    setSelectedProject(null);
    setActiveTabId("home");
    setSessionsLoading(true);
    const [sessions, projects] = await Promise.all([
      hostInvoke<SessionInfo[]>(undefined, "get_all_recent_sessions", { limit: 100 }).catch(() => [] as SessionInfo[]),
      loadHostProjects().then(r => r?.projects ?? projectsByHost.local.value),
    ]);
    setRecentSessions(sessions);
    setAllProjects(projects);
    setSessionsLoading(false);
    for (const h of remoteHosts(registry.getSnapshot())) fetchHostData(h.id);
  }, [projectsByHost.local, fetchHostData]);

  // ── Project management ────────────────────────────────────────────
  const handleToggleProject = useCallback(async (key: ProjectKey) => {
    const exists = flattenSidebarPaths(sidebarLayout).some(p => sameKey(p, key));
    const next = exists ? removeProjectFromLayout(sidebarLayout, key) : addProjectToLayout(sidebarLayout, key);
    await persistSidebarLayout(next);
    if (exists && selectedProject && sameKey(keyOf(selectedProject), key)) setSelectedProject(null);
  }, [sidebarLayout, persistSidebarLayout, selectedProject]);

  const handleRemoveProject = useCallback(async (key: ProjectKey) => {
    await persistSidebarLayout(removeProjectFromLayout(sidebarLayout, key));
    if (selectedProject && sameKey(keyOf(selectedProject), key)) { setSelectedProject(null); setActiveTabId("home"); }
  }, [sidebarLayout, persistSidebarLayout, selectedProject]);

  const handleSaveProjectSettings = useCallback(async (projectKey: ProjectKey, next: ProjectSettings) => {
    const key = lookupProjectValueKey(projectIcons, projectKey);
    const existing = projectIcons[key] || {};
    // Editor only touches icon + color + customName; preserve folders that already exist.
    const entry: ProjectSettings = { ...existing, icon: next.icon, color: next.color, customName: next.customName };
    const merged: Record<string, ProjectSettings> = { ...projectIcons, [key]: entry };
    if (!entry.icon && !entry.color && !entry.customName && (!entry.folders || entry.folders.length === 0)) delete merged[key];
    await persistIcons(merged);
  }, [projectIcons, persistIcons]);

  const handleSaveFolders = useCallback(async (projectKey: ProjectKey, folders: SessionFolder[]) => {
    const key = lookupProjectValueKey(projectIcons, projectKey);
    const existing = projectIcons[key] || {};
    const entry: ProjectSettings = { ...existing, folders: folders.length > 0 ? folders : undefined };
    const merged: Record<string, ProjectSettings> = { ...projectIcons, [key]: entry };
    if (!entry.icon && !entry.customName && (!entry.folders || entry.folders.length === 0)) delete merged[key];
    await persistIcons(merged);
  }, [projectIcons, persistIcons]);

  const handleBrowseFolder = useCallback(async () => {
    try {
      const selected = await open({ directory: true, multiple: false, title: "Select project folder" });
      // Browse is Local only: the picked folder is on this computer.
      if (selected && typeof selected === "string" && !flattenSidebarPaths(sidebarLayout).some(p => sameKey(p, selected))) {
        await persistSidebarLayout(addProjectToLayout(sidebarLayout, asProjectKey(selected)));
        const result = await loadHostProjects();
        if (result) setAllProjects(result.projects);
      }
    } catch (_) {}
  }, [sidebarLayout, persistSidebarLayout]);

  // ── Settings → Hosts ──────────────────────────────────────────────
  // Persist the `hosts` key, then reconfigure the registry (starts it on the first Host).
  const hostsMutation = useRef(false);
  // `moved` (#119): saved Hosts that leave the list and continue under their Ring id. Their
  // Terminals are rebound to that identity exactly as for a changed SSH target. `durable`
  // (asked for once the Terminals are detached) gives everything else that must be on disk
  // with the new list: it is written with it and saved explicitly before the registry
  // forgets the SSH route, and `applied` runs once that save succeeded. A failed save puts
  // the old values back and leaves the Host saved.
  const persistHosts = useCallback(async (list: HostConfig[], moved: { id: HostId; identity: HostId }[] = [], durable?: () => Promise<{ values: [string, unknown][]; applied: () => void }>): Promise<boolean> => {
    if (hostsMutation.current) { showNotice("Another Host configuration change is still being saved. Try again when it finishes."); return false; }
    const added = list.filter(h => !registry.isConfigured(h.id));
    const retargeted: { id: HostId; identity: HostId | undefined }[] = [...list.flatMap(h => {
      const old = registry.config(h.id);
      if (!old || (old.sshTarget === h.sshTarget && (old.daemonCommand ?? "") === (h.daemonCommand ?? ""))) return [];
      const available = registry.availableHost(h.id);
      const identity = available?.daemonKey ? available.aliases.find(alias => /^r_[0-9a-f]{64}$/.test(alias)) : undefined;
      return [{ id: h.id, identity }];
    }), ...moved];
    const isMoved = (id: HostId) => moved.some(m => m.id === id);
    if (retargeted.some(h => registry.isRetargeting(h.id))) { showNotice("This Host is already changing its connection."); return false; }
    hostsMutation.current = true;
    for (const h of retargeted) registry.beginRetarget(h.id);
    try {
      const rebindings = retargeted.flatMap(({ id, identity }) => identity ? [{ id, identity,
        uuids: [...new Set([...tabsRef.current.filter(t => t.host === id && t.terminal).map(t => t.terminal!), ...[...pendingOpens].filter(([, p]) => p.host === id).map(([uuid]) => uuid)])],
      }] : []);
      // This call synchronously fences input/output before its first await. Configure must
      // not retain an old h_ subscription on the successor target.
      const preparations = await Promise.allSettled(rebindings.map(r => remoteTerminals.prepareIdentityRebind(r.id, r.identity, r.uuids)));
      if (rightPanelsLoaded) {
        const panels = { ...rightPanelsRef.current }, seen = { ...completionSeenRef.current };
        for (const r of rebindings) for (const terminal of r.uuids) {
          const tab = tabsRef.current.find(t => t.terminal === terminal && t.host === r.id);
          if (!tab) continue;
          const original = rightPanelKey(tab), retained = rightPanelKey({ ...tab, host: r.identity });
          if (panels[retained] === undefined && panels[original] !== undefined) panels[retained] = panels[original];
          if (seen[retained] === undefined && seen[original] !== undefined) seen[retained] = seen[original];
        }
        updateRightPanels(panels); updateCompletionSeen(seen);
      }
      // Nothing was reconfigured: the Terminals recover under their identity, which the
      // unchanged saved Host still answers for.
      const abort = () => {
        for (const r of rebindings) {
          remoteTerminals.abortIdentityRebind(r.identity, r.uuids);
          setTabs(prev => prev.map(t => t.host === r.id && t.terminal && r.uuids.includes(t.terminal) ? { ...t, host: r.identity } : t));
        }
      };
      const failed = preparations.find((r): r is PromiseRejectedResult => r.status === "rejected");
      if (failed) {
        abort();
        // A move is not something the user asked to save: the Host just stays an SSH Host.
        if (!moved.length) showNotice(`Cannot detach the original Host: ${String(failed.reason)}`);
        return false;
      }
      let saved = false;
      if (moved.length) {
        // One file, one explicit save. The Ring-keyed values go first and the list last: the
        // saved Host answers for its Ring id too, so whatever part an autosave writes in
        // between is still the old, working state.
        const old: [string, unknown][] = [];
        let store: Awaited<ReturnType<typeof load>> | null = null;
        try {
          const next = await durable?.();
          store = await load("settings.json", { defaults: {}, autoSave: true });
          for (const [key, value] of [...(next?.values ?? []), ["hosts", list] as [string, unknown]]) {
            old.push([key, await store.get(key)]);
            await store.set(key, value);
          }
          await store.save();
          saved = true;
          next?.applied();
        } catch (_) {
          for (const [key, value] of old.reverse()) {
            try { if (value === null || value === undefined) await store!.delete(key); else await store!.set(key, value); } catch (_) {}
          }
          abort();
          return false;
        }
      }
      for (const { id, identity } of retargeted) {
        // Preserve old positively associated Terminals under their stable identity, never
        // silently attach them to the new SSH target. Unknown old data stays only in cache.
        setProjectsByHost(prev => { const next = { ...prev }; if (identity && prev[id]) next[identity] = { ...prev[id], value: prev[id].value.map(p => ({ ...p, host: identity })) }; delete next[id]; return next; });
        setRecentByHost(prev => { const next = { ...prev }; if (identity && prev[id]) next[identity] = { ...prev[id], value: prev[id].value.map(s => ({ ...s, host: identity })) }; delete next[id]; return next; });
        if (selectedProject?.host === id && !isMoved(id)) { setProjectSessions([]); setProjectSessionsStale(false); }
      }
      configuredHostsRef.current = list;
      // The registry drops removed Hosts synchronously, so no late event re-adds their Tabs.
      const configured = registry.configure(list).catch(() => {});
      if (list.length > 0) cache.load().catch(() => {});
      if (!saved) try { const store = await load("settings.json", { defaults: {}, autoSave: true }); await store.set("hosts", list); } catch (_) {}
      await configured;
      for (const r of rebindings) {
        remoteTerminals.finishIdentityRebind(r.identity, r.uuids);
        setTabs(prev => prev.map(t => t.host === r.id && t.terminal && r.uuids.includes(t.terminal) ? { ...t, host: r.identity } : t));
      }
      for (const h of added) fetchHostData(h.id);
      return true;
    } finally {
      for (const h of retargeted) registry.endRetarget(h.id);
      hostsMutation.current = false;
    }
  }, [fetchHostData, selectedProject, showNotice, rightPanelsLoaded, updateRightPanels, updateCompletionSeen]);

  // Remove a Host: its Tabs go away here without a close intent (they detach; the Terminals
  // keep running on the Host), its projects are unpinned and its cache is dropped.
  const handleRemoveHost = useCallback(async (id: HostId) => {
    if (!registry.isConfigured(id)) return; // Only explicit saved-SSH removal is destructive.
    const saved = await persistHosts(registry.getSnapshot().configs.filter(c => c.id !== id));
    if (!saved) return;
    if (rightPanelsLoaded) {
      updateRightPanels(removeRightPanelHost(rightPanelsRef.current, id));
      updateCompletionSeen(removeCompletionSeenHost(completionSeenRef.current, id));
    }
    const gone = tabsRef.current.filter(t => t.host === id).map(t => t.id);
    for (const [uuid, p] of pendingOpens) if (p.host === id) pendingOpens.delete(uuid);
    for (const tid of gone) metaSync.forget(tid);
    if (gone.length) {
      setTabs(prev => prev.filter(t => t.host !== id));
      setGroups(prev => applyGroupRemovals(prev, gone));
      setActiveLeafByGroup(prev => applyFocusRemovals(prev, applyGroupRemovals(groupsRef.current, gone), gone));
      if (gone.includes(activeTabIdRef.current)) setActiveTabId("home");
    }
    const layout = sidebarLayout
      .map((item): SidebarItem => item.kind === "folder" ? { ...item, projectPaths: item.projectPaths.filter(k => parseProjectKey(k).host !== id) } : item)
      .filter(item => item.kind === "folder" ? item.projectPaths.length > 0 : parseProjectKey(item.path).host !== id);
    if (layout.length !== sidebarLayout.length || layout.some((it, i) => it !== sidebarLayout[i])) await persistSidebarLayout(layout);
    if (selectedProject?.host === id) { setSelectedProject(null); setActiveTabId("home"); }
    setProjectsByHost(prev => { const n = { ...prev }; delete n[id]; return n; });
    setRecentByHost(prev => { const n = { ...prev }; delete n[id]; return n; });
    delete appliedLiveRef.current[id];
    adoptedPanelsRef.current.delete(id);
    cache.dropHost(id);
    void cache.dropPendingCloses(id);
  }, [sidebarLayout, persistSidebarLayout, selectedProject, persistHosts, rightPanelsLoaded, updateRightPanels, updateCompletionSeen]);

  // Add to Ring succeeded on a saved SSH Host (#119): the Host leaves the SSH list and
  // continues as its Ring machine, reached through the Relay. Its Terminals keep running and
  // their Tabs reattach; pinned Projects, their settings and the per-Terminal state follow
  // under the Ring id. Not moved (the Host stays an SSH Host, labelled as a member, with the
  // reason noted on its row) unless the Relay reports it online and its Daemon starts by
  // itself after a restart: afterwards no SSH connection wakes it.
  const movingHosts = useRef(new Set<HostId>());
  const personalRef = useRef({ sidebarLayout, projectIcons, selectedProject });
  personalRef.current = { sidebarLayout, projectIcons, selectedProject };
  const [ringArrival, setRingArrival] = useState<RingArrival | null>(null);
  const consumeRingArrival = useCallback(() => setRingArrival(null), []);
  // This session's notes: why a Host added to the Ring is still an SSH Host.
  const [ringStays, setRingStays] = useState<Record<HostId, RingStayReason>>({});
  const moveHostToRing = useCallback(async (id: HostId): Promise<void> => {
    if (movingHosts.current.has(id)) return;
    movingHosts.current.add(id);
    const stays = (reason: RingStayReason) => setRingStays(prev => ({ ...prev, [id]: reason }));
    try {
      const before = registry.config(id);
      if (!before) return;
      if (hasLaunchPrefix(before)) return stays("prefixes");
      if (!(await waitRingMoveTarget(id))) { if (registry.isConfigured(id)) stays(hasLaunchPrefix(registry.config(id)) ? "prefixes" : "notOnline"); return; }
      try { await invoke("ring_ssh_host_keep_running", { host: id }); } catch (_) { return stays("restart"); }
      // Checked again after the waits: the same connection, still a member the Relay sees.
      const config = registry.config(id), row = registry.availableHost(id);
      const identity = ringMoveTarget(config, row);
      if (!config || config.sshTarget !== before.sshTarget || (config.daemonCommand ?? "") !== (before.daemonCommand ?? "")) return;
      if (!row?.daemonKey || !identity) return stays(hasLaunchPrefix(config) ? "prefixes" : "notOnline");
      const daemonKey = row.daemonKey;
      // The last list goes to the cache under the Daemon's identity, so the Tabs are there
      // after a restart even before the Relay link has listed them.
      const live = registry.getSnapshot().live[row.id];
      if (live) cache.putTerminals(id, live);
      // Everything on disk that is keyed by the saved id, as it is once the Terminals are
      // detached; saved with the new Host list, then shown.
      const durable = async () => {
        const { sidebarLayout: layout, projectIcons: icons } = personalRef.current;
        const nextLayout = moveSidebarLayout(layout, id, identity), nextIcons = moveProjectSettings(icons, id, identity);
        const panels = rightPanelsLoaded ? moveTerminalKeys(rightPanelsRef.current, id, identity) : null;
        const seen = rightPanelsLoaded ? moveTerminalKeys(completionSeenRef.current, id, identity) : null;
        const skipped = await skippedVersions.moved(id, identity);
        const values: [string, unknown][] = [];
        if (nextLayout !== layout) values.push(["sidebar_layout", nextLayout], ["project_paths", flattenSidebarPaths(nextLayout)]);
        if (nextIcons !== icons) values.push(["project_icons", nextIcons]);
        if (panels) values.push([RIGHT_PANELS_SETTING, { version: 1, entries: panels }]);
        if (seen) values.push([COMPLETION_SEEN_SETTING, { version: 1, entries: persistedCompletionSeen(seen) }]);
        if (skipped) values.push([SKIPPED_VERSIONS_SETTING, skipped]);
        const applied = () => {
          if (nextLayout !== layout) { setSidebarLayout(nextLayout); setSavedPaths(flattenSidebarPaths(nextLayout)); }
          if (nextIcons !== icons) setProjectIcons(nextIcons);
          if (panels) updateRightPanels(panels);
          if (seen) updateCompletionSeen(seen);
          if (skipped) skippedVersions.adopt(skipped);
        };
        return { values, applied };
      };
      if (!(await persistHosts(registry.getSnapshot().configs.filter(c => c.id !== id), [{ id, identity }], durable))) return;
      // From here the Host is the Ring machine: what is only in memory follows.
      setTabs(prev => prev.some(t => t.host === id) ? prev.map(t => t.host === id ? { ...t, host: identity } : t) : prev);
      for (const p of pendingOpens.values()) if (p.host === id) p.host = identity;
      delete appliedLiveRef.current[id];
      const adopted = adoptedPanelsRef.current.get(id);
      if (adopted) { adoptedPanelsRef.current.delete(id); adoptedPanelsRef.current.set(identity, adopted); }
      remoteTerminals.rehostCloses(id, identity); // closes still waiting for the SSH Host
      cache.dropHost(id); // what was cached before it had a Daemon identity
      const selected = personalRef.current.selectedProject;
      if (selected?.host === id) setSelectedProject({ ...selected, host: identity });
      setRingStays(prev => { if (!(id in prev)) return prev; const next = { ...prev }; delete next[id]; return next; });
      setRingArrival({ daemonKey, token: Date.now() });
    } finally {
      movingHosts.current.delete(id);
    }
  }, [persistHosts, rightPanelsLoaded, updateRightPanels, updateCompletionSeen]);

  // Pin a folder on a Remote Host by path; validated on the Host with list_dir.
  const handleAddRemotePath = useCallback(async (host: HostId, path: string): Promise<"ok" | "notFound" | "offline"> => {
    if (!registry.isUsable(host)) return "offline";
    try { await hostInvoke(host, "list_dir", { path }); } catch (_) { return registry.isUsable(host) ? "notFound" : "offline"; }
    await persistSidebarLayout(addProjectToLayout(sidebarLayout, toProjectKey(host, path)));
    return "ok";
  }, [sidebarLayout, persistSidebarLayout]);

  // ── Tab management ────────────────────────────────────────────────
  // Context for the pure Terminal-start planners (src/hosts/sessionOps.ts).
  const openContext = useCallback((): OpenContext => ({
    now: Date.now(),
    uuid: () => crypto.randomUUID(),
    fullscreenRendering,
    forceSyncOutput,
    isUsable: (h) => !registry.isRetargeting(h) && registry.isUsable(h),
    isAvailable: (h) => registry.isAvailable(h),
    status: (h) => registry.getStatus(h),
    hostName: (h) => registry.hostName(h),
    statusLabel,
    localDaemon: localDaemonRef.current,
  }), [fullscreenRendering, forceSyncOutput]);

  // Applies a plan: refusal → notice; create → add the tab (and register a remote open).
  const applyPlan = useCallback((plan: Plan, activate: boolean): Tab | null => {
    if (plan.kind === "refuse") { showNotice(plan.notice); return null; }
    if (plan.kind === "focus") return plan.tab;
    if (plan.pending) pendingOpens.set(plan.pending.uuid, plan.pending.open);
    setTabs(prev => [...prev, plan.tab]);
    if (activate) setActiveTabId(plan.tab.id);
    return plan.tab;
  }, [showNotice]);

  // Show a Tab: a Tab inside a group surfaces that group with the matching pane focused.
  const applyFocus = useCallback((f: Focus) => {
    setActiveTabId(f.activeTabId);
    if (f.leaf) {
      const { groupId, tabId } = f.leaf;
      setActiveLeafByGroup(prev => ({ ...prev, [groupId]: tabId }));
    }
  }, []);

  // Amendment 18: one host-aware open path for every session-open entry point.
  const openSession = useCallback((session: SessionInfo, project: ProjectInfo | undefined, opts: { background: boolean }) => {
    const plan = planOpenSession(session, project, tabs, openContext());
    if (plan.kind === "focus") {
      if (opts.background) return;
      applyFocus(focusOf(plan.tab));
      return;
    }
    applyPlan(plan, !opts.background);
  }, [tabs, openContext, applyPlan, applyFocus]);

  const handleOpenSession = useCallback((session: SessionInfo, project?: ProjectInfo) => openSession(session, project, { background: false }), [openSession]);
  // Add as tab without switching to it — stays on current view.
  const handleOpenSessionBackground = useCallback((session: SessionInfo, project?: ProjectInfo) => openSession(session, project, { background: true }), [openSession]);

  // Which agent CLIs exist on a Host: this machine's probe for Local, the registry's for a
  // Remote Host (never the Desktop's).
  const installedAgentsFor = useCallback((host?: HostId): Record<AgentId, boolean> => {
    const observed = host ? registry.resolveAlias(host) : undefined;
    if (!observed || observed === "local") return installedAgents;
    return hostsSnap.agents[observed] ?? (Object.fromEntries(AGENT_IDS.map(a => [a, false])) as Record<AgentId, boolean>);
  }, [installedAgents, hostsSnap]);

  const handleNewChat = useCallback((project: ProjectInfo, agent?: AgentId) => {
    const ctx = openContext();
    const notice = project.host ? refusal(project.host, ctx) : null;
    if (notice) { applyPlan({ kind: "refuse", notice }, true); return; }
    const agents = installedAgentsFor(project.host);
    const choice = resolveNewChatChoice(defaultAgent, AGENT_IDS.filter(a => agents[a]), agent);
    if (choice.kind === "picker") { setAgentPickerProject(project); return; }
    // Claude and Pi receive a pre-allocated exact session UUID. Other harnesses start
    // unlinked and the title-sync associates a newly recorded session when supported.
    applyPlan(planNewChat(project, choice.agent, ctx), true);
  }, [installedAgentsFor, defaultAgent, applyPlan, openContext]);

  // Open a raw shell tab (no Claude wrapping) — disposable by design, not persisted across restart.
  // project === null → shell spawned in the user's home directory.
  const handleNewShell = useCallback((project: ProjectInfo | null, shellId: string, shellName: string) => {
    applyPlan(planNewShell(project, shellId, shellName, openContext()), true);
  }, [applyPlan, openContext]);

  const [closingTabIds, setClosingTabIds] = useState<Set<string>>(new Set());
  const saveInProcessTitle = useOpenTabsPersistence({ tabs, closing: closingTabIds, enabled: tabsRestored,
    localDaemon: localDaemonRef.current, migration: migrationRef.current }, setTabs);

  const handleCloseTab = useCallback((id: string) => {
    // Group close: drop the group entry + all tabs that belong to it.
    const group = groupsRef.current.find(g => g.id === id);
    if (group) {
      const memberIds = collectLeafIds(group.layout);
      // Close intent first: remote Terminals end for every Desktop (not just detach).
      markClosing(tabsRef.current.filter(t => memberIds.includes(t.id)));
      if (activeTabId === id) setActiveTabId("home");
      setGroups(prev => prev.filter(g => g.id !== id));
      forgetInProcessPanels(tabsRef.current.filter(t => memberIds.includes(t.id)));
      setTabs(prev => prev.filter(t => !memberIds.includes(t.id)));
      return;
    }
    // Standalone tab close (existing animated path).
    markClosing(tabsRef.current.filter(t => t.id === id));
    setClosingTabIds(prev => new Set(prev).add(id));
    if (activeTabId === id) {
      const idx = tabsRef.current.findIndex(t => t.id === id);
      const remaining = tabsRef.current.filter(t => t.id !== id);
      setActiveTabId(remaining.length > 0 ? remaining[Math.min(idx, remaining.length - 1)]?.id || "home" : "home");
    }
    setTimeout(() => {
      forgetInProcessPanels(tabsRef.current.filter(t => t.id === id));
      setTabs(prev => prev.filter(t => t.id !== id));
      setClosingTabIds(prev => { const next = new Set(prev); next.delete(id); return next; });
    }, 180);
  }, [activeTabId, forgetInProcessPanels]);

  // "Close tab" on a Tab whose machine left the Ring: only this Tab goes (nothing is closed on
  // that machine), and it is not restored from the retained list again.
  const closeDepartedTab = useCallback((id: string) => {
    const tab = tabsRef.current.find(t => t.id === id);
    if (!tab) return;
    if (tab.host && tab.terminal) cache.forgetTerminal(tab.host, tab.terminal);
    const removed = [id];
    if (activeTabIdRef.current === id || (tab.groupId && activeTabIdRef.current === tab.groupId && groupsRef.current.find(g => g.id === tab.groupId) && collectLeafIds(groupsRef.current.find(g => g.id === tab.groupId)!.layout).length <= 1)) setActiveTabId("home");
    setTabs(prev => prev.filter(t => t.id !== id));
    setGroups(prev => applyGroupRemovals(prev, removed));
    setActiveLeafByGroup(prev => applyFocusRemovals(prev, applyGroupRemovals(groupsRef.current, removed), removed));
  }, []);

  const handleReorderProjects = useCallback(async (newPaths: ProjectKey[]) => {
    await persistPaths(newPaths);
  }, [persistPaths]);

  void handleReorderProjects; // kept for any legacy callers; new Sidebar uses onLayoutChange.

  const handleReorderTabs = useCallback((newTabs: Tab[]) => {
    setTabs(newTabs);
  }, []);

  const [hoveredProjectKey, setHoveredProjectKey] = useState<ProjectKey | null>(null);

  // Active terminal-tab count per project (used for sidebar badges), by lookupKey.
  const activeCountByProject = new Map<string, number>();
  for (const t of tabs) {
    const tk = keyOfTab(t);
    if (tk) {
      const key = lookupKey(tk);
      activeCountByProject.set(key, (activeCountByProject.get(key) || 0) + 1);
    }
  }
  const asksByProjectMap = useMemo(() => asksByProject(tabs, hostsSnap), [tabs, hostsSnap]);
  // Agent access (ADR-0023): one dialog for the Tab menu and the Project-page rows. It closes
  // when its Terminal closes or leaves the list.
  const accessTabsRef = useRef<Tab[]>(tabs);
  accessTabsRef.current = tabs.filter(t => !closingTabIds.has(t.id));
  const [agentAccess] = useState(() => new AgentAccessController(() => accessTabsRef.current, registry.getSnapshot, undefined, () => registry.refreshStatus(), () => ringRef.current?.members ?? null));
  const agentAccessState = useSyncExternalStore(agentAccess.subscribe, agentAccess.getSnapshot);
  useEffect(() => { agentAccess.invalidate(); }, [agentAccess, tabs, hostsSnap, closingTabIds]);
  const agentAccessTab = agentAccessState.dialog ? agentAccess.currentTab() : undefined;
  const accessDialog = agentAccessState.dialog;
  const accessCross = useCrossView(accessDialog ? { host: accessDialog.wire, terminal: accessDialog.terminal } : null);
  // Where keyboard focus goes when the dialog closes: from the Tab menu, the active Tab's terminal
  // (the menu item that had focus is gone by then); from a Project-page row, that row.
  const accessReturnRef = useRef<HTMLElement | null>(null);
  const activeTerminalInput = (): HTMLElement | null => {
    const active = activeTabIdRef.current;
    const group = groupsRef.current.find(g => g.id === active);
    const id = group ? (activeLeafByGroupRef.current[active] || collectLeafIds(group.layout)[0]) : active;
    return (id && terminalHostsRef.current.get(id)?.querySelector<HTMLElement>("textarea.xterm-helper-textarea")) || null;
  };
  const openAgentAccess = useCallback((tab: Tab) => {
    if (agentAccess.open(tab)) accessReturnRef.current = activeTerminalInput();
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [agentAccess]);
  const openAgentAccessById = useCallback((tabId: string) => {
    const tab = accessTabsRef.current.find(t => t.id === tabId);
    const from = document.activeElement instanceof HTMLElement && document.activeElement !== document.body ? document.activeElement : null;
    if (tab && agentAccess.open(tab)) accessReturnRef.current = from;
  }, [agentAccess]);
  const accessUnavailableOf = (tabId: string) => {
    const tab = accessTabsRef.current.find(t => t.id === tabId);
    return tab ? accessUnavailable(tab, hostsSnap) : accessFmt("access.menu.unavailable.gone");
  };
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const showSettings = activeTabId === "settings";
  // The setup screen is a pseudo tab like Settings: leaving it unmounts it (cancelling shown words).
  const showRingSetup = activeTabId === RING_SETUP_TAB;
  const [ringSetup, setRingSetup] = useState<{ variant: SetupVariant; initial?: "join"; key: number }>({ variant: "first", key: 0 });
  const ring = useRingStatus();
  // Remembers a Join/Create being finished even while no Ring screen is open (finishing → none).
  useNotAdded(ring.status);
  // Which Ring Hosts are still in the Roster: Tabs of a machine that left say so (never "Waiting").
  useEffect(() => {
    const s = ring.status;
    // Member names under their Host ids: a machine that leaves is still named.
    if (s) cache.rememberNames(s.members.flatMap(m => [m.daemonKey, m.signKey].map(k => ({ id: ringHostId(k) ?? "", name: m.name }))).filter(r => r.id));
    registry.setRingHosts(s?.membership === "member" ? s.members.flatMap(m => [m.daemonKey, m.signKey]).map(ringHostId).filter((x): x is string => !!x) : null);
  }, [ring.status]);
  const local = useLocalInfo();
  const ringRef = useRef(ring.status);
  ringRef.current = ring.status;
  const openRingSetup = useCallback((initial?: "join") => {
    const s = ringRef.current;
    const variant: SetupVariant = s?.membership === "removed" ? "removed" : s?.oldRing ? "old" : "first";
    setRingSetup(prev => ({ variant, initial, key: prev.key + 1 }));
    setActiveTabId(RING_SETUP_TAB);
  }, []);
  // The removal notice (U3) stays dismissed for the removal it was dismissed for.
  const [removedDismissedAt, setRemovedDismissedAt] = useState<number | null>(null);
  const closeRingSetup = useCallback(() => {
    const s = ringRef.current;
    if (s?.membership === "removed" && s.removed) setRemovedDismissedAt(s.removed.at);
    setActiveTabId("home");
  }, []);
  // A notice about this machine's Ring membership belongs to that membership: the next change
  // (removed, left, joined again) clears it, so two contradicting notices never show together.
  const ringNoticeId = useRef<number | null>(null);
  const ringSetupDone = useCallback((text: string) => {
    setActiveTabId(id => (id === RING_SETUP_TAB ? "home" : id));
    const id = Date.now();
    ringNoticeId.current = id;
    setNotice({ id, text, good: true });
  }, []);
  const membershipNow = ring.status?.membership;
  const membershipSeen = useRef<string | undefined>(undefined);
  useEffect(() => {
    const before = membershipSeen.current;
    membershipSeen.current = membershipNow;
    if (before === undefined || before === membershipNow) return;
    const id = ringNoticeId.current;
    if (id === null) return;
    // The notice of the change that just happened stays (created/joined arrives with "member").
    if (membershipNow === "member") return;
    ringNoticeId.current = null;
    setNotice(n => (n && n.id === id ? null : n));
  }, [membershipNow]);
  // At the end of startup: the setup screen when this machine is in no Ring (D9), after old Ring
  // data was set aside, or after a removal.
  const [setupPrefs, setSetupPrefs] = useState<{ skipped: boolean; oldSeenAt: number | null } | null>(null);
  useEffect(() => {
    let live = true;
    (async () => {
      let skipped = false, oldSeenAt: number | null = null;
      try {
        const store = await load("settings.json", { defaults: {}, autoSave: true });
        skipped = (await store.get<boolean>(SETUP_SKIPPED_SETTING)) === true;
        const at = await store.get<number>(OLD_SEEN_SETTING);
        oldSeenAt = typeof at === "number" ? at : null;
      } catch { /* defaults */ }
      if (live) setSetupPrefs({ skipped, oldSeenAt });
    })();
    return () => { live = false; };
  }, []);
  const startDecided = useRef(false);
  const [startViewDecided, setStartViewDecided] = useState(false);
  useEffect(() => {
    if (startDecided.current || !tabsRestored || !setupPrefs || !ring.status || ring.overview === undefined) return;
    startDecided.current = true;
    setStartViewDecided(true);
    const v = startView({ status: ring.status, local: localView(local.info), overview: ring.overview, ...setupPrefs });
    if (v) {
      setRingSetup(prev => ({ variant: v, key: prev.key + 1 }));
      setActiveTabId(RING_SETUP_TAB);
    }
  }, [tabsRestored, setupPrefs, ring.status, ring.overview, local.info]);
  // Local Terminals failing after start-up in a Daemon-mode window: nothing more is saved
  // until they run again, and then the window reloads (start-up runs again).
  const localState = localView(local.info);
  if (localState === "failed" && localDaemonRef.current && migrationRef.current.writesLayout) {
    needsReload = true;
    migrationRef.current = { ...migrationRef.current, ownsOpenTabs: false, writesLayout: false };
  }
  useEffect(() => { if (needsReload && localState === "ready") window.location.reload(); }, [localState]);
  const removedAt = ring.status?.membership === "removed" ? (ring.status.removed?.at ?? 0) : null;
  const showRemovedNotice = startViewDecided && removedAt !== null && removedAt !== removedDismissedAt && !showRingSetup;
  const activeTab = tabs.find(t => t.id === activeTabId);
  const activeTabProjectPath = activeTab?.projectPath || null;
  const activeTabProjectKey = activeTab ? keyOfTab(activeTab) : null;

  // ── Groups (multi-pane split view) ────────────────────────────
  // A Group bundles up to 8 tabs into one "entry" in the tab bar, displaying them
  // in a binary-tree split layout. A tab is either standalone OR inside one group.
  const MAX_GROUP_LEAVES = 8;
  const [groups, setGroups] = useState<Group[]>([]);
  const showHome = !showSettings && !showRingSetup && !tabs.find(t => t.id === activeTabId) && !groups.find(g => g.id === activeTabId);

  // Viewing consumes only this Desktop's exact observation, never a Host message.
  const visibleIds = visibleTerminalIds(tabs, groups, activeTabId);
  const viewingIds = new Set<string>();
  if (rightPanelsLoaded && desktopForeground && !hostUpdateConfirmation && !tabDialogOpen && !agentAccessState.dialog && !showProjectPicker && !agentPickerProject && !editingProjectKey) {
    for (const tab of tabs) {
      if (!visibleIds.has(tab.id) || closingTabIds.has(tab.id)) continue;
      const host = daemonHost(tab);
      const info = host ? hostsSnap.live[registry.resolveAlias(host)]?.find(i => i.terminal === tab.terminal) : undefined;
      const status = agentStatusOf(tab, { live: host ? hostsSnap.live[registry.resolveAlias(host)] : undefined, status: host ? hostsSnap.status[registry.resolveAlias(host)] : undefined, local: localAgentStatuses });
      if (status && !status.stale && status.status === "finished" && info?.exitCode == null) viewingIds.add(tab.id);
    }
  }
  // Each Daemon learns which of its Terminals a person is at here, and sends no push for them (#125).
  useAttendedTerminals({ focused: desktopForeground, showing: !showSettings && !showHome && !showRingSetup, tabs, groups, activeTabId, closing: closingTabIds, status: hostsSnap.status, resolveAlias: registry.resolveAlias.bind(registry) });
  useEffect(() => {
    if (!isForeground() || hostUpdates.getSnapshot().confirmation) return;
    let next = completionSeenRef.current;
    for (const tab of tabs) {
      if (!viewingIds.has(tab.id)) continue;
      const host = daemonHost(tab);
      const observed = host ? hostsSnap.live[registry.resolveAlias(host)]?.find(i => i.terminal === tab.terminal)?.completionAttention?.completionId : localAgentStatus.completionOf(tab.id);
      const current = host ? registry.getSnapshot().live[registry.resolveAlias(host)]?.find(i => i.terminal === tab.terminal)?.completionAttention?.completionId : localAgentStatus.completionOf(tab.id);
      next = markCompletionSeen(next, attentionKey(tab), observed, current);
    }
    updateCompletionSeen(next);
  });

  // Persist groups whenever they change (after initial restore, same pattern as tabs).
  useEffect(() => {
    if (!tabsRestored) return;
    (async () => {
      try {
        const store = await load("settings.json", { defaults: {}, autoSave: true });
        // Without the migration lock nothing is written; held-back leaves stay saved (F).
        const next = groupsToPersist(groups, tabsRef.current, durableGroupsRef.current, migrationRef.current);
        if (next) await store.set("open_groups", next);
      } catch (_) {}
    })();
  }, [groups, tabsRestored]);
  const groupsRef = useRef<Group[]>([]);
  useEffect(() => { groupsRef.current = groups; }, [groups]);
  // Which leaf inside an active group currently has focus (receives input).
  const [activeLeafByGroup, setActiveLeafByGroup] = useState<Record<string, string>>({});
  const activeLeafByGroupRef = useRef<Record<string, string>>({});
  useEffect(() => { activeLeafByGroupRef.current = activeLeafByGroup; }, [activeLeafByGroup]);
  // Live drag state: which tab is being dragged, which leaf it's hovering over, which edge zone.
  const [dragOver, setDragOver] = useState<{ tabId: string; targetTabId: string | null; zone: DropZone | null } | null>(null);
  // Pointer position for rendering the floating drag ghost.
  const [dragPos, setDragPos] = useState<{ x: number; y: number } | null>(null);
  const workAreaRef = useRef<HTMLDivElement>(null);
  const groupCounterRef = useRef(1);

  // Stable DOM host per terminal tab — owned imperatively so React's reconciliation never
  // destroys them. Each host receives a portal-rendered <TerminalTab/> and is physically
  // reparented into the right slot (or the parking area) after every layout render.
  const terminalHostsRef = useRef<Map<string, HTMLDivElement>>(new Map());
  const parkingRef = useRef<HTMLDivElement>(null);
  const ensureHost = useCallback((tabId: string) => {
    let host = terminalHostsRef.current.get(tabId);
    if (!host) {
      host = document.createElement("div");
      host.className = "terminal-host";
      host.style.width = "100%";
      host.style.height = "100%";
      host.style.display = "flex";
      terminalHostsRef.current.set(tabId, host);
    }
    return host;
  }, []);

  // Global capture-phase listener: when the user clicks anywhere inside a pane belonging
  // to a group, mark that leaf as the focused one. We do this at the document level so
  // xterm's own internal event handlers can't shadow it.
  useEffect(() => {
    const onDown = (e: PointerEvent) => {
      const tgt = e.target as HTMLElement | null;
      if (!tgt) return;
      const pane = tgt.closest("[data-group-leaf]") as HTMLElement | null;
      if (!pane) return;
      const leafId = pane.getAttribute("data-group-leaf");
      if (!leafId) return;
      const tab = tabsRef.current.find(t => t.id === leafId);
      if (!tab?.groupId) return;
      setActiveLeafByGroup(prev => (prev[tab.groupId!] === leafId ? prev : { ...prev, [tab.groupId!]: leafId }));
    };
    document.addEventListener("pointerdown", onDown, true);
    return () => document.removeEventListener("pointerdown", onDown, true);
  }, []);

  // Bump lastActiveAt on the currently focused tab whenever activeTabId or the focused
  // leaf inside a group changes. Powers the "recent" sort in the tab search dialog.
  useEffect(() => {
    const group = groupsRef.current.find(g => g.id === activeTabId);
    const id = group ? (activeLeafByGroup[activeTabId] || collectLeafIds(group.layout)[0]) : activeTabId;
    if (!id) return;
    const now = Date.now();
    setTabs(prev => {
      const found = prev.find(t => t.id === id);
      if (!found) return prev;
      return prev.map(t => t.id === id ? { ...t, lastActiveAt: now } : t);
    });
  }, [activeTabId, activeLeafByGroup]);

  // After each render: park every terminal host in its current slot (or the parking div).
  // Drop obsolete hosts for tabs that no longer exist.
  useLayoutEffect(() => {
    const liveIds = new Set(tabs.map(t => t.id));
    for (const [id, host] of Array.from(terminalHostsRef.current.entries())) {
      if (!liveIds.has(id)) {
        host.remove();
        terminalHostsRef.current.delete(id);
        continue;
      }
      const slot = document.querySelector(`[data-terminal-slot="${CSS.escape(id)}"]`) as HTMLElement | null;
      const target = slot || parkingRef.current;
      if (target && host.parentElement !== target) target.appendChild(host);
    }
  });

  // Arriving Tabs take their remembered place before paint; then the order shown is the one
  // remembered and saved. Runs before the Project normalization below, which it records.
  useLayoutEffect(() => {
    if (!tabsRestored || !tabOrderLoadedRef.current) return;
    const wasShown = shownTabIdsRef.current;
    shownTabIdsRef.current = new Set(tabs.map(t => t.id));
    if (placeTabs(tabs, tabOrderRef.current, wasShown) !== tabs) {
      setTabs(prev => placeTabs(prev, tabOrderRef.current, wasShown));
      return;
    }
    const next = rememberTabOrder(tabs, tabOrderRef.current);
    if (next === tabOrderRef.current) return;
    tabOrderRef.current = next;
    // Serialized, so an older save cannot land after a newer one.
    tabOrderSavesRef.current = tabOrderSavesRef.current.then(async () => {
      const store = await load("settings.json", { defaults: {}, autoSave: true });
      await store.set(TAB_ORDER_SETTING, next);
    }).catch(() => {});
  }, [tabs, tabsRestored]);

  // One canonical atomic entry sequence serves rendering and drag hit-testing.
  // Normalize the actual Tabs before paint, preserving each Terminal's keyed portal.
  const entries = useMemo(() => tabBarEntries(tabs, groups), [tabs, groups]);
  useLayoutEffect(() => {
    if (tabsRestored && groupTabsByProject) setTabs(prev => normalizeProjectTabs(prev, groups));
  }, [tabs, groups, tabsRestored, groupTabsByProject]);
  const selectedProjectTerminals = useMemo(() => {
    const key = selectedProject ? runtimeProjectKey(selectedProject) : null;
    return projectTerminals(tabs, groups, hostsSnap, closingTabIds, localAgentStatuses).filter(row => row.projectKey === key);
  }, [tabs, groups, hostsSnap, closingTabIds, localAgentStatuses, selectedProject]);

  // ── Remote Tabs mirror each Host's `terminals` list (ADR-0001) ──────
  // Buffered until the restore of open_tabs + cache has committed (amendment 21); then the
  // latest list per Host is applied. Lists already applied are skipped by identity.
  const appliedLiveRef = useRef<Record<string, TerminalInfo[]>>({});
  // A close the Host rejected for good restores the Tab: forget the applied list so the next
  // pass re-adds it, and show the error.
  const [reconcileTick, setReconcileTick] = useState(0);
  useEffect(() => remoteTerminals.onCloseFailed(f => {
    delete appliedLiveRef.current[f.host];
    setReconcileTick(n => n + 1);
    showNotice(f.error);
  }), [showNotice]);
  // xshell#41: the Host answered an open with the Terminal that already runs its agent
  // session. The pending Tab gives way to that Terminal's Tab, which the user lands on if
  // they were looking at the pending one: now, or once the Host lists it.
  const focusWhenListedRef = useRef<string | null>(null);
  // Adoption can precede the owner's first list. Do not prune its transferred choice
  // against an older list until that owner has actually been observed.
  const adoptedPanelsRef = useRef(new Map<HostId, Set<string>>());
  useEffect(() => remoteTerminals.onAdopted(a => {
    if (!registry.getSnapshot().live[registry.resolveAlias(a.host)]?.some(info => info.terminal === a.to)) {
      const awaiting = adoptedPanelsRef.current.get(a.host) ?? new Set<string>();
      awaiting.add(a.to);
      adoptedPanelsRef.current.set(a.host, awaiting);
    }
    updateRightPanels(adoptRightPanel(rightPanelsRef.current, a.host, a.from, a.to));
    const r = adoptTab({ tabs: tabsRef.current, groups: groupsRef.current, activeLeafByGroup: activeLeafByGroupRef.current }, activeTabIdRef.current, a.from, a.to);
    remoteTerminals.forget(a.from);
    const removed = r.removed;
    if (removed.length) {
      for (const id of removed) metaSync.forget(id);
      setTabs(prev => prev.filter(t => !removed.includes(t.id)));
      setGroups(prev => applyGroupRemovals(prev, removed));
      setActiveLeafByGroup(prev => applyFocusRemovals(prev, applyGroupRemovals(groupsRef.current, removed), removed));
    }
    if (r.focus) applyFocus(r.focus);
    if (r.focusWhenListed) focusWhenListedRef.current = r.focusWhenListed;
  }), [applyFocus, updateRightPanels]);
  useEffect(() => {
    const want = focusWhenListedRef.current;
    if (!want) return;
    const t = tabs.find(x => x.id === remoteTabId(want));
    if (!t) return;
    focusWhenListedRef.current = null;
    applyFocus(focusOf(t));
  }, [tabs, applyFocus]);
  // The user went elsewhere meanwhile: never pull them back.
  useEffect(() => { if (!keepsFocusWhenListed(activeTabId)) focusWhenListedRef.current = null; }, [activeTabId]);
  // Startup Parameters (#141, P-15): every parameter seen on any Terminal this Desktop knows
  // (live lists, and the retained lists of offline Hosts) joins its agent's offered list.
  useEffect(() => { if (tabsRestored) offeredParameters.seen(heldByAgent(knownTerminalLists(hostsSnap))); }, [tabsRestored, hostsSnap.live]); // eslint-disable-line react-hooks/exhaustive-deps
  // Pending closes follow the Hosts: a machine that left the Ring gets none (its Terminal is
  // forgotten), a Host that became available gets its close.
  useEffect(() => { if (tabsRestored) settlePendingCloses(); }, [tabsRestored, hostsSnap]);
  useEffect(() => {
    if (!tabsRestored) return;
    const hosts = remoteHosts(hostsSnap).filter(h => hostsSnap.live[h.id] == null).map(h => h.id);
    const cached = restorableTabs({ saved: [], hosts, localDaemon: false, cached: h => cache.terminals(h), closing: uuid => remoteTerminals.isClosing(uuid) });
    const ids = new Set(tabsRef.current.map(t => t.id));
    const added = cached.filter(t => !ids.has(t.id));
    if (!added.length) return;
    const restored = restoreGroups([...tabsRef.current, ...added], durableGroupsRef.current);
    const recover = restored.groups.filter(g => !groupsRef.current.some(current => current.id === g.id)
      && collectLeafIds(g.layout).every(id => { const tab = tabsRef.current.find(t => t.id === id); return !tab?.groupId || tab.groupId === g.id; }));
    const recovered = new Map(recover.flatMap(g => collectLeafIds(g.layout).map(id => [id, g.id] as const)));
    // Late identity corroboration may restore a saved split, but cannot overwrite a
    // current user's group membership or the layout of an already mounted group.
    setTabs(prev => [...prev.map(t => !t.groupId && recovered.has(t.id) ? { ...t, groupId: recovered.get(t.id) } : t),
      ...added.map(t => ({ ...t, groupId: recovered.get(t.id) }))]);
    setGroups(prev => [...prev, ...recover.filter(g => !prev.some(p => p.id === g.id))]);
  }, [tabsRestored, hostsSnap.available]);
  useEffect(() => {
    if (!tabsRestored) return;
    const fresh: [HostId, TerminalInfo[]][] = []; // by wire id ("local" included)
    for (const [host, list] of Object.entries(hostsSnap.live)) {
      if (!list || !registry.isAvailable(host) || registry.resolveAlias(host) !== host || appliedLiveRef.current[host] === list) continue;
      appliedLiveRef.current[host] = list;
      cache.putTerminals(host, list);
      metaSync.observe(host, list, tabsRef.current);
      fresh.push([host, list]);
    }
    if (fresh.length === 0) return;
    if (rightPanelsLoaded) {
      let next = rightPanelsRef.current;
      for (const [host, list] of fresh) {
        const awaiting = adoptedPanelsRef.current.get(host);
        for (const info of list) awaiting?.delete(info.terminal);
        if (awaiting?.size === 0) adoptedPanelsRef.current.delete(host);
        next = pruneRightPanels(next, host, list.map(i => i.terminal), new Set([...pendingUuids(), ...(awaiting ?? [])]));
        updateCompletionSeen(pruneCompletionSeen(completionSeenRef.current, host, list.map(i => i.terminal)));
      }
      updateRightPanels(next);
    }
    // Every Host's delta in one transaction (tabs, groups and focus together).
    const identityTabs = tabsRef.current.map(t => {
      const host = daemonHost(t);
      const identity = host && t.terminal ? remoteTerminals.identityHost(t.terminal, host) : host;
      return identity && identity !== host ? { ...t, host: identity } : t;
    });
    const r = reconcileHosts(identityTabs, listsForReconcile(fresh), {
      pending: pendingUuids(),
      isDirty: (id, f) => metaSync.isDirty(id, f),
      isClosing: (uuid) => remoteTerminals.isClosing(uuid),
    });
    for (const uuid of r.confirmed) if (pendingOpens.get(uuid)?.state === "sent") pendingOpens.delete(uuid);
    // Terminals the Host stopped listing while their close was pending are done.
    for (const [host, list] of fresh) remoteTerminals.forgetUnlisted(host, list.map(i => i.terminal));
    if (r.deltas.length === 0) return;
    for (const id of r.removed) {
      const t = tabsRef.current.find(x => x.id === id);
      // Not a Terminal being closed: its pending close stays until the Host's list drops it.
      if (t?.terminal) remoteTerminals.forgetRemoved(t.terminal);
      metaSync.forget(id);
    }
    setTabs(prev => applyTabDeltas(prev, r.deltas));
    if (r.removed.length) {
      const removed = r.removed;
      setGroups(prev => applyGroupRemovals(prev, removed));
      // Amendment 22: focus moves to a leaf that survives every Host's removals.
      setActiveLeafByGroup(prev => applyFocusRemovals(prev, applyGroupRemovals(groupsRef.current, removed), removed));
      if (removed.includes(activeTabIdRef.current)) setActiveTabId("home");
    }
  }, [tabsRestored, hostsSnap.live, hostsSnap.available, reconcileTick, rightPanelsLoaded, updateRightPanels, updateCompletionSeen]);

  // Push local edits of remote Tabs (linked session id, title) to their Terminal's meta.
  // Only while the Host is usable; a failed call is retried once (amendment 17), one refused
  // by a frozen Daemon is kept and retried with backoff (B17).
  const [metaTick, setMetaTick] = useState(0);
  useEffect(() => {
    if (!tabsRestored) return;
    const ready = tabs.filter(t => { const h = daemonHost(t); return !!h && registry.isUsable(h); });
    if (ready.length === 0) return;
    for (const u of metaSync.takeUpdates(ready)) {
      const args: Record<string, unknown> = { host: u.host, terminal: u.terminal };
      if (u.sessionId !== undefined) args.sessionId = u.sessionId;
      if (u.meta) args.meta = u.meta;
      // Once settled, the Host's latest list is reconciled again: a list that arrived while
      // the update was in flight could not settle it (the Daemon may have linked the agent's
      // own session meanwhile, and refuses a guess of another one).
      const reconcileAgain = () => {
        delete appliedLiveRef.current[u.host];
        setReconcileTick(n => n + 1);
      };
      invoke("host_term_update", args)
        .then(() => { metaSync.settled(u, true); reconcileAgain(); })
        .catch((err) => {
          // A frozen Daemon keeps the edit and it is tried again with backoff (B17).
          metaSync.settled(u, false, err);
          reconcileAgain();
          const kept = metaSync.nextKeptIn();
          if (kept !== null) window.setTimeout(() => setMetaTick(n => n + 1), kept + 50);
          else if (metaSync.hasPending()) window.setTimeout(() => setMetaTick(n => n + 1), 2000);
        });
    }
    // A kept edit that was not due yet comes back on its own (a thaw publishes nothing).
    const due = metaSync.nextKeptIn();
    if (due === null) return;
    const timer = window.setTimeout(() => setMetaTick(n => n + 1), due + 50);
    return () => window.clearTimeout(timer);
  }, [tabs, tabsRestored, hostsSnap.status, metaTick]);

  // Dissolve a group when it has 0 or 1 leaves left; 1-leaf groups are pointless.
  useEffect(() => {
    const d = dissolveSmallGroups(tabs, groups, activeTabIdRef.current);
    if (!d) return;
    // On the latest Tabs: an order set in this same pass (xshell#124) is not undone.
    setTabs(prev => prev.map(t => t.groupId && d.dissolved.includes(t.groupId) ? { ...t, groupId: undefined } : t));
    setGroups(prev => prev.filter(g => !d.dissolved.includes(g.id)));
    // If the active entry was a dissolved group, switch to the remaining leaf (or home).
    if (d.activeTabId !== activeTabIdRef.current) setActiveTabId(d.activeTabId);
  }, [groups, tabs]);

  // Drop a tab into the current work area. If `targetTabId` is a standalone tab, a new
  // group is created containing both. If it's inside a group, the dragged tab is inserted.
  const performDrop = useCallback((draggedTabId: string, targetTabId: string, zone: DropZone) => {
    if (draggedTabId === targetTabId) return;
    const dragged = tabsRef.current.find(t => t.id === draggedTabId);
    const target = tabsRef.current.find(t => t.id === targetTabId);
    if (!dragged || !target) return;
    if (dragged.groupId) return; // Already in a group — not allowed to re-add without removing first.

    if (target.groupId) {
      // Insert into the target's existing group.
      const group = groupsRef.current.find(g => g.id === target.groupId);
      if (!group) return;
      if (countLeaves(group.layout) >= MAX_GROUP_LEAVES) return;
      const newLayout = insertLeaf(group.layout, targetTabId, draggedTabId, zone);
      setGroups(prev => prev.map(g => g.id === group.id ? { ...g, layout: newLayout } : g));
      setTabs(prev => prev.map(t => t.id === draggedTabId ? { ...t, groupId: group.id } : t));
      setActiveTabId(group.id);
      setActiveLeafByGroup(prev => ({ ...prev, [group.id]: draggedTabId }));
    } else {
      // Both tabs are standalone → create a new group with both.
      const id = `group-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
      const name = `Group ${groupCounterRef.current++}`;
      const direction: "col" | "row" = zone === "left" || zone === "right" ? "col" : "row";
      const draggedLeaf: LayoutNode = { kind: "leaf", tabId: draggedTabId };
      const targetLeaf: LayoutNode = { kind: "leaf", tabId: targetTabId };
      const children: [LayoutNode, LayoutNode] = zone === "left" || zone === "top"
        ? [draggedLeaf, targetLeaf]
        : [targetLeaf, draggedLeaf];
      const layout: LayoutNode = { kind: "split", direction, children, ratio: 0.5 };
      setGroups(prev => [...prev, { id, name, layout }]);
      setTabs(prev => prev.map(t => (t.id === draggedTabId || t.id === targetTabId) ? { ...t, groupId: id } : t));
      setActiveTabId(id);
      setActiveLeafByGroup(prev => ({ ...prev, [id]: draggedTabId }));
    }
  }, []);

  // Close a pane in a group — removes the underlying tab entirely (matches the
  // expectation that × closes that terminal, not just ejects it).
  const closePaneInGroup = useCallback((tabId: string) => {
    const tab = tabsRef.current.find(t => t.id === tabId);
    if (!tab?.groupId) return;
    const group = groupsRef.current.find(g => g.id === tab.groupId);
    if (!group) return;
    markClosing([tab]);
    const nextLayout = removeLeaf(group.layout, tabId);
    if (nextLayout) {
      setGroups(prev => prev.map(g => g.id === group.id ? { ...g, layout: nextLayout } : g));
      // If the closed pane was the focused leaf, advance focus to another surviving leaf.
      setActiveLeafByGroup(prev => {
        if (prev[group.id] !== tabId) return prev;
        const survivors = collectLeafIds(nextLayout).filter(id => id !== tabId);
        const next = { ...prev };
        if (survivors.length) next[group.id] = survivors[0];
        else delete next[group.id];
        return next;
      });
    } else {
      setGroups(prev => prev.filter(g => g.id !== group.id));
      setActiveLeafByGroup(prev => { const n = { ...prev }; delete n[group.id]; return n; });
    }
    forgetInProcessPanels(tabsRef.current.filter(t => t.id === tabId));
    setTabs(prev => prev.filter(t => t.id !== tabId));
  }, [forgetInProcessPanels]);

  // Adjust a split's ratio at the given path in the active group's layout tree.
  const updateGroupRatio = useCallback((groupId: string, path: number[], ratio: number) => {
    setGroups(prev => prev.map(g => {
      if (g.id !== groupId) return g;
      const next = setRatioAt(g.layout, path, ratio);
      return { ...g, layout: next };
    }));
  }, []);

  // ── Drag from tab bar → drop on a pane in the work area ───────
  // One pointerdown listener at the app level. It avoids touching useDragReorder so
  // intra-tab-bar reordering still works; once the pointer leaves the tab bar, we
  // enter split-drag mode and start painting drop zones over the pane under the cursor.
  useEffect(() => {
    let startTabId: string | null = null;
    let startX = 0, startY = 0;
    let dragging = false;

    // Find which leaf pane (and which zone of it) the pointer is over.
    const zoneAt = (x: number, y: number): { targetTabId: string | null; zone: DropZone | null } => {
      const area = workAreaRef.current;
      if (!area) return { targetTabId: null, zone: null };
      const areaRect = area.getBoundingClientRect();
      if (x < areaRect.left || x > areaRect.right || y < areaRect.top || y > areaRect.bottom) {
        return { targetTabId: null, zone: null };
      }
      // Pane-aware: if the active entry is a group, we want the specific pane the user
      // is over. Single-tab work areas carry a data-group-leaf on the wrapper.
      const hits = document.elementsFromPoint(x, y);
      let paneEl: HTMLElement | null = null;
      for (const el of hits) {
        const e = el as HTMLElement;
        if (e.dataset && e.dataset.groupLeaf) { paneEl = e; break; }
      }
      if (!paneEl) return { targetTabId: null, zone: null };
      const r = paneEl.getBoundingClientRect();
      const relX = (x - r.left) / r.width;
      const relY = (y - r.top) / r.height;
      // Split the pane into 4 triangles by its diagonals — every point inside the pane
      // falls into exactly one zone, so there's no dead middle.
      const dx = relX - 0.5;
      const dy = relY - 0.5;
      const zone: DropZone = Math.abs(dx) > Math.abs(dy)
        ? (dx < 0 ? "left" : "right")
        : (dy < 0 ? "top" : "bottom");
      return { targetTabId: paneEl.dataset.groupLeaf || null, zone };
    };

    const onDown = (e: PointerEvent) => {
      if (e.button !== 0) return;
      const tgt = e.target as HTMLElement | null;
      if (!tgt || tgt.closest(".tab-item-close")) return;
      const item = tgt.closest(".tab-item[data-drag-id]") as HTMLElement | null;
      if (!item) return;
      const id = item.getAttribute("data-drag-id");
      if (!id) return;
      startTabId = id;
      startX = e.clientX;
      startY = e.clientY;
      dragging = false;
    };
    const onMove = (e: PointerEvent) => {
      if (!startTabId) return;
      const dist = Math.hypot(e.clientX - startX, e.clientY - startY);
      if (!dragging && dist > 10) dragging = true;
      if (!dragging) return;
      const { targetTabId, zone } = zoneAt(e.clientX, e.clientY);
      // If the pointer is still inside the tab bar (no pane under it), let the intra-bar
      // reorder hook own the gesture — don't churn App state or show the split-drag ghost.
      // Return prev from the setters so React bails out (Object.is equality → no re-render).
      setDragOver(prev => {
        if (!prev && !targetTabId) return prev;
        return { tabId: startTabId!, targetTabId, zone };
      });
      setDragPos(prev => {
        if (!targetTabId && !prev) return prev;
        return { x: e.clientX, y: e.clientY };
      });
    };
    const onUp = (e: PointerEvent) => {
      if (startTabId && dragging) {
        const { targetTabId, zone } = zoneAt(e.clientX, e.clientY);
        if (targetTabId && zone) performDrop(startTabId, targetTabId, zone);
      }
      startTabId = null;
      dragging = false;
      setDragOver(null);
      setDragPos(null);
    };
    window.addEventListener("pointerdown", onDown, true);
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    window.addEventListener("pointercancel", onUp);
    return () => {
      window.removeEventListener("pointerdown", onDown, true);
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", onUp);
    };
  }, [performDrop]);

  // Sidebar only collapses via explicit user action (button in sidebar top, or chevron in TabBar).

  // Current project context: active terminal's project, or selected project on the project view.
  // Null on home (no context → hide + and dropdown).
  const contextProject: ProjectInfo | null = (() => {
    if (activeTabProjectPath && activeTabProjectKey) {
      return resolveTabProject(allProjects, activeTab);
    }
    if (selectedProject) return selectedProject;
    return null;
  })();

  const handleNewChatInActive = useCallback((agent?: AgentId) => {
    if (contextProject) handleNewChat(contextProject, agent);
  }, [contextProject, handleNewChat]);

  // The + button in the tab bar: always open a raw shell using the user's default shell,
  // cwd = context project (or home if none).
  const handleNewShellInContext = useCallback(() => {
    // A Remote Host never gets the Desktop's default shell: use its OS's default instead.
    const shell = defaultShellForHost(!!contextProject?.host, contextProject?.host ? registry.getStatus(contextProject.host)?.os : undefined, defaultShell);
    handleNewShell(contextProject, shell.id, shell.name);
  }, [contextProject, defaultShell, handleNewShell]);

  // Group-aware tab selection: a tab inside a group requires activating its group AND
  // marking that pane as the focused leaf. Standalone tabs and groups themselves fall
  // through to a plain setActiveTabId. Used by both the tab bar and the search dialog.
  const handleSelectTab = useCallback((id: string) => {
    const tab = tabsRef.current.find(t => t.id === id);
    if (tab?.groupId) {
      setActiveTabId(tab.groupId);
      setActiveLeafByGroup(prev => ({ ...prev, [tab.groupId!]: id }));
    } else {
      setActiveTabId(id);
    }
  }, []);

  return (
    <div className={`app-layout ${sidebarCollapsed ? "sidebar-collapsed" : ""}`}>
      {/* Boot splash — full-window, screen-centered, drawn above everything (incl. the sidebar)
          so it isn't offset by the layout while the app loads. */}
      {initialLoading && (
        <div className="app-loading-overlay">
          <div className="spinner" />
          <span>Loading...</span>
        </div>
      )}
      <TabBar onAgentAccess={openAgentAccess} modalOpen={!!agentAccessState.dialog} onSaveInProcessTitle={saveInProcessTitle} onDialogOpenChange={setTabDialogOpen} completionSeen={completionSeen} viewingIds={viewingIds} groupTabsByProject={groupTabsByProject} tabs={tabs} entries={entries} onRenameGroup={(id, name) => setGroups(prev => prev.map(g => g.id === id ? { ...g, name } : g))} closingTabIds={closingTabIds} activeTabId={activeTabId} selectedProject={selectedProject} hoveredProjectKey={hoveredProjectKey} linkedProjectKey={activeTabProjectKey} activeTabProject={contextProject} openSessionIds={new Set(tabs.map(sessionKeyOfTab).filter(Boolean) as string[])} projectIcons={projectIcons} pinnedProjects={userProjects} sidebarCollapsed={sidebarCollapsed} defaultShell={defaultShell} installedAgents={installedAgentsFor(contextProject?.host)} updateAvailable={desktopUpdateAvailable} onExpandSidebar={() => setSidebarCollapsed(false)} onSelectTab={handleSelectTab} onCloseTab={handleCloseTab} onReorderTabs={handleReorderTabs} onNewChat={handleNewChat} onNewChatInActive={handleNewChatInActive} onNewShellInContext={handleNewShellInContext} onOpenSession={handleOpenSession} onNewShell={handleNewShell} onGoHome={handleGoHome} onOpenSettings={() => setActiveTabId("settings")} onToggleSidebar={() => setSidebarCollapsed(c => !c)} />
      <div className="app-body">
      <Sidebar projects={userProjects} projectIcons={projectIcons} selectedProject={selectedProject} activeCountByProject={activeCountByProject} asksByProject={asksByProjectMap} sidebarLayout={sidebarLayout} onLayoutChange={persistSidebarLayout} onSelectProject={handleSelectProject} onGoHome={handleGoHome} onRemoveProject={handleRemoveProject} onEditProject={(k) => setEditingProjectKey(k)} onHoverProject={setHoveredProjectKey} onOpenSettings={() => setActiveTabId("settings")} onAddProject={() => setShowProjectPicker(true)} onCollapse={() => setSidebarCollapsed(true)} activeTabId={activeTabId} linkedProjectKey={activeTabProjectKey} showRateLimit={showRateLimitInSidebar} showRateLimitCodex={showRateLimitInSidebarCodex} updateAvailable={desktopUpdateAvailable} />
      <div className="main-content">
        <HostUpdateConfirmation />
        {/* One fixed bottom-right column over the content (Update Notices and Terminal notices): never changes the work area's size. */}
        <NoticeCorner><UpdateNotices /></NoticeCorner>
        {/* Settings view — hidden unless activeTabId === 'settings' */}
        <div style={{ display: showSettings ? "flex" : "none", flex: 1, overflow: "hidden" }}>
          <SettingsView groupTabsByProject={groupTabsByProject} onSetGroupTabsByProject={persistGroupTabsByProject} onSaveHosts={async list => { await persistHosts(list); }} onRemoveHost={handleRemoveHost} onHostAddedToRing={moveHostToRing} ringStays={ringStays} ringArrival={ringArrival} onRingArrivalConsumed={consumeRingArrival} theme={theme} onSetTheme={persistTheme} defaultAgent={defaultAgent} onSetDefaultAgent={persistDefaultAgent} gitLazyPolling={gitLazyPolling} onSetGitLazyPolling={persistGitLazyPolling} gitChangesTree={gitChangesTree} onSetGitChangesTree={persistGitChangesTree} fileExplorerOnStart={fileExplorerOnStart} onSetFileExplorerOnStart={persistFileExplorerOnStart} contextTreeEnabled={contextTreeEnabled} onSetContextTreeEnabled={persistContextTreeEnabled} terminalBgColor={terminalBgColor} onSetTerminalBgColor={persistTerminalBgColor} defaultTerminalFontSize={defaultTerminalFontSize} onSetDefaultTerminalFontSize={persistDefaultTerminalFontSize} alwaysOnTop={alwaysOnTop} onSetAlwaysOnTop={persistAlwaysOnTop} defaultShell={defaultShell} onSetDefaultShell={persistDefaultShell} fullscreenRendering={fullscreenRendering} onSetFullscreenRendering={persistFullscreenRendering} forceSyncOutput={forceSyncOutput} onSetForceSyncOutput={persistForceSyncOutput} webglRendering={webglRendering} onSetWebglRendering={persistWebglRendering} terminalFontWeight={terminalFontWeight} onSetTerminalFontWeight={persistTerminalFontWeight} eagerInitTabs={eagerInitTabs} onSetEagerInitTabs={persistEagerInitTabs} showRateLimitInSidebar={showRateLimitInSidebar} onSetShowRateLimitInSidebar={persistShowRateLimitInSidebar} showSessionRowMetrics={showSessionRowMetrics} onSetShowSessionRowMetrics={persistShowSessionRowMetrics} showSessionRowMetricsCodex={showSessionRowMetricsCodex} onSetShowSessionRowMetricsCodex={persistShowSessionRowMetricsCodex} showSessionRowMetricsOpencode={showSessionRowMetricsOpencode} onSetShowSessionRowMetricsOpencode={persistShowSessionRowMetricsOpencode} showRateLimitInSidebarCodex={showRateLimitInSidebarCodex} onSetShowRateLimitInSidebarCodex={persistShowRateLimitInSidebarCodex} showTerminalHeaderStats={showTerminalHeaderStats} onSetShowTerminalHeaderStats={persistShowTerminalHeaderStats} showProjectStatsChart={showProjectStatsChart} onSetShowProjectStatsChart={persistShowProjectStatsChart} visible={showSettings} onOpenRingSetup={openRingSetup} />
        </div>
        {/* The Ring setup screen — mounted only while shown */}
        <div style={{ display: showRingSetup ? "flex" : "none", flex: 1, overflow: "auto" }}>
          {showRingSetup && <RingSetup key={ringSetup.key} variant={ringSetup.variant} initial={ringSetup.initial} onClose={closeRingSetup} onDone={ringSetupDone} />}
        </div>
        {/* Home view — hidden when a terminal tab is active */}
        <div style={{ display: showHome ? "flex" : "none", flex: 1, overflow: "hidden" }}>
          <HomeView projectTerminals={selectedProjectTerminals} onFocusTerminal={handleSelectTab} accessUnavailableOf={accessUnavailableOf} onAgentAccess={openAgentAccessById} contextTreeEnabled={contextTreeEnabled} showSessionRowMetrics={showSessionRowMetrics} showSessionRowMetricsCodex={showSessionRowMetricsCodex} showSessionRowMetricsOpencode={showSessionRowMetricsOpencode} showProjectStatsChart={showProjectStatsChart} projects={userProjects} allProjects={allProjects} activeCountByProject={activeCountByProject} selectedProject={selectedProject} projectIcons={projectIcons} recentSessions={recentSessions} projectSessions={projectSessions} projectSessionsStale={projectSessionsStale || (!!selectedProject?.host && !registry.isUsable(selectedProject.host))} openSessionIds={new Set(tabs.map(sessionKeyOfTab).filter(Boolean) as string[])} sessionGroupName={(() => {
            const map: Record<string, string> = {};
            for (const t of tabs) {
              const sk = sessionKeyOfTab(t);
              if (sk && t.groupId) {
                const g = groups.find(gr => gr.id === t.groupId);
                if (g) map[sk] = g.name;
              }
            }
            return map;
          })()} loading={initialLoading} sessionsLoading={sessionsLoading} projectStatsView={projectStatsView} onChangeProjectStatsView={persistProjectStatsView} onOpenSession={handleOpenSession} onOpenSessionBackground={handleOpenSessionBackground} onSelectProject={handleSelectProject} onNewChat={handleNewChat} onAddProject={() => setShowProjectPicker(true)} onRemoveProject={handleRemoveProject} onEditProject={(k) => setEditingProjectKey(k)} onSaveFolders={handleSaveFolders} />
        </div>
        {/* Work area — shows the active entry (either a single tab or a group's split layout).
            Terminal DOM hosts (created imperatively below) are physically reparented into
            the relevant slots on each layout change; the TerminalTab React instance stays
            alive throughout, so its xterm + PTY are never re-spawned. */}
        <div ref={workAreaRef} className="work-area" style={{ display: showSettings || showHome || showRingSetup ? "none" : "flex", flex: 1, overflow: "hidden", position: "relative" }}>
          {/* Standalone tabs render a bare slot (no React-level TerminalTab here). */}
          {tabs.filter(t => !t.groupId).map(tab => (
            <div key={tab.id} data-group-leaf={tab.id} className="work-pane" style={{ display: tab.id === activeTabId ? "flex" : "none" }}>
              <div className="terminal-slot" data-terminal-slot={tab.id} />
            </div>
          ))}
          {/* Group panes — the GroupView also renders slot divs for its leaves. */}
          {groups.map(g => {
            const isActive = g.id === activeTabId;
            const activeLeafId = activeLeafByGroup[g.id] || collectLeafIds(g.layout)[0] || null;
            return (
              <div key={g.id} className="work-pane" style={{ display: isActive ? "flex" : "none" }}>
                <GroupView
                  layout={g.layout}
                  activeLeafId={activeLeafId}
                  onFocusLeaf={(tabId) => setActiveLeafByGroup(prev => ({ ...prev, [g.id]: tabId }))}
                  onClosePane={closePaneInGroup}
                  onRatioChange={(path, ratio) => updateGroupRatio(g.id, path, ratio)}
                />
              </div>
            );
          })}
          {dragOver && dragOver.targetTabId && dragOver.zone && (
            <DropZoneOverlay targetTabId={dragOver.targetTabId} zone={dragOver.zone} />
          )}
        </div>

        {/* Floating drag ghost — a small pill with the dragged tab's label that follows the
            cursor while the user is dragging a tab into the work area. */}
        {dragOver && dragPos && (() => {
          const t = tabs.find(x => x.id === dragOver.tabId);
          if (!t) return null;
          const label = t.title || t.projectName || "Tab";
          return (
            <div className="tab-drag-ghost" style={{ top: dragPos.y + 12, left: dragPos.x + 14 }}>
              <span className="tab-drag-ghost-dot" />
              <span className="tab-drag-ghost-label">{label}</span>
              {t.projectName && <span className="tab-drag-ghost-sub">{t.projectName}</span>}
            </div>
          );
        })()}

        {/* Hidden parking area for terminal hosts that currently have no visible slot
            (inactive tabs, groups in the background). Keeps the React tree stable. */}
        <div ref={parkingRef} style={{ display: "none" }} aria-hidden />

        {/* Portal each TerminalTab into its stable DOM host. Because the host is a plain
            DOM node (not managed by React's child reconciliation for the work area),
            we can appendChild it into whichever slot corresponds to its current layout
            position without triggering an unmount — the xterm and PTY keep running. */}
        {tabs.map(tab => {
          const host = ensureHost(tab.id);
          // Look up the encoded claude-projects dir name for this tab's project so the
          // TerminalTab can pull cost/context stats. Empty string when the project hasn't
          // been seen by claude yet — TerminalTab handles that by hiding the stats strip.
          const tabKey = keyOfTab(tab);
          const encodedName = tabKey
            ? (allProjects.find(p => sameKey(keyOf(p), tabKey))?.encoded_name || "")
            : "";
          // The third arg is the portal's key — without it, this array reconciles by index,
          // so reordering tabs shuffles which host each portal targets and React remounts
          // the subtree (which kills the PTY in TerminalTab's cleanup). Keying by tab.id
          // makes a reorder a pure move — the TerminalTab instance, xterm, and PTY survive.
          const wireHost = daemonHost(tab);
          const observedCompletionId = wireHost ? hostsSnap.live[registry.resolveAlias(wireHost)]?.find(i => i.terminal === tab.terminal)?.completionAttention?.completionId : undefined;
          return createPortal(
            <TerminalTab onCloseDeparted={closeDepartedTab} tab={tab} onScreen={visibleIds.has(tab.id)} observedCompletionId={observedCompletionId} windowForeground={desktopForeground} isActive={tab.id === activeTabId || (!!tab.groupId && tab.groupId === activeTabId && activeLeafByGroup[tab.groupId] === tab.id)} gitLazyPolling={gitLazyPolling} gitChangesTree={gitChangesTree} rightPanel={rightPanels[rightPanelKey(tab)] ?? defaultRightPanel(tab, fileExplorerOnStart)} onRightPanelChange={panel => changeRightPanel(tab, panel)} terminalBgColor={terminalBgColor} defaultFontSize={defaultTerminalFontSize} defaultShellId={defaultShell} fullscreenRendering={fullscreenRendering} forceSyncOutput={forceSyncOutput} webglRendering={webglRendering} terminalFontWeight={terminalFontWeight} eagerInit={eagerInitTabs} theme={theme} projectEncodedName={encodedName} showTerminalHeaderStats={showTerminalHeaderStats} onBranchSwitch={handleSwitchTabToBranch} onSkipPermissionsChange={handleSkipPermissionsChange} />,
            host,
            tab.id,
          );
        })}
      </div>
      </div>
      {showProjectPicker && <ProjectPicker allProjects={allProjects} savedPaths={savedPaths} onToggle={handleToggleProject} onBrowse={() => { handleBrowseFolder(); setShowProjectPicker(false); }} onClose={() => setShowProjectPicker(false)} onRefresh={async () => { const result = await loadHostProjects(); if (result) setAllProjects(result.projects); }} onAddRemotePath={handleAddRemotePath} />}
      {agentPickerProject && <AgentPickerDialog project={agentPickerProject} hostName={agentPickerProject.host ? registry.hostName(agentPickerProject.host) : undefined} agents={AGENT_IDS.filter(a => installedAgentsFor(agentPickerProject.host)[a])} onPick={(agent) => { const p = agentPickerProject; setAgentPickerProject(null); handleNewChat(p, agent); }} onShell={() => {
        const project = agentPickerProject;
        setAgentPickerProject(null);
        const shell = defaultShellForHost(!!project.host, project.host ? registry.getStatus(project.host)?.os : undefined, defaultShell);
        handleNewShell(project, shell.id, shell.name);
      }} onClose={() => setAgentPickerProject(null)} onOpenSettings={() => { setAgentPickerProject(null); setActiveTabId("settings"); }} />}
      {editingProjectKey && (() => {
        const proj = allProjects.find(p => sameKey(keyOf(p), editingProjectKey)) || userProjects.find(p => sameKey(keyOf(p), editingProjectKey));
        if (!proj) { setEditingProjectKey(null); return null; }
        const settings = lookupProjectValue(projectIcons, editingProjectKey) || {};
        return <ProjectEditorDialog project={proj} settings={settings} onSave={(s) => handleSaveProjectSettings(editingProjectKey, s)} onClose={() => setEditingProjectKey(null)} />;
      })()}
      {showRemovedNotice && <RingRemovedNotice onJoin={() => openRingSetup("join")} onDismiss={() => setRemovedDismissedAt(removedAt)} />}
      {agentAccessState.dialog && agentAccessTab && <AgentAccessDialog dialog={agentAccessState.dialog} tab={agentAccessTab} tabs={accessTabsRef.current} snap={hostsSnap} controller={agentAccess} returnFocus={accessReturnRef.current} cross={accessCross} />}
      <AppNotice notice={notice} onDismiss={dismissNotice} />
      <QuitPrompt />
      <LocalFailedView info={local.info} retry={local.retry} />
    </div>
  );
}
