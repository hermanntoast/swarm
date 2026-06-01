// SPDX-License-Identifier: GPL-3.0-or-later
//! Tauri State that drives one [`RemoteConnection`] per remote SSH host and
//! routes the remote PTY's grid frames into the SAME grid `Channel` the local
//! terminal uses — so the canvas renders a remote terminal unchanged.
//!
//! The blocking ssh/scp work lives in `swarm_core::remote`; this layer only
//! holds the connections, maps `pane_id -> Channel` so a streamed frame finds
//! its pane, and surfaces the RPC as Tauri commands. The connection's blocking
//! RPC calls are always issued with the manager mutex released (the Arc is
//! cloned out first), so a slow remote round-trip never blocks other panes.

use crate::tauri_sinks::UpdateChannel;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use swarm_core::error::{AppError, AppResult};
use swarm_core::fsbrowse::DirListing;
use swarm_core::remote::{RemoteConnection, RemoteHost, ServerContext};
use swarm_core::rpc::Response;
use swarm_core::terminal::SpawnResult;
use tauri::ipc::InvokeResponseBody;
use tauri::path::BaseDirectory;
use tauri::{AppHandle, Emitter, Manager};

/// An open connection paired with the SERVER-side launch context fetched once at
/// connect, as held in the `conns` map.
type ConnEntry = (Arc<RemoteConnection>, ServerContext);

/// One live SSH connection per host plus the `pane_id -> Channel` routes shared
/// with each connection's frame callback. Cloning is cheap (Arc clones); Tauri
/// hands `State<RemoteManager>` to every command.
#[derive(Clone, Default)]
pub struct RemoteManager {
    /// host string -> the open connection driving its remote daemon, paired with
    /// the SERVER-side launch context fetched once at connect.
    conns: Arc<parking_lot::Mutex<HashMap<String, ConnEntry>>>,
    /// pane id -> the renderer channel its remote grid frames stream into. The
    /// frame callback (registered at `connect`) reads this map, so a `pty_spawn`
    /// only needs to insert the route before issuing the RPC.
    routes: Arc<parking_lot::Mutex<HashMap<String, UpdateChannel>>>,
}

impl RemoteManager {
    /// Open and bootstrap a connection to `host` (no-op if already connected).
    /// The connection's `on_pty_frame` looks the pane's channel up in the shared
    /// `routes` map and forwards the raw grid bytes verbatim; `on_event` emits
    /// `remote:event` to the frontend. Blocks on ssh/scp.
    pub fn connect(&self, app: AppHandle, host: &str) -> AppResult<ServerContext> {
        if let Some((_, ctx)) = self.conns.lock().get(host) {
            return Ok(ctx.clone());
        }

        let helper = resolve_helper(&app)?;
        let ssh_dir = ssh_dir()?;
        let remote_host = RemoteHost(host.to_string());

        let routes = self.routes.clone();
        let on_pty_frame = move |pane_id: String, bytes: Vec<u8>| {
            // A missing route just means the pane is gone/hidden — drop the frame,
            // exactly like the local detached-channel path in `TauriFrameSink`.
            if let Some(chan) = routes.lock().get(&pane_id) {
                let _ = chan.send(InvokeResponseBody::Raw(bytes));
            }
        };
        let on_event = move |ev: serde_json::Value| {
            // Translate the daemon's watcher-event frames into the EXACT Tauri
            // events the frontend already listens for, so remote file-watching is
            // indistinguishable from local. Anything else (title/exit/notify/…)
            // keeps flowing through `remote:event` as before.
            match ev.get("type").and_then(|t| t.as_str()) {
                Some("fs_changed") => {
                    let _ = app.emit(
                        "fs:changed",
                        serde_json::json!({
                            "workspaceId": ev.get("workspaceId"),
                            "gitMeta": ev.get("gitMeta"),
                        }),
                    );
                }
                Some("pane_notify") => {
                    let _ = app.emit(
                        "pane:notify",
                        serde_json::json!({
                            "paneId": ev.get("paneId"),
                            "body": ev.get("body"),
                        }),
                    );
                }
                _ => {
                    let _ = app.emit("remote:event", ev);
                }
            }
        };

        let conn = RemoteConnection::open(&remote_host, &ssh_dir, &helper, on_pty_frame, on_event)
            .map_err(|e| AppError::Other(e.to_string()))?;

        // Fetch the SERVER-side launch context once, up front: a remote agent pane
        // needs the *remote* swarm bin / events dir / codex home, not the local
        // ones. Cached on the connection so later panes don't re-RPC.
        let ctx = conn
            .server_context()
            .map_err(|e| AppError::Other(e.to_string()))?;

        self.conns
            .lock()
            .insert(host.to_string(), (Arc::new(conn), ctx.clone()));
        Ok(ctx)
    }

    /// The SERVER-side launch context for an already-connected `host`.
    pub fn context(&self, host: &str) -> AppResult<ServerContext> {
        self.conns
            .lock()
            .get(host)
            .map(|(_, ctx)| ctx.clone())
            .ok_or_else(|| AppError::NotFound(format!("not connected to remote host: {host}")))
    }

    /// List the immediate subdirectories of `path` on an already-connected
    /// `host` (for the path picker). The Arc is cloned out of the lock first so
    /// the manager mutex stays free during the RPC round-trip.
    pub fn list_dir(&self, host: &str, path: &str) -> AppResult<DirListing> {
        let conn = self.conn(host)?;
        conn.client()
            .list_dir(path)
            .map_err(|e| AppError::Other(e.to_string()))
    }

    /// Spawn a remote PTY for `pane_id` and route its frames into `chan`. Blocks
    /// on the RPC round-trip — the Arc is cloned out of the lock first so the
    /// manager mutex is free while we wait on the network.
    #[allow(clippy::too_many_arguments)]
    pub fn pty_spawn(
        &self,
        host: &str,
        pane_id: &str,
        chan: UpdateChannel,
        cwd: &str,
        command: &str,
        args: Vec<String>,
        env: &[(String, String)],
        cols: u16,
        rows: u16,
    ) -> AppResult<SpawnResult> {
        let conn = self.conn(host)?;
        self.routes.lock().insert(pane_id.to_string(), chan);
        let resp = conn
            .client()
            .pty_spawn(pane_id, cwd, command, args, env, cols, rows)
            .map_err(|e| AppError::Other(e.to_string()))?;
        parse_spawn(resp)
    }

    /// Write `data` to a live remote PTY (token checked by the remote daemon).
    pub fn pty_write(&self, host: &str, id: &str, token: &str, data: &str) -> AppResult<()> {
        let conn = self.conn(host)?;
        let resp = conn
            .client()
            .pty_write(id, token, data)
            .map_err(|e| AppError::Other(e.to_string()))?;
        check_ok(resp)
    }

    /// Resize a live remote PTY (token checked by the remote daemon).
    pub fn pty_resize(
        &self,
        host: &str,
        id: &str,
        token: &str,
        cols: u16,
        rows: u16,
    ) -> AppResult<()> {
        let conn = self.conn(host)?;
        let resp = conn
            .client()
            .pty_resize(id, token, cols, rows)
            .map_err(|e| AppError::Other(e.to_string()))?;
        check_ok(resp)
    }

    /// Kill a live remote PTY (token checked by the remote daemon).
    pub fn pty_kill(&self, host: &str, id: &str, token: &str) -> AppResult<()> {
        let conn = self.conn(host)?;
        let resp = conn
            .client()
            .pty_kill(id, token)
            .map_err(|e| AppError::Other(e.to_string()))?;
        check_ok(resp)
    }

    /// Scroll a live remote PTY's viewport by `delta` lines (token checked by the
    /// remote daemon).
    pub fn pty_scroll(&self, host: &str, id: &str, token: &str, delta: i32) -> AppResult<()> {
        let conn = self.conn(host)?;
        let resp = conn
            .client()
            .pty_scroll(id, token, delta)
            .map_err(|e| AppError::Other(e.to_string()))?;
        check_ok(resp)
    }

    /// Extract the text between two viewport cells from a remote PTY (token
    /// checked by the remote daemon). Returns the selected string directly.
    pub fn pty_selection_text(
        &self,
        host: &str,
        id: &str,
        token: &str,
        start: (usize, usize),
        end: (usize, usize),
    ) -> AppResult<String> {
        let conn = self.conn(host)?;
        conn.client()
            .pty_selection_text(id, token, start, end)
            .map_err(|e| AppError::Other(e.to_string()))
    }

    /// Show/hide a live remote PTY (token checked by the remote daemon).
    pub fn pty_set_visible(
        &self,
        host: &str,
        id: &str,
        token: &str,
        visible: bool,
    ) -> AppResult<()> {
        let conn = self.conn(host)?;
        let resp = conn
            .client()
            .pty_set_visible(id, token, visible)
            .map_err(|e| AppError::Other(e.to_string()))?;
        check_ok(resp)
    }

    /// Persist a base64 clipboard image to the SERVER's `~/.swarm/clipboard` and
    /// return the absolute server path (so a remote agent reads the image off the
    /// server's own disk). The Arc is cloned out of the lock first so the blocking
    /// RPC never holds the manager mutex.
    pub fn save_clipboard_image(&self, host: &str, data: &str, ext: &str) -> AppResult<String> {
        let conn = self.conn(host)?;
        conn.client()
            .save_clipboard_image(data, ext)
            .map_err(|e| AppError::Other(e.to_string()))
    }

    /// Look up a SERVER-side captured agent session for `pane_id` and return its
    /// native resume command as JSON (a null value when nothing was captured —
    /// the caller treats that the same as the local resume returning `None` and
    /// falls back to a fresh spawn). The Arc is cloned out of the lock first so
    /// the blocking RPC never holds the manager mutex.
    pub fn agent_session_resume(&self, host: &str, pane_id: &str) -> AppResult<serde_json::Value> {
        let conn = self.conn(host)?;
        let resp = conn
            .client()
            .agent_session_resume(pane_id)
            .map_err(|e| AppError::Other(e.to_string()))?;
        if let Some(err) = resp.err {
            return Err(AppError::Other(err));
        }
        // A null `ok` is a legitimate result (no captured session), so pass it
        // through rather than erroring on absence.
        Ok(resp.ok.unwrap_or(serde_json::Value::Null))
    }

    /// Delete the SERVER-side captured session record for `pane_id` (remote
    /// analogue of the local `agent_session_forget`).
    pub fn agent_session_forget(&self, host: &str, pane_id: &str) -> AppResult<()> {
        let conn = self.conn(host)?;
        let resp = conn
            .client()
            .agent_session_forget(pane_id)
            .map_err(|e| AppError::Other(e.to_string()))?;
        check_ok(resp)
    }

    /// Generic git router: forward `method` + `params` to the remote daemon's
    /// git dispatch and return its `ok` value (mapping a daemon-side `err` or a
    /// missing result to an `AppError`). One router keeps the 16 git operations
    /// behind a single command instead of ballooning into 16 — the frontend
    /// dispatches any git method through `remote_git`. The Arc is cloned out of
    /// the lock first, so the blocking RPC never holds the manager mutex.
    pub fn git(
        &self,
        host: &str,
        method: &str,
        params: serde_json::Value,
    ) -> AppResult<serde_json::Value> {
        let conn = self.conn(host)?;
        let resp = conn
            .client()
            .call(method, params)
            .map_err(|e| AppError::Other(e.to_string()))?;
        if let Some(err) = resp.err {
            return Err(AppError::Other(err));
        }
        resp.ok
            .ok_or_else(|| AppError::Other(format!("remote git {method} returned no result")))
    }

    /// Generic GitHub router: forward a `pr_*`/`gh_*` `method` + `params` to the
    /// remote daemon and return its `ok` value. Like [`git`](Self::git) this keeps
    /// every PR op behind one command, but with a crucial extra step: the local
    /// machine's gh auth is BRIDGED to the remote so the server's `gh` runs as the
    /// desktop user's GitHub identity even when the remote has no gh auth.
    ///
    /// SECURITY: the token is read fresh per call by running the LOCAL `gh auth
    /// token` (never exposed to the renderer — the frontend calls this with NO
    /// token), injected into `params["ghToken"]`, and sent ONLY over the
    /// already-encrypted SSH RPC channel. It is never stored on `self`, never
    /// written to disk, and never logged. The daemon uses it solely as the gh
    /// subprocess's `GH_TOKEN` env. `gh_available` carries no token (it just
    /// probes the server binary). The Arc is cloned out of the lock first, so the
    /// blocking RPC never holds the manager mutex.
    pub fn github(
        &self,
        host: &str,
        method: &str,
        mut params: serde_json::Value,
    ) -> AppResult<serde_json::Value> {
        let conn = self.conn(host)?;
        // Bridge the local gh token into the params for the auth-bearing methods.
        // `gh_available` needs none; everything else runs as the local identity.
        if method != "gh_available" {
            if let (Some(token), Some(obj)) = (local_gh_token(), params.as_object_mut()) {
                obj.insert("ghToken".to_string(), serde_json::Value::String(token));
            }
        }
        let resp = conn
            .client()
            .call(method, params)
            .map_err(|e| AppError::Other(e.to_string()))?;
        if let Some(err) = resp.err {
            return Err(AppError::Other(err));
        }
        // A null `ok` is a legitimate result here (e.g. pr_detail → None, or
        // gh_login → null), so pass it through rather than erroring on absence.
        Ok(resp.ok.unwrap_or(serde_json::Value::Null))
    }

    /// Start (or replace) a remote worktree watcher. The daemon streams debounced
    /// `fs_changed` events back over this connection; `connect`'s `on_event`
    /// re-emits them as the `fs:changed` Tauri event. The Arc is cloned out of the
    /// lock first so the RPC never holds the manager mutex.
    pub fn watch_worktree(&self, host: &str, workspace_id: &str, path: &str) -> AppResult<()> {
        let conn = self.conn(host)?;
        let resp = conn
            .client()
            .watch_worktree(workspace_id, path)
            .map_err(|e| AppError::Other(e.to_string()))?;
        check_ok(resp)
    }

    /// Stop the remote worktree watcher for `workspace_id`.
    pub fn unwatch_worktree(&self, host: &str, workspace_id: &str) -> AppResult<()> {
        let conn = self.conn(host)?;
        let resp = conn
            .client()
            .unwatch_worktree(workspace_id)
            .map_err(|e| AppError::Other(e.to_string()))?;
        check_ok(resp)
    }

    /// Tear down the connection to `host` (no-op if not connected). The remote
    /// daemon's PTYs survive — `close` only ends this transport.
    pub fn disconnect(&self, host: &str) -> AppResult<()> {
        let conn = self.conns.lock().remove(host).map(|(conn, _)| conn);
        if let Some(conn) = conn {
            // `close` consumes the connection; unwrap the Arc when we hold the
            // last reference. A still-shared Arc (an in-flight blocking call)
            // is dropped instead — `RemoteConnection::Drop` is absent, but the
            // bridge child closes when the last Arc drops, which is correct.
            if let Ok(conn) = Arc::try_unwrap(conn) {
                conn.close();
            }
        }
        Ok(())
    }

    /// Clone the connection's Arc OUT of the lock so the blocking RPC call that
    /// follows never holds the manager mutex.
    fn conn(&self, host: &str) -> AppResult<Arc<RemoteConnection>> {
        self.conns
            .lock()
            .get(host)
            .map(|(conn, _)| conn.clone())
            .ok_or_else(|| AppError::NotFound(format!("not connected to remote host: {host}")))
    }
}

/// Read the LOCAL machine's gh auth token by running `gh auth token`. Returns
/// `None` on any failure (gh missing, not authed, non-zero exit) or an empty
/// token, so a missing local auth degrades to ambient/no-auth on the server
/// rather than erroring.
///
/// SECURITY: this is the ONE place the bridged credential is read. It is read in
/// Rust (never the renderer), kept only in a local `String` that the caller
/// inserts into the RPC params, and dropped after the call. It is never logged,
/// persisted, or returned to JS.
fn local_gh_token() -> Option<String> {
    let out = std::process::Command::new("gh")
        .args(["auth", "token"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// The per-host ControlMaster socket dir, `~/.swarm/ssh`.
fn ssh_dir() -> AppResult<PathBuf> {
    let dir = dirs::home_dir()
        .map(|h| h.join(".swarm").join("ssh"))
        .ok_or_else(|| AppError::Other("no home directory".into()))?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Resolve the local helper binary to upload to the remote.
///
/// Preference order:
/// 1. The bundled Tauri **resource** (`resources/swarm-remote`, packaged into the
///    app via `bundle.resources` in `tauri.conf.json`) — this is the production
///    path. The release build copies the static-musl `swarm-remote` artifact to
///    `src-tauri/resources/swarm-remote` before `tauri build` (see that file's
///    note); at runtime it resolves under `BaseDirectory::Resource`.
/// 2. `SWARM_REMOTE_HELPER` env override (CI/dev — point at any built artifact).
/// 3. The repo's built static-musl artifact relative to this crate's manifest
///    dir, which works for `tauri dev` from a checkout.
fn resolve_helper(app: &AppHandle) -> AppResult<PathBuf> {
    // 1. Bundled resource (production). In `tauri dev` this resolves to the
    // checked-in `resources/swarm-remote` PLACEHOLDER (a text file that only
    // exists so the bundle path resolves at build time) — uploading and exec'ing
    // it on the server fails with "PLACEHOLDER: command not found", surfacing as
    // "transport closed before the Hello handshake". So accept this candidate
    // ONLY when it is a real ELF binary; otherwise fall through to the dev path.
    if let Ok(p) = app.path().resolve("swarm-remote", BaseDirectory::Resource) {
        if is_elf_binary(&p) {
            return Ok(p);
        }
    }

    if let Ok(p) = std::env::var("SWARM_REMOTE_HELPER") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
        return Err(AppError::Invalid(format!(
            "SWARM_REMOTE_HELPER does not point at a file: {}",
            p.display()
        )));
    }

    // CARGO_MANIFEST_DIR is this crate (`src-tauri`); the workspace root is one
    // level up, where `crates/swarm-remote` lives.
    let dev = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("crates")
        .join("swarm-remote")
        .join("target")
        .join("x86_64-unknown-linux-musl")
        .join("release")
        .join("swarm-remote");
    if dev.is_file() {
        return Ok(dev);
    }

    Err(AppError::Invalid(format!(
        "remote helper not found; set SWARM_REMOTE_HELPER or build the musl artifact at {}",
        dev.display()
    )))
}

/// True iff `p` is a regular file whose first four bytes are the ELF magic
/// (`\x7fELF`). Used to reject the checked-in `resources/swarm-remote` text
/// placeholder so it is never uploaded as the server helper.
fn is_elf_binary(p: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(p) else {
        return false;
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && magic == *b"\x7fELF"
}

/// Parse a successful `pty_spawn`/`pty_attach` Response into a [`SpawnResult`].
/// A daemon `err`, a missing `ok`, or a malformed payload all map to an error.
fn parse_spawn(resp: Response) -> AppResult<SpawnResult> {
    if let Some(err) = resp.err {
        return Err(AppError::Other(err));
    }
    let ok = resp
        .ok
        .ok_or_else(|| AppError::Other("remote pty_spawn returned no result".into()))?;
    let id = ok
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AppError::Other("remote pty_spawn result missing id".into()))?
        .to_string();
    let token = ok
        .get("token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AppError::Other("remote pty_spawn result missing token".into()))?
        .to_string();
    Ok(SpawnResult { id, token })
}

/// Surface a daemon-side `err` on an otherwise-fire-and-forget call.
fn check_ok(resp: Response) -> AppResult<()> {
    match resp.err {
        Some(err) => Err(AppError::Other(err)),
        None => Ok(()),
    }
}
