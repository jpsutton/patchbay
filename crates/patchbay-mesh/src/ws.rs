//! The WebSocket transport and message framing over an established [`Secure`] link.

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc;

use crate::handshake::{Frame, Link, Secure};
use crate::wire::Msg;

pub const DEFAULT_PORT: u16 = 41890;

/// A mesh URL from what a user typed: `host`, `host:port`, `http(s)://…` or `ws(s)://…`.
pub fn normalize_url(s: &str) -> String {
    let s = s.trim().trim_end_matches('/');
    if s.starts_with("ws://") || s.starts_with("wss://") {
        s.to_owned()
    } else if let Some(rest) = s.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = s.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if s.contains(':') {
        format!("ws://{s}")
    } else {
        format!("ws://{s}:{DEFAULT_PORT}")
    }
}

pub fn send(sec: &mut Secure, link: &Link, m: &Msg) -> Result<()> {
    let bytes = serde_json::to_vec(m)?;
    for f in sec.seal(&bytes)? {
        link.tx.send((Instant::now(), f)).map_err(|_| anyhow!("connection closed"))?;
    }
    Ok(())
}

pub async fn recv(sec: &mut Secure, link: &mut Link) -> Result<Option<Msg>> {
    Ok(recv_timed(sec, link).await?.map(|(m, _)| m))
}

/// [`recv`], with how long the message (its last frame) waited here before it was read.
pub async fn recv_timed(sec: &mut Secure, link: &mut Link) -> Result<Option<(Msg, Duration)>> {
    loop {
        let Some((queued, frame)) = link.rx.recv().await else { return Ok(None) };
        let waited = queued.elapsed();
        if let Some(whole) = sec.open(&frame)? {
            return Ok(Some((serde_json::from_slice(&whole)?, waited)));
        }
    }
}

/// How long one frame may take to go out. A peer that stops reading would otherwise block the
/// writer for good, and with it the socket and everything queued for it.
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 1 } else { 60 });

/// Frames over a WebSocket, pumped by two tasks that end with the socket.
///
/// Neither task may outlive the connection: the socket stays open as long as either half is
/// held. The writer gives up on a frame the peer doesn't take within [`WRITE_TIMEOUT`] (then
/// sending on the link fails, so its user sees the connection gone). The reader stops when the
/// link's user drops it, and when the peer's side ends it stops the writer too.
pub fn ws_link<S>(ws: tokio_tungstenite::WebSocketStream<S>) -> Link
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use tokio_tungstenite::tungstenite::Message;
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Frame>();
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let peer_gone = tokio_util::sync::CancellationToken::new();
    let writer_stop = peer_gone.clone();
    tokio::spawn(async move {
        loop {
            // Frames still queued when the link's user drops it go out first.
            let f = tokio::select! {
                f = out_rx.recv() => f,
                _ = writer_stop.cancelled() => None,
            };
            let Some((_, f)) = f else { break };
            match tokio::time::timeout(WRITE_TIMEOUT, sink.send(Message::binary(f))).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => break,
                Err(_) => {
                    tracing::debug!("mesh: a peer took no data for {}s; closing", WRITE_TIMEOUT.as_secs());
                    break;
                }
            }
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), sink.close()).await;
    });
    tokio::spawn(async move {
        loop {
            let m = tokio::select! {
                m = stream.next() => m,
                // The link's user is done with it: no one reads what arrives.
                _ = in_tx.closed() => return,
            };
            match m {
                Some(Ok(Message::Binary(b))) => {
                    if in_tx.send((Instant::now(), b.to_vec())).is_err() {
                        return;
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            }
        }
        peer_gone.cancel();
    });
    Link { tx: out_tx, rx: in_rx }
}

/// Largest WebSocket frame or message either side reads. Every valid frame is one Noise message
/// (at most 65,535 bytes; handshake and relay envelopes ride inside them), so a peer that sends
/// more is refused here, before the socket buffers it, instead of at the 16-64 MiB defaults.
pub const WS_MAX: usize = 65_535 + 1024;

/// Socket limits for every mesh connection, dialed or accepted.
pub fn ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_frame_size(Some(WS_MAX))
        .max_message_size(Some(WS_MAX))
}

/// Dial `url`, giving up after `timeout`.
pub async fn dial(url: &str, timeout: std::time::Duration) -> Result<Link> {
    let (ws, _) = tokio::time::timeout(timeout, tokio_tungstenite::connect_async_with_config(url, Some(ws_config()), false))
        .await
        .map_err(|_| anyhow!("timed out"))??;
    Ok(ws_link(ws))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::Role;

    /// A peer that stops reading ends the link, so the socket doesn't linger with data queued.
    #[tokio::test]
    async fn a_peer_that_stops_reading_closes_the_link() {
        let (a, _peer) = tokio::io::duplex(1024);
        let link = ws_link(tokio_tungstenite::WebSocketStream::from_raw_socket(a, Role::Client, None).await);
        // `_peer` never reads: its buffer fills, and the writer stalls on the next frame.
        let gone = async {
            while link.tx.send((Instant::now(), vec![0u8; 4096])).is_ok() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), gone).await.expect("the link should close");
    }

    /// A raw WebSocket peer that sends `bytes` in one frame; true when the receiving link
    /// (limits as the mesh sets them) ends without delivering anything.
    async fn refuses_frame_of(bytes: usize, server_limits: bool) -> bool {
        use tokio_tungstenite::tungstenite::Message;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let cfg = server_limits.then(ws_config);
            tokio_tungstenite::accept_async_with_config(tcp, cfg).await.unwrap()
        });
        // Dial side: `dial` is the mesh's own connector (limits on); the other leg uses a
        // plain client, so the accepting side's limits are what is tested.
        if server_limits {
            let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}")).await.unwrap();
            let mut server_link = ws_link(server.await.unwrap());
            let (mut sink, _stream) = ws.split();
            let _ = sink.send(Message::binary(vec![0u8; bytes])).await;
            tokio::time::timeout(Duration::from_secs(5), server_link.rx.recv()).await.expect("link should end").is_none()
        } else {
            let mut client = dial(&format!("ws://{addr}"), Duration::from_secs(5)).await.unwrap();
            let mut plain = server.await.unwrap();
            let _ = plain.send(Message::binary(vec![0u8; bytes])).await;
            tokio::time::timeout(Duration::from_secs(5), client.rx.recv()).await.expect("link should end").is_none()
        }
    }

    /// A peer that has not done any Noise handshake can't make the accepting side buffer more
    /// than the frame limit: a 1 MiB frame ends the link with nothing delivered, on both legs.
    #[tokio::test]
    async fn a_one_mib_frame_is_refused_at_the_websocket_layer() {
        assert!(refuses_frame_of(1024 * 1024, true).await, "accept side took a 1 MiB frame");
        assert!(refuses_frame_of(1024 * 1024, false).await, "dial side took a 1 MiB frame");
    }

    /// The largest valid Noise frame still passes the limit.
    #[tokio::test]
    async fn a_full_noise_frame_passes_the_websocket_limit() {
        assert!(!refuses_frame_of(65_535, true).await);
    }
}
