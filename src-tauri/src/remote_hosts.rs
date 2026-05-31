// SPDX-License-Identifier: GPL-3.0-or-later
//! Remote-host trust registry — the SSH analogue of `guard::WorkspaceRegistry`.
//!
//! swarm's invariant is that authorization is Rust-only: the renderer can never
//! hand the backend a path/target to act on. Local workspaces enforce this via
//! `WorkspaceRegistry`; remote SSH hosts enforce it here. A host string sent by
//! the renderer is inert until a Rust-side gate (the native confirmation dialog
//! in `lib.rs::register_remote_host`) calls `register`. `remote_connect` then
//! refuses any host that isn't in this set, so a subverted webview can't make
//! swarm ssh into — and upload a helper binary to — an arbitrary machine.
//!
//! Mirrors `WorkspaceRegistry` exactly: a cheap `Clone` wrapper around
//! `Arc<Mutex<HashSet<String>>>` plus a `OnceLock` persist path, managed by
//! Tauri. The set is mirrored to `~/.swarm/remotes.json` (`0600` via `fsperm`)
//! so a relaunch restores trusted hosts without re-confirming each one.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use swarm_core::error::{AppError, AppResult};
use swarm_core::fsperm;

/// On-disk schema for the remote-hosts file. A flat versioned envelope so a
/// future shape change won't silently downgrade the contents — same pattern as
/// `guard::TrustedRoots`.
#[derive(Serialize, Deserialize)]
struct RemoteHosts {
    v: u32,
    hosts: Vec<String>,
}

const SCHEMA_V: u32 = 1;

/// Hosts the user has explicitly confirmed (via the native "Add remote host"
/// dialog or session restore). `remote_connect` is gated on membership here.
#[derive(Clone, Default)]
pub struct RemoteHostRegistry {
    hosts: Arc<Mutex<HashSet<String>>>,
    /// Set once at startup (via `load`); when present every `register`/`remove`
    /// writes the snapshot back. A bare `OnceLock` so the path is fixed for the
    /// process — no race with concurrent registrations.
    persist_path: Arc<OnceLock<PathBuf>>,
}

impl RemoteHostRegistry {
    /// Record a host the user confirmed. Validates the string first (see
    /// [`validate_host`]) so a malformed or shell-metacharacter-laden alias
    /// never enters the trusted set, then writes the snapshot to the persist
    /// file (if configured).
    pub fn register(&self, host: &str) -> AppResult<()> {
        let host = validate_host(host)?;
        self.hosts.lock().insert(host);
        self.persist();
        Ok(())
    }

    /// Validate a host string WITHOUT registering it — used by the command layer
    /// to reject a malformed host before raising the native confirmation dialog
    /// (so garbage never even prompts the user), while keeping the actual trust
    /// decision gated on the dialog. Returns the trimmed, validated host.
    pub fn validate(&self, host: &str) -> AppResult<String> {
        validate_host(host)
    }

    /// True when `host` is in the trusted set. The membership check uses the
    /// trimmed form so a stray surrounding space from the renderer doesn't make
    /// an otherwise-trusted host look unregistered.
    pub fn is_registered(&self, host: &str) -> bool {
        self.hosts.lock().contains(host.trim())
    }

    /// Snapshot of trusted hosts, sorted for deterministic on-disk output and a
    /// stable UI list.
    pub fn list(&self) -> Vec<String> {
        let mut v: Vec<String> = self.hosts.lock().iter().cloned().collect();
        v.sort();
        v
    }

    /// Drop a host from the trusted set and rewrite the snapshot. A no-op if the
    /// host wasn't registered.
    pub fn remove(&self, host: &str) {
        self.hosts.lock().remove(host.trim());
        self.persist();
    }

    /// Load trusted hosts from a previously persisted snapshot and fix the
    /// persist path as a side effect (so any later `register`/`remove` rewrites
    /// this file). Tolerates a missing file (first run), unparseable JSON, or an
    /// unknown schema version — all yield an empty set rather than an error, the
    /// same defensive posture as `guard::load_trusted`.
    pub fn load(&self, path: &Path) {
        let _ = self.persist_path.set(path.to_path_buf());
        let Ok(s) = std::fs::read_to_string(path) else {
            return; // missing file: first-run, nothing to load
        };
        let Ok(envelope) = serde_json::from_str::<RemoteHosts>(&s) else {
            return; // unparseable: ignore, will be overwritten on next register
        };
        if envelope.v != SCHEMA_V {
            return; // unknown schema — drop silently
        }
        // Re-validate on load so a hand-edited file can't smuggle in a host that
        // `register` would have rejected.
        let loaded: HashSet<String> = envelope
            .hosts
            .into_iter()
            .filter_map(|h| validate_host(&h).ok())
            .collect();
        *self.hosts.lock() = loaded;
    }

    /// Write the current snapshot to the persist file (best-effort), then tighten
    /// it to `0600`. A write failure is intentionally swallowed: the in-memory
    /// set stays correct for the session and the file is reconstructed on the
    /// next successful write — same contract as `guard::persist`.
    fn persist(&self) {
        let Some(path) = self.persist_path.get() else {
            return;
        };
        let envelope = RemoteHosts {
            v: SCHEMA_V,
            hosts: self.list(),
        };
        let Ok(json) = serde_json::to_string(&envelope) else {
            return;
        };
        if std::fs::write(path, json).is_ok() {
            fsperm::restrict_file(path);
        }
    }
}

/// Validate and normalise a host string before it can be trusted. Returns the
/// trimmed host on success. A host is an ssh alias or `user@host[:port]`, so we
/// allow only `[A-Za-z0-9._@:-]` — letters, digits, and the punctuation those
/// forms use. Empty, whitespace-bearing, or shell-metacharacter input is
/// rejected with `AppError::Invalid`, which keeps a `; rm -rf …` style alias out
/// of the set we later hand to the ssh command line.
fn validate_host(host: &str) -> AppResult<String> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Err(AppError::Invalid("remote host is empty".into()));
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | ':' | '-'))
    {
        Ok(trimmed.to_string())
    } else {
        Err(AppError::Invalid(format!(
            "invalid remote host (allowed: letters, digits, and ._@:-): {host}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_file() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("swarm-remotes-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("remotes.json")
    }

    #[test]
    fn validate_accepts_alias_and_user_at_host() {
        assert_eq!(validate_host("myserver").unwrap(), "myserver");
        assert_eq!(
            validate_host("user@host.example.com").unwrap(),
            "user@host.example.com"
        );
        assert_eq!(
            validate_host("user@10.0.0.1:2222").unwrap(),
            "user@10.0.0.1:2222"
        );
        // Surrounding whitespace is trimmed, not rejected.
        assert_eq!(validate_host("  box-1  ").unwrap(), "box-1");
    }

    #[test]
    fn validate_rejects_empty_and_whitespace() {
        assert!(matches!(validate_host(""), Err(AppError::Invalid(_))));
        assert!(matches!(validate_host("   "), Err(AppError::Invalid(_))));
        // Interior whitespace is a separate-tokens / injection risk.
        assert!(matches!(validate_host("a b"), Err(AppError::Invalid(_))));
    }

    #[test]
    fn validate_rejects_shell_metacharacters() {
        for bad in [
            "host; rm -rf /",
            "host`whoami`",
            "host$(id)",
            "host|nc evil 1",
            "host&bg",
            "host>out",
            "host'q",
            "host\"q",
            "host\\esc",
            "host/slash",
            "host*glob",
        ] {
            assert!(
                matches!(validate_host(bad), Err(AppError::Invalid(_))),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn register_then_is_registered() {
        let reg = RemoteHostRegistry::default();
        assert!(!reg.is_registered("box"));
        reg.register("box").unwrap();
        assert!(reg.is_registered("box"));
        // Membership tolerates a stray surrounding space from the renderer.
        assert!(reg.is_registered("  box  "));
        // An unregistered host is still rejected.
        assert!(!reg.is_registered("other"));
    }

    #[test]
    fn register_rejects_invalid_host_without_inserting() {
        let reg = RemoteHostRegistry::default();
        assert!(reg.register("bad; host").is_err());
        assert!(reg.list().is_empty());
    }

    #[test]
    fn remove_drops_the_host() {
        let reg = RemoteHostRegistry::default();
        reg.register("a").unwrap();
        reg.register("b").unwrap();
        reg.remove("a");
        assert!(!reg.is_registered("a"));
        assert!(reg.is_registered("b"));
        assert_eq!(reg.list(), vec!["b".to_string()]);
    }

    #[test]
    fn list_is_sorted() {
        let reg = RemoteHostRegistry::default();
        reg.register("zeta").unwrap();
        reg.register("alpha").unwrap();
        reg.register("mid").unwrap();
        assert_eq!(reg.list(), vec!["alpha", "mid", "zeta"]);
    }

    #[test]
    fn round_trips_through_disk() {
        let path = scratch_file();
        let first = RemoteHostRegistry::default();
        first.load(&path); // fixes the persist path (file absent → empty set)
        first.register("user@host:22").unwrap();
        first.register("alias").unwrap();
        assert!(path.exists(), "register must write the persist file");

        let second = RemoteHostRegistry::default();
        second.load(&path);
        assert!(second.is_registered("user@host:22"));
        assert!(second.is_registered("alias"));
        assert_eq!(second.list(), vec!["alias", "user@host:22"]);
    }

    #[test]
    fn load_tolerates_missing_and_garbage() {
        // Missing file: empty set, no error.
        let missing = std::env::temp_dir().join(format!(
            "swarm-remotes-missing-{}.json",
            uuid::Uuid::new_v4()
        ));
        let reg = RemoteHostRegistry::default();
        reg.load(&missing);
        assert!(reg.list().is_empty());

        // Garbage JSON: empty set, no error.
        let path = scratch_file();
        std::fs::write(&path, b"{not json at all").unwrap();
        let reg = RemoteHostRegistry::default();
        reg.load(&path);
        assert!(reg.list().is_empty());

        // Unknown schema version: dropped.
        std::fs::write(&path, br#"{"v":99,"hosts":["x"]}"#).unwrap();
        let reg = RemoteHostRegistry::default();
        reg.load(&path);
        assert!(reg.list().is_empty());
    }

    #[test]
    fn load_drops_entries_that_fail_validation() {
        // A hand-edited file must not be able to smuggle an injection-bearing
        // host past `register`'s validation.
        let path = scratch_file();
        std::fs::write(
            &path,
            br#"{"v":1,"hosts":["good","bad; host","also@ok:22"]}"#,
        )
        .unwrap();
        let reg = RemoteHostRegistry::default();
        reg.load(&path);
        assert_eq!(reg.list(), vec!["also@ok:22", "good"]);
    }

    #[cfg(unix)]
    #[test]
    fn persist_file_is_0600_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let path = scratch_file();
        let reg = RemoteHostRegistry::default();
        reg.load(&path);
        reg.register("box").unwrap();
        let m = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(m, 0o600, "persist file must be owner-only, got {m:o}");
    }
}
