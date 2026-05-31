// SPDX-License-Identifier: GPL-3.0-or-later
//! Filesystem watchers, replacing interval polling with `notify` (FSEvents on
//! macOS, inotify on Linux, kqueue on the BSDs). Two kinds:
//!
//!  - one global watcher on `~/.swarm/events`: an agent appending to its file
//!    fires `pane:notify` immediately, with no 700 ms poll and no `seen` map.
//!  - one watcher per open worktree: any change, debounced ~300 ms, fires
//!    `fs:changed` so the frontend can refresh git status live.
//!
//! Watcher handles live in a `State`-managed map (analogous to `TerminalManager`):
//! adding/removing a workspace adds/drops its watcher.

use crate::error::{AppError, AppResult};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};

const GIT_DEBOUNCE: Duration = Duration::from_millis(300);

/// Sink for watcher-originated UI events. Carrying these behind a trait (instead
/// of `AppHandle::emit` calls inside the watcher threads) lets a remote helper
/// relay them over the RPC event channel; the local impl ([`TauriWatchSink`])
/// emits them as Tauri events with the exact same names and payload shapes. This
/// is the watcher half of the remote-backend seam (mirrors terminal's EventSink).
pub trait WatchSink: Send + Sync {
    /// An agent appended to its event file → `pane:notify { paneId, body }`.
    fn pane_notify(&self, pane_id: &str, body: &str);
    /// A worktree changed (debounced) → `fs:changed { workspaceId, gitMeta }`.
    fn fs_changed(&self, workspace_id: &str, git_meta: bool);
}

/// Local [`WatchSink`] backed by a Tauri `AppHandle`. Preserves the exact event
/// names and JSON payload shapes the frontend listens for.
struct TauriWatchSink {
    app: AppHandle,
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

/// True when `p` lies under `<root>/.git/` — used by the worktree watcher to
/// tell apart user-file changes (status/diff) from repo-state changes (HEAD,
/// refs, config). A path *inside* the `.git/` directory ⇒ HEAD moved, a branch
/// landed, a remote was added, etc. — the frontend bumps gitNonce and re-reads
/// repo info / PRs on top of the usual status refresh.
fn is_git_meta_path(root: &Path, p: &Path) -> bool {
    let Ok(rel) = p.strip_prefix(root) else {
        return false;
    };
    let mut comps = rel.components();
    matches!(
        comps.next(),
        Some(std::path::Component::Normal(seg)) if seg == ".git"
    )
}

#[derive(Default)]
struct WatcherState {
    /// Global watcher on the agent-events directory; kept alive for app lifetime.
    events: Option<RecommendedWatcher>,
    /// One watcher per workspace id; dropping it stops the watch (and its thread).
    worktrees: HashMap<String, RecommendedWatcher>,
}

#[derive(Clone, Default)]
pub struct WatcherManager {
    inner: Arc<Mutex<WatcherState>>,
}

/// Read the last non-empty line of a file (the agent's latest notification body).
fn last_line(path: &Path) -> String {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|c| c.lines().last().map(str::to_string))
        .unwrap_or_default()
}

/// Hard cap on the per-pane dedup map so it can't grow forever across a long
/// session that visits many pane ids. At the cap we just clear it: dedup state
/// is best-effort (the worst case is a single duplicate notification right
/// after the wipe), and a bounded eviction policy would buy nothing here.
const PANE_DEDUP_CAP: usize = 1024;

/// True when `(name, body)` differs from the last seen entry for `name` (so the
/// caller should emit). Updates `last` to remember the new body. Guarded by
/// [`PANE_DEDUP_CAP`] so the map can't grow without bound.
fn bump_dedup(last: &mut HashMap<String, String>, name: &str, body: &str) -> bool {
    if last.get(name).is_some_and(|b| b == body) {
        return false;
    }
    if last.len() >= PANE_DEDUP_CAP {
        last.clear();
    }
    last.insert(name.to_string(), body.to_string());
    true
}

impl WatcherManager {
    /// Start the global agent-events watcher. Pre-existing files don't fire events
    /// (no change), so there's no startup spam and no need for a "first run" guard.
    pub fn start_events(&self, app: AppHandle, dir: std::path::PathBuf) -> AppResult<()> {
        std::fs::create_dir_all(&dir)?;
        let (tx, rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = tx.send(res);
        })
        .map_err(|e| AppError::Other(e.to_string()))?;
        watcher
            .watch(&dir, RecursiveMode::NonRecursive)
            .map_err(|e| AppError::Other(e.to_string()))?;

        let sink: Arc<dyn WatchSink> = Arc::new(TauriWatchSink { app });
        std::thread::spawn(move || {
            // Dedup identical content per pane so one logical notification (which
            // can arrive as several create/modify events) emits once.
            let mut last: HashMap<String, String> = HashMap::new();
            while let Ok(Ok(event)) = rx.recv() {
                if !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                    continue;
                }
                for path in event.paths {
                    let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned())
                    else {
                        continue;
                    };
                    let body = last_line(&path);
                    if !bump_dedup(&mut last, &name, &body) {
                        continue;
                    }
                    sink.pane_notify(&name, &body);
                }
            }
        });

        self.inner.lock().events = Some(watcher);
        Ok(())
    }

    /// Watch a worktree for changes; emits a debounced
    /// `fs:changed { workspaceId, gitMeta }`. `gitMeta` is true when any path in
    /// the coalesced burst lived under `<worktree>/.git/` (HEAD, refs/, config,
    /// packed-refs): a commit landed, the branch was switched, a remote was
    /// added, etc. The frontend uses it to re-read repo info / PRs / history in
    /// addition to the always-emitted status refresh.
    pub fn watch_worktree(
        &self,
        app: AppHandle,
        workspace_id: String,
        path: String,
    ) -> AppResult<()> {
        let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = tx.send(res);
        })
        .map_err(|e| AppError::Other(e.to_string()))?;
        watcher
            .watch(Path::new(&path), RecursiveMode::Recursive)
            .map_err(|e| AppError::Other(e.to_string()))?;

        let emit_id = workspace_id.clone();
        let root: PathBuf = PathBuf::from(&path);
        let sink: Arc<dyn WatchSink> = Arc::new(TauriWatchSink { app });
        std::thread::spawn(move || loop {
            // Block for the first event, then coalesce the burst: keep draining
            // until the tree has been quiet for the debounce window, then emit once.
            let mut git_meta = false;
            let first = match rx.recv() {
                Ok(r) => r,
                Err(_) => break, // watcher dropped → workspace closed
            };
            if let Ok(ev) = first {
                git_meta |= ev.paths.iter().any(|p| is_git_meta_path(&root, p));
            }
            loop {
                match rx.recv_timeout(GIT_DEBOUNCE) {
                    Ok(res) => {
                        if let Ok(ev) = res {
                            git_meta |= ev.paths.iter().any(|p| is_git_meta_path(&root, p));
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            sink.fs_changed(&emit_id, git_meta);
        });

        // Replacing an existing entry drops the old watcher (and ends its thread).
        self.inner.lock().worktrees.insert(workspace_id, watcher);
        Ok(())
    }

    /// Stop watching a worktree (drops the watcher and lets its thread exit).
    pub fn unwatch_worktree(&self, workspace_id: &str) {
        self.inner.lock().worktrees.remove(workspace_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn last_line_reads_final_nonempty_line() {
        let dir = std::env::temp_dir().join(format!("swarm-w-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("pane-1");
        let mut file = std::fs::File::create(&f).unwrap();
        writeln!(file, "first").unwrap();
        writeln!(file, "second").unwrap();
        assert_eq!(last_line(&f), "second");
    }

    #[test]
    fn last_line_of_missing_file_is_empty() {
        assert_eq!(last_line(Path::new("/no/such/swarm/file")), "");
    }

    #[test]
    fn unwatch_unknown_workspace_is_a_noop() {
        let m = WatcherManager::default();
        m.unwatch_worktree("nope"); // must not panic
    }

    /// A [`WatchSink`] that records calls, for asserting the seam carries the
    /// right arguments without a live Tauri `AppHandle`.
    #[derive(Default)]
    struct RecordingWatchSink {
        notifies: Mutex<Vec<(String, String)>>,
        changes: Mutex<Vec<(String, bool)>>,
    }

    impl WatchSink for RecordingWatchSink {
        fn pane_notify(&self, pane_id: &str, body: &str) {
            self.notifies
                .lock()
                .push((pane_id.to_string(), body.to_string()));
        }
        fn fs_changed(&self, workspace_id: &str, git_meta: bool) {
            self.changes
                .lock()
                .push((workspace_id.to_string(), git_meta));
        }
    }

    #[test]
    fn watch_sink_carries_pane_notify_and_fs_changed_args() {
        let sink = RecordingWatchSink::default();
        sink.pane_notify("pane-3", "build done");
        sink.fs_changed("ws-1", true);
        sink.fs_changed("ws-2", false);
        assert_eq!(
            *sink.notifies.lock(),
            vec![("pane-3".to_string(), "build done".to_string())]
        );
        assert_eq!(
            *sink.changes.lock(),
            vec![("ws-1".to_string(), true), ("ws-2".to_string(), false)]
        );
    }

    #[test]
    fn is_git_meta_path_recognises_dot_git_descendants() {
        let root = Path::new("/tmp/repo");
        assert!(is_git_meta_path(root, Path::new("/tmp/repo/.git/HEAD")));
        assert!(is_git_meta_path(
            root,
            Path::new("/tmp/repo/.git/refs/heads/main")
        ));
        assert!(is_git_meta_path(root, Path::new("/tmp/repo/.git/config")));
        // Plain worktree changes are *not* git meta.
        assert!(!is_git_meta_path(root, Path::new("/tmp/repo/src/main.rs")));
        assert!(!is_git_meta_path(root, Path::new("/tmp/repo/.gitignore")));
        // A file outside the root cannot be a meta path.
        assert!(!is_git_meta_path(root, Path::new("/tmp/other/.git/HEAD")));
        // The bare `.git` directory itself counts as meta (covers `git init`).
        assert!(is_git_meta_path(root, Path::new("/tmp/repo/.git")));
    }

    #[test]
    fn bump_dedup_dedupes_and_caps_the_map() {
        let mut last: HashMap<String, String> = HashMap::new();

        // First sighting → emit; second identical sighting → skip.
        assert!(bump_dedup(&mut last, "p1", "hello"));
        assert!(!bump_dedup(&mut last, "p1", "hello"));
        // Body change for the same pane → emit again.
        assert!(bump_dedup(&mut last, "p1", "world"));
        assert_eq!(last.get("p1").map(String::as_str), Some("world"));

        // Push past the cap with distinct pane ids: the map must never grow
        // past PANE_DEDUP_CAP entries. At cap we clear and re-seed, so the size
        // oscillates but stays bounded — the only observable effect is a single
        // duplicate notification right after the wipe.
        last.clear();
        for i in 0..(PANE_DEDUP_CAP * 3) {
            assert!(bump_dedup(&mut last, &format!("pane-{i}"), "x"));
            assert!(last.len() <= PANE_DEDUP_CAP, "grew to {}", last.len());
        }
        assert!(last.contains_key(&format!("pane-{}", PANE_DEDUP_CAP * 3 - 1)));
    }
}
