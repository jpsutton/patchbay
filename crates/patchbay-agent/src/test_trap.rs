//! A loopback redirect trap for tests (the same shape as src-tauri's `test_support::redirect_trap`).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A server answering every request with `status` (301, 307...) pointing at a SECOND loopback
/// server on another port. Returns the first one's base URL and the hit counts of (first, second): a
/// client that follows the redirect shows up as a hit on the second, and would carry its
/// credentials there. Both serve until the test's runtime ends.
pub async fn redirect_trap(status: u16) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let (first, second) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target.local_addr().unwrap().port();
    let hits = second.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = target.accept().await {
            hits.fetch_add(1, Ordering::SeqCst);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").await;
        }
    });
    let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_port = origin.local_addr().unwrap().port();
    let hits = first.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = origin.accept().await {
            hits.fetch_add(1, Ordering::SeqCst);
            let _ = s.read(&mut [0u8; 16384]).await;
            let reply = format!("HTTP/1.1 {status} Redirect\r\nlocation: http://127.0.0.1:{target_port}/elsewhere\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            let _ = s.write_all(reply.as_bytes()).await;
        }
    });
    (format!("http://127.0.0.1:{origin_port}"), first, second)
}
