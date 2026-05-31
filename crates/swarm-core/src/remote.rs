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

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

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

#[cfg(test)]
mod tests {
    use super::*;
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
}
