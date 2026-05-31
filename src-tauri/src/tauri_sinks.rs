// SPDX-License-Identifier: GPL-3.0-or-later
//! Tauri-backed implementations of swarm-core's UI-event sinks.
//!
//! `swarm-core` is deliberately Tauri-free: the terminal and watcher cores route
//! frames/events through the [`FrameSink`](swarm_core::terminal::FrameSink),
//! [`EventSink`](swarm_core::terminal::EventSink), and
//! [`WatchSink`](swarm_core::watcher::WatchSink) traits without ever naming a
//! concrete backend. These impls bind those traits to the desktop app's Tauri
//! `Channel`/`AppHandle`, emitting the exact event names and JSON payload shapes
//! the frontend listens for. A future remote backend supplies RPC-relay impls
//! instead, while the core stays unchanged.

use swarm_core::terminal::{EventSink, FrameSink, TermEvent};
use swarm_core::watcher::WatchSink;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Emitter};

/// Grid frames travel as raw bytes (`InvokeResponseBody::Raw`), not JSON — see
/// `terminal::encode` for the layout. A `Serialize` channel would emit a number
/// array.
pub type UpdateChannel = Channel<InvokeResponseBody>;

/// [`FrameSink`] backed by a Tauri `Channel`. The channel is swapped on
/// `attach`/`reattach` (a remount re-binds a fresh channel while the PTY lives
/// on), so the session keeps the boxed sink behind a lock.
pub struct TauriFrameSink {
    pub chan: UpdateChannel,
}

impl FrameSink for TauriFrameSink {
    fn send_frame(&self, bytes: Vec<u8>) {
        // Ignore send errors: a detached (unmounted) channel just means the pane
        // is hidden; the render loop ends only when the PTY closes.
        let _ = self.chan.send(InvokeResponseBody::Raw(bytes));
    }
}

/// [`EventSink`] backed by a Tauri `AppHandle`. Preserves the exact event names
/// and JSON payload shapes the frontend listens for.
pub struct TauriEventSink {
    pub app: AppHandle,
}

impl EventSink for TauriEventSink {
    fn emit(&self, event: TermEvent) {
        match event {
            TermEvent::Title { id, title } => {
                let _ = self.app.emit(
                    "term:title",
                    serde_json::json!({ "id": id, "title": title }),
                );
            }
            TermEvent::Clipboard { id, text } => {
                let _ = self.app.emit(
                    "term:clipboard",
                    serde_json::json!({ "id": id, "text": text }),
                );
            }
            TermEvent::Exit { id, code } => {
                let _ = self
                    .app
                    .emit("pty:exit", serde_json::json!({ "id": id, "code": code }));
            }
            TermEvent::Notify { id, title, body } => {
                // `source` flags the untrusted origin: this text came from a PTY's
                // OSC sequence (any program in the terminal can emit it), so the UI
                // labels it and never treats the body as actionable.
                let _ = self.app.emit(
                    "term:notify",
                    serde_json::json!({ "id": id, "title": title, "body": body, "source": "terminal" }),
                );
            }
            TermEvent::Attention { id } => {
                let _ = self
                    .app
                    .emit("term:attention", serde_json::json!({ "id": id }));
            }
        }
    }
}

/// [`WatchSink`] backed by a Tauri `AppHandle`. Preserves the exact event names
/// and JSON payload shapes the frontend listens for.
pub struct TauriWatchSink {
    pub app: AppHandle,
}

impl WatchSink for TauriWatchSink {
    fn pane_notify(&self, pane_id: &str, body: &str) {
        let _ = self.app.emit(
            "pane:notify",
            serde_json::json!({ "paneId": pane_id, "body": body }),
        );
    }
    fn fs_changed(&self, workspace_id: &str, git_meta: bool) {
        let _ = self.app.emit(
            "fs:changed",
            serde_json::json!({ "workspaceId": workspace_id, "gitMeta": git_meta }),
        );
    }
}
