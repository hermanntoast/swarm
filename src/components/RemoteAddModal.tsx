// SPDX-License-Identifier: GPL-3.0-or-later
import { useEffect, useState } from "react";
import { Modal } from "./Modal";
import { api } from "../lib/ipc";
import { useStore } from "../store";

// Add a REMOTE (SSH) workspace: pick (or type) a host and a path on it, then hand
// off to `store.addRemoteWorkspace`, which registers/confirms the host (native
// prompt in Rust), opens the connection, and creates the workspace. The host
// field is seeded from `~/.ssh/config` aliases but stays free-text so an unlisted
// host can be typed; the path defaults to the remote home (`~`).
export function RemoteAddModal({ onClose }: { onClose: () => void }) {
  const addRemoteWorkspace = useStore((s) => s.addRemoteWorkspace);
  const [hosts, setHosts] = useState<string[]>([]);
  const [host, setHost] = useState("");
  const [path, setPath] = useState("~");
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

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    const h = host.trim();
    if (!h || busy) return;
    setBusy(true);
    try {
      await addRemoteWorkspace(h, path);
    } finally {
      // addRemoteWorkspace surfaces its own errors on the store banner; close
      // regardless so the modal doesn't trap the user on a cancelled confirm.
      onClose();
    }
  };

  return (
    <Modal onClose={onClose} labelledBy="remote-add-title">
      <form onSubmit={submit} className="p-4">
        <h2 id="remote-add-title" className="mb-1 text-md font-semibold text-[var(--color-text)]">
          Add Remote Project
        </h2>
        <p className="mb-3 text-sm text-[var(--color-muted)]">
          Connect over SSH. You'll be asked to confirm the host before swarm trusts it.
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

        <label htmlFor="remote-path" className="mb-1 mt-3 block text-sm text-[var(--color-muted)]">
          Path
        </label>
        <input
          id="remote-path"
          value={path}
          onChange={(e) => setPath(e.target.value)}
          placeholder="~"
          spellCheck={false}
          autoCapitalize="off"
          autoCorrect="off"
          className="field"
        />

        <div className="mt-4 flex justify-end gap-2">
          <button type="button" onClick={onClose} className="btn h-9 text-base">
            Cancel
          </button>
          <button
            type="submit"
            disabled={!host.trim() || busy}
            className="btn btn-accent h-9 text-base"
          >
            Add
          </button>
        </div>
      </form>
    </Modal>
  );
}
