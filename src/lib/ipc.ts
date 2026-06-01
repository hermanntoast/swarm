// SPDX-License-Identifier: GPL-3.0-or-later
import { invoke, Channel } from "@tauri-apps/api/core";
import { decodeUpdate } from "./term/grid";
import type {
  AgentDef,
  CommitDetail,
  CommitDiff,
  CommitInfo,
  HunkBundle,
  PrDetail,
  IntegrationPreview,
  IntegrationStatus,
  PrSummary,
  PtyHandle,
  RemoteContext,
  RemoteDirListing,
  RepoInfo,
  ResumeCommand,
  StatusAndStats,
  WireUpdate,
} from "./types";

// Older Rust `repo_info`/`pick_workspace`/`init_repo` responses don't carry the
// `location` field yet; default it to local so the frontend's required TS field
// is always present at the one boundary where a RepoInfo crosses from Rust.
function withLocation(info: RepoInfo): RepoInfo {
  return info.location ? info : { ...info, location: { kind: "local" } };
}

export const api = {
  // Raise the OS folder picker in Rust, register the picked path with the
  // workspace guard, and return its repo info. Replaces the old
  // renderer-side dialog + `register_root` pair: the registry is now a real
  // security boundary because the renderer can no longer authorize a path.
  // `null` when the user cancels the dialog.
  pickWorkspace: () =>
    invoke<RepoInfo | null>("pick_workspace").then((r) => (r ? withLocation(r) : r)),
  repoInfo: (path: string) => invoke<RepoInfo>("repo_info", { path }).then(withLocation),
  // Session-restore variant: returns null for a path that no longer resolves
  // (renamed / moved / deleted while swarm was off), so the renderer can keep a
  // "missing" workspace stub in the sidebar instead of silently dropping it.
  repoInfoForRestore: (path: string) =>
    invoke<RepoInfo | null>("repo_info_for_restore", { path }).then((r) =>
      r ? withLocation(r) : r,
    ),
  initRepo: (path: string) => invoke<RepoInfo>("init_repo", { path }).then(withLocation),
  fileDiffHunks: (worktreePath: string, file: string, staged: boolean) =>
    invoke<HunkBundle>("file_diff_hunks", { worktreePath, file, staged }),
  statusAndStats: (worktreePath: string) =>
    invoke<StatusAndStats>("status_and_stats", { worktreePath }),
  gitLog: (repoPath: string, limit = 200) => invoke<CommitInfo[]>("git_log", { repoPath, limit }),
  commitDetail: (repoPath: string, oid: string) =>
    invoke<CommitDetail>("commit_detail", { repoPath, oid }),
  commitDiff: (repoPath: string, oid: string) =>
    invoke<CommitDiff>("commit_diff", { repoPath, oid }),
  saveSession: (data: string) => invoke<void>("save_session", { data }),
  loadSession: () => invoke<string | null>("load_session"),
  eventsDir: () => invoke<string>("events_dir"),
  prepareCodexHome: () => invoke<string>("prepare_codex_home"),
  stage: (worktreePath: string, paths: string[]) => invoke<void>("stage", { worktreePath, paths }),
  unstage: (worktreePath: string, paths: string[]) =>
    invoke<void>("unstage", { worktreePath, paths }),
  stageAll: (worktreePath: string) => invoke<void>("stage_all", { worktreePath }),
  unstageAll: (worktreePath: string) => invoke<void>("unstage_all", { worktreePath }),
  commit: (worktreePath: string, message: string) =>
    invoke<string>("commit", { worktreePath, message }),
  discard: (worktreePath: string, paths: string[]) =>
    invoke<void>("discard", { worktreePath, paths }),
  checkoutRef: (repoPath: string, name: string) => invoke<void>("checkout_ref", { repoPath, name }),
  createBranch: (repoPath: string, name: string, start: string) =>
    invoke<void>("create_branch", { repoPath, name, start }),
  resetTo: (repoPath: string, oid: string, mode: "soft" | "mixed" | "hard") =>
    invoke<void>("reset_to", { repoPath, oid, mode }),
  revertCommit: (repoPath: string, oid: string) =>
    invoke<string>("revert_commit", { repoPath, oid }),
  revealPath: (path: string) => invoke<void>("reveal_path", { path }),
  prCheckout: (repoPath: string, number: number) =>
    invoke<void>("pr_checkout", { repoPath, number }),
  prList: (repoPath: string) => invoke<PrSummary[]>("pr_list", { repoPath }),
  prDetail: (repoPath: string, number: number) =>
    invoke<PrDetail | null>("pr_detail", { repoPath, number }),
  ghLogin: () => invoke<string | null>("gh_login"),
  ghAvailable: () => invoke<boolean>("gh_available"),
  watchWorktree: (workspaceId: string, path: string) =>
    invoke<void>("watch_worktree", { workspaceId, path }),
  unwatchWorktree: (workspaceId: string) => invoke<void>("unwatch_worktree", { workspaceId }),
  listAgents: () => invoke<AgentDef[]>("list_agents"),
  claudeSessionExists: (id: string) => invoke<boolean>("claude_session_exists", { id }),
  swarmBin: () => invoke<string>("swarm_bin"),
  installAgentHooks: () => invoke<void>("install_agent_hooks"),
  agentIntegrationsStatus: () => invoke<IntegrationStatus[]>("agent_integrations_status"),
  agentIntegrationPreview: (agent: string) =>
    invoke<IntegrationPreview>("agent_integration_preview", { agent }),
  agentIntegrationApply: (agent: string) => invoke<void>("agent_integration_apply", { agent }),
  agentIntegrationRemove: (agent: string) => invoke<void>("agent_integration_remove", { agent }),
  notifyOs: (
    title: string,
    body: string,
    sound: string | undefined,
    paneId: string,
    workspaceId: string,
  ) => invoke<void>("notify_os", { title, body, sound, paneId, workspaceId }),

  ptySpawn: (
    opts: {
      cwd: string;
      command: string;
      args?: string[];
      env?: [string, string][];
      cols: number;
      rows: number;
    },
    onUpdate: (u: WireUpdate) => void,
  ): Promise<PtyHandle> => {
    // Frames arrive as raw bytes (ArrayBuffer); decode straight into a WireUpdate.
    const channel = new Channel<ArrayBuffer>();
    channel.onmessage = (raw) => onUpdate(decodeUpdate(raw));
    return invoke<PtyHandle>("pty_spawn", { opts, onUpdate: channel });
  },
  // Re-bind a still-running PTY to a fresh channel after the pane's component
  // remounts in the SAME page. The caller proves it's still the legitimate
  // owner by presenting the sealed token from `ptySpawn` / `ptyReattach`.
  ptyAttach: (handle: PtyHandle, onUpdate: (u: WireUpdate) => void) => {
    const channel = new Channel<ArrayBuffer>();
    channel.onmessage = (raw) => onUpdate(decodeUpdate(raw));
    return invoke<void>("pty_attach", {
      id: handle.id,
      token: handle.token,
      onUpdate: channel,
    });
  },
  // Cross-page reattach for a webview that just reloaded: bind to the PTY
  // backing `paneId` and ROTATE its sealed token. The pre-reload page's token
  // is invalidated by the rotation, so even if some script in the dead page
  // is still parked, it can no longer write into our pane. Throws when no PTY
  // survives for that pane (the caller then spawns fresh).
  ptyReattach: (paneId: string, onUpdate: (u: WireUpdate) => void): Promise<PtyHandle> => {
    const channel = new Channel<ArrayBuffer>();
    channel.onmessage = (raw) => onUpdate(decodeUpdate(raw));
    return invoke<PtyHandle>("pty_reattach", { paneId, onUpdate: channel });
  },
  ptyWrite: (handle: PtyHandle, data: string) =>
    invoke<void>("pty_write", { id: handle.id, token: handle.token, data }),
  // Persist a clipboard image (base64-encoded bytes from the WebKit paste event)
  // to a temp file in the core and return its absolute path, which the caller
  // then pastes into the PTY so a CLI agent can read the image off disk.
  saveClipboardImage: (data: string, ext: string) =>
    invoke<string>("save_clipboard_image", { data, ext }),
  // Native clipboard read — used by the menu "Paste" to dodge WKWebView's
  // DOM-paste permission prompt that `navigator.clipboard.readText()` raises.
  readClipboardText: () => invoke<string>("read_clipboard_text"),
  ptyResize: (handle: PtyHandle, cols: number, rows: number) =>
    invoke<void>("pty_resize", { id: handle.id, token: handle.token, cols, rows }),
  // Scroll the viewport through scrollback by `delta` lines (>0 = back into
  // history). The core replies with a fresh full frame at the new offset.
  ptyScroll: (handle: PtyHandle, delta: number) =>
    invoke<void>("pty_scroll", { id: handle.id, token: handle.token, delta }),
  // Extract the text between two 0-based viewport cells (resolved through the
  // current scroll offset by the core). Endpoints may be in any drag order.
  ptySelectionText: (handle: PtyHandle, start: [number, number], end: [number, number]) =>
    invoke<string>("pty_selection_text", {
      id: handle.id,
      token: handle.token,
      start,
      end,
    }),
  agentSessionResume: (paneId: string) =>
    invoke<ResumeCommand | null>("agent_session_resume", { paneId }),
  agentSessionForget: (paneId: string) =>
    invoke<void>("agent_session_forget", { paneId }).catch(() => {}),
  ptySetVisible: (handle: PtyHandle, visible: boolean) =>
    invoke<void>("pty_set_visible", { id: handle.id, token: handle.token, visible }),
  ptyKill: (handle: PtyHandle) => invoke<void>("pty_kill", { id: handle.id, token: handle.token }),
  ptyAlive: (id: string) => invoke<boolean>("pty_alive", { id }),
  // [paneId, ptyId] for every PTY that outlived a webview reload (the Rust process
  // survives a WebContent reload). Hydrate uses it to reattach to live agents
  // rather than re-spawning them (which would orphan the old PTY — see store.ts).
  // Tokens are NOT in this list — the renderer can read live ids but must call
  // `ptyReattach` per-pane to obtain (and rotate) the sealed token.
  ptyLive: () => invoke<[string, string][]>("pty_live"),
  // Kill any live PTY not in `keep` — the post-hydrate sweep of reload orphans.
  ptyReap: (keep: string[]) => invoke<void>("pty_reap", { keep }),

  // Remote SSH hosts. Registration is Rust-only (the SSH analogue of the
  // workspace path guard): `registerRemoteHost` raises a native confirmation
  // dialog and only then trusts the host; `remoteConnect` refuses any host that
  // isn't registered. Returns `true` when the user confirmed, `false` on cancel.
  registerRemoteHost: (host: string) => invoke<boolean>("register_remote_host", { host }),
  listRemoteHosts: () => invoke<string[]>("list_remote_hosts"),
  removeRemoteHost: (host: string) => invoke<void>("remove_remote_host", { host }),
  // Concrete `Host` aliases parsed from `~/.ssh/config` (wildcards skipped), to
  // seed an "add remote host" picker.
  sshConfigHosts: () => invoke<string[]>("ssh_config_hosts"),
  // Open (and bootstrap) the SSH connection to a registered host. Refused by
  // Rust unless the host was registered via `registerRemoteHost`. Returns the
  // host's SERVER-side launch paths (helper bin, events dir, codex home) so a
  // remote agent pane can target them instead of the local ones.
  remoteConnect: (host: string) => invoke<RemoteContext>("remote_connect", { host }),
  // The cached SERVER-side launch paths for an already-connected host (errors if
  // not connected). `remoteConnect` returns the same value at connect time.
  remoteContext: (host: string) => invoke<RemoteContext>("remote_context", { host }),
  // Browse the server's directory tree for the "Add Remote Project" path picker.
  // Requires a prior `remoteConnect` (the modal connects first, then browses).
  // `path` may be `~` (server home), absolute, or a subdirectory; the result's
  // `path` is the resolved absolute location.
  remoteListDir: (host: string, path: string) =>
    invoke<RemoteDirListing>("remote_list_dir", { host, path }),
  // Tear down the connection (the remote daemon's PTYs survive).
  remoteDisconnect: (host: string) => invoke<void>("remote_disconnect", { host }),
  // Spawn a remote PTY whose grid frames stream into `onUpdate` — the SAME
  // channel type the local terminal renders from, so the canvas is unchanged.
  // `opts.env` must carry SWARM_PANE_ID (the Rust side reads it to route
  // frames), exactly like a local spawn.
  remotePtySpawn: (
    host: string,
    opts: {
      cwd: string;
      command: string;
      args?: string[];
      env?: [string, string][];
      cols: number;
      rows: number;
    },
    onUpdate: (u: WireUpdate) => void,
  ): Promise<PtyHandle> => {
    const channel = new Channel<ArrayBuffer>();
    channel.onmessage = (raw) => onUpdate(decodeUpdate(raw));
    return invoke<PtyHandle>("remote_pty_spawn", { host, opts, onUpdate: channel });
  },
  remotePtyWrite: (host: string, handle: PtyHandle, data: string) =>
    invoke<void>("remote_pty_write", { host, id: handle.id, token: handle.token, data }),
  remotePtyResize: (host: string, handle: PtyHandle, cols: number, rows: number) =>
    invoke<void>("remote_pty_resize", { host, id: handle.id, token: handle.token, cols, rows }),
  remotePtyKill: (host: string, handle: PtyHandle) =>
    invoke<void>("remote_pty_kill", { host, id: handle.id, token: handle.token }),
  remotePtyScroll: (host: string, handle: PtyHandle, delta: number) =>
    invoke<void>("remote_pty_scroll", { host, id: handle.id, token: handle.token, delta }),
  remotePtySelectionText: (
    host: string,
    handle: PtyHandle,
    start: [number, number],
    end: [number, number],
  ) =>
    invoke<string>("remote_pty_selection_text", {
      host,
      id: handle.id,
      token: handle.token,
      start,
      end,
    }),
  remotePtySetVisible: (host: string, handle: PtyHandle, visible: boolean) =>
    invoke<void>("remote_pty_set_visible", { host, id: handle.id, token: handle.token, visible }),
  // Persist a pasted image to the REMOTE server's clipboard dir and return the
  // server path — the remote analogue of `saveClipboardImage` (the agent runs on
  // the server, so the file must live there for it to read off disk).
  remoteSaveClipboardImage: (host: string, data: string, ext: string) =>
    invoke<string>("remote_save_clipboard_image", { host, data, ext }),
  // Dispatch any git method to a connected remote host through one command. The
  // remote daemon runs the operation via libgit2 on the server; `method` is a
  // `swarm_core::git` op name (e.g. "status_and_stats", "commit") and `params`
  // carries its args (worktreePath/repoPath/paths/oid/…). Returns the method's
  // serialized result — the caller casts to the matching git shape.
  remoteGit: (host: string, method: string, params: Record<string, unknown>): Promise<unknown> =>
    invoke<unknown>("remote_git", { host, method, params }),
  // Dispatch a GitHub PR method (pr_list/pr_detail/pr_checkout/gh_login/
  // gh_available) to a connected remote host. The renderer passes NO token — the
  // Rust side reads the LOCAL machine's gh auth and bridges it over the encrypted
  // RPC channel, where the daemon uses it only as the server gh's GH_TOKEN. The
  // token never reaches JS, disk, or logs; this surface is deliberately tokenless.
  remoteGithub: (host: string, method: string, params: Record<string, unknown>): Promise<unknown> =>
    invoke<unknown>("remote_github", { host, method, params }),
  // Start (or replace) a remote worktree watcher. The daemon streams fs changes
  // back over the connection, which Rust re-emits as the SAME `fs:changed` Tauri
  // event a local watch fires — so the frontend handler refreshes remote git
  // status live, unchanged. Mirrors `watchWorktree` for a connected host.
  remoteWatchWorktree: (host: string, workspaceId: string, path: string) =>
    invoke<void>("remote_watch_worktree", { host, workspaceId, path }),
  remoteUnwatchWorktree: (host: string, workspaceId: string) =>
    invoke<void>("remote_unwatch_worktree", { host, workspaceId }),
  // Resume a captured agent session from a connected remote host's SERVER-side
  // ~/.swarm/agent-sessions (the server's `swarm-remote --notify-helper
  // session-start` hook captured it). Returns null when nothing was captured —
  // hydrate then falls back to a fresh spawn, exactly like the local
  // `agentSessionResume`. Mirrors that shape so the hydrate logic is identical.
  remoteAgentSessionResume: (host: string, paneId: string) =>
    invoke<ResumeCommand | null>("remote_agent_session_resume", { host, paneId }),
  remoteAgentSessionForget: (host: string, paneId: string) =>
    invoke<void>("remote_agent_session_forget", { host, paneId }).catch(() => {}),
};
