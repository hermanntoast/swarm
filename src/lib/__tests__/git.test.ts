// SPDX-License-Identifier: GPL-3.0-or-later
import { beforeEach, describe, expect, it, vi } from "vitest";

// Mock the IPC boundary. makeGitApi only forwards to these spies; the routing
// logic (local api.* vs the host-addressed remoteGit dispatch, and the exact
// daemon method names + param shapes) runs for real.
vi.mock("../ipc", () => ({
  api: {
    repoInfo: vi.fn(),
    statusAndStats: vi.fn(),
    fileDiffHunks: vi.fn(),
    gitLog: vi.fn(),
    commitDetail: vi.fn(),
    commitDiff: vi.fn(),
    stage: vi.fn(),
    unstage: vi.fn(),
    stageAll: vi.fn(),
    unstageAll: vi.fn(),
    commit: vi.fn(),
    discard: vi.fn(),
    checkoutRef: vi.fn(),
    createBranch: vi.fn(),
    resetTo: vi.fn(),
    revertCommit: vi.fn(),
    remoteGit: vi.fn(),
  },
}));

import { api } from "../ipc";
import { makeGitApi } from "../git";

const m = api as unknown as Record<string, ReturnType<typeof vi.fn>>;

beforeEach(() => {
  vi.clearAllMocks();
});

describe("makeGitApi — local", () => {
  it("forwards every method to the matching local api.* command unchanged", async () => {
    const git = makeGitApi({ kind: "local" });

    await git.repoInfo("/repo");
    expect(m.repoInfo).toHaveBeenCalledWith("/repo");

    await git.statusAndStats("/repo");
    expect(m.statusAndStats).toHaveBeenCalledWith("/repo");

    await git.fileDiffHunks("/repo", "a.txt", true);
    expect(m.fileDiffHunks).toHaveBeenCalledWith("/repo", "a.txt", true);

    await git.gitLog("/repo", 50);
    expect(m.gitLog).toHaveBeenCalledWith("/repo", 50);

    await git.commitDetail("/repo", "deadbee");
    expect(m.commitDetail).toHaveBeenCalledWith("/repo", "deadbee");

    await git.commitDiff("/repo", "deadbee");
    expect(m.commitDiff).toHaveBeenCalledWith("/repo", "deadbee");

    await git.stage("/repo", ["a.txt"]);
    expect(m.stage).toHaveBeenCalledWith("/repo", ["a.txt"]);

    await git.unstage("/repo", ["a.txt"]);
    expect(m.unstage).toHaveBeenCalledWith("/repo", ["a.txt"]);

    await git.stageAll("/repo");
    expect(m.stageAll).toHaveBeenCalledWith("/repo");

    await git.unstageAll("/repo");
    expect(m.unstageAll).toHaveBeenCalledWith("/repo");

    await git.commit("/repo", "msg");
    expect(m.commit).toHaveBeenCalledWith("/repo", "msg");

    await git.discard("/repo", ["a.txt"]);
    expect(m.discard).toHaveBeenCalledWith("/repo", ["a.txt"]);

    await git.checkoutRef("/repo", "main");
    expect(m.checkoutRef).toHaveBeenCalledWith("/repo", "main");

    await git.createBranch("/repo", "feat", "main");
    expect(m.createBranch).toHaveBeenCalledWith("/repo", "feat", "main");

    await git.resetTo("/repo", "deadbee", "hard");
    expect(m.resetTo).toHaveBeenCalledWith("/repo", "deadbee", "hard");

    await git.revertCommit("/repo", "deadbee");
    expect(m.revertCommit).toHaveBeenCalledWith("/repo", "deadbee");

    // The local path never touches the remote dispatch.
    expect(m.remoteGit).not.toHaveBeenCalled();
  });

  it("returns the local command's result", async () => {
    m.statusAndStats.mockResolvedValueOnce({
      changes: [],
      stats: { filesChanged: 0, insertions: 0, deletions: 0 },
    });
    const git = makeGitApi({ kind: "local" });
    await expect(git.statusAndStats("/repo")).resolves.toEqual({
      changes: [],
      stats: { filesChanged: 0, insertions: 0, deletions: 0 },
    });
  });
});

describe("makeGitApi — remote", () => {
  const loc = { kind: "remote" as const, host: "build-box", path: "/srv/app" };

  it("routes every method to remoteGit with the daemon method name + param shape", async () => {
    m.remoteGit.mockResolvedValue(undefined);
    const git = makeGitApi(loc);

    await git.repoInfo("/srv/app");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "repo_info", { path: "/srv/app" });

    await git.statusAndStats("/srv/app");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "status_and_stats", {
      worktreePath: "/srv/app",
    });

    await git.fileDiffHunks("/srv/app", "a.txt", true);
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "file_diff_hunks", {
      worktreePath: "/srv/app",
      file: "a.txt",
      staged: true,
    });

    await git.gitLog("/srv/app", 300);
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "git_log", {
      repoPath: "/srv/app",
      limit: 300,
    });

    await git.commitDetail("/srv/app", "deadbee");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "commit_detail", {
      repoPath: "/srv/app",
      oid: "deadbee",
    });

    await git.commitDiff("/srv/app", "deadbee");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "commit_diff", {
      repoPath: "/srv/app",
      oid: "deadbee",
    });

    await git.stage("/srv/app", ["a.txt"]);
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "stage_paths", {
      worktreePath: "/srv/app",
      paths: ["a.txt"],
    });

    await git.unstage("/srv/app", ["a.txt"]);
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "unstage_paths", {
      worktreePath: "/srv/app",
      paths: ["a.txt"],
    });

    await git.stageAll("/srv/app");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "stage_all", {
      worktreePath: "/srv/app",
    });

    await git.unstageAll("/srv/app");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "unstage_all", {
      worktreePath: "/srv/app",
    });

    await git.commit("/srv/app", "msg");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "commit", {
      worktreePath: "/srv/app",
      message: "msg",
    });

    await git.discard("/srv/app", ["a.txt"]);
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "discard_paths", {
      worktreePath: "/srv/app",
      paths: ["a.txt"],
    });

    await git.checkoutRef("/srv/app", "main");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "checkout_ref", {
      repoPath: "/srv/app",
      name: "main",
    });

    await git.createBranch("/srv/app", "feat", "main");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "create_branch", {
      repoPath: "/srv/app",
      name: "feat",
      start: "main",
    });

    await git.resetTo("/srv/app", "deadbee", "hard");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "reset_to", {
      repoPath: "/srv/app",
      oid: "deadbee",
      mode: "hard",
    });

    await git.revertCommit("/srv/app", "deadbee");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "revert_commit", {
      repoPath: "/srv/app",
      oid: "deadbee",
    });

    // The remote path never touches the local IPC.
    expect(m.statusAndStats).not.toHaveBeenCalled();
    expect(m.stage).not.toHaveBeenCalled();
    expect(m.commit).not.toHaveBeenCalled();
  });

  it("defaults gitLog's limit to 200 when omitted", async () => {
    m.remoteGit.mockResolvedValue([]);
    await makeGitApi(loc).gitLog("/srv/app");
    expect(m.remoteGit).toHaveBeenCalledWith("build-box", "git_log", {
      repoPath: "/srv/app",
      limit: 200,
    });
  });

  it("returns the daemon's serialized result cast to the local shape", async () => {
    m.remoteGit.mockResolvedValueOnce({
      changes: [
        { path: "a.txt", oldPath: null, status: "modified", staged: false, unstaged: true },
      ],
      stats: { filesChanged: 1, insertions: 2, deletions: 1 },
    });
    const res = await makeGitApi(loc).statusAndStats("/srv/app");
    expect(res.changes).toHaveLength(1);
    expect(res.stats.filesChanged).toBe(1);
  });

  it("addresses each remote workspace to its own host", async () => {
    m.remoteGit.mockResolvedValue(undefined);
    const a = makeGitApi({ kind: "remote", host: "host-a", path: "/a" });
    const b = makeGitApi({ kind: "remote", host: "host-b", path: "/b" });
    await a.statusAndStats("/a");
    await b.statusAndStats("/b");
    expect(m.remoteGit).toHaveBeenNthCalledWith(1, "host-a", "status_and_stats", {
      worktreePath: "/a",
    });
    expect(m.remoteGit).toHaveBeenNthCalledWith(2, "host-b", "status_and_stats", {
      worktreePath: "/b",
    });
  });
});
