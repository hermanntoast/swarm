// SPDX-License-Identifier: GPL-3.0-or-later
import { useCallback, useEffect, useState } from "react";
import { Modal } from "./Modal";
import { api } from "../lib/ipc";
import { useStore } from "../store";
import type { RemoteDirListing } from "../lib/types";

// Add a REMOTE (SSH) workspace in two steps:
//   1. Host — pick (or type) a host, then Connect. This registers/confirms the
//      host (native prompt in Rust) and opens the SSH connection.
//   2. Path — browse the SERVER's filesystem (the login already happened) to
//      pick a project folder, with type-ahead and click-to-descend navigation.
// The host field is seeded from `~/.ssh/config` aliases but stays free-text so
// an unlisted host can be typed.
export function RemoteAddModal({ onClose }: { onClose: () => void }) {
  const connectRemoteHost = useStore((s) => s.connectRemoteHost);
  const addRemoteWorkspace = useStore((s) => s.addRemoteWorkspace);

  const [hosts, setHosts] = useState<string[]>([]);
  const [host, setHost] = useState("");
  const [connectedHost, setConnectedHost] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  // Seed the datalist from the user's SSH config (best-effort — an empty list
  // just means free-text entry only).
  useEffect(() => {
    let cancelled = false;
    api
      .sshConfigHosts()
      .then((h) => {
        if (!cancelled) setHosts(h);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, []);

  const connect = async (e: React.FormEvent) => {
    e.preventDefault();
    const h = host.trim();
    if (!h || busy) return;
    setBusy(true);
    try {
      // Native confirm + SSH bootstrap happen here. A null return = the user
      // cancelled the trust prompt or the connection failed (the store surfaces
      // the error on its banner) — stay on step 1 so they can retry.
      const ctx = await connectRemoteHost(h);
      if (ctx !== null) setConnectedHost(h);
    } finally {
      setBusy(false);
    }
  };

  if (!connectedHost) {
    return (
      <Modal onClose={onClose} labelledBy="remote-add-title">
        <form onSubmit={connect} className="p-4">
          <h2 id="remote-add-title" className="mb-1 text-md font-semibold text-[var(--color-text)]">
            Add Remote Project
          </h2>
          <p className="mb-3 text-sm text-[var(--color-muted)]">
            Connect over SSH. You'll be asked to confirm the host before swarm trusts it, then you
            can browse the server to pick a folder.
          </p>

          <label htmlFor="remote-host" className="mb-1 block text-sm text-[var(--color-muted)]">
            Host
          </label>
          <input
            id="remote-host"
            list="remote-host-options"
            aria-labelledby="remote-add-title"
            autoFocus
            value={host}
            onChange={(e) => setHost(e.target.value)}
            placeholder="user@server or an SSH config alias"
            spellCheck={false}
            autoCapitalize="off"
            autoCorrect="off"
            className="field"
          />
          <datalist id="remote-host-options">
            {hosts.map((h) => (
              <option key={h} value={h} />
            ))}
          </datalist>

          <div className="mt-4 flex justify-end gap-2">
            <button type="button" onClick={onClose} className="btn h-9 text-base">
              Cancel
            </button>
            <button
              type="submit"
              disabled={!host.trim() || busy}
              className="btn btn-accent h-9 text-base"
            >
              {busy ? "Connecting…" : "Connect"}
            </button>
          </div>
        </form>
      </Modal>
    );
  }

  return (
    <RemotePathPicker
      host={connectedHost}
      onClose={onClose}
      onAdd={async (path) => {
        await addRemoteWorkspace(connectedHost, path);
        onClose();
      }}
    />
  );
}

// Step 2: browse the connected server's directory tree. Navigation is driven by
// `remoteListDir`, which resolves `~`/symlinks and returns the canonical path,
// its parent, and immediate subdirectories (repos flagged). The text field is a
// type-ahead: its datalist offers the current directory's children, and Enter
// (or Go) lists whatever absolute/`~` path is typed.
function RemotePathPicker({
  host,
  onClose,
  onAdd,
}: {
  host: string;
  onClose: () => void;
  onAdd: (path: string) => Promise<void>;
}) {
  const [listing, setListing] = useState<RemoteDirListing | null>(null);
  const [query, setQuery] = useState("~");
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [adding, setAdding] = useState(false);

  const browse = useCallback(
    async (path: string) => {
      setLoading(true);
      setError(null);
      try {
        const res = await api.remoteListDir(host, path);
        setListing(res);
        setQuery(res.path);
      } catch (e) {
        setError(String(e));
      } finally {
        setLoading(false);
      }
    },
    [host],
  );

  // Start at the server home.
  useEffect(() => {
    void browse("~");
  }, [browse]);

  const current = listing?.path ?? "~";

  return (
    <Modal onClose={onClose} labelledBy="remote-path-title">
      <div className="flex w-[32rem] max-w-full flex-col p-4">
        <h2 id="remote-path-title" className="mb-1 text-md font-semibold text-[var(--color-text)]">
          Choose a folder on {host}
        </h2>
        <p className="mb-3 text-sm text-[var(--color-muted)]">
          Browse the server and pick a project folder. Repositories are marked ◆.
        </p>

        <form
          onSubmit={(e) => {
            e.preventDefault();
            if (!loading) void browse(query.trim() || "~");
          }}
          className="mb-2 flex gap-2"
        >
          <input
            aria-label="Remote path"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            list="remote-path-options"
            placeholder="~"
            spellCheck={false}
            autoCapitalize="off"
            autoCorrect="off"
            className="field flex-1"
          />
          <datalist id="remote-path-options">
            {listing?.entries.map((e) => (
              <option key={e.name} value={joinPath(listing.path, e.name)} />
            ))}
          </datalist>
          <button type="submit" disabled={loading} className="btn h-9 text-base">
            Go
          </button>
        </form>

        <div className="mb-3 h-64 overflow-auto rounded border border-[var(--color-border)] bg-[var(--color-bg)]">
          {listing?.parent && (
            <button
              type="button"
              onClick={() => void browse(listing.parent as string)}
              disabled={loading}
              className="block w-full px-3 py-1.5 text-left text-sm text-[var(--color-muted)] hover:bg-[var(--color-surface)]"
            >
              ‹ ..
            </button>
          )}
          {listing?.entries.length === 0 && !loading && (
            <div className="px-3 py-2 text-sm text-[var(--color-muted)]">No subfolders here.</div>
          )}
          {listing?.entries.map((entry) => (
            <button
              key={entry.name}
              type="button"
              onClick={() => void browse(joinPath(listing.path, entry.name))}
              disabled={loading}
              className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-sm text-[var(--color-text)] hover:bg-[var(--color-surface)]"
            >
              <span className="w-3 text-[var(--color-accent)]">{entry.isRepo ? "◆" : ""}</span>
              <span className="truncate">{entry.name}</span>
            </button>
          ))}
          {loading && <div className="px-3 py-2 text-sm text-[var(--color-muted)]">Loading…</div>}
        </div>

        {error && <p className="mb-2 text-sm text-[var(--color-danger)]">{error}</p>}

        <div className="flex items-center justify-between gap-2">
          <span className="truncate text-xs text-[var(--color-muted)]" title={current}>
            {current}
          </span>
          <div className="flex gap-2">
            <button type="button" onClick={onClose} className="btn h-9 text-base">
              Cancel
            </button>
            <button
              type="button"
              disabled={adding || loading || !listing}
              onClick={async () => {
                setAdding(true);
                try {
                  await onAdd(current);
                } finally {
                  setAdding(false);
                }
              }}
              className="btn btn-accent h-9 text-base"
            >
              {adding ? "Adding…" : "Add this folder"}
            </button>
          </div>
        </div>
      </div>
    </Modal>
  );
}

// Join a resolved absolute base with a child name. The base is canonical (no
// trailing slash except at root `/`), so a single separator is always correct.
function joinPath(base: string, name: string): string {
  return base === "/" ? `/${name}` : `${base}/${name}`;
}
