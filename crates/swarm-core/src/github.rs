// SPDX-License-Identifier: GPL-3.0-or-later
use crate::error::AppResult;
use serde::Serialize;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Hard cap on any `gh` invocation. A hung subprocess (network stall, auth
/// prompt slipping through) must never wedge the off-thread pool indefinitely.
const GH_TIMEOUT: Duration = Duration::from_secs(15);

/// Build the hardened `gh` [`Command`] shared by every invocation: prompt/update/
/// colour env forced off, optional working dir, and — when a bridged token is
/// supplied — `GH_TOKEN` set on the child's env ONLY.
///
/// The `token` is the local machine's `gh auth token`, forwarded for a remote
/// helper's gh subprocess. It is written into the process env and nowhere else —
/// never logged, never echoed in a response. `None` leaves the env untouched, so
/// gh uses its ambient auth (the local desktop path, unchanged).
fn build_gh_command(args: &[&str], cwd: Option<&str>, token: Option<&str>) -> Command {
    let mut cmd = Command::new("gh");
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("NO_COLOR", "1");
    if let Some(tok) = token {
        // The bridged credential: scoped to this subprocess's environment only.
        cmd.env("GH_TOKEN", tok);
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd
}

/// Run `gh` non-interactively and return its stdout on success, or `None` on any
/// failure (spawn error, non-zero exit, or timeout) so every caller degrades
/// gracefully to an empty result — exactly the prior behaviour, now bounded.
///
/// Hardening: stdin is `/dev/null` and the prompt/update/colour env is forced
/// off, so `gh` can never block waiting for a human; a watchdog kills it past
/// `GH_TIMEOUT`. stdout is drained on a side thread so a large `--json` payload
/// can't deadlock against the pipe buffer while we wait.
///
/// `token` (when `Some`) is forwarded as `GH_TOKEN` on the subprocess env only —
/// the bridged-auth path for a remote helper. `None` keeps the ambient-auth
/// behaviour the local desktop relies on.
fn run_gh(args: &[&str], cwd: Option<&str>, token: Option<&str>) -> Option<Vec<u8>> {
    let mut cmd = build_gh_command(args, cwd, token);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if start.elapsed() >= GH_TIMEOUT {
                    let _ = child.kill();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break None,
        }
    };
    let _ = child.wait(); // reap; the reader thread ends as the pipe closes

    match status {
        Some(status) if status.success() => rx.recv_timeout(Duration::from_secs(1)).ok(),
        _ => None,
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrSummary {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub is_draft: bool,
    pub author: String,
    pub head_ref: String,
    pub review_decision: Option<String>,
    pub checks: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrFile {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrDetail {
    pub body: String,
    pub additions: u64,
    pub deletions: u64,
    pub files: Vec<PrFile>,
}

/// The richer per-PR payload behind the PR view: description body, line totals
/// and the changed-file list. Degrades to `None` if `gh` is unavailable or the
/// number doesn't resolve (same graceful pattern as the other calls).
pub fn pr_detail(repo_path: &str, number: u64) -> AppResult<Option<PrDetail>> {
    pr_detail_with_token(repo_path, number, None)
}

/// [`pr_detail`] with an optional bridged `GH_TOKEN` (the local machine's gh
/// auth, forwarded to a remote helper over the encrypted RPC channel). `None`
/// keeps the ambient-auth behaviour.
pub fn pr_detail_with_token(
    repo_path: &str,
    number: u64,
    token: Option<&str>,
) -> AppResult<Option<PrDetail>> {
    let num = number.to_string();
    let stdout = match run_gh(
        &[
            "pr",
            "view",
            "--json",
            "body,additions,deletions,files",
            "--",
            &num,
        ],
        Some(repo_path),
        token,
    ) {
        Some(o) => o,
        None => return Ok(None),
    };
    let v: serde_json::Value = match serde_json::from_slice(&stdout) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    let files = v
        .get("files")
        .and_then(|f| f.as_array())
        .map(|arr| {
            arr.iter()
                .map(|f| PrFile {
                    path: f
                        .get("path")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    additions: f.get("additions").and_then(|x| x.as_u64()).unwrap_or(0),
                    deletions: f.get("deletions").and_then(|x| x.as_u64()).unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Some(PrDetail {
        body: v
            .get("body")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        additions: v.get("additions").and_then(|x| x.as_u64()).unwrap_or(0),
        deletions: v.get("deletions").and_then(|x| x.as_u64()).unwrap_or(0),
        files,
    }))
}

fn rollup_status(v: &serde_json::Value) -> Option<String> {
    let arr = v.get("statusCheckRollup")?.as_array()?;
    let mut failing = 0;
    let mut pending = 0;
    for c in arr {
        match c.get("conclusion").and_then(|x| x.as_str()).unwrap_or("") {
            "SUCCESS" | "NEUTRAL" | "SKIPPED" => {}
            "" => pending += 1,
            _ => failing += 1,
        }
    }
    Some(if failing > 0 {
        "failing".into()
    } else if pending > 0 {
        "pending".into()
    } else {
        "passing".into()
    })
}

pub fn pr_list(repo_path: &str) -> AppResult<Vec<PrSummary>> {
    pr_list_with_token(repo_path, None)
}

/// [`pr_list`] with an optional bridged `GH_TOKEN` (the local machine's gh auth,
/// forwarded to a remote helper over the encrypted RPC channel). `None` keeps
/// the ambient-auth behaviour.
pub fn pr_list_with_token(repo_path: &str, token: Option<&str>) -> AppResult<Vec<PrSummary>> {
    let stdout = match run_gh(
        &[
            "pr",
            "list",
            "--state",
            "open",
            "--limit",
            "50",
            "--json",
            "number,title,url,state,isDraft,author,headRefName,reviewDecision,statusCheckRollup",
        ],
        Some(repo_path),
        token,
    ) {
        Some(o) => o,
        None => return Ok(vec![]),
    };
    let arr: serde_json::Value = serde_json::from_slice(&stdout).unwrap_or_default();
    let items = match arr.as_array() {
        Some(a) => a,
        None => return Ok(vec![]),
    };

    Ok(items
        .iter()
        .map(|v| PrSummary {
            number: v.get("number").and_then(|x| x.as_u64()).unwrap_or(0),
            title: v
                .get("title")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            url: v
                .get("url")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            state: v
                .get("state")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            is_draft: v.get("isDraft").and_then(|x| x.as_bool()).unwrap_or(false),
            author: v
                .get("author")
                .and_then(|a| a.get("login"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            head_ref: v
                .get("headRefName")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            review_decision: v
                .get("reviewDecision")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            checks: rollup_status(v),
        })
        .collect())
}

pub fn gh_login() -> Option<String> {
    gh_login_with_token(None)
}

/// [`gh_login`] with an optional bridged `GH_TOKEN`. With the local token the
/// reported login is the LOCAL user's account (the auth that actually owns the
/// remote PR operations), which is the identity the PR panel filters "mine" by.
pub fn gh_login_with_token(token: Option<&str>) -> Option<String> {
    let stdout = run_gh(&["api", "user", "-q", ".login"], None, token)?;
    let s = String::from_utf8_lossy(&stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn gh_available() -> bool {
    run_gh(&["--version"], None, None).is_some()
}

/// Check out a PR's head branch locally via `gh pr checkout <n>`. Unlike the
/// read-only calls, a failure here is actionable (dirty worktree, no network),
/// so we capture stderr and surface it instead of degrading to an empty result.
/// Bounded by the same watchdog so a hung `gh` can't wedge the pool.
pub fn pr_checkout(repo_path: &str, number: u64) -> AppResult<()> {
    pr_checkout_with_token(repo_path, number, None)
}

/// [`pr_checkout`] with an optional bridged `GH_TOKEN` (the local machine's gh
/// auth, forwarded to a remote helper over the encrypted RPC channel). `None`
/// keeps the ambient-auth behaviour.
pub fn pr_checkout_with_token(repo_path: &str, number: u64, token: Option<&str>) -> AppResult<()> {
    let num = number.to_string();
    let mut cmd = build_gh_command(&["pr", "checkout", "--", &num], Some(repo_path), token);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| crate::error::AppError::Other(format!("gh not available: {e}")))?;
    let mut stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel();
    if let Some(mut err) = stderr.take() {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
    }

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if start.elapsed() >= GH_TIMEOUT {
                    let _ = child.kill();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break None,
        }
    };
    let _ = child.wait();

    match status {
        Some(s) if s.success() => Ok(()),
        _ => {
            let msg = rx
                .recv_timeout(Duration::from_secs(1))
                .ok()
                .map(|b| String::from_utf8_lossy(&b).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "gh pr checkout failed".into());
            Err(crate::error::AppError::Other(msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rollup_passing_when_all_checks_succeed() {
        let v = json!({
            "statusCheckRollup": [
                { "conclusion": "SUCCESS" },
                { "conclusion": "NEUTRAL" },
                { "conclusion": "SKIPPED" },
            ]
        });
        assert_eq!(rollup_status(&v).as_deref(), Some("passing"));
    }

    #[test]
    fn rollup_failing_dominates_pending() {
        let v = json!({
            "statusCheckRollup": [
                { "conclusion": "SUCCESS" },
                { "conclusion": "" },          // pending
                { "conclusion": "FAILURE" },   // failing
            ]
        });
        assert_eq!(rollup_status(&v).as_deref(), Some("failing"));
    }

    #[test]
    fn rollup_pending_when_any_check_is_unfinished() {
        let v = json!({
            "statusCheckRollup": [
                { "conclusion": "SUCCESS" },
                { "conclusion": "" },
            ]
        });
        assert_eq!(rollup_status(&v).as_deref(), Some("pending"));
    }

    #[test]
    fn rollup_missing_conclusion_field_is_pending() {
        // A check object with no `conclusion` key counts as pending.
        let v = json!({ "statusCheckRollup": [ { "name": "build" } ] });
        assert_eq!(rollup_status(&v).as_deref(), Some("pending"));
    }

    #[test]
    fn rollup_empty_array_is_passing() {
        let v = json!({ "statusCheckRollup": [] });
        assert_eq!(rollup_status(&v).as_deref(), Some("passing"));
    }

    #[test]
    fn rollup_absent_field_yields_none() {
        assert_eq!(rollup_status(&json!({})), None);
        assert_eq!(rollup_status(&json!({ "statusCheckRollup": null })), None);
    }

    #[test]
    fn pr_list_returns_empty_when_gh_unavailable() {
        // A non-repo path with gh likely uninstalled in CI: must degrade to [].
        let out = pr_list("/nonexistent-path-xyz").unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn pr_detail_returns_none_when_gh_unavailable() {
        assert!(pr_detail("/nonexistent-path-xyz", 1).unwrap().is_none());
    }

    /// Collect a `Command`'s configured env overrides as `(key, value)` pairs,
    /// skipping any explicit removals (`None` values). Lets us assert exactly
    /// which env vars `build_gh_command` sets — including whether `GH_TOKEN` is
    /// present — without spawning gh.
    fn env_pairs(cmd: &Command) -> Vec<(String, String)> {
        cmd.get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().into_owned(),
                    v?.to_string_lossy().into_owned(),
                ))
            })
            .collect()
    }

    #[test]
    fn build_gh_command_sets_args_and_hardening_env() {
        let cmd = build_gh_command(&["pr", "list"], Some("/repo"), None);
        // Program + args land verbatim.
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["pr", "list"]);
        assert_eq!(cmd.get_current_dir(), Some(std::path::Path::new("/repo")));
        // The non-interactive hardening env is always present.
        let env = env_pairs(&cmd);
        assert!(env.contains(&("GIT_TERMINAL_PROMPT".into(), "0".into())));
        assert!(env.contains(&("GH_PROMPT_DISABLED".into(), "1".into())));
    }

    #[test]
    fn build_gh_command_includes_gh_token_only_when_supplied() {
        // No token => no GH_TOKEN on the child env (ambient-auth, local path).
        let without = build_gh_command(&["pr", "list"], None, None);
        assert!(
            !env_pairs(&without).iter().any(|(k, _)| k == "GH_TOKEN"),
            "GH_TOKEN must be absent when no token is bridged"
        );

        // A bridged token => GH_TOKEN set to exactly that value, on the env only.
        let with = build_gh_command(&["pr", "list"], None, Some("ghp_secret123"));
        let token_env: Vec<_> = env_pairs(&with)
            .into_iter()
            .filter(|(k, _)| k == "GH_TOKEN")
            .collect();
        assert_eq!(
            token_env,
            vec![("GH_TOKEN".to_string(), "ghp_secret123".to_string())],
            "GH_TOKEN must carry exactly the bridged token"
        );
    }
}
