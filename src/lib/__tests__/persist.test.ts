// SPDX-License-Identifier: GPL-3.0-or-later
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { leaf } from "../layout";
import { loadSnap, migrateSnap, type Snap, saveSnap } from "../persist";

// Mock the Tauri IPC boundary — persist.ts must not touch the real backend.
vi.mock("../ipc", () => ({
  api: {
    saveSession: vi.fn(),
    loadSession: vi.fn(),
  },
}));

import { api } from "../ipc";

const sampleSnap = (): Snap => ({
  v: 2,
  activeWorkspaceId: "ws-1",
  workspaces: [
    {
      id: "ws-1",
      repoPath: "/repo",
      location: { kind: "local" },
      panel: "terminals",
      activeTab: "tab-1",
      tabs: [{ id: "tab-1", layout: leaf("pane-1"), activeLeaf: "pane-1" }],
      panes: [
        {
          paneId: "pane-1",
          tabId: "tab-1",
          agentId: "claude",
          command: "claude",
          args: [],
          cwd: "/repo",
          title: "Claude Code",
          sessionId: "uuid-1",
        },
      ],
    },
  ],
});

beforeEach(() => {
  vi.mocked(api.saveSession).mockResolvedValue(undefined);
  vi.mocked(api.loadSession).mockReset();
});

afterEach(() => {
  vi.clearAllMocks();
});

describe("saveSnap", () => {
  it("serializes the snapshot and forwards it to the backend", () => {
    const snap = sampleSnap();
    saveSnap(snap);
    expect(api.saveSession).toHaveBeenCalledTimes(1);
    const arg = vi.mocked(api.saveSession).mock.calls[0][0];
    expect(JSON.parse(arg)).toEqual(snap);
  });

  it("swallows backend rejections without throwing", () => {
    vi.mocked(api.saveSession).mockRejectedValue(new Error("disk full"));
    expect(() => saveSnap(sampleSnap())).not.toThrow();
  });
});

describe("loadSnap", () => {
  it("parses a stored snapshot", async () => {
    const snap = sampleSnap();
    vi.mocked(api.loadSession).mockResolvedValue(JSON.stringify(snap));
    await expect(loadSnap()).resolves.toEqual(snap);
  });

  it("returns null when nothing is stored", async () => {
    vi.mocked(api.loadSession).mockResolvedValue(null);
    await expect(loadSnap()).resolves.toBeNull();
  });

  it("returns null on malformed JSON", async () => {
    vi.mocked(api.loadSession).mockResolvedValue("{not json");
    await expect(loadSnap()).resolves.toBeNull();
  });

  it("returns null when the backend call rejects", async () => {
    vi.mocked(api.loadSession).mockRejectedValue(new Error("ipc down"));
    await expect(loadSnap()).resolves.toBeNull();
  });

  it("migrates a v1 file read from the backend to v2", async () => {
    const v1 = { ...sampleSnap(), v: 1 };
    // Drop the field a real v1 file wouldn't have.
    v1.workspaces = v1.workspaces.map(({ location: _loc, ...rest }) => rest) as never;
    vi.mocked(api.loadSession).mockResolvedValue(JSON.stringify(v1));
    const loaded = await loadSnap();
    expect(loaded?.v).toBe(2);
    expect(loaded?.workspaces[0].location).toEqual({ kind: "local" });
  });
});

describe("migrateSnap", () => {
  // A v1 workspace, as it would appear on disk before the `location` field.
  const v1Workspace = (id: string, repoPath: string) => ({
    id,
    repoPath,
    panel: "scm",
    activeTab: "tab-1",
    tabs: [{ id: "tab-1", layout: leaf("pane-1"), activeLeaf: "pane-1" }],
    panes: [
      {
        paneId: "pane-1",
        tabId: "tab-1",
        agentId: "claude",
        command: "claude",
        args: ["--foo"],
        cwd: repoPath,
        title: "Claude Code",
        sessionId: "uuid-1",
      },
    ],
  });

  it("migrates a v1 snapshot with two workspaces to v2 with local locations", () => {
    const raw = {
      v: 1,
      activeWorkspaceId: "ws-1",
      workspaces: [v1Workspace("ws-1", "/a"), v1Workspace("ws-2", "/b")],
    };
    const out = migrateSnap(raw);
    expect(out?.v).toBe(2);
    expect(out?.activeWorkspaceId).toBe("ws-1");
    expect(out?.workspaces).toHaveLength(2);
    for (const ws of out!.workspaces) {
      expect(ws.location).toEqual({ kind: "local" });
    }
    // Non-location fields are preserved verbatim.
    expect(out?.workspaces[0].id).toBe("ws-1");
    expect(out?.workspaces[0].repoPath).toBe("/a");
    expect(out?.workspaces[0].tabs).toEqual(v1Workspace("ws-1", "/a").tabs);
    expect(out?.workspaces[0].panes).toEqual(v1Workspace("ws-1", "/a").panes);
    expect(out?.workspaces[1].repoPath).toBe("/b");
  });

  it("treats a legacy blob with no version but a workspaces array as v1", () => {
    const raw = {
      activeWorkspaceId: "ws-1",
      workspaces: [v1Workspace("ws-1", "/a")],
    };
    const out = migrateSnap(raw);
    expect(out?.v).toBe(2);
    expect(out?.workspaces[0].location).toEqual({ kind: "local" });
  });

  it("round-trips a v2 snapshot and fills a missing location with local", () => {
    const raw = {
      v: 2,
      activeWorkspaceId: "ws-1",
      workspaces: [{ ...v1Workspace("ws-1", "/a") }], // no location field
    };
    const out = migrateSnap(raw);
    expect(out?.v).toBe(2);
    expect(out?.workspaces[0].location).toEqual({ kind: "local" });
  });

  it("preserves a v2 remote workspace location", () => {
    const remote = { kind: "remote", host: "build-box", path: "/srv/repo" };
    const raw = {
      v: 2,
      activeWorkspaceId: "ws-1",
      workspaces: [{ ...v1Workspace("ws-1", "/a"), location: remote }],
    };
    const out = migrateSnap(raw);
    expect(out?.workspaces[0].location).toEqual(remote);
  });

  it("drops a malformed location (remote missing host) back to local", () => {
    const raw = {
      v: 2,
      activeWorkspaceId: null,
      workspaces: [{ ...v1Workspace("ws-1", "/a"), location: { kind: "remote", path: "/srv" } }],
    };
    const out = migrateSnap(raw);
    expect(out?.workspaces[0].location).toEqual({ kind: "local" });
  });

  it("coerces a non-string activeWorkspaceId to null", () => {
    const raw = { v: 2, activeWorkspaceId: 42, workspaces: [v1Workspace("ws-1", "/a")] };
    expect(migrateSnap(raw)?.activeWorkspaceId).toBeNull();
  });

  it.each([
    ["null", null],
    ["empty object", {}],
    ["unknown version", { v: 99, workspaces: [] }],
    ["non-object", 7],
    ["a string", "nope"],
    ["workspaces not an array", { v: 1, workspaces: "oops" }],
  ])("returns null for %s", (_label, input) => {
    expect(migrateSnap(input as unknown)).toBeNull();
  });
});
