// SPDX-License-Identifier: GPL-3.0-or-later
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { PtyHandle, WireUpdate } from "../types";

// Mock the IPC boundary. makePtyApi only forwards to these spies; the routing
// logic (which spy a location targets, and how the host threads through) runs
// for real.
vi.mock("../ipc", () => ({
  api: {
    ptySpawn: vi.fn(),
    ptyWrite: vi.fn(),
    ptyResize: vi.fn(),
    ptyKill: vi.fn(),
    remotePtySpawn: vi.fn(),
    remotePtyWrite: vi.fn(),
    remotePtyResize: vi.fn(),
    remotePtyKill: vi.fn(),
  },
}));

import { api } from "../ipc";
import { makePtyApi } from "../pty";

const m = api as unknown as Record<string, ReturnType<typeof vi.fn>>;

const HANDLE: PtyHandle = { id: "pty-1", token: "tok-1" };
const OPTS = { cwd: "/repo", command: "bash", args: ["-l"], cols: 80, rows: 24 };
const onUpdate = (_u: WireUpdate) => {};

beforeEach(() => {
  vi.clearAllMocks();
});

describe("makePtyApi — local", () => {
  it("routes spawn/write/resize/kill to the local api.pty* commands", async () => {
    const handle: PtyHandle = { id: "p", token: "t" };
    m.ptySpawn.mockResolvedValue(handle);
    const pty = makePtyApi({ kind: "local" });

    await expect(pty.spawn(OPTS, onUpdate)).resolves.toBe(handle);
    expect(m.ptySpawn).toHaveBeenCalledWith(OPTS, onUpdate);

    await pty.write(HANDLE, "hi");
    expect(m.ptyWrite).toHaveBeenCalledWith(HANDLE, "hi");

    await pty.resize(HANDLE, 100, 40);
    expect(m.ptyResize).toHaveBeenCalledWith(HANDLE, 100, 40);

    await pty.kill(HANDLE);
    expect(m.ptyKill).toHaveBeenCalledWith(HANDLE);

    // Local path never touches the remote IPC.
    expect(m.remotePtySpawn).not.toHaveBeenCalled();
    expect(m.remotePtyWrite).not.toHaveBeenCalled();
    expect(m.remotePtyResize).not.toHaveBeenCalled();
    expect(m.remotePtyKill).not.toHaveBeenCalled();
  });
});

describe("makePtyApi — remote", () => {
  it("routes to api.remotePty* with the host threaded through every call", async () => {
    const handle: PtyHandle = { id: "rp", token: "rt" };
    m.remotePtySpawn.mockResolvedValue(handle);
    const pty = makePtyApi({ kind: "remote", host: "build-box", path: "/srv/app" });

    await expect(pty.spawn(OPTS, onUpdate)).resolves.toBe(handle);
    expect(m.remotePtySpawn).toHaveBeenCalledWith("build-box", OPTS, onUpdate);

    await pty.write(HANDLE, "ls\n");
    expect(m.remotePtyWrite).toHaveBeenCalledWith("build-box", HANDLE, "ls\n");

    await pty.resize(HANDLE, 120, 50);
    expect(m.remotePtyResize).toHaveBeenCalledWith("build-box", HANDLE, 120, 50);

    await pty.kill(HANDLE);
    expect(m.remotePtyKill).toHaveBeenCalledWith("build-box", HANDLE);

    // Remote path never touches the local IPC.
    expect(m.ptySpawn).not.toHaveBeenCalled();
    expect(m.ptyWrite).not.toHaveBeenCalled();
    expect(m.ptyResize).not.toHaveBeenCalled();
    expect(m.ptyKill).not.toHaveBeenCalled();
  });

  it("addresses each remote pane to its own host", async () => {
    const a = makePtyApi({ kind: "remote", host: "host-a", path: "/a" });
    const b = makePtyApi({ kind: "remote", host: "host-b", path: "/b" });
    await a.write(HANDLE, "x");
    await b.write(HANDLE, "y");
    expect(m.remotePtyWrite).toHaveBeenNthCalledWith(1, "host-a", HANDLE, "x");
    expect(m.remotePtyWrite).toHaveBeenNthCalledWith(2, "host-b", HANDLE, "y");
  });
});
