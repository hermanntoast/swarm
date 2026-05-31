// SPDX-License-Identifier: GPL-3.0-or-later
// Session snapshot persisted to a file by the Rust core (~/.swarm/session.json).
// Like cmux, we restore the *layout* + working dirs and re-spawn terminals
// (resuming agent sessions) — live process state is not checkpointed.
import type { Layout } from "./layout";
import type { Location } from "./types";
import { api } from "./ipc";

interface SnapPane {
  paneId: string;
  tabId: string;
  agentId: string;
  command: string;
  args: string[];
  cwd: string;
  title: string;
  sessionId?: string;
}
interface SnapTab {
  id: string;
  layout: Layout;
  activeLeaf: string;
}
interface SnapWorkspace {
  id: string;
  repoPath: string;
  // Optional user-set display-name override (falls back to the repo folder name).
  name?: string;
  // Where the workspace's repo lives. v1 snapshots predate this field; the
  // migration fills it with `{ kind: "local" }`.
  location: Location;
  panel: string;
  activeTab: string | null;
  tabs: SnapTab[];
  panes: SnapPane[];
}
export interface Snap {
  v: 2;
  activeWorkspaceId: string | null;
  workspaces: SnapWorkspace[];
}

export function saveSnap(s: Snap): void {
  api.saveSession(JSON.stringify(s)).catch(() => {});
}

const LOCAL: Location = { kind: "local" };

// A workspace's location is trusted only when it's a well-formed local/remote
// tag; anything else (missing, wrong shape) falls back to local.
function normalizeLocation(loc: unknown): Location {
  if (loc && typeof loc === "object") {
    const l = loc as Record<string, unknown>;
    if (l.kind === "local") return LOCAL;
    if (l.kind === "remote" && typeof l.host === "string" && typeof l.path === "string") {
      return { kind: "remote", host: l.host, path: l.path };
    }
  }
  return LOCAL;
}

// Migrate a parsed session blob to the current `Snap` shape (v2). Pure: no I/O.
// - null / non-object / unrecognized => null
// - v2 => validated, each workspace's `location` normalized (missing => local)
// - v1, or a legacy blob with no `v` but a `workspaces` array => upgraded to v2
//   by stamping every workspace with `{ kind: "local" }`.
export function migrateSnap(raw: unknown): Snap | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  if (!Array.isArray(obj.workspaces)) return null;
  // A missing version is treated as the original v1 (the first shipped schema).
  const v = obj.v;
  if (v !== undefined && v !== 1 && v !== 2) return null;

  const activeWorkspaceId =
    typeof obj.activeWorkspaceId === "string" ? obj.activeWorkspaceId : null;
  const workspaces: SnapWorkspace[] = obj.workspaces.map((w) => {
    const ws = w as SnapWorkspace;
    return { ...ws, location: normalizeLocation((ws as { location?: unknown }).location) };
  });
  return { v: 2, activeWorkspaceId, workspaces };
}

export async function loadSnap(): Promise<Snap | null> {
  try {
    const raw = await api.loadSession();
    return raw ? migrateSnap(JSON.parse(raw)) : null;
  } catch {
    return null;
  }
}
