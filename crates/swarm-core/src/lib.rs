// SPDX-License-Identifier: GPL-3.0-or-later
//! Tauri-free backend core for swarm.
//!
//! This crate holds all of swarm's backend logic — real VT terminal emulation,
//! git/github access, agent session capture and hook installation, filesystem
//! watching, and the security primitives (path-allowlist guard, token checks,
//! file-permission helpers). It is deliberately free of any Tauri dependency so
//! the same code can run unchanged on a remote helper behind an RPC transport.
//!
//! The UI-facing boundary is expressed as traits — [`terminal::FrameSink`],
//! [`terminal::EventSink`], and [`watcher::WatchSink`]. The desktop app
//! (`src-tauri`) supplies Tauri-backed implementations; a future remote backend
//! supplies RPC-relay implementations. The core never names a concrete sink.

pub mod agent_hooks;
pub mod agent_session;
pub mod agents;
pub mod codex;
pub mod error;
pub mod fsbrowse;
pub mod fsperm;
#[cfg(feature = "git")]
pub mod git;
pub mod github;
pub mod guard;
pub mod notify_helper;
pub mod osc;
pub mod remote;
pub mod rpc;
pub mod terminal;
pub mod watcher;
