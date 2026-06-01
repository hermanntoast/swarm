// SPDX-License-Identifier: GPL-3.0-or-later
import { api } from "./ipc";
import type {
  CommitDetail,
  CommitDiff,
  CommitInfo,
  HunkBundle,
  Location,
  RepoInfo,
  StatusAndStats,
} from "./types";

// A location-agnostic git surface. The SCM panel drives a workspace's repo
// through one of these so the store never branches on local-vs-remote at every
// call site: the router closes over the workspace's `location` once and forwards
// each call to either the local `api.*` git IPC or the host-addressed
// `api.remoteGit` dispatch. Mirrors `makePtyApi` (lib/pty.ts).
//
// The remote daemon runs the SAME libgit2 ops the local commands run and
// serializes the identical JSON shape, so casting `remoteGit`'s `unknown` result
// to the local return type is sound — the wire shapes are by construction equal.
export interface GitApi {
  repoInfo(path: string): Promise<RepoInfo>;
  statusAndStats(worktreePath: string): Promise<StatusAndStats>;
  fileDiffHunks(worktreePath: string, file: string, staged: boolean): Promise<HunkBundle>;
  gitLog(repoPath: string, limit?: number): Promise<CommitInfo[]>;
  commitDetail(repoPath: string, oid: string): Promise<CommitDetail>;
  commitDiff(repoPath: string, oid: string): Promise<CommitDiff>;
  stage(worktreePath: string, paths: string[]): Promise<void>;
  unstage(worktreePath: string, paths: string[]): Promise<void>;
  stageAll(worktreePath: string): Promise<void>;
  unstageAll(worktreePath: string): Promise<void>;
  commit(worktreePath: string, message: string): Promise<string>;
  discard(worktreePath: string, paths: string[]): Promise<void>;
  checkoutRef(repoPath: string, name: string): Promise<void>;
  createBranch(repoPath: string, name: string, start: string): Promise<void>;
  resetTo(repoPath: string, oid: string, mode: "soft" | "mixed" | "hard"): Promise<void>;
  revertCommit(repoPath: string, oid: string): Promise<string>;
}

// Build the git surface for a workspace's location. Local repos route to the
// existing `api.*` commands unchanged. Remote repos route every op to the
// connected daemon via `api.remoteGit(host, method, params)` — the `method`
// names and `params` keys here MUST match the daemon's git method table exactly.
export function makeGitApi(location: Location): GitApi {
  if (location.kind === "remote") {
    const host = location.host;
    const call = <T>(method: string, params: Record<string, unknown>): Promise<T> =>
      api.remoteGit(host, method, params) as Promise<T>;
    return {
      // The daemon's RepoInfo has no `location` (the Rust struct doesn't carry
      // one) — attach the remote location here, exactly as `withLocation`
      // (lib/ipc.ts) does for the local commands. Without this a `refreshRepoMeta`
      // that replaces `repo` with the fetched info would drop the workspace's
      // location and the next `makeGitApi(ws.repo.location)` would throw.
      repoInfo: (path) =>
        call<RepoInfo>("repo_info", { path }).then((info) => ({ ...info, location })),
      statusAndStats: (worktreePath) => call<StatusAndStats>("status_and_stats", { worktreePath }),
      fileDiffHunks: (worktreePath, file, staged) =>
        call<HunkBundle>("file_diff_hunks", { worktreePath, file, staged }),
      gitLog: (repoPath, limit = 200) => call<CommitInfo[]>("git_log", { repoPath, limit }),
      commitDetail: (repoPath, oid) => call<CommitDetail>("commit_detail", { repoPath, oid }),
      commitDiff: (repoPath, oid) => call<CommitDiff>("commit_diff", { repoPath, oid }),
      stage: (worktreePath, paths) => call<void>("stage_paths", { worktreePath, paths }),
      unstage: (worktreePath, paths) => call<void>("unstage_paths", { worktreePath, paths }),
      stageAll: (worktreePath) => call<void>("stage_all", { worktreePath }),
      unstageAll: (worktreePath) => call<void>("unstage_all", { worktreePath }),
      commit: (worktreePath, message) => call<string>("commit", { worktreePath, message }),
      discard: (worktreePath, paths) => call<void>("discard_paths", { worktreePath, paths }),
      checkoutRef: (repoPath, name) => call<void>("checkout_ref", { repoPath, name }),
      createBranch: (repoPath, name, start) =>
        call<void>("create_branch", { repoPath, name, start }),
      resetTo: (repoPath, oid, mode) => call<void>("reset_to", { repoPath, oid, mode }),
      revertCommit: (repoPath, oid) => call<string>("revert_commit", { repoPath, oid }),
    };
  }
  return {
    repoInfo: (path) => api.repoInfo(path),
    statusAndStats: (worktreePath) => api.statusAndStats(worktreePath),
    fileDiffHunks: (worktreePath, file, staged) => api.fileDiffHunks(worktreePath, file, staged),
    gitLog: (repoPath, limit) => api.gitLog(repoPath, limit),
    commitDetail: (repoPath, oid) => api.commitDetail(repoPath, oid),
    commitDiff: (repoPath, oid) => api.commitDiff(repoPath, oid),
    stage: (worktreePath, paths) => api.stage(worktreePath, paths),
    unstage: (worktreePath, paths) => api.unstage(worktreePath, paths),
    stageAll: (worktreePath) => api.stageAll(worktreePath),
    unstageAll: (worktreePath) => api.unstageAll(worktreePath),
    commit: (worktreePath, message) => api.commit(worktreePath, message),
    discard: (worktreePath, paths) => api.discard(worktreePath, paths),
    checkoutRef: (repoPath, name) => api.checkoutRef(repoPath, name),
    createBranch: (repoPath, name, start) => api.createBranch(repoPath, name, start),
    resetTo: (repoPath, oid, mode) => api.resetTo(repoPath, oid, mode),
    revertCommit: (repoPath, oid) => api.revertCommit(repoPath, oid),
  };
}
