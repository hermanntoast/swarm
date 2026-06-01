// SPDX-License-Identifier: GPL-3.0-or-later
import { create } from "zustand";
import { api } from "./lib/ipc";
import { makeGitApi } from "./lib/git";
import { makeGhApi } from "./lib/gh";
import {
  type Dir,
  type Layout,
  leaf,
  leaves,
  removeLeaf,
  replaceLeaf,
  setRatio as setRatioIn,
  splitId,
} from "./lib/layout";
import { loadSnap, saveSnap } from "./lib/persist";
import { confirmDialog } from "./lib/dialog";
import { notifyOS } from "./lib/notify";
import { updater } from "./lib/updater";
import type {
  AgentDef,
  DiffStatsInfo,
  FileChange,
  Location,
  PrSummary,
  PtyHandle,
  RemoteContext,
  RepoInfo,
} from "./lib/types";

export interface Pane {
  paneId: string;
  workspaceId: string;
  tabId: string;
  // Sealed handle to the live PTY: { id, token }. `null` when no PTY backs the
  // pane yet (initial spawn pending, or a hydrate that couldn't reattach).
  // Every mutating PTY call goes through this; the token rotates on `ptyReattach`.
  pty: PtyHandle | null;
  title: string;
  agentId: string;
  command: string;
  args: string[];
  cwd: string;
  attention: boolean;
  sessionId?: string;
  env: [string, string][];
}

export interface Tab {
  id: string;
  layout: Layout;
  activeLeaf: string;
}

// The inspector views. Terminals are no longer a panel — they're the content
// (tabs in the TopBar); the inspector is independent of the editor and stays
// put while you work, instead of snapping back to a terminal list.
export type Panel = "scm" | "prs" | "notifications" | "history";

type Editor =
  | { type: "terminal" }
  | { type: "diff"; file: string; staged: boolean }
  | { type: "pr"; pr: PrSummary }
  | { type: "commit"; oid: string };

export interface Workspace {
  id: string;
  repo: RepoInfo;
  // User-set display name override. When unset the repo's folder name is shown
  // (`name ?? repo.name`). We don't mutate `repo.name` so the original is kept
  // for re-resolution; an empty rename clears the override back to the repo name.
  name?: string;
  panel: Panel;
  editor: Editor;
  tabs: Tab[];
  activeTab: string | null;
  commitMsg: string;
  changes: FileChange[];
  diffStats: DiffStatsInfo | null;
  prs: PrSummary[];
  ghLogin: string | null;
}

export interface Notif {
  id: string;
  workspaceId: string;
  paneId: string;
  title: string;
  body: string;
  ts: number;
  // Where the notification text came from: an untrusted OSC sequence emitted by
  // a program in the terminal ("terminal"), or an agent's Stop hook ("agent").
  // The UI labels terminal-sourced notifications and never acts on their body.
  source: "terminal" | "agent";
  // Unread until you focus the pane it came from (or click it in the panel).
  // Read notifications stay in the history list — only the unread *count* (the
  // Bell badge) clears, so re-focusing a terminal silences it without erasing it.
  read: boolean;
}

// Self-update lifecycle. `progress` is 0..1, meaningful only while downloading.
interface UpdateState {
  status: "idle" | "available" | "downloading" | "ready" | "error";
  version?: string;
  notes?: string;
  progress: number;
}

let seq = 0;
const uid = (p: string) => `${p}-${Date.now()}-${seq++}`;

// `gh` availability and the logged-in user are global (one CLI, one account), so
// resolve each once and share across every workspace instead of spawning `gh`
// per workspace on hydrate/add.
let ghAvailableCache: Promise<boolean> | null = null;
const ghAvailableOnce = () => (ghAvailableCache ??= api.ghAvailable());
let ghLoginCache: Promise<string | null> | null = null;
const ghLoginOnce = () => (ghLoginCache ??= api.ghLogin());

// Short-lived PR-list cache keyed by repo path: a `gh pr list` is slow, and the
// list rarely changes between a workspace switch and a panel open.
const PR_TTL_MS = 15_000;
const prCache = new Map<string, { ts: number; prs: PrSummary[] }>();

/// Test-only: drop the process-lifetime gh/PR caches so each test sees its own
/// mocked backend responses. Not used by the app.
export function __resetNetworkCaches() {
  ghAvailableCache = null;
  ghLoginCache = null;
  prCache.clear();
}

// Redirect Claude Code's notifications into our terminal: disable its built-in
// (desktop) channel, and make the Stop hook emit an OSC 777 our parser catches.
// So notifications fire on turn-completion only — never on startup or the bell.
// Our Claude Stop hook tags its OSC 777 with this sentinel title (see
// notify_helper.rs). On a Claude pane we accept only notifications carrying it,
// dropping Claude Code's *own* terminal notifications so a turn notifies once.
export const CLAUDE_NOTIF_SENTINEL = "swarm-claude";

function claudeSettings(bin: string): string {
  return JSON.stringify({
    preferredNotifChannel: "notifications_disabled",
    hooks: {
      // Turn-complete (Claude finished responding to the user). OSC 777 with
      // our sentinel, written to the terminal via `terminalSequence`.
      Stop: [
        {
          matcher: "",
          hooks: [
            { type: "command", command: `"${bin}" --notify-helper claude-stop`, timeout: 10 },
          ],
        },
      ],
      // Mid-turn pauses Claude surfaces through its notification flow — the 60s
      // idle reminder ("Claude is waiting for your input"), subagent permission
      // prompts, MCP elicitation. Doesn't fire instantly for the top-level
      // `requiresUserInteraction` tools (those have their own UI flow); the
      // PreToolUse hook below covers them.
      Notification: [
        {
          matcher: "",
          hooks: [
            {
              type: "command",
              command: `"${bin}" --notify-helper claude-notification`,
              timeout: 10,
            },
          ],
        },
      ],
      // Instant notification for Claude's two `requiresUserInteraction` tools:
      // `AskUserQuestion` (multiple-choice prompt) and `ExitPlanMode` (plan-
      // approval prompt). The Notification hook would catch these only via the
      // idle reminder (~60s after Claude paused); PreToolUse fires the moment
      // Claude calls the tool, so the OS banner is immediate. The matcher is a
      // regex over the tool name (verified against Claude 2.1.153's hook
      // dispatcher — `matchQuery:H` where H is the tool name). These tools
      // bypass the standard permission flow (the `requiresUserInteraction +
      // behavior==="ask"` branch returns before `runHooks` runs), so they do
      // NOT also fire PermissionRequest — no double-fire.
      PreToolUse: [
        {
          matcher: "AskUserQuestion|ExitPlanMode",
          hooks: [
            {
              type: "command",
              command: `"${bin}" --notify-helper claude-pretool`,
              timeout: 10,
            },
          ],
        },
      ],
      // Instant notification for normal tool-permission prompts (Bash, Edit,
      // Write, …). Claude's own notification-channel path (`J8H` → `uc`)
      // is NOT taken for the main agent's in-terminal permission prompt —
      // it's the prompt itself. Without this hook the user only learns
      // they're being asked after the ~60s idle reminder. PermissionRequest
      // fires before the prompt appears, so the banner is immediate.
      PermissionRequest: [
        {
          matcher: "",
          hooks: [
            {
              type: "command",
              command: `"${bin}" --notify-helper claude-permission`,
              timeout: 10,
            },
          ],
        },
      ],
    },
  });
}

// Per-agent launch args: instrument Claude (session id + settings), and on
// restore use each agent's resume command. Other agents that emit OSC
// notifications are handled generically by the terminal parser.
function launchArgs(
  agent: AgentDef,
  sessionId: string | undefined,
  resume: boolean,
  bin: string,
): string[] {
  if (agent.id === "claude" && sessionId) {
    const base = resume ? ["--resume", sessionId] : ["--session-id", sessionId];
    return [...base, "--settings", claudeSettings(bin)];
  }
  const base = resume && agent.resume.length ? agent.resume : agent.args;
  // Aider has no hook config; it takes a completion command via launch flag.
  // No assistant text is passed, so the body is the "Turn complete" fallback.
  if (agent.id === "aider") {
    return [
      ...base,
      "--notifications",
      "--notifications-command",
      `"${bin}" --notify-helper event`,
    ];
  }
  return base;
}

interface State {
  workspaces: Workspace[];
  activeWorkspaceId: string | null;
  panes: Pane[];
  notifications: Notif[];
  agents: AgentDef[];
  ghAvailable: boolean;
  busy: boolean;
  error: string | null;
  hydrated: boolean;
  // Bumped by any HEAD-mutating git op (checkout/branch/reset/revert) so views
  // that cache git state out of band — the history graph — can re-fetch.
  gitNonce: number;
  sidebarVisible: boolean;
  // True below the compact breakpoint (<768px), where the inspector panel
  // overlays the workspace as a drawer instead of pushing it. Driven by a
  // matchMedia listener in App; components read it to switch layout mode.
  compact: boolean;
  // Whether the swarm window is the focused/foreground window. Drives whether a
  // background notification escalates to an OS banner (see onNotify). Default
  // true so the app behaves as "in front" until told otherwise.
  windowFocused: boolean;
  // Whether the window is in macOS fullscreen. In fullscreen the OS hides the
  // traffic lights, so the TopBar drops its left padding that normally clears
  // them (see TopBar) — otherwise the title floats with dead space on the left.
  fullscreen: boolean;
  // Absolute path to our own binary (from the backend), used to build agent
  // hooks that re-invoke `<swarmBin> --notify-helper …`. Resolved on hydrate.
  swarmBin: string | null;
  eventsDir: string | null;
  codexHome: string | null;
  // SERVER-side paths reported by each connected remote host at `remoteConnect`,
  // keyed by host. A remote workspace's panes derive their launch bin/env from
  // the host's entry here (see `launchCtx`) so the injected hooks/`--settings`
  // and `SWARM_EVENT_FILE`/`CODEX_HOME` point at the *daemon's* paths, not ours.
  remoteContexts: Record<string, RemoteContext>;
  update: UpdateState;

  persist(): void;
  hydrate(): Promise<void>;
  /// Raise the native folder picker (in Rust, so the registry stays the real
  /// security boundary) and adopt whatever the user picks as a new workspace.
  /// No-op when the user cancels the dialog.
  addWorkspace(): Promise<void>;
  /// Register + confirm a remote SSH host (Rust raises the native confirm; a
  /// cancel returns null and we abort silently), open the connection, and stash
  /// its SERVER-side context under `remoteContexts[host]`. The "Add Remote
  /// Project" modal calls this FIRST so it can browse the server's filesystem
  /// (via `remoteListDir`) before the workspace is created. Idempotent: an
  /// already-connected host returns its cached context without re-prompting.
  connectRemoteHost(host: string): Promise<RemoteContext | null>;
  /// Adopt a REMOTE (SSH) workspace at `path`. When the host is already
  /// connected (via `connectRemoteHost`), reuses that connection and context;
  /// otherwise registers + confirms + connects first. Creates a workspace whose
  /// `repo.location` is remote, with repo info fetched over the daemon.
  addRemoteWorkspace(host: string, path: string): Promise<void>;
  /// Raise the native folder picker for a *missing* workspace (one whose
  /// `repo.path` no longer exists on disk) and adopt the result in-place: the
  /// workspace keeps its id, name, tabs, and panes; only `repo` swaps. Lets
  /// the user repoint after a rename/move without losing the tab. No-op when
  /// the workspace isn't missing or the user cancels the picker.
  locateMissingWorkspace(id: string): Promise<void>;
  closeWorkspace(id: string): void;
  closeWorkspaceWithConfirm(id: string): Promise<void>;
  setActiveWorkspace(id: string): void;
  cycleWorkspace(dir: number): void;
  focusWorkspaceIndex(i: number): void;
  renameWorkspace(id: string, name: string): void;

  refreshStatus(wsId?: string): Promise<void>;
  /// Re-read repo info (branch name, originUrl, isRepo) and bump the gitNonce
  /// so views that cache git state (history graph) reload. Force-reloads the
  /// PR list when the repo now has an origin remote AND gh is available — this
  /// is the path that catches `gh repo create` (or any externally added remote)
  /// while the project is open in swarm. Called from the fs:changed handler
  /// whenever the watcher reports a change inside `.git/` (HEAD, refs, config).
  refreshRepoMeta(wsId: string): Promise<void>;
  setPanel(p: Panel): void;
  /// Dismiss the global error banner (Sidebar). The banner otherwise lingers
  /// until the next op clears `error`, so a one-off failure stays on screen.
  clearError(): void;
  toggleSidebar(): void;
  setCompact(v: boolean): void;
  setWindowFocused(v: boolean): void;
  setFullscreen(v: boolean): void;
  closeActivePane(): void;

  addPane(agent?: AgentDef, wsId?: string): void;
  splitActive(dir: Dir, agent?: AgentDef): void;
  removePane(paneId: string): void;
  selectPane(paneId: string): void;
  selectTab(tabId: string): void;
  setRatio(splitNodeId: string, ratio: number): void;
  bindPty(paneId: string, pty: PtyHandle): void;

  openDiff(file: string, staged: boolean): void;
  openPr(pr: PrSummary): void;
  openCommit(oid: string): void;
  showTerminal(): void;
  setCommitMsg(s: string): void;

  initRepo(wsId?: string): Promise<void>;
  stage(path: string): Promise<void>;
  unstage(path: string): Promise<void>;
  stageAll(): Promise<void>;
  unstageAll(): Promise<void>;
  commit(): Promise<void>;
  discardFiles(paths: string[]): Promise<void>;
  checkoutRef(name: string): Promise<void>;
  createBranchAt(name: string, start: string): Promise<void>;
  resetTo(oid: string, mode: "soft" | "mixed" | "hard"): Promise<void>;
  revertCommit(oid: string): Promise<void>;
  prCheckout(pr: PrSummary): Promise<void>;
  revealPath(path: string): Promise<void>;
  loadPrs(wsId?: string, force?: boolean): Promise<void>;

  closeOtherTabs(tabId: string): void;
  closeTabsToRight(tabId: string): void;

  onAttention(ptyId: string): void;
  onNotify(ptyId: string, title: string, body: string): void;
  onPaneNotify(paneId: string, body: string): void;
  onTitle(ptyId: string, title: string): void;
  dismissNotification(id: string): void;
  clearNotifications(): void;
  setNotificationRead(id: string, read: boolean): void;

  checkForUpdate(): Promise<void>;
  installUpdate(): Promise<void>;
  restartForUpdate(): Promise<void>;
}

export const useStore = create<State>((set, get) => {
  const active = () => get().workspaces.find((w) => w.id === get().activeWorkspaceId) ?? null;
  const patch = (id: string, p: Partial<Workspace>) =>
    set((s) => ({ workspaces: s.workspaces.map((w) => (w.id === id ? { ...w, ...p } : w)) }));
  const patchTab = (wsId: string, tabId: string, fn: (t: Tab) => Tab) =>
    set((s) => ({
      workspaces: s.workspaces.map((w) =>
        w.id === wsId ? { ...w, tabs: w.tabs.map((t) => (t.id === tabId ? fn(t) : t)) } : w,
      ),
    }));
  // Focusing a pane both clears its attention dot and marks its notifications
  // read — they stay in the history list, but the unread Bell badge drops. So
  // "re-focus the terminal it came from" silences the notification without
  // erasing it.
  const clearAttn = (predicate: (p: Pane) => boolean) =>
    set((s) => {
      const focusedPaneIds = new Set(s.panes.filter(predicate).map((p) => p.paneId));
      return {
        panes: s.panes.map((p) => (predicate(p) ? { ...p, attention: false } : p)),
        notifications: s.notifications.map((n) =>
          focusedPaneIds.has(n.paneId) && !n.read ? { ...n, read: true } : n,
        ),
      };
    });
  // In compact mode the panel floats over the workspace as a drawer; once the
  // user picks something from it (a file/PR/commit), dismiss it so the chosen
  // view isn't hidden behind it. A no-op in regular mode (push layout).
  const closeDrawerIfCompact = () => {
    if (get().compact) set({ sidebarVisible: false });
  };

  // Run a git write-op against the active workspace with shared bookkeeping:
  // busy flag + error surfacing (mirrors `commit`), a status refresh, and — when
  // the op moved HEAD — a repo-info re-fetch (branch name) plus a `gitNonce` bump
  // so the history graph reloads. Errors are caught and shown, never thrown.
  const gitMutate = async (
    fn: (ws: Workspace) => Promise<void>,
    opts: { movedHead?: boolean } = {},
  ) => {
    const ws = active();
    if (!ws) return;
    set({ busy: true, error: null });
    try {
      await fn(ws);
      await get().refreshStatus(ws.id);
      if (opts.movedHead) {
        const info = await makeGitApi(ws.repo.location)
          .repoInfo(ws.repo.path)
          .catch(() => null);
        // Preserve the workspace's path/name/location (a remote daemon returns a
        // canonical path and no location) — re-read only the git metadata.
        if (info)
          patch(ws.id, {
            repo: { ...info, path: ws.repo.path, name: ws.repo.name, location: ws.repo.location },
          });
        set((s) => ({ gitNonce: s.gitNonce + 1 }));
      }
    } catch (e: any) {
      set({ error: e?.message ?? String(e) });
    } finally {
      set({ busy: false });
    }
  };

  const paneVisible = (pane: Pane) => {
    const ws = get().workspaces.find((w) => w.id === pane.workspaceId);
    return (
      !!ws &&
      ws.id === get().activeWorkspaceId &&
      pane.tabId === ws.activeTab &&
      ws.editor.type === "terminal"
    );
  };

  // "Looking at it" = the swarm window is in front AND this pane is the visible
  // one. Only then is a notification pointless. If the window is backgrounded
  // (another app, minimized, behind a window), you can't see even the visible
  // pane — so it still warrants an OS banner. Mirrors cmux's app-focus + active
  // -pane gate (our own implementation).
  const lookingAtPane = (pane: Pane) => get().windowFocused && paneVisible(pane);

  // Per-pane env: SWARM_EVENT_FILE wires the generic notification watcher;
  // CODEX_HOME redirects Codex onto our notify-enabled config.
  const paneEnv = (
    paneId: string,
    agentId: string,
    args: string[] | undefined,
    eventsDir: string | null,
    codexHome: string | null,
  ): [string, string][] => {
    const env: [string, string][] = [];
    if (eventsDir) env.push(["SWARM_EVENT_FILE", `${eventsDir}/${paneId}`]);
    // Stamp every PTY with its pane id so an agent's session-start hook can key
    // its capture record to this pane (enables cmux-style resume-on-restart, even
    // for an agent typed by hand into a shell). See src-tauri/agent_session.rs.
    env.push(["SWARM_PANE_ID", paneId]);
    // When swarm launches the agent it knows the exact argv — hand it over so the
    // capture is precise (values with spaces, e.g. the injected `--settings`,
    // survive), rather than relying on the process-scan fallback.
    if (agentId !== "shell" && args && args.length) {
      env.push(["SWARM_AGENT_ARGV_JSON", JSON.stringify(args)]);
    }
    if (agentId === "codex" && codexHome) env.push(["CODEX_HOME", codexHome]);
    return env;
  };

  // The bin/event/codex paths a pane's agent must be launched against. For a
  // LOCAL workspace these are the desktop's own resolved values (byte-identical
  // to before this existed). For a REMOTE workspace they are the SERVER paths
  // the host reported at connect (`remoteContexts[host]`) — so the agent's
  // hooks/`--settings` and env point at the daemon, not the desktop. Both
  // `addRemoteWorkspace` and hydrate populate `remoteContexts[host]` (via
  // `remoteConnect`) before any pane is built, so this is non-null in practice;
  // all-null is only the brief window before a connection is established.
  const launchCtx = (
    ws: Workspace,
  ): { swarmBin: string | null; eventsDir: string | null; codexHome: string | null } => {
    const loc = ws.repo.location;
    if (loc.kind === "remote") {
      const ctx = get().remoteContexts[loc.host];
      return {
        swarmBin: ctx?.swarmBin ?? null,
        eventsDir: ctx?.eventsDir ?? null,
        codexHome: ctx?.codexHome ?? null,
      };
    }
    return { swarmBin: get().swarmBin, eventsDir: get().eventsDir, codexHome: get().codexHome };
  };

  const makePane = (ws: Workspace, tabId: string, agent?: AgentDef): Pane => {
    const a = agent ?? get().agents.find((x) => x.id === "shell");
    const paneId = uid("pane");
    const agentId = a?.id ?? "shell";
    const sessionId = agentId === "claude" ? crypto.randomUUID() : undefined;
    const ctx = launchCtx(ws);
    const args = a ? launchArgs(a, sessionId, false, ctx.swarmBin ?? "swarm") : [];
    return {
      paneId,
      workspaceId: ws.id,
      tabId,
      pty: null,
      title: a?.name ?? "Shell",
      agentId,
      command: a?.command ?? "bash",
      args,
      cwd: ws.repo.path,
      attention: false,
      sessionId,
      env: paneEnv(paneId, agentId, args, ctx.eventsDir, ctx.codexHome),
    };
  };

  return {
    workspaces: [],
    activeWorkspaceId: null,
    panes: [],
    notifications: [],
    agents: [],
    ghAvailable: false,
    busy: false,
    error: null,
    gitNonce: 0,
    hydrated: false,
    sidebarVisible: true,
    compact: false,
    windowFocused: true,
    fullscreen: false,
    swarmBin: null,
    eventsDir: null,
    codexHome: null,
    remoteContexts: {},
    update: { status: "idle", progress: 0 },

    clearError() {
      set({ error: null });
    },

    toggleSidebar() {
      set((s) => ({ sidebarVisible: !s.sidebarVisible }));
    },

    setCompact(v) {
      if (get().compact !== v) set({ compact: v });
    },

    setFullscreen(v) {
      if (get().fullscreen !== v) set({ fullscreen: v });
    },

    setWindowFocused(v) {
      if (get().windowFocused === v) return;
      set({ windowFocused: v });
      // Regaining focus = you're now looking at the visible pane(s): clear their
      // attention + mark their notifications read, without needing a pane click.
      if (v) {
        const ws = active();
        if (ws && ws.editor.type === "terminal") {
          clearAttn((p) => p.workspaceId === ws.id && p.tabId === ws.activeTab);
        }
      }
    },

    cycleWorkspace(dir) {
      const { workspaces, activeWorkspaceId } = get();
      if (!workspaces.length) return;
      const i = workspaces.findIndex((w) => w.id === activeWorkspaceId);
      const next = workspaces[(i + dir + workspaces.length) % workspaces.length];
      get().setActiveWorkspace(next.id);
    },

    focusWorkspaceIndex(i) {
      const ws = get().workspaces[i - 1];
      if (ws) get().setActiveWorkspace(ws.id);
    },

    // Override the rail/tooltip display name. A blank (or repo-name-equal) value
    // clears the override so it falls back to the repo's folder name. Stored on
    // the workspace, not `repo`, so the canonical name is never lost.
    renameWorkspace(id, name) {
      const clean = name.trim();
      const ws = get().workspaces.find((w) => w.id === id);
      const next = !clean || clean === ws?.repo.name ? undefined : clean;
      patch(id, { name: next });
    },

    closeActivePane() {
      const ws = active();
      const tab = ws?.tabs.find((t) => t.id === ws.activeTab);
      if (tab) get().removePane(tab.activeLeaf);
    },

    persist() {
      if (!get().hydrated) return;
      const { workspaces, panes, activeWorkspaceId } = get();
      saveSnap({
        v: 2,
        activeWorkspaceId,
        workspaces: workspaces.map((w) => ({
          id: w.id,
          repoPath: w.repo.path,
          name: w.name,
          location: w.repo.location,
          panel: w.panel,
          activeTab: w.activeTab,
          tabs: w.tabs.map((t) => ({ id: t.id, layout: t.layout, activeLeaf: t.activeLeaf })),
          panes: panes
            .filter((p) => p.workspaceId === w.id)
            .map((p) => ({
              paneId: p.paneId,
              tabId: p.tabId,
              agentId: p.agentId,
              command: p.command,
              args: p.args,
              cwd: p.cwd,
              title: p.title,
              sessionId: p.sessionId,
            })),
        })),
      });
    },

    async hydrate() {
      try {
        const [agents, gh, eventsDir, swarmBin, live] = await Promise.all([
          api.listAgents(),
          ghAvailableOnce(),
          api.eventsDir().catch(() => null),
          api.swarmBin().catch(() => null),
          // PTYs that outlived a webview reload (the Rust process survives a
          // WebContent reload). Their panes reattach to the running agent below
          // instead of re-spawning — re-spawning would orphan the live PTY, whose
          // render thread then leaks frames into the webview and OOMs it.
          api.ptyLive().catch(() => [] as [string, string][]),
        ]);
        const livePty = new Map<string, string>(live);
        set({ agents, ghAvailable: gh, eventsDir, swarmBin });
        api
          .prepareCodexHome()
          .then((p) => set({ codexHome: p }))
          .catch(() => {});
        // Install completion-notification hooks for agents without an isolated
        // config (Gemini/Cursor/OpenCode/Amp). Best-effort, gated on PATH in Rust.
        api.installAgentHooks().catch(() => {});
        const snap = await loadSnap();
        if (snap?.workspaces.length) {
          const workspaces: Workspace[] = [];
          const panes: Pane[] = [];
          for (const sw of snap.workspaces) {
            let repo: RepoInfo;
            const location = sw.location ?? { kind: "local" };
            if (location.kind === "remote") {
              // A REMOTE workspace lives on the server, so the local
              // `repoInfoForRestore` can never resolve it — restore must reconnect
              // and ask the daemon. The host is already registered (it was confirmed
              // when the workspace was first added and persisted to remotes.json), so
              // we connect directly: re-raising the native confirm on every launch
              // would be hostile. Stash the returned context into `remoteContexts`
              // (mirroring `addRemoteWorkspace`) so this workspace's panes derive
              // their launch bin/env from the daemon's SERVER paths.
              const { host, path } = location;
              const base = path.split("/").filter(Boolean).pop();
              const name = sw.name ?? (base && base !== "~" ? base : host);
              try {
                const ctx = await api.remoteConnect(host);
                set((st) => ({ remoteContexts: { ...st.remoteContexts, [host]: ctx } }));
                const fetched = await makeGitApi(location)
                  .repoInfo(path)
                  .catch(() => null);
                // Keep our remote `location` + path-basename name (the wire shape
                // defaults `location` to local — see withLocation).
                repo = fetched
                  ? { ...fetched, path, name, location }
                  : { path, name, headBranch: null, location, isRepo: false, originUrl: null };
              } catch {
                // Host unreachable (or connect failed): keep the workspace as a
                // visible "offline" stub instead of silently dropping it, so the
                // user can see it's there and retry.
                repo = {
                  path,
                  name,
                  headBranch: null,
                  location,
                  isRepo: false,
                  originUrl: null,
                  missing: true,
                };
              }
            } else {
              try {
                // Trusted roots are now loaded Rust-side from `trusted-roots.json`
                // before this command runs (see `setup` + `WorkspaceRegistry::load_trusted`).
                // `repoInfoForRestore` returns null when the path no longer resolves
                // (renamed / moved / deleted) — we keep the workspace as a missing
                // stub so the sidebar can show Locate / Forget instead of silently
                // vanishing.
                const fetched = await api.repoInfoForRestore(sw.repoPath);
                repo = fetched ?? {
                  path: sw.repoPath,
                  name: sw.name ?? sw.repoPath.split("/").pop() ?? sw.repoPath,
                  headBranch: null,
                  location,
                  isRepo: false,
                  originUrl: null,
                  missing: true,
                };
              } catch {
                continue; // outside-root or other unrecoverable — drop this workspace
              }
            }
            workspaces.push({
              id: sw.id,
              repo,
              name: sw.name,
              // Migrate the retired "terminals" panel (and any unknown) to scm.
              panel:
                sw.panel === "scm" ||
                sw.panel === "prs" ||
                sw.panel === "notifications" ||
                sw.panel === "history"
                  ? sw.panel
                  : "scm",
              editor: { type: "terminal" },
              tabs: sw.tabs,
              activeTab: sw.activeTab,
              commitMsg: "",
              changes: [],
              diffStats: null,
              prs: [],
              ghLogin: null,
            });
            // Missing workspace: skip pane restore entirely. Pane cwds point at
            // the dead root, agent-sessions resume commands would `cd` into a
            // nonexistent dir, and the Workspace placeholder doesn't render the
            // tiling area anyway. Panes come back when the user runs Locate.
            if (repo.missing) continue;
            // The bin/event/codex paths every pane in this workspace launches
            // against. Local = the desktop's own values (byte-identical to
            // before remote support). Remote = the host's reported SERVER paths
            // — the remote branch above reconnected and stored them in
            // `remoteContexts[host]` before reaching here, so a restored remote
            // pane launches against the daemon (an offline host fell through to
            // the `missing` stub and was skipped above).
            const ctx = launchCtx({ repo } as Workspace);
            for (const sp of sw.panes) {
              // A live PTY for this pane means we're recovering from a webview
              // reload (not a fresh launch): bind the surviving PTY's handle to
              // the pane so Terminal.tsx reattaches to it (rotating the sealed
              // token in the process — the pre-reload page's token is dead).
              // Re-resuming would spawn a second agent and orphan the live PTY —
              // the leak that OOMs WebContent and causes the reload. The
              // persisted launch info is kept so a later in-app respawn works.
              // The fast `ptyLive` shape (pane_id, pty_id) is the optimisation
              // hint; we only round-trip to `ptyReattach` for panes that
              // actually have a surviving PTY.
              if (livePty.has(sp.paneId)) {
                panes.push({
                  paneId: sp.paneId,
                  workspaceId: sw.id,
                  tabId: sp.tabId,
                  // Reattach happens in Terminal.tsx once the pane mounts —
                  // store the live pty_id provisionally so the reaper sees it
                  // as kept, and Terminal.tsx swaps in the rotated handle.
                  pty: { id: livePty.get(sp.paneId)!, token: "" },
                  title: sp.title,
                  agentId: sp.agentId,
                  command: sp.command,
                  args: sp.args,
                  cwd: sp.cwd,
                  attention: false,
                  sessionId: sp.sessionId,
                  env: paneEnv(sp.paneId, sp.agentId, sp.args, ctx.eventsDir, ctx.codexHome),
                });
                continue;
              }
              // cmux-style restore: if an agent ran in this pane and its hook
              // captured a session (even a `claude --dangerously-skip-permissions`
              // typed into a shell), re-spawn its native resume command — the
              // session *and* the user's flags come back. Takes precedence over the
              // persisted pane kind (a shell pane that ran Claude restores as
              // Claude). Claude additionally keeps swarm's notification settings.
              // A remote pane's session was captured on the SERVER (by the
              // daemon's `swarm-remote --notify-helper session-start` hook), so
              // its resume lookup must route to the remote daemon — not the local
              // ~/.swarm. Same returned shape, so the rebuild below is identical.
              // A failed/absent remote lookup falls back to a fresh spawn, the
              // existing "no captured session" behaviour.
              const captured =
                repo.location.kind === "remote"
                  ? await api
                      .remoteAgentSessionResume(repo.location.host, sp.paneId)
                      .catch(() => null)
                  : await api.agentSessionResume(sp.paneId).catch(() => null);
              if (captured) {
                const a = agents.find((x) => x.id === captured.agent);
                const args =
                  captured.agent === "claude"
                    ? [...captured.args, "--settings", claudeSettings(ctx.swarmBin ?? "swarm")]
                    : captured.args;
                panes.push({
                  paneId: sp.paneId,
                  workspaceId: sw.id,
                  tabId: sp.tabId,
                  pty: null,
                  title: a?.name ?? sp.title,
                  agentId: captured.agent,
                  command: captured.command,
                  args,
                  cwd: captured.cwd || sp.cwd,
                  attention: false,
                  sessionId: captured.sessionId,
                  env: paneEnv(sp.paneId, captured.agent, args, ctx.eventsDir, ctx.codexHome),
                });
                continue;
              }
              // Relaunch resuming the same session. Claude only persists a
              // transcript after the first turn, so a session that was opened but
              // never used cannot be `--resume`d ("No conversation found with
              // session ID"). Check persistence first: resume when it exists,
              // otherwise start fresh reusing the same id (`--session-id`).
              const agent = agents.find((a) => a.id === sp.agentId);
              let resume = true;
              if (agent?.id === "claude") {
                resume = sp.sessionId ? await api.claudeSessionExists(sp.sessionId) : false;
              }
              const args = agent
                ? launchArgs(agent, sp.sessionId, resume, ctx.swarmBin ?? "swarm")
                : sp.args;
              panes.push({
                paneId: sp.paneId,
                workspaceId: sw.id,
                tabId: sp.tabId,
                pty: null,
                title: sp.title,
                agentId: sp.agentId,
                command: sp.command,
                args,
                cwd: sp.cwd,
                attention: false,
                sessionId: sp.sessionId,
                env: paneEnv(sp.paneId, sp.agentId, args, ctx.eventsDir, ctx.codexHome),
              });
            }
          }
          const activeWorkspaceId =
            workspaces.find((w) => w.id === snap.activeWorkspaceId)?.id ??
            workspaces[0]?.id ??
            null;
          // Reap PTYs orphaned by a reload — every live PTY we did NOT reattach to
          // (a closed pane, a workspace dropped above, or a duplicate for one pane).
          // Must run BEFORE `set` mounts the panes: panes about to re-spawn have no
          // PTY yet, so keeping only the reattached ids can't reap a fresh spawn.
          const keepPtyIds = panes.map((p) => p.pty?.id).filter((id): id is string => id != null);
          await api.ptyReap(keepPtyIds).catch(() => {});
          set({ workspaces, panes, activeWorkspaceId });
          for (const w of workspaces) {
            if (w.repo.missing) continue; // nothing to watch/refresh on a dead path
            // refreshStatus self-routes by location (local IPC vs remote daemon).
            // File-watching routes too: local → `watchWorktree`, remote → the
            // daemon over `remoteWatchWorktree` (its fs events re-emit as the same
            // `fs:changed`). loadPrs (GitHub) stays local-only.
            const isLocal = w.repo.location.kind === "local";
            if (isLocal) api.watchWorktree(w.id, w.repo.path).catch(() => {});
            else if (w.repo.location.kind === "remote")
              api.remoteWatchWorktree(w.repo.location.host, w.id, w.repo.path).catch(() => {});
            get().refreshStatus(w.id);
            if (gh && isLocal && w.repo.isRepo) {
              ghLoginOnce().then((l) => patch(w.id, { ghLogin: l }));
              get().loadPrs(w.id);
            }
          }
        }
      } catch {
        /* ignore */
      } finally {
        set({ hydrated: true });
      }
    },

    async addWorkspace() {
      set({ busy: true, error: null });
      try {
        if (!get().agents.length) set({ agents: await api.listAgents() });
        // pickWorkspace raises the OS folder picker IN RUST, registers the
        // chosen path as a trusted root (along with the canonical workdir from
        // repo_info), and returns the repo info — there is no longer a renderer
        // call that authorizes a path. `null` = user cancelled.
        const picked = await api.pickWorkspace();
        if (!picked) return;
        const gh = await ghAvailableOnce();
        const repo: RepoInfo = picked;
        const id = uid("ws");
        const ws: Workspace = {
          id,
          repo,
          panel: "scm",
          editor: { type: "terminal" },
          tabs: [],
          activeTab: null,
          commitMsg: "",
          changes: [],
          diffStats: null,
          prs: [],
          ghLogin: null,
        };
        set((s) => ({ workspaces: [...s.workspaces, ws], activeWorkspaceId: id, ghAvailable: gh }));
        api.watchWorktree(id, repo.path).catch(() => {});
        get().addPane(undefined, id);
        await get().refreshStatus(id);
        if (gh && repo.isRepo) {
          ghLoginOnce().then((l) => patch(id, { ghLogin: l }));
          get().loadPrs(id);
        }
      } catch (e: any) {
        set({ error: e?.message ?? String(e) });
      } finally {
        set({ busy: false });
      }
    },

    async connectRemoteHost(host) {
      const h = host.trim();
      if (!h) return null;
      // Already connected this session: reuse the cached context, no re-prompt.
      const cached = get().remoteContexts[h];
      if (cached) return cached;
      set({ error: null });
      try {
        // Registration raises the native confirm (the SSH analogue of the
        // workspace path guard). A false return = the user cancelled — abort
        // silently (null), exactly like a cancelled folder picker.
        const ok = await api.registerRemoteHost(h);
        if (!ok) return null;
        // Open (and bootstrap) the connection. The returned context carries the
        // host's SERVER paths (its own binary, events dir, codex home); stash it
        // so the path picker can browse and a later `addRemoteWorkspace` reuses
        // it instead of re-prompting/re-connecting.
        const ctx = await api.remoteConnect(h);
        set((s) => ({ remoteContexts: { ...s.remoteContexts, [h]: ctx } }));
        return ctx;
      } catch (e: any) {
        // null distinguishes a real failure from a connected-but-empty context.
        set({ error: e?.message ?? String(e) });
        return null;
      }
    },

    async addRemoteWorkspace(host, path) {
      const h = host.trim();
      const p = path.trim() || "~";
      if (!h) return;
      set({ busy: true, error: null });
      try {
        if (!get().agents.length) set({ agents: await api.listAgents() });
        // Reuse an existing connection (the modal connects first to browse), or
        // register + confirm + connect now. `connectRemoteHost` raises the native
        // confirm only when the host isn't already connected, so the two-step
        // modal flow never double-prompts. It stashes the context itself; a null
        // return means cancelled/failed (NOT merely an empty context), so abort.
        const ctx = await get().connectRemoteHost(h);
        if (ctx === null) return;
        // Name from the path's basename, but the bare home (`~`) is no name —
        // fall back to the host so the rail square reads as the machine.
        const base = p.split("/").filter(Boolean).pop();
        const name = base && base !== "~" ? base : h;
        const location: Location = { kind: "remote", host: h, path: p };
        // Ask the daemon for the REAL repo info over the remote transport, so the
        // SCM panel reflects the server-side repo (branch/origin/isRepo). If the
        // path isn't a git repo — or the call fails — fall back to a minimal
        // non-repo RepoInfo so the workspace still opens (panes drive the daemon
        // via the location regardless; see makePtyApi in Terminal.tsx).
        const fallback: RepoInfo = {
          path: p,
          name,
          headBranch: null,
          location,
          isRepo: false,
          originUrl: null,
        };
        const fetched = await makeGitApi(location)
          .repoInfo(p)
          .catch(() => null);
        // The daemon's repo_info carries its own path/name/origin; keep our
        // remote `location` (the wire shape defaults it to local — see
        // withLocation) and the path basename name for the rail square.
        const repo: RepoInfo = fetched ? { ...fetched, path: p, name, location } : fallback;
        const id = uid("ws");
        const ws: Workspace = {
          id,
          repo,
          panel: "scm",
          editor: { type: "terminal" },
          tabs: [],
          activeTab: null,
          commitMsg: "",
          changes: [],
          diffStats: null,
          prs: [],
          ghLogin: null,
        };
        set((s) => ({ workspaces: [...s.workspaces, ws], activeWorkspaceId: id }));
        get().addPane(undefined, id);
        // Remote git status routes to the daemon (refreshStatus → makeGitApi), and
        // so does file-watching: the daemon watches the remote worktree and streams
        // fs events back, which Rust re-emits as `fs:changed`.
        api.remoteWatchWorktree(h, id, p).catch(() => {});
        if (repo.isRepo) await get().refreshStatus(id);
        // PRs now route remotely too (the daemon's gh runs with the bridged local
        // token). Defensive: only attempt it for a git repo with an origin, and
        // let a non-gh remote degrade cleanly — gh_login/loadPrs each swallow
        // failures, so the panel just shows no PRs rather than erroring.
        if (repo.isRepo && repo.originUrl) {
          makeGhApi(location)
            .ghLogin()
            .then((l) => patch(id, { ghLogin: l }))
            .catch(() => {});
          get().loadPrs(id);
        }
      } catch (e: any) {
        set({ error: e?.message ?? String(e) });
      } finally {
        set({ busy: false });
      }
    },

    async locateMissingWorkspace(id) {
      const ws = get().workspaces.find((w) => w.id === id);
      if (!ws || !ws.repo.missing) return;
      set({ busy: true, error: null });
      try {
        // pickWorkspace raises the OS picker in Rust and registers the chosen
        // path as a trusted root — exactly the same path as Add Project, just
        // we keep this workspace's id/name/tabs and only swap the repo.
        const picked = await api.pickWorkspace();
        if (!picked) return;
        set((s) => ({
          workspaces: s.workspaces.map((w) => (w.id === id ? { ...w, repo: picked } : w)),
        }));
        api.watchWorktree(id, picked.path).catch(() => {});
        await get().refreshStatus(id);
        const gh = get().ghAvailable;
        if (gh && picked.isRepo) {
          ghLoginOnce().then((l) => patch(id, { ghLogin: l }));
          get().loadPrs(id);
        }
        // No pane restore — the panes that were tied to the old path were
        // dropped at hydrate time. The user spawns a fresh terminal/agent here.
        get().persist();
      } catch (e: any) {
        set({ error: e?.message ?? String(e) });
      } finally {
        set({ busy: false });
      }
    },

    closeWorkspace(id) {
      // Stop the file-watcher on the matching surface: local → `unwatchWorktree`,
      // remote → the daemon over `remoteUnwatchWorktree` (mirrors the watch start).
      const closing = get().workspaces.find((w) => w.id === id);
      const loc = closing?.repo.location;
      if (loc?.kind === "remote") api.remoteUnwatchWorktree(loc.host, id).catch(() => {});
      else api.unwatchWorktree(id).catch(() => {});
      // Kill the workspace's PTYs explicitly — their components unmount without
      // killing, so closing the workspace is where they're reaped.
      for (const p of get().panes) {
        if (p.workspaceId === id) {
          if (p.pty) api.ptyKill(p.pty).catch(() => {});
          api.agentSessionForget(p.paneId);
        }
      }
      set((s) => {
        const workspaces = s.workspaces.filter((w) => w.id !== id);
        return {
          workspaces,
          panes: s.panes.filter((p) => p.workspaceId !== id),
          notifications: s.notifications.filter((n) => n.workspaceId !== id),
          activeWorkspaceId:
            s.activeWorkspaceId === id ? (workspaces[0]?.id ?? null) : s.activeWorkspaceId,
        };
      });
      // Persist *immediately*, don't wait for the debounced autosave. Closing is
      // a deliberate, structural change, and it's commonly the last thing done
      // before quitting — the 400ms debounce (App.tsx) would lose it if the
      // window closed first, and the workspace would resurrect on next launch.
      get().persist();
    },

    // Close, but prompt first when the workspace has a *running agent* (a
    // non-shell pane with a live PTY) — the case where closing silently kills
    // work (a Claude / Codex session). A bare shell, or an empty workspace,
    // closes without a prompt. Shared by the rail's context menu and the
    // Project ▸ Close Project menu item (Cmd+Shift+W).
    async closeWorkspaceWithConfirm(id) {
      const ws = get().workspaces.find((w) => w.id === id);
      if (!ws) return;
      const running = get().panes.filter(
        (p) => p.workspaceId === id && p.agentId !== "shell" && p.pty,
      );
      if (running.length) {
        const kinds = [...new Set(running.map((p) => p.agentId))].join(", ");
        const plural = running.length > 1 ? "s" : "";
        const ok = await confirmDialog({
          title: `Close “${ws.repo.name}”?`,
          body: `${running.length} running agent${plural} (${kinds}) will be stopped.`,
          confirmLabel: "Close",
          destructive: true,
        });
        if (!ok) return;
      }
      get().closeWorkspace(id);
    },

    setActiveWorkspace(id) {
      set({ activeWorkspaceId: id });
      const ws = get().workspaces.find((w) => w.id === id);
      if (ws?.activeTab) clearAttn((p) => p.tabId === ws.activeTab);
    },

    async refreshStatus(wsId) {
      const ws = wsId ? get().workspaces.find((w) => w.id === wsId) : active();
      if (!ws || !ws.repo.isRepo) return; // a plain folder has no git status to read
      const { changes, stats } = await makeGitApi(ws.repo.location).statusAndStats(ws.repo.path);
      patch(ws.id, { changes, diffStats: stats });
    },

    async refreshRepoMeta(wsId) {
      const ws = get().workspaces.find((w) => w.id === wsId);
      if (!ws) return;
      // Re-read RepoInfo: a `.git/` event can mean the user `git init`'d a
      // previously-plain folder, switched branch (`HEAD`), added a remote
      // (`config`), or landed a commit (`refs/heads/*`). Each of those is
      // observable in the panel header, History, and PR panel.
      const info = await makeGitApi(ws.repo.location)
        .repoInfo(ws.repo.path)
        .catch(() => null);
      if (!info) return;
      const prev = ws.repo;
      // Keep the workspace's own identity (path/name/location): a remote daemon
      // returns its CANONICAL path (e.g. a trailing slash) and carries no
      // location, so adopting the fetched values wholesale would drift the path
      // and drop the remote location — re-read only the mutable git metadata.
      patch(ws.id, {
        repo: { ...info, path: prev.path, name: prev.name, location: prev.location },
      });
      // Always bump on a `.git/` event — refs may have moved even when the
      // symbolic HEAD branch name didn't change (commit, push, pull), and the
      // history graph keys its reload off this nonce.
      set((s) => ({ gitNonce: s.gitNonce + 1 }));
      // Origin appeared (or swapped) AND gh is wired → fetch PRs so the panel
      // flips out of the "no GitHub remote" state without a manual refresh.
      const originAppeared = !prev.originUrl && !!info.originUrl;
      if (info.isRepo && get().ghAvailable && info.originUrl) {
        if (originAppeared && !ws.ghLogin) {
          ghLoginOnce().then((l) => patch(ws.id, { ghLogin: l }));
        }
        get().loadPrs(ws.id, true);
      }
    },

    // Turn an opened plain folder into a git repo (the SCM panel's Initialize
    // button). The same path everything else uses: re-read repo info, then wire
    // up the watcher/status/PRs as a freshly-opened real repo would.
    async initRepo(wsId) {
      const ws = wsId ? get().workspaces.find((w) => w.id === wsId) : active();
      if (!ws || ws.repo.isRepo) return;
      set({ busy: true, error: null });
      try {
        const repo = await api.initRepo(ws.repo.path);
        patch(ws.id, { repo });
        await get().refreshStatus(ws.id);
        if (get().ghAvailable) {
          ghLoginOnce().then((l) => patch(ws.id, { ghLogin: l }));
          get().loadPrs(ws.id);
        }
      } catch (e: any) {
        set({ error: e?.message ?? String(e) });
      } finally {
        set({ busy: false });
      }
    },

    setPanel(panel) {
      const ws = active();
      // Inspector is independent of the editor now: switching panels never
      // touches the main area (a diff/pr/commit stays open behind the panel).
      if (ws) patch(ws.id, { panel });
      set({ sidebarVisible: true });
    },

    addPane(agent, wsId) {
      const ws = get().workspaces.find((w) => w.id === (wsId ?? get().activeWorkspaceId));
      if (!ws) return;
      const tabId = uid("tab");
      const pane = makePane(ws, tabId, agent);
      const tab: Tab = { id: tabId, layout: leaf(pane.paneId), activeLeaf: pane.paneId };
      set((s) => ({ panes: [...s.panes, pane] }));
      patch(ws.id, {
        tabs: [...ws.tabs, tab],
        activeTab: tabId,
        editor: { type: "terminal" },
      });
    },

    splitActive(dir, agent) {
      const ws = active();
      const tab = ws?.tabs.find((t) => t.id === ws.activeTab);
      if (!ws || !tab) return;
      const pane = makePane(ws, tab.id, agent);
      const newLayout = replaceLeaf(tab.layout, tab.activeLeaf, {
        type: "split",
        id: splitId(),
        dir,
        a: leaf(tab.activeLeaf),
        b: leaf(pane.paneId),
        ratio: 0.5,
      });
      set((s) => ({ panes: [...s.panes, pane] }));
      patchTab(ws.id, tab.id, (t) => ({ ...t, layout: newLayout, activeLeaf: pane.paneId }));
      patch(ws.id, { editor: { type: "terminal" } });
    },

    removePane(paneId) {
      const pane = get().panes.find((p) => p.paneId === paneId);
      // The Terminal no longer kills on unmount (PTYs survive workspace switches),
      // so removal is the explicit kill point.
      if (pane?.pty) api.ptyKill(pane.pty).catch(() => {});
      // Drop any captured agent-session record so a closed pane doesn't resurrect
      // an agent on next launch.
      api.agentSessionForget(paneId);
      set((s) => ({ panes: s.panes.filter((p) => p.paneId !== paneId) }));
      if (!pane) return;
      const ws = get().workspaces.find((w) => w.id === pane.workspaceId);
      const tab = ws?.tabs.find((t) => t.id === pane.tabId);
      if (!ws || !tab) return;
      const newLayout = removeLeaf(tab.layout, paneId);
      if (newLayout === null) {
        const tabs = ws.tabs.filter((t) => t.id !== tab.id);
        patch(ws.id, {
          tabs,
          activeTab: ws.activeTab === tab.id ? (tabs[tabs.length - 1]?.id ?? null) : ws.activeTab,
        });
      } else {
        patchTab(ws.id, tab.id, (t) => ({
          ...t,
          layout: newLayout,
          activeLeaf: t.activeLeaf === paneId ? leaves(newLayout)[0] : t.activeLeaf,
        }));
      }
    },

    selectPane(paneId) {
      const pane = get().panes.find((p) => p.paneId === paneId);
      if (!pane) return;
      clearAttn((p) => p.paneId === paneId);
      patchTab(pane.workspaceId, pane.tabId, (t) => ({ ...t, activeLeaf: paneId }));
      // Focusing a terminal surfaces it in the editor; the inspector stays on
      // whatever panel the user had open.
      patch(pane.workspaceId, {
        activeTab: pane.tabId,
        editor: { type: "terminal" },
      });
    },

    selectTab(tabId) {
      const ws = active();
      if (!ws) return;
      clearAttn((p) => p.tabId === tabId);
      patch(ws.id, { activeTab: tabId, editor: { type: "terminal" } });
    },

    // Close every tab except `tabId` (VS Code "Close Others"). Each tab is torn
    // down by removing all its leaf panes — reusing removePane so the PTY kill +
    // session-forget bookkeeping runs exactly once per pane.
    closeOtherTabs(tabId) {
      const ws = active();
      if (!ws) return;
      const doomed = ws.tabs.filter((t) => t.id !== tabId);
      const paneIds = doomed.flatMap((t) => leaves(t.layout));
      paneIds.forEach((id) => get().removePane(id));
      get().selectTab(tabId);
    },

    // Close every tab to the right of `tabId` (VS Code "Close to the Right").
    closeTabsToRight(tabId) {
      const ws = active();
      if (!ws) return;
      const idx = ws.tabs.findIndex((t) => t.id === tabId);
      if (idx < 0) return;
      const paneIds = ws.tabs.slice(idx + 1).flatMap((t) => leaves(t.layout));
      paneIds.forEach((id) => get().removePane(id));
    },

    setRatio(splitNodeId, ratio) {
      const ws = active();
      const tab = ws?.tabs.find((t) => t.id === ws.activeTab);
      if (!ws || !tab) return;
      patchTab(ws.id, tab.id, (t) => ({ ...t, layout: setRatioIn(t.layout, splitNodeId, ratio) }));
    },

    bindPty(paneId, pty) {
      set((s) => ({ panes: s.panes.map((p) => (p.paneId === paneId ? { ...p, pty } : p)) }));
    },

    openDiff(file, staged) {
      const ws = active();
      if (ws) patch(ws.id, { editor: { type: "diff", file, staged } });
      closeDrawerIfCompact();
    },
    openPr(pr) {
      const ws = active();
      if (ws) patch(ws.id, { editor: { type: "pr", pr } });
      closeDrawerIfCompact();
    },
    openCommit(oid) {
      const ws = active();
      if (ws) patch(ws.id, { editor: { type: "commit", oid } });
      closeDrawerIfCompact();
    },
    showTerminal() {
      const ws = active();
      if (ws) patch(ws.id, { editor: { type: "terminal" } });
    },
    setCommitMsg(commitMsg) {
      const ws = active();
      if (ws) patch(ws.id, { commitMsg });
    },

    async stage(path) {
      const ws = active();
      if (!ws) return;
      await makeGitApi(ws.repo.location).stage(ws.repo.path, [path]);
      await get().refreshStatus(ws.id);
    },
    async unstage(path) {
      const ws = active();
      if (!ws) return;
      await makeGitApi(ws.repo.location).unstage(ws.repo.path, [path]);
      await get().refreshStatus(ws.id);
    },
    async stageAll() {
      const ws = active();
      if (!ws) return;
      await makeGitApi(ws.repo.location).stageAll(ws.repo.path);
      await get().refreshStatus(ws.id);
    },
    async unstageAll() {
      const ws = active();
      if (!ws) return;
      await makeGitApi(ws.repo.location).unstageAll(ws.repo.path);
      await get().refreshStatus(ws.id);
    },
    async commit() {
      const ws = active();
      const msg = ws?.commitMsg.trim();
      if (!ws || !msg) return;
      set({ busy: true, error: null });
      try {
        const git = makeGitApi(ws.repo.location);
        if (!ws.changes.some((c) => c.staged)) await git.stageAll(ws.repo.path);
        await git.commit(ws.repo.path, msg);
        patch(ws.id, { commitMsg: "" });
        await get().refreshStatus(ws.id);
      } catch (e: any) {
        set({ error: e?.message ?? String(e) });
      } finally {
        set({ busy: false });
      }
    },

    async discardFiles(paths) {
      if (!paths.length) return;
      await gitMutate((ws) => makeGitApi(ws.repo.location).discard(ws.repo.path, paths));
    },
    async checkoutRef(name) {
      await gitMutate((ws) => makeGitApi(ws.repo.location).checkoutRef(ws.repo.path, name), {
        movedHead: true,
      });
    },
    async createBranchAt(name, start) {
      const clean = name.trim();
      if (!clean) return;
      await gitMutate(
        (ws) => makeGitApi(ws.repo.location).createBranch(ws.repo.path, clean, start),
        {
          movedHead: true,
        },
      );
    },
    async resetTo(oid, mode) {
      await gitMutate((ws) => makeGitApi(ws.repo.location).resetTo(ws.repo.path, oid, mode), {
        movedHead: true,
      });
    },
    async revertCommit(oid) {
      await gitMutate(
        (ws) =>
          makeGitApi(ws.repo.location)
            .revertCommit(ws.repo.path, oid)
            .then(() => {}),
        {
          movedHead: true,
        },
      );
    },
    async prCheckout(pr) {
      // Routes by location: a remote workspace checks the PR out on the SERVER
      // (its gh, with the bridged local token), a local one runs locally.
      await gitMutate((ws) => makeGhApi(ws.repo.location).prCheckout(ws.repo.path, pr.number), {
        movedHead: true,
      });
    },
    async revealPath(path) {
      await api.revealPath(path).catch((e: any) => set({ error: e?.message ?? String(e) }));
    },

    async loadPrs(wsId, force = false) {
      const ws = wsId ? get().workspaces.find((w) => w.id === wsId) : active();
      if (!ws) return;
      const cached = prCache.get(ws.repo.path);
      if (!force && cached && Date.now() - cached.ts < PR_TTL_MS) {
        patch(ws.id, { prs: cached.prs });
        return;
      }
      try {
        // Routes by location: a remote workspace's PR list comes from the
        // SERVER's gh (run with the bridged local token); a local one runs gh
        // locally. A missing/unauthed gh on either side degrades to [].
        const prs = await makeGhApi(ws.repo.location).prList(ws.repo.path);
        prCache.set(ws.repo.path, { ts: Date.now(), prs });
        patch(ws.id, { prs });
      } catch {
        /* gh missing/unauthed */
      }
    },

    onAttention(ptyId) {
      const pane = get().panes.find((p) => p.pty?.id === ptyId);
      if (!pane || lookingAtPane(pane)) return;
      set((s) => ({
        panes: s.panes.map((p) => (p.paneId === pane.paneId ? { ...p, attention: true } : p)),
      }));
    },

    onNotify(ptyId, title, body) {
      const pane = get().panes.find((p) => p.pty?.id === ptyId);
      // Suppress entirely only when you're already looking at the pane (window
      // in front AND this is the visible pane). Otherwise record it in-app and
      // escalate to an OS banner: by symmetry with the suppression rule, *any*
      // pane the user isn't looking at — backgrounded window, different
      // workspace, different tab, or hidden behind a diff/PR view — warrants
      // a banner. The previous `!windowFocused` gate dropped the
      // cross-workspace + cross-editor cases (only the small in-app bell
      // remained, easy to miss).
      if (!pane || lookingAtPane(pane)) return;
      // On a Claude pane our Stop hook is the source of truth (sentinel title);
      // drop Claude Code's own terminal notifications so a turn fires once, with
      // our real-last-message body — not a duplicate / an intermediate preamble.
      if (pane.agentId === "claude" && title !== CLAUDE_NOTIF_SENTINEL) return;
      const shownTitle = pane.agentId === "claude" ? pane.title : title || pane.title;
      const notif: Notif = {
        id: uid("n"),
        workspaceId: pane.workspaceId,
        paneId: pane.paneId,
        title: shownTitle,
        body,
        ts: Date.now(),
        source: "terminal",
        read: false,
      };
      set((s) => ({
        notifications: [notif, ...s.notifications].slice(0, 100),
        panes: s.panes.map((p) => (p.paneId === pane.paneId ? { ...p, attention: true } : p)),
      }));
      notifyOS(notif.title, body, pane.paneId, pane.workspaceId);
    },

    onPaneNotify(paneId, body) {
      const pane = get().panes.find((p) => p.paneId === paneId);
      if (!pane || lookingAtPane(pane)) return;
      const notif: Notif = {
        id: uid("n"),
        workspaceId: pane.workspaceId,
        paneId: pane.paneId,
        title: pane.title,
        body,
        ts: Date.now(),
        source: "agent",
        read: false,
      };
      set((s) => ({
        notifications: [notif, ...s.notifications].slice(0, 100),
        panes: s.panes.map((p) => (p.paneId === pane.paneId ? { ...p, attention: true } : p)),
      }));
      notifyOS(notif.title, body, pane.paneId, pane.workspaceId);
    },

    onTitle(ptyId, title) {
      const t = title.trim();
      if (!t) return;
      set((s) => ({
        panes: s.panes.map((p) => (p.pty?.id === ptyId ? { ...p, title: t } : p)),
      }));
    },

    dismissNotification(id) {
      set((s) => ({ notifications: s.notifications.filter((n) => n.id !== id) }));
    },

    clearNotifications() {
      set({ notifications: [] });
    },

    setNotificationRead(id, read) {
      set((s) => {
        const updated = s.notifications.map((n) => (n.id === id ? { ...n, read } : n));
        // Marking unread re-surfaces it: lift it to the front (the list is
        // otherwise newest-first by prepend) so it's visible again, mirroring how
        // a fresh notification arrives at the top.
        if (!read) {
          const hit = updated.find((n) => n.id === id);
          if (hit) return { notifications: [hit, ...updated.filter((n) => n.id !== id)] };
        }
        return { notifications: updated };
      });
    },

    // Background check — fires on startup and on an interval. Stays silent on
    // failure (no network, dev build with no bundle): an update check is never
    // worth surfacing an error for. Won't disturb an in-flight download/ready.
    async checkForUpdate() {
      if (get().update.status === "downloading" || get().update.status === "ready") return;
      try {
        const meta = await updater.check();
        if (meta) {
          set({
            update: {
              status: "available",
              version: meta.version,
              notes: meta.notes,
              progress: 0,
            },
          });
        } else if (get().update.status !== "idle") {
          set({ update: { status: "idle", progress: 0 } });
        }
      } catch {
        /* offline / no updater in this build — ignore */
      }
    },

    // User clicked "Update available": download + install, streaming progress.
    // Stops at "ready" — the relaunch is a second, explicit click.
    async installUpdate() {
      if (get().update.status !== "available") return;
      set((s) => ({ update: { ...s.update, status: "downloading", progress: 0 } }));
      try {
        await updater.downloadAndInstall((downloaded, total) => {
          const progress = total ? Math.min(1, downloaded / total) : 0;
          set((s) => ({ update: { ...s.update, progress } }));
        });
        set((s) => ({ update: { ...s.update, status: "ready", progress: 1 } }));
      } catch (e: any) {
        set((s) => ({ update: { ...s.update, status: "error" } }));
      }
    },

    async restartForUpdate() {
      if (get().update.status !== "ready") return;
      await updater.relaunch();
    },
  };
});

export const useActiveWorkspace = () =>
  useStore((s) => s.workspaces.find((w) => w.id === s.activeWorkspaceId) ?? null);
