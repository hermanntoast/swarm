// SPDX-License-Identifier: GPL-3.0-or-later
//! Prepare an isolated `CODEX_HOME` that mirrors the user's `~/.codex` (so auth/
//! settings carry over) but adds a `notify` program writing to `SWARM_EVENT_FILE`
//! and a session-capture hook trusted in `config.toml`. The user's real config is
//! never modified.
//!
//! Shared by the desktop app (`src-tauri/src/lib.rs::prepare_codex_home`) and the
//! remote daemon (`crates/swarm-remote/src/daemon.rs::run_daemon`), so a codex
//! pane gets the same notify-enabled isolated home whether it runs locally or on
//! the server. No Tauri deps — this is pure filesystem + TOML work.

use std::path::Path;

use crate::error::AppResult;
use crate::{agent_hooks, fsperm};

/// Build the `notify = [...]` TOML array literal for Codex's verbatim-append
/// fallback. The naïve format `"{bin}"` breaks the moment `bin` contains a
/// quote or backslash — `toml::Value::String` handles every TOML escaping rule
/// (quotes, control chars, backslashes) byte-correctly. Tested with a golden
/// round-trip back through `toml::from_str`.
pub fn codex_notify_string(bin: &str) -> String {
    let arr = toml::Value::Array(vec![
        toml::Value::String(bin.to_string()),
        toml::Value::String("--notify-helper".into()),
        toml::Value::String("event".into()),
    ]);
    arr.to_string()
}

/// Mirror `real_home/.codex` into `codex_home_dst`: symlink every non-config file
/// (so auth/settings carry over), write swarm's `hooks.json`, and rewrite
/// `config.toml` to add the `notify` program, `[features] hooks = true`, and the
/// pre-trusted `[hooks.state."<key>"] trusted_hash`. `bin` is the swarm binary the
/// hooks re-invoke as `--notify-helper`. Returns the destination directory path.
///
/// An absent `real_home/.codex` simply yields no symlinks and a config built from
/// an empty base — the isolated home is still valid.
pub fn prepare_codex_home(bin: &str, real_home: &Path, codex_home_dst: &Path) -> AppResult<String> {
    let src = real_home.join(".codex");
    let dst = codex_home_dst;
    std::fs::create_dir_all(dst)?;
    fsperm::restrict_dir(dst);
    #[cfg(unix)]
    if src.is_dir() {
        for e in std::fs::read_dir(&src)?.flatten() {
            // config.toml is rewritten below; hooks.json is ours (don't symlink the
            // user's over it).
            let name = e.file_name();
            if name == std::ffi::OsStr::new("config.toml")
                || name == std::ffi::OsStr::new("hooks.json")
            {
                continue;
            }
            let target = dst.join(name);
            if !target.exists() {
                let _ = std::os::unix::fs::symlink(e.path(), &target);
            }
        }
    }
    // Session-capture hook (cmux-style restore): write hooks.json into the isolated
    // home and trust it in config.toml so a Codex launched from swarm records its
    // session for `codex resume <id>` on restart.
    let hooks_path = dst.join("hooks.json");
    let _ = std::fs::write(&hooks_path, agent_hooks::codex_session_hooks_json(bin));
    fsperm::restrict_file(&hooks_path);
    let hooks_real = std::fs::canonicalize(&hooks_path).unwrap_or_else(|_| hooks_path.clone());

    let raw = std::fs::read_to_string(src.join("config.toml")).unwrap_or_default();
    // Codex's `notify` invokes our cross-platform helper with the turn JSON as an
    // argv arg; it forwards the agent's *actual last message* into SWARM_EVENT_FILE.
    let cfg_out = match toml::from_str::<toml::Table>(&raw) {
        Ok(mut cfg) => {
            cfg.insert(
                "notify".into(),
                toml::Value::Array(vec![
                    toml::Value::String(bin.to_string()),
                    toml::Value::String("--notify-helper".into()),
                    toml::Value::String("event".into()),
                ]),
            );
            // `[features] hooks = true` enables Codex's hook system.
            if let Some(t) = cfg
                .entry("features".to_string())
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
            {
                t.insert("hooks".into(), toml::Value::Boolean(true));
            }
            // `[hooks.state."<key>"] trusted_hash` pre-trusts our hook so Codex runs
            // it without a prompt.
            let (key, hash) = agent_hooks::codex_trust_entry(bin, &hooks_real.to_string_lossy());
            if let Some(st) = cfg
                .entry("hooks".to_string())
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .and_then(|ht| {
                    ht.entry("state".to_string())
                        .or_insert_with(|| toml::Value::Table(Default::default()))
                        .as_table_mut()
                })
            {
                let mut entry = toml::map::Map::new();
                entry.insert("trusted_hash".into(), toml::Value::String(hash));
                st.insert(key, toml::Value::Table(entry));
            }
            toml::to_string(&cfg).unwrap_or(raw)
        }
        // Unparseable config: preserve it verbatim and only append the notify line
        // (string form), skipping the hooks rather than risk losing the user's settings.
        Err(_) => {
            let mut s = raw;
            if !s.contains("swarm-notify") {
                s.push_str(&format!(
                    "\n# swarm-notify\nnotify = {}\n",
                    codex_notify_string(bin)
                ));
            }
            s
        }
    };
    let cfg_path = dst.join("config.toml");
    std::fs::write(&cfg_path, cfg_out)?;
    // Holds a copy of the user's Codex config (may carry auth-adjacent settings).
    fsperm::restrict_file(&cfg_path);
    Ok(dst.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_codex_home_writes_hooks_and_notify_config() {
        // No real ~/.codex is needed — an absent source just yields no symlinks and
        // a config built from an empty base. Point `real_home` at an empty temp dir.
        let tmp = std::env::temp_dir().join(format!("swarm-codex-test-{}", std::process::id()));
        let real_home = tmp.join("home");
        let dst = tmp.join("codex-home");
        std::fs::create_dir_all(&real_home).unwrap();

        let out = prepare_codex_home("/usr/local/bin/swarm", &real_home, &dst).unwrap();
        assert_eq!(out, dst.to_string_lossy());

        // hooks.json is swarm's session-capture hook.
        let hooks = std::fs::read_to_string(dst.join("hooks.json")).unwrap();
        assert!(hooks.contains("--notify-helper"));

        // config.toml carries the notify program and enables the hook system.
        let cfg = std::fs::read_to_string(dst.join("config.toml")).unwrap();
        assert!(cfg.contains("notify"));
        assert!(cfg.contains("--notify-helper"));
        assert!(cfg.contains("/usr/local/bin/swarm"));
        let parsed: toml::Table = toml::from_str(&cfg).unwrap();
        assert_eq!(
            parsed
                .get("features")
                .and_then(|f| f.as_table())
                .and_then(|t| t.get("hooks"))
                .and_then(|h| h.as_bool()),
            Some(true)
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn codex_notify_string_round_trips_a_quote_in_bin_path() {
        let nasty = r#"/weird path/swa"rm"#;
        let line = format!("notify = {}", codex_notify_string(nasty));
        let parsed: toml::Table = toml::from_str(&line).unwrap();
        let arr = parsed.get("notify").and_then(|v| v.as_array()).unwrap();
        assert_eq!(arr[0].as_str(), Some(nasty));
    }
}
