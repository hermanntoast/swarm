// SPDX-License-Identifier: GPL-3.0-or-later
//! The persistent PTY daemon and the thin SSH bridge.
//!
//! PTY survival across an SSH drop is the whole point of running a daemon: the
//! `swarm-remote daemon` process owns the [`TerminalManager`] and listens on a
//! unix socket; an `ssh host -- swarm-remote serve` invocation is just a
//! *bridge* that pumps bytes between its stdio (the SSH pipe) and that socket.
//! When the SSH connection drops the bridge dies, but the daemon — and every
//! live PTY in it — keeps running. A reconnect starts a fresh bridge and
//! re-attaches to the live PTYs via `pty_attach` (the same swap-the-frame-sink
//! mechanism that lets the desktop app reattach after a webview reload).
//!
//! Wire: a connection speaks the same framed protocol as [`crate::serve`] —
//! Hello handshake, then `Control` [`Request`]/[`Response`] for the `pty_*`
//! methods, with `PtyFrame`/`Event` frames pushed from the daemon to the
//! currently-attached bridge.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use swarm_core::rpc::{
    encode_frame, FrameDecoder, FrameKind, Hello, PtyFramePayload, Request, Response,
};
use swarm_core::terminal::{
    is_allowed_command, EventSink, FrameSink, SpawnOpts, SpawnResult, TermEvent, TerminalManager,
};
use swarm_core::watcher::{WatchSink, WatcherManager};

use crate::serve::HELPER_VERSION;

/// `~/.swarm-remote/run` — holds the daemon socket and log. Created `0700`.
fn run_dir() -> io::Result<PathBuf> {
    let home = dirs_home()?;
    Ok(home.join(".swarm-remote").join("run"))
}

/// HOME without pulling a crate: the daemon runs in the user's own account.
fn dirs_home() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME not set"))
}

/// Path of the daemon's unix socket.
pub fn daemon_socket_path() -> io::Result<PathBuf> {
    Ok(run_dir()?.join("daemon.sock"))
}

fn restrict_dir(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

fn restrict_file(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

// ---------------------------------------------------------------------------
// Socket-backed sinks: relay a PTY's frames/events to the attached bridge.
// ---------------------------------------------------------------------------

/// A [`FrameSink`] that writes grid frames to a connection as `PtyFrame`s tagged
/// with the pane id. A write failure (the bridge went away) is swallowed exactly
/// like the desktop app's detached-channel case — the PTY stays alive.
struct SocketFrameSink {
    out: Arc<Mutex<UnixStream>>,
    pane_id: String,
}

impl FrameSink for SocketFrameSink {
    fn send_frame(&self, bytes: Vec<u8>) {
        let payload = PtyFramePayload {
            pane_id: self.pane_id.clone(),
            frame: bytes,
        }
        .encode();
        let frame = encode_frame(FrameKind::PtyFrame, &payload);
        let _ = self
            .out
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(&frame);
    }
}

/// An [`EventSink`] that relays terminal events to the bridge as JSON `Event`
/// frames so the client learns about title changes, exits, and notifications.
struct SocketEventSink {
    out: Arc<Mutex<UnixStream>>,
}

impl SocketEventSink {
    fn send(&self, value: serde_json::Value) {
        if let Ok(payload) = serde_json::to_vec(&value) {
            let frame = encode_frame(FrameKind::Event, &payload);
            let _ = self
                .out
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .write_all(&frame);
        }
    }
}

impl EventSink for SocketEventSink {
    fn emit(&self, event: TermEvent) {
        let v = match event {
            TermEvent::Title { id, title } => {
                serde_json::json!({ "type": "title", "id": id, "title": title })
            }
            TermEvent::Clipboard { id, text } => {
                serde_json::json!({ "type": "clipboard", "id": id, "text": text })
            }
            TermEvent::Exit { id, code } => {
                serde_json::json!({ "type": "exit", "id": id, "code": code })
            }
            TermEvent::Notify { id, title, body } => {
                serde_json::json!({ "type": "notify", "id": id, "title": title, "body": body })
            }
            TermEvent::Attention { id } => serde_json::json!({ "type": "attention", "id": id }),
        };
        self.send(v);
    }
}

/// A [`WatchSink`] that relays filesystem-watcher events to the bridge as the
/// SAME JSON `Event` frames [`SocketEventSink`] uses, so the client's `on_event`
/// callback can re-emit them as the existing `fs:changed` / `pane:notify` Tauri
/// events. The sink targets one connection's socket: events reach whichever
/// bridge issued the watch (or re-issued it after a reconnect).
struct SocketWatchSink {
    out: Arc<Mutex<UnixStream>>,
}

impl SocketWatchSink {
    fn send(&self, value: serde_json::Value) {
        if let Ok(payload) = serde_json::to_vec(&value) {
            let frame = encode_frame(FrameKind::Event, &payload);
            let _ = self
                .out
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .write_all(&frame);
        }
    }
}

impl WatchSink for SocketWatchSink {
    fn pane_notify(&self, pane_id: &str, body: &str) {
        self.send(serde_json::json!({
            "type": "pane_notify",
            "paneId": pane_id,
            "body": body,
        }));
    }

    fn fs_changed(&self, workspace_id: &str, git_meta: bool) {
        self.send(serde_json::json!({
            "type": "fs_changed",
            "workspaceId": workspace_id,
            "gitMeta": git_meta,
        }));
    }
}

/// Maps a client-generated `group` id to the FRAMES connection's socket. A
/// control connection paired with the same group routes a PTY's grid frames to
/// THIS socket instead of its own, so a flood of frames travels its own SSH
/// channel and can't head-of-line-block control/event traffic. An unpaired group
/// (single-channel client that never sent `set_role`) is simply absent here, and
/// the lookup falls back to the control connection's own socket — exactly today's
/// behavior, so nothing regresses.
type FramesRegistry = Arc<Mutex<HashMap<String, Arc<Mutex<UnixStream>>>>>;

/// The role a connection took via `set_role`, plus the `group` that pairs a
/// control connection with its frames connection.
enum ConnRole {
    /// Carries Control + Event traffic; routes its PTYs' frames to the frames
    /// connection registered under `group` (falling back to itself if absent).
    Control { group: String },
    /// Receive-mostly: it only carries this group's PTY grid frames.
    Frames { group: String },
}

/// Pick the socket a control connection's PTY frames should stream to: the
/// frames connection registered under this connection's group, or — when no
/// frames channel is paired (a single-channel client that never called
/// `set_role`) — the control connection's own socket. The latter is exactly the
/// pre-split behavior, so a single-channel client keeps working unchanged.
fn frames_out(
    frames: &FramesRegistry,
    role: &Arc<Mutex<Option<ConnRole>>>,
    control_out: &Arc<Mutex<UnixStream>>,
) -> Arc<Mutex<UnixStream>> {
    let guard = role.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ConnRole::Control { group }) = &*guard {
        if let Some(sock) = frames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(group)
            .cloned()
        {
            return sock;
        }
    }
    control_out.clone()
}

// ---------------------------------------------------------------------------
// Daemon
// ---------------------------------------------------------------------------

/// Run the daemon: bind the socket and serve bridge connections forever. If a
/// live daemon already owns the socket, exit cleanly (singleton).
pub fn run_daemon() -> io::Result<()> {
    let dir = run_dir()?;
    std::fs::create_dir_all(&dir)?;
    restrict_dir(&dir);
    if let Some(parent) = dir.parent() {
        restrict_dir(parent);
    }
    let sock = daemon_socket_path()?;

    // Singleton: if something answers on the socket, another daemon is live.
    if UnixStream::connect(&sock).is_ok() {
        return Ok(());
    }
    // Otherwise the socket file is stale (crash/reboot) — remove and rebind.
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)?;

    // Install the agent session-capture hooks into the SERVER user's real agent
    // configs (~/.claude/settings.json, …), pointing them at this daemon's own
    // binary. A remote agent's `SessionStart` hook then runs `swarm-remote
    // --notify-helper session-start <agent>`, recording the session into the
    // SERVER's ~/.swarm/agent-sessions so `agent_session_resume` can rebuild the
    // resume command across an app restart. Best-effort + idempotent, exactly
    // like the desktop's local `install_agent_hooks` in setup() — a failure here
    // (e.g. an unparseable user config) must never stop the daemon from serving.
    if let Ok(exe) = std::env::current_exe() {
        let bin = exe.to_string_lossy().into_owned();
        swarm_core::agent_hooks::install_all(&bin);
        // Prepare the SERVER's isolated CODEX_HOME ($HOME/.swarm/codex-home) so a
        // remote codex pane gets the notify-enabled home (its CODEX_HOME env is
        // already this path via server_context/paneEnv). Best-effort, like the
        // desktop's local prepare_codex_home — a failure must not stop serving.
        if let Ok(home) = dirs_home() {
            let dst = home.join(".swarm").join("codex-home");
            let _ = swarm_core::codex::prepare_codex_home(&bin, &home, &dst);
        }
    }

    // One TerminalManager shared by every bridge connection — this is what makes
    // PTYs outlive any single connection.
    let manager = TerminalManager::default();
    // One WatcherManager likewise shared, so worktree/event watches survive a
    // bridge drop. The watcher entries persist; only their SINK (which targets a
    // connection's socket) is per-connection. A fresh bridge re-issues
    // `watch_worktree`, which replaces the entry (and its now-dead sink).
    let watcher = WatcherManager::default();
    let ids = Arc::new(AtomicU64::new(1));
    // Shared across every connection: a control connection looks up its paired
    // frames connection here (by group id) so PTY frames travel a separate SSH
    // channel from control/event traffic.
    let frames: FramesRegistry = Arc::new(Mutex::new(HashMap::new()));

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let manager = manager.clone();
        let watcher = watcher.clone();
        let ids = ids.clone();
        let frames = frames.clone();
        std::thread::spawn(move || {
            let _ = handle_connection(stream, manager, watcher, ids, frames);
        });
    }
    Ok(())
}

fn io_err<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

/// Serve one bridge connection: handshake, then dispatch `pty_*` requests
/// against the shared manager, installing this connection's socket as the frame
/// sink for any PTY it spawns or attaches. PTYs spawned/attached here are tracked
/// so they can be detached when the bridge goes away (see below).
fn handle_connection(
    stream: UnixStream,
    manager: TerminalManager,
    watcher: WatcherManager,
    ids: Arc<AtomicU64>,
    frames: FramesRegistry,
) -> io::Result<()> {
    let read_half = stream.try_clone()?;
    let out = Arc::new(Mutex::new(stream));
    // (pty_id, token) for every PTY this connection owns a sink for.
    let owned: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    // This connection's role+group, set by a `set_role` request:
    //  - a CONTROL connection records its group so `pty_spawn`/`pty_attach` can
    //    route frames to the paired frames socket.
    //  - a FRAMES connection records its group so teardown can remove its (now
    //    dead) socket from `frames` and a stale write is never attempted.
    // `None` until `set_role` arrives — a single-channel client never sets it, so
    // its frames stay on this control connection (today's behavior).
    let role: Arc<Mutex<Option<ConnRole>>> = Arc::new(Mutex::new(None));

    let result = session_loop(
        read_half, &out, &manager, &watcher, &ids, &owned, &frames, &role,
    );

    // If this was the frames half, drop its registry entry so a control
    // connection paired to the same group falls back to its own socket rather
    // than writing into a dead frames socket.
    if let Some(ConnRole::Frames { group }) = &*role.lock().unwrap_or_else(|e| e.into_inner()) {
        let mut reg = frames.lock().unwrap_or_else(|e| e.into_inner());
        // Only remove if it's still OUR socket (a re-paired frames conn for the
        // same group must not be evicted by our teardown).
        if reg.get(group).is_some_and(|s| Arc::ptr_eq(s, &out)) {
            reg.remove(group);
        }
    }

    // Bridge gone (clean EOF or error). The PTYs MUST stay live in the shared
    // manager — that is the whole point — but two things have to happen or the
    // bridge process never exits: (1) hide this connection's PTYs so the render
    // threads stop snapshotting into a dead socket, and (2) shut the socket down
    // so the bridge's read side gets EOF. A live PTY's sinks still hold this
    // socket's handle until the next bridge reattaches and swaps them out, so an
    // explicit shutdown — not just dropping handles — is what releases the bridge.
    for (id, token) in owned.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        let _ = manager.set_visible(id, token, false);
    }
    let _ = out
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .shutdown(std::net::Shutdown::Both);
    result
}

/// The handshake + request loop for one connection. Returns when the peer closes
/// the stream (`Ok`) or on a protocol error.
#[allow(clippy::too_many_arguments)]
fn session_loop(
    mut reader: UnixStream,
    out: &Arc<Mutex<UnixStream>>,
    manager: &TerminalManager,
    watcher: &WatcherManager,
    ids: &Arc<AtomicU64>,
    owned: &Arc<Mutex<Vec<(String, String)>>>,
    frames: &FramesRegistry,
    role: &Arc<Mutex<Option<ConnRole>>>,
) -> io::Result<()> {
    write_control(out, &serde_json::to_vec(&Hello::current(HELPER_VERSION))?)?;

    let mut dec = FrameDecoder::new();
    let mut handshaken = false;
    let mut buf = [0u8; 8192];
    loop {
        loop {
            match dec.next_frame().map_err(io_err)? {
                Some((FrameKind::Control, payload)) => {
                    if !handshaken {
                        let peer: Hello = serde_json::from_slice(&payload).map_err(io_err)?;
                        peer.check_compatible().map_err(io_err)?;
                        handshaken = true;
                    } else {
                        let req: Request = serde_json::from_slice(&payload).map_err(io_err)?;
                        let resp = dispatch(&req, manager, watcher, ids, out, owned, frames, role);
                        write_control(out, &serde_json::to_vec(&resp)?)?;
                    }
                }
                Some(_) => {}
                None => break,
            }
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        dec.push(&buf[..n]);
    }
}

fn write_control(out: &Arc<Mutex<UnixStream>>, payload: &[u8]) -> io::Result<()> {
    let frame = encode_frame(FrameKind::Control, payload);
    let mut g = out.lock().unwrap_or_else(|e| e.into_inner());
    g.write_all(&frame)?;
    g.flush()
}

/// Map one request to a response, performing the PTY side effect. Frame/event
/// streaming is wired through `out` so it reaches whichever bridge is attached.
#[allow(clippy::too_many_arguments)]
fn dispatch(
    req: &Request,
    manager: &TerminalManager,
    watcher: &WatcherManager,
    ids: &Arc<AtomicU64>,
    out: &Arc<Mutex<UnixStream>>,
    owned: &Arc<Mutex<Vec<(String, String)>>>,
    frames: &FramesRegistry,
    role: &Arc<Mutex<Option<ConnRole>>>,
) -> Response {
    match req.method.as_str() {
        // Pair this connection into a control/frames group. A frames connection
        // registers its socket so the control connection's PTYs stream grid
        // frames here; a control connection records its group so it can look the
        // frames socket up at spawn/attach time. A single-channel client never
        // sends this — its PTYs then fall back to streaming on the control
        // connection (today's behavior).
        "set_role" => {
            let role_str = str_field(&req.params, "role", "");
            let group = str_field(&req.params, "group", "");
            if group.is_empty() {
                return Response::err(req.id, "set_role requires a non-empty group");
            }
            match role_str.as_str() {
                "frames" => {
                    frames
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(group.clone(), out.clone());
                    *role.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(ConnRole::Frames { group });
                    Response::ok(req.id, serde_json::Value::Null)
                }
                "control" => {
                    *role.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(ConnRole::Control { group });
                    Response::ok(req.id, serde_json::Value::Null)
                }
                other => Response::err(req.id, format!("unknown role: {other}")),
            }
        }
        "pty_spawn" => {
            let p = &req.params;
            let pane_id = p
                .get("paneId")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            // Defense-in-depth: the SSH auth is the outer boundary, but the daemon
            // must not spawn an arbitrary binary a subverted bridge names. Mirror
            // the local `lib.rs` pty_spawn gate — only the login shell or a
            // registered agent passes.
            let command = str_field(p, "command", "bash");
            if !is_allowed_command(&command) {
                return Response::err(req.id, format!("command not allowed: {command}"));
            }
            // The desktop sends the allowlisted agent env ([[k,v],…]); pass it
            // through (terminal::spawn re-filters it via ENV_ALLOW, same as local)
            // and ensure SWARM_PANE_ID is present so live_panes()/reattach() work.
            let mut env: Vec<(String, String)> = p
                .get("env")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|e| {
                            let pair = e.as_array()?;
                            Some((
                                pair.first()?.as_str()?.to_string(),
                                pair.get(1)?.as_str()?.to_string(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !env.iter().any(|(k, _)| k == "SWARM_PANE_ID") {
                env.push(("SWARM_PANE_ID".to_string(), pane_id.clone()));
            }
            let opts = SpawnOpts {
                cwd: str_field(p, "cwd", "."),
                command,
                args: p
                    .get("args")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
                env,
                cols: u16_field(p, "cols", 80),
                rows: u16_field(p, "rows", 24),
            };
            let id = format!("pty-{}", ids.fetch_add(1, Ordering::Relaxed));
            // Frames go to the paired frames socket (or this control socket when
            // single-channel); events always stay on the control socket.
            let frame_sink = Box::new(SocketFrameSink {
                out: frames_out(frames, role, out),
                pane_id: pane_id.clone(),
            });
            let event_sink = Arc::new(SocketEventSink { out: out.clone() });
            match manager.spawn(id, opts, frame_sink, event_sink) {
                Ok(SpawnResult { id, token }) => {
                    owned
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((id.clone(), token.clone()));
                    Response::ok(req.id, serde_json::json!({ "id": id, "token": token }))
                }
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "pty_list" => {
            let panes: Vec<_> = manager
                .live_panes()
                .into_iter()
                .map(|(pane_id, id)| serde_json::json!({ "paneId": pane_id, "id": id }))
                .collect();
            Response::ok(req.id, serde_json::json!({ "panes": panes }))
        }
        "pty_attach" => {
            let pane_id = str_field(&req.params, "paneId", "");
            let frame_sink = Box::new(SocketFrameSink {
                out: frames_out(frames, role, out),
                pane_id: pane_id.clone(),
            });
            // Swap in THIS connection's event sink too, so the reconnected bridge
            // gets the PTY's events (title/exit/notify/attention) — not the dead
            // socket from the pre-reconnect bridge.
            let event_sink = Arc::new(SocketEventSink { out: out.clone() });
            match manager.reattach(&pane_id, frame_sink, event_sink) {
                Ok(SpawnResult { id, token }) => {
                    owned
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((id.clone(), token.clone()));
                    Response::ok(req.id, serde_json::json!({ "id": id, "token": token }))
                }
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "pty_write" => {
            let id = str_field(&req.params, "id", "");
            let token = str_field(&req.params, "token", "");
            let data = str_field(&req.params, "data", "");
            match manager.write(&id, &token, &data) {
                Ok(()) => Response::ok(req.id, serde_json::Value::Null),
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "pty_resize" => {
            let id = str_field(&req.params, "id", "");
            let token = str_field(&req.params, "token", "");
            let cols = u16_field(&req.params, "cols", 80);
            let rows = u16_field(&req.params, "rows", 24);
            match manager.resize(&id, &token, cols, rows) {
                Ok(()) => Response::ok(req.id, serde_json::Value::Null),
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "pty_kill" => {
            let id = str_field(&req.params, "id", "");
            let token = str_field(&req.params, "token", "");
            match manager.kill(&id, &token) {
                Ok(()) => Response::ok(req.id, serde_json::Value::Null),
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "pty_scroll" => {
            let id = str_field(&req.params, "id", "");
            let token = str_field(&req.params, "token", "");
            let delta = i32_field(&req.params, "delta", 0);
            match manager.scroll(&id, &token, delta) {
                Ok(()) => Response::ok(req.id, serde_json::Value::Null),
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "pty_selection_text" => {
            let id = str_field(&req.params, "id", "");
            let token = str_field(&req.params, "token", "");
            let start = cell_field(&req.params, "start");
            let end = cell_field(&req.params, "end");
            match manager.selection_text(&id, &token, start, end) {
                Ok(text) => Response::ok(req.id, serde_json::Value::String(text)),
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "pty_set_visible" => {
            let id = str_field(&req.params, "id", "");
            let token = str_field(&req.params, "token", "");
            let visible = req
                .params
                .get("visible")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match manager.set_visible(&id, &token, visible) {
                Ok(()) => Response::ok(req.id, serde_json::Value::Null),
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "save_clipboard_image" => save_clipboard_image(&req.params, req.id, ids),
        "watch_worktree" => {
            let workspace_id = str_field(&req.params, "workspaceId", "");
            let path = str_field(&req.params, "path", "");
            let sink = Arc::new(SocketWatchSink { out: out.clone() });
            // `watch_worktree` replaces any prior entry for this id (and its dead
            // sink) — exactly what a reconnect's re-issue needs.
            match watcher.watch_worktree(sink, workspace_id, path) {
                Ok(()) => Response::ok(req.id, serde_json::Value::Null),
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "unwatch_worktree" => {
            let workspace_id = str_field(&req.params, "workspaceId", "");
            watcher.unwatch_worktree(&workspace_id);
            Response::ok(req.id, serde_json::Value::Null)
        }
        "start_events" => {
            // Default to the server's own `~/.swarm/events` so a remote agent's
            // pane:notify reaches the attached bridge.
            let dir = match req.params.get("dir").and_then(|v| v.as_str()) {
                Some(d) if !d.is_empty() => PathBuf::from(d),
                _ => match dirs_home() {
                    Ok(h) => h.join(".swarm").join("events"),
                    Err(e) => return Response::err(req.id, e.to_string()),
                },
            };
            let sink = Arc::new(SocketWatchSink { out: out.clone() });
            match watcher.start_events(sink, dir) {
                Ok(()) => Response::ok(req.id, serde_json::Value::Null),
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "server_context" => server_context(req.id),
        // Browse the server's directory tree for the "Add Remote Project" path
        // picker. Not git-gated — always available, including the transport-only
        // build. Defaults to the server's HOME (`~`) when no path is given.
        "list_dir" => {
            let path = str_field(&req.params, "path", "~");
            match swarm_core::fsbrowse::list_directory(&path) {
                Ok(listing) => match serde_json::to_value(listing) {
                    Ok(v) => Response::ok(req.id, v),
                    Err(e) => Response::err(req.id, e.to_string()),
                },
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        // Agent session restore is NOT git-gated — `swarm_core::agent_session` is
        // always compiled in, so both the full and transport-only builds serve it.
        "agent_session_resume" => {
            let pane_id = str_field(&req.params, "paneId", "");
            // A null `ok` means "no captured session" — the desktop falls back to
            // a fresh spawn, mirroring the local `agent_session_resume` returning
            // `Option::None`.
            match swarm_core::agent_session::resume_command(&pane_id) {
                Some(cmd) => match serde_json::to_value(cmd) {
                    Ok(v) => Response::ok(req.id, v),
                    Err(e) => Response::err(req.id, e.to_string()),
                },
                None => Response::ok(req.id, serde_json::Value::Null),
            }
        }
        "agent_session_forget" => {
            let pane_id = str_field(&req.params, "paneId", "");
            swarm_core::agent_session::forget(&pane_id);
            Response::ok(req.id, serde_json::Value::Null)
        }
        // GitHub PR ops shell out to `gh` (no libgit2), so they are NOT gated on
        // the `git` feature — the transport-only musl build serves them too. The
        // optional `ghToken` is the desktop's LOCAL gh auth, bridged over the
        // already-encrypted RPC channel and used ONLY as the gh subprocess's
        // GH_TOKEN env. It is never written to disk, never logged, and never
        // echoed in a Response.
        "pr_list" => {
            let repo_path = str_field(&req.params, "repoPath", "");
            let token = gh_token_field(&req.params);
            match swarm_core::github::pr_list_with_token(&repo_path, token.as_deref()) {
                Ok(list) => match serde_json::to_value(list) {
                    Ok(v) => Response::ok(req.id, v),
                    Err(e) => Response::err(req.id, e.to_string()),
                },
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "pr_detail" => {
            let repo_path = str_field(&req.params, "repoPath", "");
            let number = req
                .params
                .get("number")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let token = gh_token_field(&req.params);
            match swarm_core::github::pr_detail_with_token(&repo_path, number, token.as_deref()) {
                Ok(detail) => match serde_json::to_value(detail) {
                    Ok(v) => Response::ok(req.id, v),
                    Err(e) => Response::err(req.id, e.to_string()),
                },
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "pr_checkout" => {
            let repo_path = str_field(&req.params, "repoPath", "");
            let number = req
                .params
                .get("number")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let token = gh_token_field(&req.params);
            match swarm_core::github::pr_checkout_with_token(&repo_path, number, token.as_deref()) {
                Ok(()) => Response::ok(req.id, serde_json::Value::Null),
                Err(e) => Response::err(req.id, e.to_string()),
            }
        }
        "gh_login" => {
            let token = gh_token_field(&req.params);
            let login = swarm_core::github::gh_login_with_token(token.as_deref());
            Response::ok(req.id, serde_json::json!(login))
        }
        "gh_available" => Response::ok(
            req.id,
            serde_json::json!(swarm_core::github::gh_available()),
        ),
        _ => {
            // Git methods run on the server only when this helper was built WITH
            // the `git` feature (the full libgit2 binary). The transport-only
            // musl build has no git module, so these fall through to the
            // `unknown method` error below — that is correct.
            #[cfg(feature = "git")]
            {
                if let Some(r) = git_dispatch(req.method.as_str(), &req.params, req.id) {
                    return r;
                }
            }
            Response::err(req.id, format!("unknown method: {}", req.method))
        }
    }
}

/// Route a git RPC to the matching `swarm_core::git` fn, serializing the Ok value
/// into the response. Returns `None` for a non-git method so `dispatch` can fall
/// through to its `unknown method` error. Only present in the git-feature build.
#[cfg(feature = "git")]
fn git_dispatch(method: &str, p: &serde_json::Value, req_id: u64) -> Option<Response> {
    use swarm_core::git;

    /// `Ok(T: Serialize)` → `Response::ok(json)`, `Err(AppError)` → `Response::err`.
    fn reply<T: serde::Serialize>(req_id: u64, r: swarm_core::error::AppResult<T>) -> Response {
        match r {
            Ok(v) => match serde_json::to_value(v) {
                Ok(value) => Response::ok(req_id, value),
                Err(e) => Response::err(req_id, e.to_string()),
            },
            Err(e) => Response::err(req_id, e.to_string()),
        }
    }

    let resp = match method {
        "repo_info" => reply(req_id, git::repo_info(&str_field(p, "path", ""))),
        "status_and_stats" => reply(
            req_id,
            git::status_and_stats(&str_field(p, "worktreePath", "")),
        ),
        "file_diff_hunks" => reply(
            req_id,
            git::file_diff_hunks(
                &str_field(p, "worktreePath", ""),
                &str_field(p, "file", ""),
                bool_field(p, "staged"),
            ),
        ),
        "git_log" => reply(
            req_id,
            git::git_log(&str_field(p, "repoPath", ""), usize_field(p, "limit", 0)),
        ),
        "commit_detail" => reply(
            req_id,
            git::commit_detail(&str_field(p, "repoPath", ""), &str_field(p, "oid", "")),
        ),
        "commit_diff" => reply(
            req_id,
            git::commit_diff(&str_field(p, "repoPath", ""), &str_field(p, "oid", "")),
        ),
        "stage_paths" => reply(
            req_id,
            git::stage_paths(
                &str_field(p, "worktreePath", ""),
                str_array_field(p, "paths"),
            ),
        ),
        "unstage_paths" => reply(
            req_id,
            git::unstage_paths(
                &str_field(p, "worktreePath", ""),
                str_array_field(p, "paths"),
            ),
        ),
        "stage_all" => reply(req_id, git::stage_all(&str_field(p, "worktreePath", ""))),
        "unstage_all" => reply(req_id, git::unstage_all(&str_field(p, "worktreePath", ""))),
        "commit" => reply(
            req_id,
            git::commit(
                &str_field(p, "worktreePath", ""),
                &str_field(p, "message", ""),
            ),
        ),
        "discard_paths" => reply(
            req_id,
            git::discard_paths(
                &str_field(p, "worktreePath", ""),
                str_array_field(p, "paths"),
            ),
        ),
        "checkout_ref" => reply(
            req_id,
            git::checkout_ref(&str_field(p, "repoPath", ""), &str_field(p, "name", "")),
        ),
        "create_branch" => reply(
            req_id,
            git::create_branch(
                &str_field(p, "repoPath", ""),
                &str_field(p, "name", ""),
                &str_field(p, "start", ""),
            ),
        ),
        "reset_to" => reply(
            req_id,
            git::reset_to(
                &str_field(p, "repoPath", ""),
                &str_field(p, "oid", ""),
                &str_field(p, "mode", ""),
            ),
        ),
        "revert_commit" => reply(
            req_id,
            git::revert_commit(&str_field(p, "repoPath", ""), &str_field(p, "oid", "")),
        ),
        _ => return None,
    };
    Some(resp)
}

/// Report the SERVER-side paths a remote agent launch needs: this daemon's own
/// binary (so injected `--settings` hooks call the *remote* swarm-remote, not the
/// desktop's local bin), the events dir, and the codex home. The events dir is
/// created best-effort so a hook can write to it immediately.
fn server_context(id: u64) -> Response {
    let exe = match std::env::current_exe() {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(e) => return Response::err(id, format!("current_exe failed: {e}")),
    };
    let home = match dirs_home() {
        Ok(h) => h,
        Err(e) => return Response::err(id, e.to_string()),
    };
    let events_dir = home.join(".swarm").join("events");
    let codex_home = home.join(".swarm").join("codex-home");
    let _ = std::fs::create_dir_all(&events_dir);
    Response::ok(
        id,
        serde_json::json!({
            "swarmBin": exe,
            "eventsDir": events_dir.to_string_lossy(),
            "codexHome": codex_home.to_string_lossy(),
        }),
    )
}

fn str_field(v: &serde_json::Value, key: &str, default: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or(default)
        .to_string()
}

/// Read the optional bridged `ghToken` param. A missing key or an empty string
/// reads as `None` (ambient gh auth on the server, or — far more likely — no gh
/// auth at all, in which case the github fns degrade to an empty result). The
/// value is returned to the caller and NEVER logged here.
fn gh_token_field(v: &serde_json::Value) -> Option<String> {
    v.get("ghToken")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn u16_field(v: &serde_json::Value, key: &str, default: u16) -> u16 {
    v.get(key)
        .and_then(|x| x.as_u64())
        .map(|n| n.min(u16::MAX as u64) as u16)
        .unwrap_or(default)
}

/// Read a signed integer field (clamped to `i32`), used by `pty_scroll`'s delta —
/// the desktop sends large magnitudes (e.g. `-1_000_000`) to snap to the tail.
fn i32_field(v: &serde_json::Value, key: &str, default: i32) -> i32 {
    v.get(key)
        .and_then(|x| x.as_i64())
        .map(|n| n.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
        .unwrap_or(default)
}

/// Read a `[row, col]` cell pair (the selection endpoints `pty_selection_text`
/// takes). A missing/short array reads as the origin `(0, 0)`.
fn cell_field(v: &serde_json::Value, key: &str) -> (usize, usize) {
    let arr = v.get(key).and_then(|x| x.as_array());
    let at = |i: usize| {
        arr.and_then(|a| a.get(i))
            .and_then(|x| x.as_u64())
            .map(|n| n.min(usize::MAX as u64) as usize)
            .unwrap_or(0)
    };
    (at(0), at(1))
}

/// Per-paste size cap for clipboard images. Mirrors the desktop's
/// `MAX_CLIPBOARD_IMAGE_BYTES` (32 MiB): well above any screenshot, well below
/// where the base64 round-trip costs a noticeable fraction of a second.
const MAX_CLIPBOARD_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// Persist a base64 clipboard image to the SERVER's `~/.swarm/clipboard` and
/// reply with the absolute server path the desktop pastes into the remote PTY.
/// Mirrors `src-tauri/src/lib.rs::save_clipboard_image`: decode, 32 MiB cap,
/// dir created `0700`, extension allowlisted (default `png`). The filename uses
/// the shared id counter (no Date/random — keeps the musl build dependency-free).
fn save_clipboard_image(p: &serde_json::Value, req_id: u64, ids: &Arc<AtomicU64>) -> Response {
    use base64::Engine as _;
    let data = str_field(p, "data", "");
    let bytes = match base64::engine::general_purpose::STANDARD.decode(data.as_bytes()) {
        Ok(b) => b,
        Err(e) => return Response::err(req_id, format!("invalid image data: {e}")),
    };
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Response::err(
            req_id,
            format!(
                "image too large: {} bytes (max {} bytes)",
                bytes.len(),
                MAX_CLIPBOARD_IMAGE_BYTES
            ),
        );
    }
    let home = match dirs_home() {
        Ok(h) => h,
        Err(e) => return Response::err(req_id, e.to_string()),
    };
    let dir = home.join(".swarm").join("clipboard");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Response::err(req_id, e.to_string());
    }
    restrict_dir(&dir);
    let ext = match str_field(p, "ext", "png").to_ascii_lowercase().as_str() {
        e @ ("png" | "jpg" | "jpeg" | "gif" | "webp" | "tiff" | "bmp") => e.to_string(),
        _ => "png".to_string(),
    };
    let n = ids.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("paste-{n}.{ext}"));
    if let Err(e) = std::fs::write(&path, &bytes) {
        return Response::err(req_id, e.to_string());
    }
    restrict_file(&path);
    Response::ok(
        req_id,
        serde_json::Value::String(path.to_string_lossy().into_owned()),
    )
}

/// Field helpers used only by the git dispatch (gated to keep the transport-only
/// `--no-default-features` build free of dead-code warnings).
#[cfg(feature = "git")]
fn usize_field(v: &serde_json::Value, key: &str, default: usize) -> usize {
    v.get(key)
        .and_then(|x| x.as_u64())
        .map(|n| n.min(usize::MAX as u64) as usize)
        .unwrap_or(default)
}

#[cfg(feature = "git")]
fn bool_field(v: &serde_json::Value, key: &str) -> bool {
    v.get(key).and_then(|x| x.as_bool()).unwrap_or(false)
}

/// Extract a JSON string array (`["a","b"]`) into a `Vec<String>`; non-string
/// entries and a missing/non-array value yield an empty vec.
#[cfg(feature = "git")]
fn str_array_field(v: &serde_json::Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| e.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Bridge
// ---------------------------------------------------------------------------

/// Ensure a daemon is listening, launching a detached one if not, and return a
/// connected stream. Polls briefly for the socket to come up after a launch.
fn ensure_daemon() -> io::Result<UnixStream> {
    let sock = daemon_socket_path()?;
    if let Ok(s) = UnixStream::connect(&sock) {
        return Ok(s);
    }
    spawn_detached_daemon()?;
    // The daemon binds the socket within a few ms; poll up to ~2s.
    for _ in 0..200 {
        if let Ok(s) = UnixStream::connect(&sock) {
            return Ok(s);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "daemon did not come up",
    ))
}

/// Fork+exec `swarm-remote daemon` in a new session (`setsid`) so it outlives
/// this bridge and the SSH session that started it.
fn spawn_detached_daemon() -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe()?;
    let log = run_dir()?.join("daemon.log");
    std::fs::create_dir_all(run_dir()?)?;
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)?;
    let err = out.try_clone()?;

    let mut cmd = Command::new(exe);
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    // SAFETY: setsid() in the child between fork and exec detaches it from the
    // controlling terminal/session so an SSH disconnect (SIGHUP to the session)
    // does not reap the daemon. No allocation or non-async-signal-safe work.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()?;
    Ok(())
}

/// Bridge mode (`swarm-remote serve`): connect this process's stdio to the
/// daemon socket. Frames flow client↔daemon transparently; the daemon keeps the
/// PTYs when this bridge exits.
pub fn run_bridge() -> io::Result<()> {
    let sock = ensure_daemon()?;
    let mut sock_read = sock.try_clone()?;
    let mut sock_write = sock;

    // stdin → socket. Over SSH, stdin half-close is not reliably propagated, so
    // this thread normally lives until the process is killed by a real disconnect
    // (SSH drop); the `shutdown` only fires on a clean local stdin EOF.
    let pump_in = std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let _ = io::copy(&mut stdin, &mut sock_write);
        let _ = sock_write.shutdown(std::net::Shutdown::Write);
    });

    // socket → stdout, flushing every chunk. `io::stdout()` is LINE-buffered:
    // binary grid frames carry no newlines, so an `io::copy` would hold them in
    // the buffer until it filled — the client would see nothing in real time.
    // Flush each chunk so frames reach the canvas immediately.
    let stdout = io::stdout();
    let mut stdout = stdout.lock();
    let mut buf = [0u8; 8192];
    loop {
        let n = sock_read.read(&mut buf)?;
        if n == 0 {
            break; // daemon closed the connection (e.g. on the client's request)
        }
        stdout.write_all(&buf[..n])?;
        stdout.flush()?;
    }
    let _ = pump_in.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_paths_live_under_run_dir() {
        // Path shape is stable regardless of HOME value.
        std::env::set_var("HOME", "/home/tester");
        assert_eq!(
            daemon_socket_path().unwrap(),
            PathBuf::from("/home/tester/.swarm-remote/run/daemon.sock")
        );
    }

    #[test]
    fn pty_spawn_gate_rejects_non_allowlisted_commands() {
        // The daemon's pty_spawn gate is `is_allowed_command` — mirror the local
        // lib.rs gate. A bare shell passes; an arbitrary binary the bridge might
        // name (curl, an absolute path outside the registry) is refused before any
        // PTY is spawned. The dispatch itself is awkward to unit-test (it needs a
        // live socket/manager), so assert the decision the gate makes here.
        assert!(is_allowed_command("bash"));
        assert!(!is_allowed_command("curl"));
        assert!(!is_allowed_command("/usr/bin/curl"));
        assert!(!is_allowed_command(""));
    }

    #[test]
    fn frames_out_routes_to_paired_socket_or_falls_back_to_control() {
        // A `UnixStream::pair` gives a real socket to register; we only compare
        // Arc identity, never actually write, so the peer end is irrelevant.
        let (control_stream, _peer_a) = UnixStream::pair().expect("pair");
        let (frames_stream, _peer_b) = UnixStream::pair().expect("pair");
        let control_out = Arc::new(Mutex::new(control_stream));
        let frames_sock = Arc::new(Mutex::new(frames_stream));

        let frames: FramesRegistry = Arc::new(Mutex::new(HashMap::new()));
        frames
            .lock()
            .unwrap()
            .insert("g1".to_string(), frames_sock.clone());

        // No role set (single-channel client) -> control socket.
        let role: Arc<Mutex<Option<ConnRole>>> = Arc::new(Mutex::new(None));
        let chosen = frames_out(&frames, &role, &control_out);
        assert!(Arc::ptr_eq(&chosen, &control_out), "unpaired -> control");

        // Control role, group present in registry -> the frames socket.
        *role.lock().unwrap() = Some(ConnRole::Control {
            group: "g1".to_string(),
        });
        let chosen = frames_out(&frames, &role, &control_out);
        assert!(
            Arc::ptr_eq(&chosen, &frames_sock),
            "paired -> frames socket"
        );

        // Control role, group absent from registry -> fall back to control.
        *role.lock().unwrap() = Some(ConnRole::Control {
            group: "missing".to_string(),
        });
        let chosen = frames_out(&frames, &role, &control_out);
        assert!(
            Arc::ptr_eq(&chosen, &control_out),
            "control group with no frames conn -> control"
        );
    }

    #[test]
    fn field_helpers_apply_defaults_and_clamp() {
        let v = serde_json::json!({ "cols": 120, "command": "zsh", "big": 999999 });
        assert_eq!(str_field(&v, "command", "bash"), "zsh");
        assert_eq!(str_field(&v, "missing", "bash"), "bash");
        assert_eq!(u16_field(&v, "cols", 80), 120);
        assert_eq!(u16_field(&v, "missing", 24), 24);
        // Out-of-range is clamped, not wrapped.
        assert_eq!(u16_field(&v, "big", 24), u16::MAX);
    }
}
