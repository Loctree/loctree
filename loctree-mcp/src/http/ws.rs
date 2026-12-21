//! WebSocket frame policy for `/mcp/ws`.
//!
//! The authenticated upgrade itself needs axum's `ws` feature (`hyper`
//! `OnUpgrade`), which this workspace manifest does not enable. The policy
//! below is what that upgrade must enforce: text JSON-RPC frames only, a
//! 1 MiB cap, a bounded outbound queue, and a 30s ping / two-missed-pong
//! close. `rmcp::transport::sink_stream::SinkStreamTransport` is the bridge
//! once the upgrade yields a UTF-8 text stream. This module does not open a
//! socket.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

// The production binary cannot call this policy until axum's `ws` feature
// is linked. Unit tests cover it. The allow is off when those tests compile.
#![cfg_attr(not(test), allow(dead_code))]

use std::time::Duration;

/// Hard cap on one inbound WebSocket frame.
pub(crate) const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Outbound queue bound per connection. A full queue closes the socket
/// instead of buffering without limit.
pub(crate) const OUTBOUND_QUEUE: usize = 32;

/// Ping cadence.
pub(crate) const PING_INTERVAL: Duration = Duration::from_secs(30);

/// Close after this many pings go unanswered.
pub(crate) const MAX_MISSED_PONGS: u32 = 2;

/// Frame classes the MCP socket accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WsFrameKind {
    Text,
    Binary,
    Ping,
    Pong,
    Close,
}

/// Why a frame was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WsReject {
    Binary,
    TooLarge,
}

/// Accept a client frame. Binary frames and oversized frames are refused.
/// Control frames are allowed through so the ping loop can run.
pub(crate) fn accept_client_frame(kind: WsFrameKind, len: usize) -> Result<(), WsReject> {
    if len > MAX_FRAME_BYTES {
        return Err(WsReject::TooLarge);
    }
    if kind == WsFrameKind::Binary {
        return Err(WsReject::Binary);
    }
    Ok(())
}

/// True when the connection must close for missed pongs.
pub(crate) fn should_close_for_missed_pongs(missed: u32) -> bool {
    missed >= MAX_MISSED_PONGS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_frames_under_the_cap_are_accepted() {
        assert!(accept_client_frame(WsFrameKind::Text, 12).is_ok());
        assert!(accept_client_frame(WsFrameKind::Ping, 0).is_ok());
        assert!(accept_client_frame(WsFrameKind::Pong, 0).is_ok());
        assert!(accept_client_frame(WsFrameKind::Close, 0).is_ok());
    }

    #[test]
    fn binary_and_oversized_frames_are_rejected() {
        assert_eq!(
            accept_client_frame(WsFrameKind::Binary, 4),
            Err(WsReject::Binary)
        );
        assert_eq!(
            accept_client_frame(WsFrameKind::Text, MAX_FRAME_BYTES + 1),
            Err(WsReject::TooLarge)
        );
    }

    #[test]
    fn two_missed_pongs_close_the_socket() {
        assert!(!should_close_for_missed_pongs(1));
        assert!(should_close_for_missed_pongs(2));
        assert_eq!(PING_INTERVAL, Duration::from_secs(30));
        assert_eq!(OUTBOUND_QUEUE, 32);
    }
}
