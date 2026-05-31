// SPDX-License-Identifier: GPL-3.0-or-later
//! The transport-agnostic serve loop.
//!
//! Given any duplex byte stream (`Read` + `Write`) the helper: sends its
//! [`Hello`], reads and version-checks the peer's [`Hello`], then services
//! [`Request`] frames by calling a dispatch function and writing back the
//! [`Response`]. Keeping it generic over the stream means the same loop drives
//! the stdio pipe (an `ssh host -- swarm-remote serve`) and, later, a connection
//! bridged from the persistent unix-socket daemon — and lets us test the whole
//! handshake/dispatch spine in memory, with no SSH and no server.
//!
//! Wire convention: the FIRST `Control` frame each direction is the [`Hello`];
//! every subsequent `Control` frame is a [`Request`]. (PtyFrame/Event frames
//! flow the other way — server→client — and are emitted by the higher layer.)

use std::io::{self, Read, Write};
use swarm_core::rpc::{encode_frame, FrameDecoder, FrameKind, Hello, Request, Response};

/// This helper binary's build version (also sent in the [`Hello`]).
pub const HELPER_VERSION: &str = env!("CARGO_PKG_VERSION");

fn io_err<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

fn write_control<W: Write>(out: &mut W, payload: &[u8]) -> io::Result<()> {
    out.write_all(&encode_frame(FrameKind::Control, payload))?;
    out.flush()
}

/// Drive one session to EOF. `dispatch` maps a request to its response (the real
/// backend wiring lands in a later milestone; the loop itself is complete here).
/// Returns `Err` on a protocol violation (bad framing, version mismatch, or
/// malformed JSON) so the caller drops the connection rather than resync.
pub fn run_session<R: Read, W: Write>(
    mut input: R,
    mut output: W,
    helper_version: &str,
    dispatch: impl Fn(&Request) -> Response,
) -> io::Result<()> {
    // Greet first; the peer does the same, so neither side waits on the other.
    write_control(
        &mut output,
        &serde_json::to_vec(&Hello::current(helper_version))?,
    )?;

    let mut dec = FrameDecoder::new();
    let mut handshaken = false;
    let mut buf = [0u8; 8192];
    loop {
        // Drain every whole frame currently buffered before blocking on more.
        loop {
            match dec.next_frame().map_err(io_err)? {
                Some((FrameKind::Control, payload)) => {
                    if !handshaken {
                        let peer: Hello = serde_json::from_slice(&payload).map_err(io_err)?;
                        peer.check_compatible().map_err(io_err)?;
                        handshaken = true;
                    } else {
                        let req: Request = serde_json::from_slice(&payload).map_err(io_err)?;
                        let resp = dispatch(&req);
                        write_control(&mut output, &serde_json::to_vec(&resp)?)?;
                    }
                }
                // The client doesn't send PtyFrame/Event frames; ignore rather
                // than fail, so a future additive use of those kinds is forward-
                // compatible on this leg.
                Some(_) => {}
                None => break,
            }
        }
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(()); // peer closed the stream
        }
        dec.push(&buf[..n]);
    }
}

/// Serve over this process's stdin/stdout — the shape `ssh host -- swarm-remote
/// serve` invokes. The dispatch is a placeholder until the backend methods are
/// wired; the framing/handshake spine is already exercised by the in-memory tests.
pub fn serve_stdio() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    run_session(stdin.lock(), stdout.lock(), HELPER_VERSION, |req| {
        Response::err(req.id, format!("method not implemented: {}", req.method))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use swarm_core::rpc::RPC_VERSION;

    /// Build a client→server byte stream: the client Hello followed by `reqs`.
    fn client_stream(rpc_version: u32, reqs: &[Request]) -> Vec<u8> {
        let hello = Hello {
            rpc_version,
            helper_version: "client-test".into(),
        };
        let mut s = encode_frame(FrameKind::Control, &serde_json::to_vec(&hello).unwrap());
        for r in reqs {
            s.extend_from_slice(&encode_frame(
                FrameKind::Control,
                &serde_json::to_vec(r).unwrap(),
            ));
        }
        s
    }

    /// Decode every Control frame the server wrote.
    fn read_control_frames(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut dec = FrameDecoder::new();
        dec.push(bytes);
        let mut out = Vec::new();
        while let Some((kind, payload)) = dec.next_frame().unwrap() {
            assert_eq!(kind, FrameKind::Control);
            out.push(payload);
        }
        out
    }

    #[test]
    fn session_greets_then_answers_requests_in_order() {
        let reqs = vec![
            Request {
                id: 1,
                method: "repo_info".into(),
                params: serde_json::json!({ "path": "/repo" }),
            },
            Request {
                id: 2,
                method: "ping".into(),
                params: serde_json::Value::Null,
            },
        ];
        let input = client_stream(RPC_VERSION, &reqs);
        let mut output = Vec::new();
        run_session(&input[..], &mut output, "srv-test", |req| {
            Response::ok(req.id, serde_json::json!({ "echo": req.method }))
        })
        .expect("clean EOF");

        let frames = read_control_frames(&output);
        // First frame: the server's Hello (compatible).
        let hello: Hello = serde_json::from_slice(&frames[0]).unwrap();
        assert!(hello.check_compatible().is_ok());
        assert_eq!(hello.helper_version, "srv-test");
        // Then one Response per Request, in order, id-correlated.
        let r1: Response = serde_json::from_slice(&frames[1]).unwrap();
        let r2: Response = serde_json::from_slice(&frames[2]).unwrap();
        assert_eq!(r1.id, 1);
        assert_eq!(r1.ok, Some(serde_json::json!({ "echo": "repo_info" })));
        assert_eq!(r2.id, 2);
        assert_eq!(r2.ok, Some(serde_json::json!({ "echo": "ping" })));
        assert_eq!(frames.len(), 3, "exactly Hello + 2 responses");
    }

    #[test]
    fn session_rejects_a_version_mismatched_peer() {
        let input = client_stream(RPC_VERSION + 1, &[]);
        let mut output = Vec::new();
        let err = run_session(&input[..], &mut output, "srv", |_| {
            panic!("must not dispatch after a failed handshake")
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        // The server still sent its own Hello before reading the peer's.
        let frames = read_control_frames(&output);
        assert_eq!(frames.len(), 1, "only the server Hello, no responses");
    }

    #[test]
    fn placeholder_dispatch_reports_unimplemented_methods() {
        // The default serve_stdio dispatch (until backend wiring) must answer,
        // not hang — an error Response keeps the protocol live.
        let input = client_stream(
            RPC_VERSION,
            &[Request {
                id: 9,
                method: "status_and_stats".into(),
                params: serde_json::Value::Null,
            }],
        );
        let mut output = Vec::new();
        run_session(&input[..], &mut output, HELPER_VERSION, |req| {
            Response::err(req.id, format!("method not implemented: {}", req.method))
        })
        .unwrap();
        let frames = read_control_frames(&output);
        let resp: Response = serde_json::from_slice(&frames[1]).unwrap();
        assert_eq!(resp.id, 9);
        assert!(resp.ok.is_none());
        assert_eq!(
            resp.err.as_deref(),
            Some("method not implemented: status_and_stats")
        );
    }
}
