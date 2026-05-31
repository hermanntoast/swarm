// SPDX-License-Identifier: GPL-3.0-or-later
//! Wire protocol for the remote backend transport.
//!
//! The local app (client) and the `swarm-remote` helper (server) talk over a
//! single multiplexed byte stream carried by one SSH `ControlMaster` connection.
//! Every message is a length-prefixed *frame*:
//!
//! ```text
//! u32 payload_len (LE) · u8 kind · payload[payload_len]
//! ```
//!
//! `kind` selects the stream the payload belongs to so control RPCs, PTY grid
//! frames, and watcher/agent events can share one pipe without a header per kind:
//!
//!  - [`FrameKind::Control`] — JSON [`Request`]/[`Response`], id-correlated, for
//!    the unary backend commands (git, repo info, session resume, …).
//!  - [`FrameKind::PtyFrame`] — a binary PTY grid frame (the exact bytes
//!    `swarm_core::terminal` already encodes), tagged with its pane id so the
//!    client can route it to the right canvas. See [`PtyFramePayload`].
//!  - [`FrameKind::Event`] — JSON push events (fs:changed, pane:notify, …).
//!
//! Three version axes are kept deliberately separate (a change to one must not
//! force a needless bump of the others):
//!  - [`RPC_VERSION`] — this framing + message vocabulary. A mismatch is fatal
//!    (the [`Hello`] handshake rejects the peer).
//!  - the terminal `WIRE_VERSION` — the PTY grid byte layout (lives in
//!    `terminal`); a mismatch only drops a frame, exactly as it does locally.
//!  - the helper *build* version — used by the bootstrap to decide whether to
//!    re-upload the binary; carried in [`Hello::helper_version`] for diagnostics.

use serde::{Deserialize, Serialize};

/// Version of the RPC framing + message vocabulary in this module. Bump when the
/// frame layout or the [`Request`]/[`Response`]/[`Hello`] shapes change in a way
/// the peer can't parse. The [`Hello`] handshake rejects a mismatched peer.
pub const RPC_VERSION: u32 = 1;

/// Upper bound on a single frame's payload, enforced by the decoder so a corrupt
/// or hostile length prefix can't make us buffer unbounded memory before we've
/// even seen the bytes. 64 MiB comfortably covers a full-screen grid frame and a
/// max clipboard-image paste (32 MiB) while still capping the blast radius.
pub const MAX_FRAME_LEN: usize = 64 * 1024 * 1024;

/// Fixed frame header size: `u32` length + `u8` kind.
const HEADER_LEN: usize = 5;

/// Which multiplexed stream a frame's payload belongs to. Encoded as a single
/// byte; an unknown byte is a protocol violation (the decoder errors).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FrameKind {
    /// JSON [`Request`]/[`Response`], id-correlated.
    Control,
    /// A binary PTY grid frame tagged with its pane id ([`PtyFramePayload`]).
    PtyFrame,
    /// A JSON push event from the server (fs/agent notifications).
    Event,
}

impl FrameKind {
    pub fn to_u8(self) -> u8 {
        match self {
            FrameKind::Control => 0,
            FrameKind::PtyFrame => 1,
            FrameKind::Event => 2,
        }
    }

    pub fn from_u8(b: u8) -> Option<Self> {
        match b {
            0 => Some(FrameKind::Control),
            1 => Some(FrameKind::PtyFrame),
            2 => Some(FrameKind::Event),
            _ => None,
        }
    }
}

/// Protocol-level failures surfaced by the decoder and the handshake.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RpcError {
    #[error("frame payload too large: {0} bytes (max {MAX_FRAME_LEN})")]
    FrameTooLarge(usize),
    #[error("unknown frame kind byte: {0}")]
    BadKind(u8),
    #[error("rpc version mismatch: local {local}, remote {remote}")]
    VersionMismatch { local: u32, remote: u32 },
}

/// Serialize one frame: `u32 len (LE) · u8 kind · payload`.
pub fn encode_frame(kind: FrameKind, payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(HEADER_LEN + payload.len());
    b.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    b.push(kind.to_u8());
    b.extend_from_slice(payload);
    b
}

/// Incremental frame reader over a streamed transport. Bytes arrive in arbitrary
/// chunks (one SSH read can split a frame or merge several), so the decoder
/// buffers and yields whole frames one at a time via [`next_frame`].
///
/// [`next_frame`]: FrameDecoder::next_frame
#[derive(Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed freshly read transport bytes into the decoder.
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Pop the next complete frame. `Ok(None)` means more bytes are needed (a
    /// partial frame is buffered). `Err` is a fatal protocol violation — an
    /// oversize length or an unknown kind byte — and the caller should drop the
    /// connection rather than try to resync.
    pub fn next_frame(&mut self) -> Result<Option<(FrameKind, Vec<u8>)>, RpcError> {
        if self.buf.len() < HEADER_LEN {
            return Ok(None);
        }
        let len = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        // Validate the length *before* waiting for the bytes, so a bogus prefix
        // can't make us buffer toward OOM.
        if len > MAX_FRAME_LEN {
            return Err(RpcError::FrameTooLarge(len));
        }
        let kind = FrameKind::from_u8(self.buf[4]).ok_or(RpcError::BadKind(self.buf[4]))?;
        if self.buf.len() < HEADER_LEN + len {
            return Ok(None);
        }
        let payload = self.buf[HEADER_LEN..HEADER_LEN + len].to_vec();
        self.buf.drain(..HEADER_LEN + len);
        Ok(Some((kind, payload)))
    }
}

/// Connection handshake, exchanged first in both directions. The client refuses
/// a peer whose [`rpc_version`](Hello::rpc_version) differs; the bootstrap uses
/// [`helper_version`](Hello::helper_version) only for logging/diagnostics.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Hello {
    pub rpc_version: u32,
    pub helper_version: String,
}

impl Hello {
    /// The hello this build sends.
    pub fn current(helper_version: impl Into<String>) -> Self {
        Self {
            rpc_version: RPC_VERSION,
            helper_version: helper_version.into(),
        }
    }

    /// Accept the peer only when its RPC version matches ours exactly.
    pub fn check_compatible(&self) -> Result<(), RpcError> {
        if self.rpc_version == RPC_VERSION {
            Ok(())
        } else {
            Err(RpcError::VersionMismatch {
                local: RPC_VERSION,
                remote: self.rpc_version,
            })
        }
    }
}

/// A unary control request: invoke `method` (the same vocabulary as the desktop
/// IPC commands) with JSON `params`, correlated by `id` to its [`Response`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub id: u64,
    pub method: String,
    pub params: serde_json::Value,
}

/// The reply to a [`Request`] with the same `id`. Exactly one of `ok`/`err` is
/// set; `err` carries a human-readable message (the server maps its `AppError`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ok: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub err: Option<String>,
}

impl Response {
    pub fn ok(id: u64, value: serde_json::Value) -> Self {
        Self {
            id,
            ok: Some(value),
            err: None,
        }
    }

    pub fn err(id: u64, message: impl Into<String>) -> Self {
        Self {
            id,
            ok: None,
            err: Some(message.into()),
        }
    }
}

/// A [`FrameKind::PtyFrame`] payload: a terminal grid frame tagged with the pane
/// it belongs to. The grid bytes are the exact output of `terminal`'s encoder —
/// the client forwards them into its local frame sink without re-encoding. The
/// pane id is length-prefixed so the binary grid bytes that follow need no
/// escaping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PtyFramePayload {
    pub pane_id: String,
    pub frame: Vec<u8>,
}

impl PtyFramePayload {
    /// `u16 pane_id_len (LE) · pane_id utf8 · grid bytes`.
    pub fn encode(&self) -> Vec<u8> {
        let id = self.pane_id.as_bytes();
        let mut b = Vec::with_capacity(2 + id.len() + self.frame.len());
        b.extend_from_slice(&(id.len() as u16).to_le_bytes());
        b.extend_from_slice(id);
        b.extend_from_slice(&self.frame);
        b
    }

    /// Inverse of [`encode`](PtyFramePayload::encode). `None` on a truncated or
    /// non-UTF-8 payload.
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 2 {
            return None;
        }
        let id_len = u16::from_le_bytes([payload[0], payload[1]]) as usize;
        let rest = &payload[2..];
        if rest.len() < id_len {
            return None;
        }
        let pane_id = std::str::from_utf8(&rest[..id_len]).ok()?.to_string();
        let frame = rest[id_len..].to_vec();
        Some(Self { pane_id, frame })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_kind_u8_round_trips_and_rejects_unknown() {
        for k in [FrameKind::Control, FrameKind::PtyFrame, FrameKind::Event] {
            assert_eq!(FrameKind::from_u8(k.to_u8()), Some(k));
        }
        assert_eq!(FrameKind::from_u8(3), None);
        assert_eq!(FrameKind::from_u8(255), None);
    }

    #[test]
    fn encode_then_decode_one_frame_round_trips() {
        let payload = b"hello rpc".to_vec();
        let wire = encode_frame(FrameKind::Control, &payload);
        // Header: len LE = 9, kind = 0.
        assert_eq!(u32::from_le_bytes([wire[0], wire[1], wire[2], wire[3]]), 9);
        assert_eq!(wire[4], 0);

        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        let (kind, got) = dec.next_frame().unwrap().expect("a whole frame");
        assert_eq!(kind, FrameKind::Control);
        assert_eq!(got, payload);
        // Nothing left over.
        assert_eq!(dec.next_frame().unwrap(), None);
    }

    #[test]
    fn decoder_reassembles_a_frame_split_across_chunks() {
        let wire = encode_frame(FrameKind::Event, b"{\"x\":1}");
        let mut dec = FrameDecoder::new();
        // Feed one byte at a time: no frame surfaces until the last byte lands.
        for (i, b) in wire.iter().enumerate() {
            dec.push(&[*b]);
            let got = dec.next_frame().unwrap();
            if i + 1 < wire.len() {
                assert_eq!(got, None, "premature frame at byte {i}");
            } else {
                let (kind, payload) = got.expect("frame on the final byte");
                assert_eq!(kind, FrameKind::Event);
                assert_eq!(payload, b"{\"x\":1}");
            }
        }
    }

    #[test]
    fn decoder_yields_multiple_concatenated_frames_in_order() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_frame(FrameKind::Control, b"a"));
        buf.extend_from_slice(&encode_frame(FrameKind::PtyFrame, b"bb"));
        buf.extend_from_slice(&encode_frame(FrameKind::Event, b"ccc"));

        let mut dec = FrameDecoder::new();
        dec.push(&buf);
        assert_eq!(
            dec.next_frame().unwrap(),
            Some((FrameKind::Control, b"a".to_vec()))
        );
        assert_eq!(
            dec.next_frame().unwrap(),
            Some((FrameKind::PtyFrame, b"bb".to_vec()))
        );
        assert_eq!(
            dec.next_frame().unwrap(),
            Some((FrameKind::Event, b"ccc".to_vec()))
        );
        assert_eq!(dec.next_frame().unwrap(), None);
    }

    #[test]
    fn decoder_rejects_an_unknown_kind_byte() {
        // len = 0, kind = 9 (invalid).
        let mut dec = FrameDecoder::new();
        dec.push(&[0, 0, 0, 0, 9]);
        assert_eq!(dec.next_frame(), Err(RpcError::BadKind(9)));
    }

    #[test]
    fn decoder_rejects_an_oversize_length_before_buffering_it() {
        // A length just past the cap must error immediately on the 5-byte header
        // alone — we must NOT wait to receive the bytes.
        let bogus = (MAX_FRAME_LEN as u32) + 1;
        let mut header = bogus.to_le_bytes().to_vec();
        header.push(FrameKind::Control.to_u8());
        let mut dec = FrameDecoder::new();
        dec.push(&header);
        assert_eq!(
            dec.next_frame(),
            Err(RpcError::FrameTooLarge(MAX_FRAME_LEN + 1))
        );
    }

    #[test]
    fn empty_payload_is_a_valid_frame() {
        let wire = encode_frame(FrameKind::Control, b"");
        assert_eq!(wire.len(), HEADER_LEN);
        let mut dec = FrameDecoder::new();
        dec.push(&wire);
        assert_eq!(
            dec.next_frame().unwrap(),
            Some((FrameKind::Control, Vec::new()))
        );
    }

    #[test]
    fn hello_handshake_accepts_matching_and_rejects_mismatched_version() {
        let ok = Hello::current("0.6.0-test");
        assert_eq!(ok.rpc_version, RPC_VERSION);
        assert!(ok.check_compatible().is_ok());

        let bad = Hello {
            rpc_version: RPC_VERSION + 1,
            helper_version: "x".into(),
        };
        assert_eq!(
            bad.check_compatible(),
            Err(RpcError::VersionMismatch {
                local: RPC_VERSION,
                remote: RPC_VERSION + 1,
            })
        );
    }

    #[test]
    fn hello_json_round_trips() {
        let h = Hello::current("0.6.0");
        let s = serde_json::to_string(&h).unwrap();
        let back: Hello = serde_json::from_str(&s).unwrap();
        assert_eq!(h, back);
    }

    #[test]
    fn request_and_response_json_round_trip() {
        let req = Request {
            id: 42,
            method: "status_and_stats".into(),
            params: serde_json::json!({ "worktreePath": "/repo" }),
        };
        let back: Request = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(req, back);

        let ok = Response::ok(42, serde_json::json!({ "changes": [] }));
        let ok_back: Response =
            serde_json::from_str(&serde_json::to_string(&ok).unwrap()).unwrap();
        assert_eq!(ok, ok_back);
        assert!(ok_back.err.is_none());

        let err = Response::err(7, "path outside any opened workspace");
        let err_back: Response =
            serde_json::from_str(&serde_json::to_string(&err).unwrap()).unwrap();
        assert_eq!(err, err_back);
        assert!(err_back.ok.is_none());
    }

    #[test]
    fn pty_frame_payload_round_trips_and_carries_raw_grid_bytes() {
        // Grid bytes can contain arbitrary binary (incl. a NUL and a byte that
        // looks like a header) — the length-prefixed pane id keeps them intact.
        let p = PtyFramePayload {
            pane_id: "pane-äöü".to_string(),
            frame: vec![2, 0, 0, 0, 0, 0xff, 0x00, 0x10],
        };
        let wire = p.encode();
        let back = PtyFramePayload::decode(&wire).expect("decodes");
        assert_eq!(back, p);
    }

    #[test]
    fn pty_frame_payload_rejects_truncated_input() {
        assert_eq!(PtyFramePayload::decode(&[]), None);
        assert_eq!(PtyFramePayload::decode(&[1]), None); // <2 header bytes
                                                         // Claims a 5-byte id but only 1 follows.
        assert_eq!(PtyFramePayload::decode(&[5, 0, b'x']), None);
    }
}
