// SPDX-License-Identifier: GPL-3.0-or-later
import { api } from "./ipc";
import type { Location, PtyHandle, WireUpdate } from "./types";

// Options for spawning a PTY — identical shape for local and remote (the remote
// daemon runs the same serve loop, so the command/env/size contract is the same).
export interface PtySpawnOpts {
  cwd: string;
  command: string;
  args?: string[];
  env?: [string, string][];
  cols: number;
  rows: number;
}

// A location-agnostic PTY surface. Terminal.tsx drives a pane through one of
// these so it never branches on local-vs-remote at every call site: the router
// closes over the pane's workspace `location` once and forwards each call to
// either the local `api.pty*` IPC or the host-addressed `api.remotePty*` IPC.
export interface PtyApi {
  spawn(opts: PtySpawnOpts, onUpdate: (u: WireUpdate) => void): Promise<PtyHandle>;
  write(handle: PtyHandle, data: string): Promise<void>;
  resize(handle: PtyHandle, cols: number, rows: number): Promise<void>;
  scroll(handle: PtyHandle, delta: number): Promise<void>;
  selectionText(handle: PtyHandle, start: [number, number], end: [number, number]): Promise<string>;
  setVisible(handle: PtyHandle, visible: boolean): Promise<void>;
  kill(handle: PtyHandle): Promise<void>;
}

// Build the PTY surface for a pane's location. Local panes route to the existing
// `api.pty*` commands unchanged. Remote panes route to `api.remotePty*`, with the
// SSH `host` threaded through from the location — so a remote handle is addressed
// to its daemon for every write/resize/kill. The remote spawn streams frames over
// the SAME grid Channel the local terminal renders from, so rendering is identical.
export function makePtyApi(location: Location): PtyApi {
  if (location.kind === "remote") {
    const host = location.host;
    return {
      spawn: (opts, onUpdate) => api.remotePtySpawn(host, opts, onUpdate),
      write: (handle, data) => api.remotePtyWrite(host, handle, data),
      resize: (handle, cols, rows) => api.remotePtyResize(host, handle, cols, rows),
      scroll: (handle, delta) => api.remotePtyScroll(host, handle, delta),
      selectionText: (handle, start, end) => api.remotePtySelectionText(host, handle, start, end),
      setVisible: (handle, visible) => api.remotePtySetVisible(host, handle, visible),
      kill: (handle) => api.remotePtyKill(host, handle),
    };
  }
  return {
    spawn: (opts, onUpdate) => api.ptySpawn(opts, onUpdate),
    write: (handle, data) => api.ptyWrite(handle, data),
    resize: (handle, cols, rows) => api.ptyResize(handle, cols, rows),
    scroll: (handle, delta) => api.ptyScroll(handle, delta),
    selectionText: (handle, start, end) => api.ptySelectionText(handle, start, end),
    setVisible: (handle, visible) => api.ptySetVisible(handle, visible),
    kill: (handle) => api.ptyKill(handle),
  };
}
