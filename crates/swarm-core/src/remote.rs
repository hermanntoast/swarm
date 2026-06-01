// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure transport + bootstrap helpers for the local-side SSH connection to a
//! `swarm-remote` helper.
//!
//! This module holds the *logic* — the exact `ssh`/`scp` argument vectors, the
//! `uname`/`sha256sum` output parsing, and the binary hashing — with no process
//! spawning, so it is fully unit-testable and the wire-level flags are pinned by
//! tests. The desktop app (`src-tauri`) layers `std::process::Command` spawning
//! on top of these to actually open the connection and bootstrap the helper.
//!
//! Transport model (validated against a real server): one `ssh` ControlMaster
//! per host (a single authentication), then cheap multiplexed channels over its
//! control socket. Wrapping the system `ssh` means the user's `~/.ssh/config`
//! (ProxyJump, IdentityFile, agent, known_hosts) applies for free.

use crate::rpc::{
    encode_frame, FrameDecoder, FrameKind, Hello, PtyFramePayload, Request, Response,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

/// An SSH destination: a `~/.ssh/config` host alias or a `user@host` string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteHost(pub String);

impl RemoteHost {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Filesystem-safe token for naming this host's control socket. Keeps
    /// `[A-Za-z0-9.-]`, maps everything else (notably `@`, `:`, `/`) to `_`, so
    /// `user@host` and `proxy/jump` produce a valid, collision-resistant
    /// filename that also stays short (unix socket paths are length-capped).
    pub fn slug(&self) -> String {
        self.0
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }
}

/// SERVER-side paths a remote agent launch needs, reported by the remote daemon
/// via the `server_context` RPC. A remote Claude/Codex pane must point its
/// injected hooks/`--settings` at these *remote* paths (the daemon's own binary,
/// its events dir, its codex home) — not the desktop app's local ones.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerContext {
    /// Absolute path of the remote `swarm-remote` daemon binary.
    pub swarm_bin: String,
    /// Remote `~/.swarm/events` dir (created by the daemon when reporting).
    pub events_dir: String,
    /// Remote `~/.swarm/codex-home` dir for the isolated `CODEX_HOME`.
    pub codex_home: String,
}

/// Path of the ControlMaster socket for `host` under `ssh_dir` (e.g.
/// `~/.swarm/ssh`).
pub fn control_socket_path(ssh_dir: &Path, host: &RemoteHost) -> PathBuf {
    ssh_dir.join(format!("{}.sock", host.slug()))
}

/// argv (after the `ssh` program name) to OPEN a backgrounded ControlMaster.
/// `-fN` backgrounds with no remote command; `ControlPersist` keeps the master
/// alive briefly after the last channel so reconnects are instant.
pub fn master_open_args(sock: &Path, host: &RemoteHost) -> Vec<String> {
    let sock = sock.to_string_lossy().into_owned();
    vec![
        "-M".into(),
        "-S".into(),
        sock,
        "-o".into(),
        "ControlMaster=auto".into(),
        "-o".into(),
        "ControlPersist=600".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
        "-fN".into(),
        host.0.clone(),
    ]
}

/// argv to run `remote_cmd` (a shell-ready command string) over an existing
/// master. The `--` stops option parsing so a command can't be read as a flag.
pub fn channel_args(sock: &Path, host: &RemoteHost, remote_cmd: &str) -> Vec<String> {
    vec![
        "-S".into(),
        sock.to_string_lossy().into_owned(),
        host.0.clone(),
        "--".into(),
        remote_cmd.into(),
    ]
}

/// argv for a master control operation: `ssh -S sock -O <op> host`. `op` is
/// `check` (is the master alive?) or `exit` (tear it down).
pub fn master_ctl_args(sock: &Path, host: &RemoteHost, op: &str) -> Vec<String> {
    vec![
        "-S".into(),
        sock.to_string_lossy().into_owned(),
        "-O".into(),
        op.into(),
        host.0.clone(),
    ]
}

/// `scp` argv to upload `local` to `host:remote` reusing the master's control
/// socket (no second authentication).
pub fn scp_upload_args(sock: &Path, local: &Path, host: &RemoteHost, remote: &str) -> Vec<String> {
    vec![
        "-o".into(),
        format!("ControlPath={}", sock.to_string_lossy()),
        "-o".into(),
        "BatchMode=yes".into(),
        local.to_string_lossy().into_owned(),
        format!("{}:{}", host.0, remote),
    ]
}

/// Remote install dir for the helper binary (expanded by the remote login
/// shell). Created `0700`.
pub const REMOTE_HELPER_DIR: &str = "~/.swarm-remote/bin";

/// Remote path of the helper binary for a given RPC protocol version. The
/// version is in the filename so an RPC bump forces a fresh upload while an
/// unchanged protocol reuses the cached binary (see [`crate::rpc::RPC_VERSION`]).
pub fn remote_helper_path(rpc_version: u32) -> String {
    format!("{REMOTE_HELPER_DIR}/swarm-remote-{rpc_version}")
}

/// The shell command that ensures the helper dir exists with `0700` perms.
pub fn ensure_dir_command() -> String {
    "mkdir -p ~/.swarm-remote/bin && chmod 700 ~/.swarm-remote ~/.swarm-remote/bin".into()
}

/// Parse `uname -sm` output into `(os, arch)`.
pub fn parse_uname(out: &str) -> Option<(String, String)> {
    let mut it = out.split_whitespace();
    let os = it.next()?.to_string();
    let arch = it.next()?.to_string();
    Some((os, arch))
}

/// True for the only target we ship today: 64-bit x86 Linux.
pub fn is_supported_target(os: &str, arch: &str) -> bool {
    os == "Linux" && (arch == "x86_64" || arch == "amd64")
}

/// Lowercase hex SHA-256 of `bytes` — matches `sha256sum`'s digest so the local
/// (bundled) binary's hash can be compared against the remote file's.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Extract the digest from `sha256sum <file>` output (`"<64-hex>  path"`).
/// `None` if the leading token isn't a 64-char hex string (e.g. the file was
/// absent and the command printed an error).
pub fn parse_sha256sum(out: &str) -> Option<String> {
    out.split_whitespace()
        .next()
        .filter(|s| s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|s| s.to_ascii_lowercase())
}

/// Decide whether the helper must be (re)uploaded: yes when the remote file is
/// absent or its digest differs from the local binary's. Keeping this a pure
/// decision (taking the already-fetched remote digest) makes the bootstrap
/// policy testable without a server.
pub fn needs_upload(local_sha: &str, remote_sha: Option<&str>) -> bool {
    match remote_sha {
        Some(r) => !r.eq_ignore_ascii_case(local_sha),
        None => true,
    }
}

// ---------------------------------------------------------------------------
// RpcClient: the local-side driver for one duplex transport to a swarm-remote
// daemon/bridge. Generic over the read/write halves so it works over an SSH
// `ssh -- swarm-remote serve` pipe (the real transport) or a `UnixStream::pair`
// in tests — anything that is `Read`/`Write`.
// ---------------------------------------------------------------------------

/// The pending-call map: a correlated `Response` is delivered back to the
/// blocked `call()` through its one-shot sender, keyed by the request id.
type Pending = Arc<Mutex<HashMap<u64, Sender<Response>>>>;

/// A concurrent RPC client over a single duplex transport.
///
/// `start` performs the [`Hello`] handshake synchronously, then spawns a reader
/// thread that demultiplexes the server's frames: `Control` → a [`Response`]
/// routed back to the matching [`call`](RpcClient::call); `PtyFrame` → the
/// `on_pty_frame` callback; `Event` → the `on_event` callback. The writer is
/// shared behind a `Mutex`, so `call` is safe to invoke from many threads at
/// once.
///
/// Shutdown: dropping the client drops the writer (`Arc<Mutex<W>>`), so once the
/// last clone is gone the transport's write half closes; for a pipe transport
/// that gives the peer EOF and unblocks the reader thread, which `join`s on drop.
/// When the reader thread ends (EOF or a protocol error) every still-pending
/// `call` is failed (its sender is dropped, so the blocked `recv` returns `Err`)
/// rather than hanging forever.
pub struct RpcClient<W: Write + Send + 'static> {
    writer: Arc<Mutex<W>>,
    pending: Pending,
    next_id: Arc<AtomicU64>,
    /// Reader thread handle, taken in `Drop` to join after the writer closes.
    reader: Option<JoinHandle<()>>,
    /// The helper version the server reported in its Hello (diagnostics only).
    peer_helper_version: String,
}

impl<W: Write + Send + 'static> RpcClient<W> {
    /// Open a client over `reader`/`writer`: send our Hello, read and verify the
    /// peer's Hello, then spawn the demultiplexing reader thread.
    ///
    /// Returns `Err` if the handshake can't be written/read, the first frame is
    /// not a Control Hello, or the peer's RPC version is incompatible.
    pub fn start<R, FP, FE>(
        mut reader: R,
        writer: W,
        on_pty_frame: FP,
        on_event: FE,
    ) -> io::Result<Self>
    where
        R: Read + Send + 'static,
        FP: Fn(String, Vec<u8>) + Send + 'static,
        FE: Fn(serde_json::Value) + Send + 'static,
    {
        let writer = Arc::new(Mutex::new(writer));

        // Send our Hello first (the wire convention: first Control frame each
        // direction is the Hello).
        let hello = Hello::current(format!("swarm-core/{}", env!("CARGO_PKG_VERSION")));
        let hello_payload = serde_json::to_vec(&hello).map_err(io_other)?;
        {
            let mut w = writer.lock();
            w.write_all(&encode_frame(FrameKind::Control, &hello_payload))?;
            w.flush()?;
        }

        // Read exactly the first Control frame for the peer Hello. Any bytes read
        // past that frame stay buffered in this decoder, which we then hand to the
        // reader thread so no frame is lost.
        let mut dec = FrameDecoder::new();
        let mut buf = [0u8; 8192];
        let peer_helper_version = loop {
            match dec.next_frame().map_err(io_other)? {
                Some((FrameKind::Control, payload)) => {
                    let peer: Hello = serde_json::from_slice(&payload).map_err(io_other)?;
                    peer.check_compatible().map_err(io_other)?;
                    break peer.helper_version;
                }
                // A non-Control frame before the Hello is a protocol violation.
                Some((kind, _)) => {
                    return Err(io_other(format!(
                        "expected Control Hello, got frame kind {kind:?}"
                    )));
                }
                None => {
                    let n = reader.read(&mut buf)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "transport closed before the Hello handshake",
                        ));
                    }
                    dec.push(&buf[..n]);
                }
            }
        };

        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let next_id = Arc::new(AtomicU64::new(1));

        let reader_pending = pending.clone();
        let handle = std::thread::spawn(move || {
            reader_loop(reader, dec, reader_pending, on_pty_frame, on_event);
        });

        Ok(Self {
            writer,
            pending,
            next_id,
            reader: Some(handle),
            peer_helper_version,
        })
    }

    /// The helper version the server reported in its Hello (diagnostics only).
    pub fn peer_helper_version(&self) -> &str {
        &self.peer_helper_version
    }

    /// Issue a unary `method` call with JSON `params` and block until the
    /// correlated [`Response`] arrives. Returns an `io::Error` (never hangs) if
    /// the reader thread has died — the registered sender is dropped on the
    /// reader's exit, so the `recv` wakes with `Err`.
    pub fn call(&self, method: &str, params: serde_json::Value) -> io::Result<Response> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = channel::<Response>();
        // Register before writing so a fast reply can never race ahead of the
        // pending entry.
        self.pending.lock().insert(id, tx);

        let req = Request {
            id,
            method: method.to_string(),
            params,
        };
        let payload = match serde_json::to_vec(&req) {
            Ok(p) => p,
            Err(e) => {
                self.pending.lock().remove(&id);
                return Err(io_other(e));
            }
        };
        let frame = encode_frame(FrameKind::Control, &payload);
        if let Err(e) = {
            let mut w = self.writer.lock();
            w.write_all(&frame).and_then(|()| w.flush())
        } {
            self.pending.lock().remove(&id);
            return Err(e);
        }

        // Block for the reply. A dropped sender (reader thread gone) yields `Err`,
        // which we map to a broken-pipe error rather than hang forever.
        rx.recv().map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "rpc connection closed before a response arrived",
            )
        })
    }

    /// Pair this transport into a control/frames group on the daemon. A `frames`
    /// connection registers its socket under `group`; the `control` connection
    /// records `group` so its PTYs stream grid frames to the paired frames
    /// connection. A single-channel client simply never calls this.
    pub fn set_role(&self, role: &str, group: &str) -> io::Result<Response> {
        self.call(
            "set_role",
            serde_json::json!({ "role": role, "group": group }),
        )
    }

    /// Spawn a PTY on the remote. `command`/`args` run under the remote login
    /// shell; the server stamps `pane_id` so it can be re-attached later.
    #[allow(clippy::too_many_arguments)]
    pub fn pty_spawn(
        &self,
        pane_id: &str,
        cwd: &str,
        command: &str,
        args: Vec<String>,
        env: &[(String, String)],
        cols: u16,
        rows: u16,
    ) -> io::Result<Response> {
        self.call(
            "pty_spawn",
            serde_json::json!({
                "paneId": pane_id,
                "cwd": cwd,
                "command": command,
                "args": args,
                // The allowlisted agent env (SWARM_EVENT_FILE/CODEX_HOME/…) the
                // desktop computes for this pane. The daemon filters it through
                // the same ENV_ALLOW the local spawn does.
                "env": env,
                "cols": cols,
                "rows": rows,
            }),
        )
    }

    /// Write `data` to a live PTY (gated by its sealed `token`).
    pub fn pty_write(&self, id: &str, token: &str, data: &str) -> io::Result<Response> {
        self.call(
            "pty_write",
            serde_json::json!({ "id": id, "token": token, "data": data }),
        )
    }

    /// List the live panes the daemon is holding.
    pub fn pty_list(&self) -> io::Result<Response> {
        self.call("pty_list", serde_json::json!({}))
    }

    /// Re-attach the transport's frame sink to an existing pane (after a
    /// reconnect). Returns the pane's `{id, token}`.
    pub fn pty_attach(&self, pane_id: &str) -> io::Result<Response> {
        self.call("pty_attach", serde_json::json!({ "paneId": pane_id }))
    }

    /// Resize a live PTY (gated by its sealed `token`).
    pub fn pty_resize(&self, id: &str, token: &str, cols: u16, rows: u16) -> io::Result<Response> {
        self.call(
            "pty_resize",
            serde_json::json!({ "id": id, "token": token, "cols": cols, "rows": rows }),
        )
    }

    /// Kill a live PTY (gated by its sealed `token`).
    pub fn pty_kill(&self, id: &str, token: &str) -> io::Result<Response> {
        self.call("pty_kill", serde_json::json!({ "id": id, "token": token }))
    }

    /// Scroll a live PTY's viewport by `delta` lines (>0 = back into history).
    pub fn pty_scroll(&self, id: &str, token: &str, delta: i32) -> io::Result<Response> {
        self.call(
            "pty_scroll",
            serde_json::json!({ "id": id, "token": token, "delta": delta }),
        )
    }

    /// Extract the text between two 0-based viewport cells (`[row, col]`),
    /// resolved through the current scroll offset by the daemon. Returns the
    /// selected text from the `ok` payload (a JSON string), or an `io::Error` on
    /// a daemon-side `err` / malformed reply.
    pub fn pty_selection_text(
        &self,
        id: &str,
        token: &str,
        start: (usize, usize),
        end: (usize, usize),
    ) -> io::Result<String> {
        let resp = self.call(
            "pty_selection_text",
            serde_json::json!({
                "id": id,
                "token": token,
                "start": [start.0, start.1],
                "end": [end.0, end.1],
            }),
        )?;
        if let Some(err) = resp.err {
            return Err(io_other(err));
        }
        match resp.ok {
            Some(serde_json::Value::String(s)) => Ok(s),
            _ => Err(io_other("pty_selection_text returned no string")),
        }
    }

    /// Show/hide a live PTY: a hidden pane's render thread stops snapshotting, so
    /// it neither streams frames nor burns CPU (gated by its sealed `token`).
    pub fn pty_set_visible(&self, id: &str, token: &str, visible: bool) -> io::Result<Response> {
        self.call(
            "pty_set_visible",
            serde_json::json!({ "id": id, "token": token, "visible": visible }),
        )
    }

    /// Persist a base64 clipboard image to the SERVER's `~/.swarm/clipboard` and
    /// return the absolute server path the desktop pastes into the remote PTY.
    /// A daemon-side `err` or a malformed reply maps to an `io::Error`.
    pub fn save_clipboard_image(&self, data: &str, ext: &str) -> io::Result<String> {
        let resp = self.call(
            "save_clipboard_image",
            serde_json::json!({ "data": data, "ext": ext }),
        )?;
        if let Some(err) = resp.err {
            return Err(io_other(err));
        }
        match resp.ok {
            Some(serde_json::Value::String(s)) => Ok(s),
            _ => Err(io_other("save_clipboard_image returned no path")),
        }
    }

    /// Start (or replace) a worktree watcher on the remote daemon. The daemon
    /// installs a sink targeting THIS connection's transport, so the debounced
    /// `fs_changed` events reach this bridge's `on_event` callback.
    pub fn watch_worktree(&self, workspace_id: &str, path: &str) -> io::Result<Response> {
        self.call(
            "watch_worktree",
            serde_json::json!({ "workspaceId": workspace_id, "path": path }),
        )
    }

    /// Stop the remote daemon's worktree watcher for `workspace_id`.
    pub fn unwatch_worktree(&self, workspace_id: &str) -> io::Result<Response> {
        self.call(
            "unwatch_worktree",
            serde_json::json!({ "workspaceId": workspace_id }),
        )
    }

    /// Start the remote daemon's agent-events watcher (default `~/.swarm/events`
    /// on the server), streaming `pane_notify` events to this connection.
    pub fn start_events(&self) -> io::Result<Response> {
        self.call("start_events", serde_json::json!({}))
    }

    /// Look up a SERVER-side captured agent session for `pane_id` and get its
    /// native resume command (or a null `ok` when nothing was captured). The
    /// daemon reads the server's own `~/.swarm/agent-sessions/<paneId>.json`, so
    /// a remote Claude/Codex's session — captured by the server's `swarm-remote
    /// --notify-helper session-start` hook — comes back across an app restart.
    pub fn agent_session_resume(&self, pane_id: &str) -> io::Result<Response> {
        self.call(
            "agent_session_resume",
            serde_json::json!({ "paneId": pane_id }),
        )
    }

    /// Delete the SERVER-side captured session record for `pane_id` (the remote
    /// analogue of the local `agent_session_forget`).
    pub fn agent_session_forget(&self, pane_id: &str) -> io::Result<Response> {
        self.call(
            "agent_session_forget",
            serde_json::json!({ "paneId": pane_id }),
        )
    }

    /// Fetch the remote's SERVER-side launch paths (helper binary, events dir,
    /// codex home). An `err` response or a malformed payload maps to an
    /// `io::Error`.
    pub fn server_context(&self) -> io::Result<ServerContext> {
        let resp = self.call("server_context", serde_json::Value::Null)?;
        if let Some(err) = resp.err {
            return Err(io_other(err));
        }
        let ok = resp
            .ok
            .ok_or_else(|| io_other("server_context returned no result"))?;
        serde_json::from_value(ok).map_err(io_other)
    }

    /// List the immediate subdirectories of a remote `path` (`~` expanded) for
    /// the "Add Remote Project" picker. An `err` response or a malformed payload
    /// maps to an `io::Error`.
    pub fn list_dir(&self, path: &str) -> io::Result<crate::fsbrowse::DirListing> {
        let resp = self.call("list_dir", serde_json::json!({ "path": path }))?;
        if let Some(err) = resp.err {
            return Err(io_other(err));
        }
        let ok = resp
            .ok
            .ok_or_else(|| io_other("list_dir returned no result"))?;
        serde_json::from_value(ok).map_err(io_other)
    }

    // -----------------------------------------------------------------------
    // Git wrappers. Thin: each builds the params JSON with the same field names
    // the daemon's `git_dispatch` reads, and returns the raw `Response` (the
    // caller maps `ok`/`err`). NOT feature-gated — the client always has them;
    // only the server side is `#[cfg(feature = "git")]`. When a transport-only
    // helper is on the far end, these surface the daemon's `unknown method`.
    // -----------------------------------------------------------------------

    /// `repo_info(path)` — branch/name/origin for the repo at `path`.
    pub fn repo_info(&self, path: &str) -> io::Result<Response> {
        self.call("repo_info", serde_json::json!({ "path": path }))
    }

    /// `status_and_stats(worktree_path)` — per-file changes + aggregate stats.
    pub fn status_and_stats(&self, path: &str) -> io::Result<Response> {
        self.call(
            "status_and_stats",
            serde_json::json!({ "worktreePath": path }),
        )
    }

    /// `file_diff_hunks(worktree_path, file, staged)` — structured diff hunks.
    pub fn file_diff_hunks(&self, path: &str, file: &str, staged: bool) -> io::Result<Response> {
        self.call(
            "file_diff_hunks",
            serde_json::json!({ "worktreePath": path, "file": file, "staged": staged }),
        )
    }

    /// `git_log(repo_path, limit)` — topologically-ordered commit history.
    pub fn git_log(&self, path: &str, limit: usize) -> io::Result<Response> {
        self.call(
            "git_log",
            serde_json::json!({ "repoPath": path, "limit": limit }),
        )
    }

    /// `commit_detail(repo_path, oid)` — message/author/files of one commit.
    pub fn commit_detail(&self, path: &str, oid: &str) -> io::Result<Response> {
        self.call(
            "commit_detail",
            serde_json::json!({ "repoPath": path, "oid": oid }),
        )
    }

    /// `commit_diff(repo_path, oid)` — full unified patch for one commit.
    pub fn commit_diff(&self, path: &str, oid: &str) -> io::Result<Response> {
        self.call(
            "commit_diff",
            serde_json::json!({ "repoPath": path, "oid": oid }),
        )
    }

    /// `stage_paths(worktree_path, paths)`.
    pub fn stage(&self, path: &str, paths: Vec<String>) -> io::Result<Response> {
        self.call(
            "stage_paths",
            serde_json::json!({ "worktreePath": path, "paths": paths }),
        )
    }

    /// `unstage_paths(worktree_path, paths)`.
    pub fn unstage(&self, path: &str, paths: Vec<String>) -> io::Result<Response> {
        self.call(
            "unstage_paths",
            serde_json::json!({ "worktreePath": path, "paths": paths }),
        )
    }

    /// `stage_all(worktree_path)`.
    pub fn stage_all(&self, path: &str) -> io::Result<Response> {
        self.call("stage_all", serde_json::json!({ "worktreePath": path }))
    }

    /// `unstage_all(worktree_path)`.
    pub fn unstage_all(&self, path: &str) -> io::Result<Response> {
        self.call("unstage_all", serde_json::json!({ "worktreePath": path }))
    }

    /// `commit(worktree_path, message)` — commit the staged index. Ok wraps the
    /// new commit's short oid (a JSON string).
    pub fn commit(&self, path: &str, message: &str) -> io::Result<Response> {
        self.call(
            "commit",
            serde_json::json!({ "worktreePath": path, "message": message }),
        )
    }

    /// `discard_paths(worktree_path, paths)`.
    pub fn discard(&self, path: &str, paths: Vec<String>) -> io::Result<Response> {
        self.call(
            "discard_paths",
            serde_json::json!({ "worktreePath": path, "paths": paths }),
        )
    }

    /// `checkout_ref(repo_path, name)`.
    pub fn checkout_ref(&self, path: &str, name: &str) -> io::Result<Response> {
        self.call(
            "checkout_ref",
            serde_json::json!({ "repoPath": path, "name": name }),
        )
    }

    /// `create_branch(repo_path, name, start)`.
    pub fn create_branch(&self, path: &str, name: &str, start: &str) -> io::Result<Response> {
        self.call(
            "create_branch",
            serde_json::json!({ "repoPath": path, "name": name, "start": start }),
        )
    }

    /// `reset_to(repo_path, oid, mode)` — mode is "soft" | "mixed" | "hard".
    pub fn reset_to(&self, path: &str, oid: &str, mode: &str) -> io::Result<Response> {
        self.call(
            "reset_to",
            serde_json::json!({ "repoPath": path, "oid": oid, "mode": mode }),
        )
    }

    /// `revert_commit(repo_path, oid)` — Ok wraps the new commit's short oid.
    pub fn revert_commit(&self, path: &str, oid: &str) -> io::Result<Response> {
        self.call(
            "revert_commit",
            serde_json::json!({ "repoPath": path, "oid": oid }),
        )
    }

    // -----------------------------------------------------------------------
    // GitHub wrappers. Like the git wrappers these are thin and NOT feature-
    // gated; the daemon serves the `pr_*`/`gh_*` methods in BOTH builds (gh is a
    // subprocess, not libgit2). The optional `gh_token` is the desktop's LOCAL
    // gh auth, forwarded over the already-encrypted RPC channel; the daemon sets
    // it as the gh subprocess's GH_TOKEN only. In practice the desktop's
    // RemoteManager injects the token into the generic `call`, so these are
    // provided mainly for symmetry/testability.
    // -----------------------------------------------------------------------

    /// `pr_list(repo_path)` over the remote daemon, optionally carrying a bridged
    /// `GH_TOKEN`.
    pub fn pr_list(&self, repo_path: &str, gh_token: Option<&str>) -> io::Result<Response> {
        self.call(
            "pr_list",
            gh_params(serde_json::json!({ "repoPath": repo_path }), gh_token),
        )
    }

    /// `pr_detail(repo_path, number)` over the remote daemon, optionally carrying
    /// a bridged `GH_TOKEN`.
    pub fn pr_detail(
        &self,
        repo_path: &str,
        number: u64,
        gh_token: Option<&str>,
    ) -> io::Result<Response> {
        self.call(
            "pr_detail",
            gh_params(
                serde_json::json!({ "repoPath": repo_path, "number": number }),
                gh_token,
            ),
        )
    }

    /// `pr_checkout(repo_path, number)` over the remote daemon, optionally
    /// carrying a bridged `GH_TOKEN`.
    pub fn pr_checkout(
        &self,
        repo_path: &str,
        number: u64,
        gh_token: Option<&str>,
    ) -> io::Result<Response> {
        self.call(
            "pr_checkout",
            gh_params(
                serde_json::json!({ "repoPath": repo_path, "number": number }),
                gh_token,
            ),
        )
    }

    /// `gh_login()` over the remote daemon, optionally carrying a bridged
    /// `GH_TOKEN`.
    pub fn gh_login(&self, gh_token: Option<&str>) -> io::Result<Response> {
        self.call("gh_login", gh_params(serde_json::json!({}), gh_token))
    }

    /// `gh_available()` over the remote daemon (no token needed — just probes the
    /// server's gh binary).
    pub fn gh_available(&self) -> io::Result<Response> {
        self.call("gh_available", serde_json::json!({}))
    }
}

/// Insert a bridged `ghToken` into a params object when present. Keeps the token
/// out of the JSON entirely when `None`, so the daemon reads ambient auth.
fn gh_params(mut params: serde_json::Value, gh_token: Option<&str>) -> serde_json::Value {
    if let (Some(tok), Some(obj)) = (gh_token, params.as_object_mut()) {
        obj.insert(
            "ghToken".to_string(),
            serde_json::Value::String(tok.to_string()),
        );
    }
    params
}

impl<W: Write + Send + 'static> Drop for RpcClient<W> {
    fn drop(&mut self) {
        // Dropping the writer Arc closes the transport's write half once the last
        // clone is gone, giving the peer EOF so the reader thread can finish. We
        // can't shut down the generic `W` directly, so for a pipe transport this
        // EOF is what unblocks the read; then we join.
        if let Some(handle) = self.reader.take() {
            // Best-effort: a reader still blocked on a transport that never EOFs
            // (no peer close) would make this join hang. Real transports here
            // (SSH pipe / UnixStream) close on the peer side, so this returns.
            let _ = handle.join();
        }
    }
}

/// Build a generic `io::Error` from any displayable error (serde/protocol).
fn io_other<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

/// The reader thread: demultiplex frames until EOF/error, then fail every
/// still-pending call by dropping the pending map (which drops every sender).
fn reader_loop<R, FP, FE>(
    mut reader: R,
    mut dec: FrameDecoder,
    pending: Pending,
    on_pty_frame: FP,
    on_event: FE,
) where
    R: Read,
    FP: Fn(String, Vec<u8>),
    FE: Fn(serde_json::Value),
{
    let mut buf = [0u8; 8192];
    'outer: loop {
        // Drain every whole frame currently buffered before reading more.
        loop {
            match dec.next_frame() {
                Ok(Some((FrameKind::Control, payload))) => {
                    if let Ok(resp) = serde_json::from_slice::<Response>(&payload) {
                        if let Some(tx) = pending.lock().remove(&resp.id) {
                            // Receiver gone (caller dropped) is fine — ignore.
                            let _ = tx.send(resp);
                        }
                    }
                }
                Ok(Some((FrameKind::PtyFrame, payload))) => {
                    if let Some(p) = PtyFramePayload::decode(&payload) {
                        on_pty_frame(p.pane_id, p.frame);
                    }
                }
                Ok(Some((FrameKind::Event, payload))) => {
                    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&payload) {
                        on_event(value);
                    }
                }
                Ok(None) => break,
                // A protocol violation is fatal: stop and fail pending calls.
                Err(_) => break 'outer,
            }
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => dec.push(&buf[..n]),
            Err(_) => break,
        }
    }
    // Drop every pending sender so blocked `call`s wake with an Err instead of
    // hanging. The lock guard drops the map's senders as we clear it.
    pending.lock().clear();
}

// ---------------------------------------------------------------------------
// RemoteConnection: open + bootstrap one host, then drive it via an RpcClient
// over an `ssh -- swarm-remote serve` bridge. This is the real client→ssh→
// daemon→PTY path the desktop app uses; it wraps the pure helpers above with
// the actual `ssh`/`scp` process spawning.
// ---------------------------------------------------------------------------

use std::process::{Child, Command, Stdio};

/// Run an ssh/scp command to completion, mapping a non-zero exit to an error.
fn run_status(program: &str, args: &[String]) -> io::Result<()> {
    let status = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("{program} exited with {status}")))
    }
}

/// Run a remote shell command over the control socket and capture its stdout.
fn ssh_capture(sock: &Path, host: &RemoteHost, remote_cmd: &str) -> io::Result<String> {
    let out = Command::new("ssh")
        .args(channel_args(sock, host, remote_cmd))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A live connection to one remote host: the ControlMaster plus TWO bridge
/// children over it — a CONTROL bridge (Control RPCs + Events) and a FRAMES
/// bridge (PTY grid frames only) — so a flood of frames travels its own SSH
/// channel and can't head-of-line-block control/event traffic. The two are
/// paired on the daemon by a client-generated `group` id (see [`RpcClient::set_role`]).
///
/// If the frames bridge can't be established, the connection degrades to a
/// single channel: the control client carries frames too (exactly the pre-split
/// behavior), `frames_client`/`_frames_bridge` are `None`, and no `set_role` is
/// sent. This is the no-regression safety net, not a workaround layer.
pub struct RemoteConnection {
    host: RemoteHost,
    sock: PathBuf,
    /// All `call()`s (pty_*/git/server_context/…) go here. Also carries frames
    /// when the frames bridge failed to open.
    client: RpcClient<std::process::ChildStdin>,
    /// Receive-mostly client for PTY frames; `None` when degraded to single-channel.
    _frames_client: Option<RpcClient<std::process::ChildStdin>>,
    _bridge: Child,
    _frames_bridge: Option<Child>,
}

impl RemoteConnection {
    /// Open and bootstrap a host: establish the ControlMaster, verify the target
    /// is Linux x86_64, upload the helper if missing or hash-mismatched, then
    /// spawn `swarm-remote serve` and wrap it in an [`RpcClient`].
    ///
    /// `ssh_dir` holds the per-host control socket (e.g. `~/.swarm/ssh`);
    /// `helper_local` is the bundled static-musl helper binary to upload.
    pub fn open<FP, FE>(
        host: &RemoteHost,
        ssh_dir: &Path,
        helper_local: &Path,
        on_pty_frame: FP,
        on_event: FE,
    ) -> io::Result<RemoteConnection>
    where
        FP: Fn(String, Vec<u8>) + Send + 'static,
        FE: Fn(serde_json::Value) + Send + 'static,
    {
        std::fs::create_dir_all(ssh_dir)?;
        let sock = control_socket_path(ssh_dir, host);

        // 1. ControlMaster (one authentication; `-fN` returns once it's up).
        run_status("ssh", &master_open_args(&sock, host))?;

        // 2. Refuse anything but the supported target.
        let uname = ssh_capture(&sock, host, "uname -sm")?;
        let (os, arch) = parse_uname(&uname)
            .ok_or_else(|| io::Error::other(format!("unparseable uname: {uname:?}")))?;
        if !is_supported_target(&os, &arch) {
            return Err(io::Error::other(format!(
                "unsupported remote target: {os} {arch} (need Linux x86_64)"
            )));
        }

        // 3. Ensure the install dir, then upload the helper if needed.
        run_status("ssh", &channel_args(&sock, host, &ensure_dir_command()))?;
        let bytes = std::fs::read(helper_local)?;
        let local_sha = sha256_hex(&bytes);
        let remote_path = remote_helper_path(crate::rpc::RPC_VERSION);
        let probe = ssh_capture(
            &sock,
            host,
            &format!("sha256sum {remote_path} 2>/dev/null || true"),
        )?;
        if needs_upload(&local_sha, parse_sha256sum(&probe).as_deref()) {
            run_status(
                "scp",
                &scp_upload_args(&sock, helper_local, host, &remote_path),
            )?;
            run_status(
                "ssh",
                &channel_args(&sock, host, &format!("chmod 700 {remote_path}")),
            )?;
            // Verify the upload landed intact before we exec it.
            let after = ssh_capture(&sock, host, &format!("sha256sum {remote_path}"))?;
            if parse_sha256sum(&after).as_deref() != Some(local_sha.as_str()) {
                return Err(io::Error::other(
                    "uploaded helper failed its integrity check",
                ));
            }
        }

        // 4. Spawn TWO bridges over the master and drive each over an RpcClient.
        // Default SHELL to bash when the non-interactive SSH env doesn't carry
        // one — the remote PTY's login-shell wrapper resolves $SHELL, and a bare
        // server may not have the zsh fallback installed.
        let serve_cmd = format!("SHELL=\"${{SHELL:-/bin/bash}}\" {remote_path} serve");

        // The frames group id pairs the two bridges on the daemon.
        let group = uuid::Uuid::new_v4().to_string();

        // FRAME CALLBACK OWNERSHIP: the real `on_pty_frame` is moved into EXACTLY
        // ONE client. Try the FRAMES bridge first; if it opens, the frames client
        // takes the frame callback and the control client's is a no-op. If it
        // fails, `on_pty_frame` falls through unmoved and the control client takes
        // it (single-channel degrade — the no-regression path). `on_event` always
        // goes to the control client. Nothing is shared across threads, so no
        // `Sync` bound is needed on the caller's closures.
        let (frames_client, frames_bridge, control_frame_cb): (
            Option<RpcClient<std::process::ChildStdin>>,
            Option<Child>,
            Option<FP>,
        ) = match Self::spawn_bridge(&sock, host, &serve_cmd) {
            Ok((fb, fsd, fso)) => match RpcClient::start(fso, fsd, on_pty_frame, |_| {}) {
                // Frames bridge up: it owns the frame callback; control gets None.
                Ok(fc) => (Some(fc), Some(fb), None),
                // The channel exists but its handshake failed — a real protocol/
                // version mismatch, not the mere absence of a second channel. Fail
                // the whole connection rather than silently degrade (unlike the
                // spawn-failure arm below), so the mismatch surfaces instead of
                // masquerading as a working single-channel session.
                Err(e) => {
                    return Err(io::Error::other(format!(
                        "frames bridge handshake failed: {e}"
                    )))
                }
            },
            Err(e) => {
                // No separate frames channel: the control client carries frames
                // too. Identical to the pre-split single-channel behavior, so
                // nothing regresses. `on_pty_frame` was not moved on this branch
                // (spawn_bridge failed before any frames client was built), so it
                // is still live and we hand it to the control client below.
                eprintln!("swarm-remote: frames bridge unavailable, using single channel: {e}");
                (None, None, Some(on_pty_frame))
            }
        };

        let (bridge, control_stdin, control_stdout) = Self::spawn_bridge(&sock, host, &serve_cmd)?;

        let client = RpcClient::start(
            control_stdout,
            control_stdin,
            move |pane, bytes| {
                // Real callback only when degraded to single-channel; otherwise a
                // no-op (frames arrive on the frames client).
                if let Some(cb) = &control_frame_cb {
                    cb(pane, bytes);
                }
            },
            on_event,
        )?;

        // Pair the channels on the daemon BEFORE returning, so the first
        // pty_spawn already finds the frames channel registered. Skipped entirely
        // when single-channel.
        if let Some(fc) = &frames_client {
            if let Some(err) = client.set_role("control", &group)?.err {
                return Err(io::Error::other(format!("set_role(control) failed: {err}")));
            }
            if let Some(err) = fc.set_role("frames", &group)?.err {
                return Err(io::Error::other(format!("set_role(frames) failed: {err}")));
            }
        }

        Ok(RemoteConnection {
            host: host.clone(),
            sock,
            client,
            _frames_client: frames_client,
            _bridge: bridge,
            _frames_bridge: frames_bridge,
        })
    }

    /// Spawn one `ssh -- swarm-remote serve` bridge over the master and return
    /// the child plus its piped stdin/stdout halves (the RpcClient transport).
    fn spawn_bridge(
        sock: &Path,
        host: &RemoteHost,
        serve_cmd: &str,
    ) -> io::Result<(Child, std::process::ChildStdin, std::process::ChildStdout)> {
        let mut bridge = Command::new("ssh")
            .args(channel_args(sock, host, serve_cmd))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = bridge
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("no bridge stdin"))?;
        let stdout = bridge
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("no bridge stdout"))?;
        Ok((bridge, stdin, stdout))
    }

    /// The RpcClient for issuing `pty_*` calls.
    pub fn client(&self) -> &RpcClient<std::process::ChildStdin> {
        &self.client
    }

    pub fn host(&self) -> &RemoteHost {
        &self.host
    }

    /// Fetch the remote's SERVER-side launch paths over this connection.
    pub fn server_context(&self) -> io::Result<ServerContext> {
        self.client().server_context()
    }

    /// Tear down: kill BOTH bridges and close the ControlMaster. PTYs in the
    /// remote daemon survive (that is the point) — this only ends *this*
    /// connection. The daemon drops the frames bridge's registry entry when its
    /// socket EOFs, so no stale frames socket lingers.
    pub fn close(mut self) {
        let _ = self._bridge.kill();
        if let Some(fb) = &mut self._frames_bridge {
            let _ = fb.kill();
        }
        let _ = run_status("ssh", &master_ctl_args(&self.sock, &self.host, "exit"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end against a REAL ssh server. Ignored by default; run with
    /// `SWARM_TEST_HOST=user@host SWARM_TEST_HELPER=/path/to/musl/swarm-remote \
    ///  cargo test -p swarm-core --no-default-features remote_connection_drives_a_real_pty \
    ///  -- --ignored --nocapture`.
    #[test]
    #[ignore = "hits a real ssh server (set SWARM_TEST_HOST + SWARM_TEST_HELPER)"]
    fn remote_connection_drives_a_real_pty() {
        let host = std::env::var("SWARM_TEST_HOST").expect("SWARM_TEST_HOST");
        let helper = std::env::var("SWARM_TEST_HELPER").expect("SWARM_TEST_HELPER");
        let frames: Arc<Mutex<Vec<(String, usize)>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = frames.clone();
        let ssh_dir = std::env::temp_dir().join("swarm-itest-ssh");

        let conn = RemoteConnection::open(
            &RemoteHost(host),
            &ssh_dir,
            Path::new(&helper),
            move |pane, bytes| captured.lock().unwrap().push((pane, bytes.len())),
            |_ev| {},
        )
        .expect("open + bootstrap connection");

        let resp = conn
            .client()
            .pty_spawn(
                "itest",
                ".",
                "bash",
                vec!["-c".into(), "echo hello-remote; sleep 2".into()],
                &[],
                80,
                24,
            )
            .expect("pty_spawn call");
        assert!(resp.ok.is_some(), "spawn should succeed: {resp:?}");

        // Give the remote PTY time to render and stream frames.
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let got = frames.lock().unwrap().clone();
        assert!(!got.is_empty(), "expected PTY frames, got none");
        assert!(
            got.iter().any(|(pane, _)| pane == "itest"),
            "frames should be tagged with the pane id: {got:?}"
        );
        conn.close();
    }
    use std::path::Path;

    fn host() -> RemoteHost {
        RemoteHost("root@185.50.122.130".into())
    }

    #[test]
    fn slug_is_filesystem_safe_and_keeps_dots_and_dashes() {
        assert_eq!(host().slug(), "root_185.50.122.130");
        assert_eq!(RemoteHost("my-server".into()).slug(), "my-server");
        assert_eq!(RemoteHost("u@h:2222".into()).slug(), "u_h_2222");
        assert_eq!(RemoteHost("a/b".into()).slug(), "a_b");
    }

    #[test]
    fn control_socket_path_lives_under_the_ssh_dir() {
        let p = control_socket_path(Path::new("/home/u/.swarm/ssh"), &host());
        assert_eq!(p, Path::new("/home/u/.swarm/ssh/root_185.50.122.130.sock"));
    }

    #[test]
    fn master_open_args_carry_the_verified_flags() {
        let sock = Path::new("/tmp/h.sock");
        let a = master_open_args(sock, &host());
        // These exact flags were validated against a live server.
        assert_eq!(a[0], "-M");
        assert!(a.windows(2).any(|w| w == ["-S", "/tmp/h.sock"]));
        assert!(a.windows(2).any(|w| w == ["-o", "ControlPersist=600"]));
        assert!(a.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
        assert!(a
            .windows(2)
            .any(|w| w == ["-o", "StrictHostKeyChecking=accept-new"]));
        assert!(a.contains(&"-fN".to_string()));
        assert_eq!(a.last().unwrap(), "root@185.50.122.130");
    }

    #[test]
    fn channel_args_stop_option_parsing_before_the_command() {
        let a = channel_args(Path::new("/tmp/h.sock"), &host(), "uname -sm");
        assert_eq!(
            a,
            vec![
                "-S",
                "/tmp/h.sock",
                "root@185.50.122.130",
                "--",
                "uname -sm"
            ]
        );
    }

    #[test]
    fn master_ctl_args_build_check_and_exit() {
        let sock = Path::new("/tmp/h.sock");
        assert_eq!(
            master_ctl_args(sock, &host(), "check"),
            vec!["-S", "/tmp/h.sock", "-O", "check", "root@185.50.122.130"]
        );
        assert_eq!(
            master_ctl_args(sock, &host(), "exit"),
            vec!["-S", "/tmp/h.sock", "-O", "exit", "root@185.50.122.130"]
        );
    }

    #[test]
    fn scp_upload_args_reuse_the_control_socket() {
        let a = scp_upload_args(
            Path::new("/tmp/h.sock"),
            Path::new("/local/swarm-remote"),
            &host(),
            "~/.swarm-remote/bin/swarm-remote-1",
        );
        assert!(a.windows(2).any(|w| w == ["-o", "ControlPath=/tmp/h.sock"]));
        assert_eq!(a[a.len() - 2], "/local/swarm-remote");
        assert_eq!(
            a[a.len() - 1],
            "root@185.50.122.130:~/.swarm-remote/bin/swarm-remote-1"
        );
    }

    #[test]
    fn remote_helper_path_encodes_the_rpc_version() {
        assert_eq!(remote_helper_path(1), "~/.swarm-remote/bin/swarm-remote-1");
        assert_eq!(remote_helper_path(7), "~/.swarm-remote/bin/swarm-remote-7");
    }

    #[test]
    fn parse_uname_splits_os_and_arch() {
        assert_eq!(
            parse_uname("Linux x86_64\n"),
            Some(("Linux".into(), "x86_64".into()))
        );
        assert_eq!(parse_uname(""), None);
        assert_eq!(parse_uname("Linux"), None);
    }

    #[test]
    fn supported_target_is_linux_x64_only() {
        assert!(is_supported_target("Linux", "x86_64"));
        assert!(is_supported_target("Linux", "amd64"));
        assert!(!is_supported_target("Linux", "aarch64"));
        assert!(!is_supported_target("Darwin", "x86_64"));
    }

    #[test]
    fn sha256_hex_matches_known_vector_and_sha256sum_format() {
        // SHA-256("") — the standard empty-input digest.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // And it round-trips against a parsed sha256sum line.
        let h = sha256_hex(b"swarm-remote-dummy-payload-v1\n");
        let line = format!("{h}  /root/.swarm-remote/bin/swarm-remote-test");
        assert_eq!(parse_sha256sum(&line), Some(h));
    }

    #[test]
    fn parse_sha256sum_rejects_non_digest_leading_tokens() {
        assert_eq!(
            parse_sha256sum("sha256sum: missing: No such file or directory"),
            None
        );
        assert_eq!(parse_sha256sum(""), None);
        // 63 hex chars (too short) is rejected.
        assert_eq!(parse_sha256sum(&"a".repeat(63)), None);
    }

    #[test]
    fn server_context_round_trips_camel_case_json() {
        let ctx = ServerContext {
            swarm_bin: "/root/.swarm-remote/bin/swarm-remote-1".into(),
            events_dir: "/root/.swarm/events".into(),
            codex_home: "/root/.swarm/codex-home".into(),
        };
        let v = serde_json::to_value(&ctx).unwrap();
        // Wire keys are camelCase (must match the daemon's JSON literal).
        assert_eq!(v["swarmBin"], "/root/.swarm-remote/bin/swarm-remote-1");
        assert_eq!(v["eventsDir"], "/root/.swarm/events");
        assert_eq!(v["codexHome"], "/root/.swarm/codex-home");
        let back: ServerContext = serde_json::from_value(v).unwrap();
        assert_eq!(back, ctx);
    }

    #[test]
    fn needs_upload_when_absent_or_mismatched_only() {
        let local = "abc123";
        assert!(needs_upload(local, None), "absent => upload");
        assert!(needs_upload(local, Some("deadbeef")), "mismatch => upload");
        assert!(!needs_upload(local, Some("abc123")), "match => skip");
        assert!(
            !needs_upload(local, Some("ABC123")),
            "hash compare is case-insensitive"
        );
    }

    // -----------------------------------------------------------------------
    // RpcClient tests. Self-contained: a UnixStream pair stands in for the SSH
    // pipe, and a mock-server thread speaks the rpc primitives directly — no
    // ssh, no swarm-remote binary.
    // -----------------------------------------------------------------------

    use crate::rpc::{
        encode_frame, FrameDecoder, FrameKind, Hello, PtyFramePayload, Request, Response,
    };
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::RecvTimeoutError;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Collected `(pane_id, grid bytes)` from the `on_pty_frame` callback.
    type CapturedFrames = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    /// Read exactly the next whole frame from `stream`, refilling the decoder as
    /// needed. `None` on EOF before a frame completes.
    fn read_frame(stream: &mut UnixStream, dec: &mut FrameDecoder) -> Option<(FrameKind, Vec<u8>)> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(frame) = dec.next_frame().expect("decode") {
                return Some(frame);
            }
            let n = stream.read(&mut buf).ok()?;
            if n == 0 {
                return None;
            }
            dec.push(&buf[..n]);
        }
    }

    fn write_control(stream: &mut UnixStream, payload: &[u8]) {
        stream
            .write_all(&encode_frame(FrameKind::Control, payload))
            .expect("write control");
        stream.flush().expect("flush");
    }

    #[test]
    fn client_handshakes_calls_and_routes_pushed_frames_and_events() {
        let (client_io, server_io) = UnixStream::pair().expect("socketpair");
        let server = std::thread::spawn(move || {
            let mut srv = server_io;
            // Server speaks first: its Hello.
            write_control(
                &mut srv,
                &serde_json::to_vec(&Hello::current("mock")).unwrap(),
            );
            let mut dec = FrameDecoder::new();
            // Read the client Hello and verify it.
            let (kind, payload) = read_frame(&mut srv, &mut dec).expect("client hello");
            assert_eq!(kind, FrameKind::Control);
            let peer: Hello = serde_json::from_slice(&payload).unwrap();
            peer.check_compatible().expect("compatible");

            // Read one Request, assert it's the pty_spawn we sent.
            let (kind, payload) = read_frame(&mut srv, &mut dec).expect("request");
            assert_eq!(kind, FrameKind::Control);
            let req: Request = serde_json::from_slice(&payload).unwrap();
            assert_eq!(req.method, "pty_spawn");
            assert_eq!(req.params["paneId"], "pane-1");
            assert_eq!(req.params["command"], "bash");
            assert_eq!(req.params["cols"], 80);

            // Push a PtyFrame and an Event (out-of-band, before the response, to
            // prove the demux doesn't depend on ordering).
            let pty = PtyFramePayload {
                pane_id: "pane-1".to_string(),
                frame: vec![1, 2, 3, 0xff],
            }
            .encode();
            srv.write_all(&encode_frame(FrameKind::PtyFrame, &pty))
                .unwrap();
            let ev =
                serde_json::to_vec(&serde_json::json!({ "type": "title", "title": "hi" })).unwrap();
            srv.write_all(&encode_frame(FrameKind::Event, &ev)).unwrap();

            // Reply ok with the request's id.
            let resp = Response::ok(req.id, serde_json::json!({ "id": "pty-1", "token": "tok" }));
            write_control(&mut srv, &serde_json::to_vec(&resp).unwrap());

            // Read the follow-up server_context request and answer with the
            // camelCase paths so the client's typed accessor can parse them.
            let (kind, payload) = read_frame(&mut srv, &mut dec).expect("server_context request");
            assert_eq!(kind, FrameKind::Control);
            let req: Request = serde_json::from_slice(&payload).unwrap();
            assert_eq!(req.method, "server_context");
            let resp = Response::ok(
                req.id,
                serde_json::json!({
                    "swarmBin": "/root/.swarm-remote/bin/swarm-remote-1",
                    "eventsDir": "/root/.swarm/events",
                    "codexHome": "/root/.swarm/codex-home",
                }),
            );
            write_control(&mut srv, &serde_json::to_vec(&resp).unwrap());

            // Drop the socket to EOF the client's reader thread. (A bidirectional
            // `UnixStream::try_clone` shares the fd, so the client dropping only
            // its writer clone wouldn't close the connection — the real transport
            // has independent stdin/stdout halves. The daemon likewise shuts the
            // socket down explicitly; here dropping `srv` is the equivalent.)
        });

        let reader = client_io.try_clone().expect("clone read half");
        let writer = client_io;

        let pty_frames: CapturedFrames = Arc::new(Mutex::new(Vec::new()));
        let events: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let pf = pty_frames.clone();
        let ev = events.clone();

        let client = RpcClient::start(
            reader,
            writer,
            move |pane_id, frame| pf.lock().unwrap().push((pane_id, frame)),
            move |value| ev.lock().unwrap().push(value),
        )
        .expect("handshake");
        assert_eq!(client.peer_helper_version(), "mock");

        let resp = client
            .pty_spawn("pane-1", ".", "bash", vec![], &[], 80, 24)
            .expect("call");
        assert!(resp.err.is_none());
        assert_eq!(resp.ok.as_ref().unwrap()["id"], "pty-1");
        assert_eq!(resp.ok.as_ref().unwrap()["token"], "tok");

        // The typed server_context accessor parses the camelCase reply.
        let ctx = client.server_context().expect("server_context call");
        assert_eq!(ctx.swarm_bin, "/root/.swarm-remote/bin/swarm-remote-1");
        assert_eq!(ctx.events_dir, "/root/.swarm/events");
        assert_eq!(ctx.codex_home, "/root/.swarm/codex-home");

        // The pushed frame/event reach the callbacks. They arrive on the reader
        // thread, so poll briefly for them to land.
        let mut tries = 0;
        loop {
            if !pty_frames.lock().unwrap().is_empty() && !events.lock().unwrap().is_empty() {
                break;
            }
            tries += 1;
            assert!(tries < 200, "callbacks never fired");
            std::thread::sleep(Duration::from_millis(5));
        }
        let frames = pty_frames.lock().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, "pane-1");
        assert_eq!(frames[0].1, vec![1, 2, 3, 0xff]);
        let evs = events.lock().unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0]["type"], "title");

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn client_set_role_round_trips() {
        // The mock server asserts the client sends the exact set_role method +
        // params for BOTH roles, and replies ok null for each — the same pairing
        // handshake RemoteConnection::open performs before its first pty_spawn.
        let (client_io, server_io) = UnixStream::pair().expect("socketpair");
        let server = std::thread::spawn(move || {
            let mut srv = server_io;
            write_control(
                &mut srv,
                &serde_json::to_vec(&Hello::current("mock")).unwrap(),
            );
            let mut dec = FrameDecoder::new();
            let (_, payload) = read_frame(&mut srv, &mut dec).expect("client hello");
            let peer: Hello = serde_json::from_slice(&payload).unwrap();
            peer.check_compatible().expect("compatible");

            // First set_role: control.
            let (kind, payload) = read_frame(&mut srv, &mut dec).expect("control set_role");
            assert_eq!(kind, FrameKind::Control);
            let req: Request = serde_json::from_slice(&payload).unwrap();
            assert_eq!(req.method, "set_role");
            assert_eq!(req.params["role"], "control");
            assert_eq!(req.params["group"], "grp-7");
            write_control(
                &mut srv,
                &serde_json::to_vec(&Response::ok(req.id, serde_json::Value::Null)).unwrap(),
            );

            // Second set_role: frames.
            let (_, payload) = read_frame(&mut srv, &mut dec).expect("frames set_role");
            let req: Request = serde_json::from_slice(&payload).unwrap();
            assert_eq!(req.method, "set_role");
            assert_eq!(req.params["role"], "frames");
            assert_eq!(req.params["group"], "grp-7");
            write_control(
                &mut srv,
                &serde_json::to_vec(&Response::ok(req.id, serde_json::Value::Null)).unwrap(),
            );
        });

        let reader = client_io.try_clone().expect("clone read half");
        let client = RpcClient::start(reader, client_io, |_, _| {}, |_| {}).expect("handshake");

        // A null `ok` round-trips to `ok: None` (serde maps JSON `null` →
        // `Option::None`), exactly like every other void daemon reply — so the
        // success signal is the absence of an `err`, which is what the open flow
        // checks.
        let r = client
            .set_role("control", "grp-7")
            .expect("control set_role");
        assert!(r.err.is_none(), "control set_role ok: {r:?}");

        let r = client.set_role("frames", "grp-7").expect("frames set_role");
        assert!(r.err.is_none(), "frames set_role ok: {r:?}");

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn client_round_trips_a_git_method() {
        // A mock server answers exactly ONE git method (status_and_stats),
        // proving the client wrapper builds the right method/params and decodes
        // the daemon's reply. No real git, no swarm-remote binary.
        let (client_io, server_io) = UnixStream::pair().expect("socketpair");
        let server = std::thread::spawn(move || {
            let mut srv = server_io;
            write_control(
                &mut srv,
                &serde_json::to_vec(&Hello::current("mock")).unwrap(),
            );
            let mut dec = FrameDecoder::new();
            let (kind, payload) = read_frame(&mut srv, &mut dec).expect("client hello");
            assert_eq!(kind, FrameKind::Control);
            let peer: Hello = serde_json::from_slice(&payload).unwrap();
            peer.check_compatible().expect("compatible");

            let (kind, payload) = read_frame(&mut srv, &mut dec).expect("request");
            assert_eq!(kind, FrameKind::Control);
            let req: Request = serde_json::from_slice(&payload).unwrap();
            assert_eq!(req.method, "status_and_stats");
            // The wrapper must use the daemon's field name.
            assert_eq!(req.params["worktreePath"], "/repo");

            let resp = Response::ok(
                req.id,
                serde_json::json!({
                    "changes": [{
                        "path": "a.txt",
                        "oldPath": null,
                        "status": "modified",
                        "staged": false,
                        "unstaged": true,
                    }],
                    "stats": { "filesChanged": 1, "insertions": 2, "deletions": 0 },
                }),
            );
            write_control(&mut srv, &serde_json::to_vec(&resp).unwrap());
        });

        let reader = client_io.try_clone().expect("clone read half");
        let writer = client_io;
        let client = RpcClient::start(reader, writer, |_, _| {}, |_| {}).expect("handshake");

        let resp = client.status_and_stats("/repo").expect("git call");
        assert!(resp.err.is_none(), "git call should succeed: {resp:?}");
        let ok = resp.ok.expect("ok payload");
        assert_eq!(ok["changes"][0]["path"], "a.txt");
        assert_eq!(ok["stats"]["insertions"], 2);

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn start_rejects_a_version_mismatched_hello() {
        let (client_io, server_io) = UnixStream::pair().expect("socketpair");
        let server = std::thread::spawn(move || {
            let mut srv = server_io;
            // A Hello one RPC version ahead — the client must refuse it.
            let bad = Hello {
                rpc_version: crate::rpc::RPC_VERSION + 1,
                helper_version: "too-new".into(),
            };
            write_control(&mut srv, &serde_json::to_vec(&bad).unwrap());
            // Drain whatever the client wrote before it bailed.
            let mut sink = [0u8; 64];
            let _ = srv.read(&mut sink);
        });

        let reader = client_io.try_clone().expect("clone");
        let writer = client_io;
        let res = RpcClient::start(reader, writer, |_, _| {}, |_| {});
        assert!(res.is_err(), "mismatched Hello must fail start()");
        server.join().unwrap();
    }

    #[test]
    fn call_after_server_close_errors_without_hanging() {
        let (client_io, server_io) = UnixStream::pair().expect("socketpair");
        let server = std::thread::spawn(move || {
            let mut srv = server_io;
            write_control(
                &mut srv,
                &serde_json::to_vec(&Hello::current("mock")).unwrap(),
            );
            // Read the client Hello, then close — every later call must error.
            let mut dec = FrameDecoder::new();
            let _ = read_frame(&mut srv, &mut dec);
            // Dropping `srv` here closes the connection (EOF to the client).
        });

        let reader = client_io.try_clone().expect("clone");
        let writer = client_io;
        let client = RpcClient::start(reader, writer, |_, _| {}, |_| {}).expect("handshake");
        server.join().unwrap();

        // Run the call on a worker thread guarded by a timeout so a regression
        // (a hang) fails the test instead of wedging the suite.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = client.pty_list();
            let _ = done_tx.send(r.is_err());
        });
        match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(is_err) => assert!(is_err, "call after close must return Err"),
            Err(RecvTimeoutError::Timeout) => panic!("call hung after server close"),
            Err(RecvTimeoutError::Disconnected) => panic!("worker thread vanished"),
        }
    }
}
