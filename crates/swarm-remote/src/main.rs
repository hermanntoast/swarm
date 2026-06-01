// SPDX-License-Identifier: GPL-3.0-or-later
//! `swarm-remote` — the headless backend that runs on a remote server.
//!
//! Invoked by the desktop app over SSH (`ssh host -- swarm-remote serve`) once
//! the bootstrap has uploaded and hash-verified the binary. It runs the same
//! `swarm-core` backend the local app does and serves it over the RPC transport
//! (see [`serve`]). Linux x86_64 is the only supported target for now.

use std::io;

mod daemon;
mod serve;

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        // `serve` is the SSH-invoked bridge: it ensures the persistent daemon is
        // running and pipes this process's stdio to it, so PTYs outlive the SSH
        // connection. `daemon` is the long-lived process the bridge launches.
        Some("serve") => daemon::run_bridge(),
        Some("daemon") => daemon::run_daemon(),
        // Direct (no-daemon) stdio serve — protocol debugging only; PTYs do not
        // survive disconnect on this path.
        Some("serve-direct") => serve::serve_stdio(),
        // A remote agent's completion/notification hooks re-invoke the helper as
        // `swarm-remote --notify-helper <mode>` (the same contract the desktop
        // `swarm` binary serves locally) — so a remote Claude/Codex's session
        // capture + notifications write to the SERVER's ~/.swarm and stream back
        // over the watcher. Delegates to the shared swarm-core implementation.
        Some("--notify-helper") => {
            let rest: Vec<String> = args.collect();
            swarm_core::notify_helper::run(&rest);
            Ok(())
        }
        // The bootstrap probes this to decide whether the on-server binary
        // matches the bundled build before exec'ing it.
        Some("--version") | Some("-V") => {
            println!("swarm-remote {}", serve::HELPER_VERSION);
            Ok(())
        }
        other => {
            eprintln!(
                "swarm-remote {}\nusage: swarm-remote <serve|--version>{}",
                serve::HELPER_VERSION,
                other
                    .map(|o| format!("\nunknown argument: {o}"))
                    .unwrap_or_default()
            );
            std::process::exit(2);
        }
    }
}
